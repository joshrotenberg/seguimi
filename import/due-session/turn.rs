//! What the end of a session file says: the state of the last turn, the
//! last prompt, and for Claude Code the directory and how it was started.
//!
//! A turn is one prompt, the work that follows, and one final answer. The
//! last record that says anything about a turn decides, so a plain file is
//! read backwards and reading stops when what is asked for is known.
//!
//! | | Claude Code | Codex |
//! |---|---|---|
//! | Open | A prompt. An assistant message whose `stop_reason` is `tool_use`, `pause_turn` or absent. | `task_started` |
//! | Closed | An assistant message with any other `stop_reason`. `[Request interrupted`. | `task_complete`, `turn_aborted` |
//! | Says nothing | Tool results, text the CLI wrote itself, a compaction summary, a subagent's records, a local command and its output | Everything else |
//! | A prompt | A user message with text that does not begin with `<` | A user message that the CLI did not write itself |

use std::fs::File;
use std::io::{self, BufRead, BufReader, Read, Seek, SeekFrom};
use std::num::NonZeroU8;

use serde_json::Value;

use crate::{Provider, SessionFile};

/// Whether the last turn of a session is still going.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum Turn {
    /// The latest turn has no recorded end.
    Open,
    /// The latest turn completed or was interrupted.
    Closed,
}

impl Turn {
    /// Return the label used for the last turn's state.
    pub fn name(self) -> &'static str {
        match self {
            Turn::Open => "open",
            Turn::Closed => "closed",
        }
    }
}

/// What the end of a session file says.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
#[non_exhaustive]
pub struct End {
    /// `None` when no record in the file decides: the session has no turn.
    pub turn: Option<Turn>,
    /// The first nonblank line of the last prompt, redacted before truncation.
    /// `None` when no prompt was found in the last 16 MB of a plain file.
    pub last_prompt: Option<String>,
    /// Claude Code: the directory, from the last records.
    pub cwd: Option<String>,
    /// Claude Code: how the process was started, such as `cli` or `sdk-cli`.
    pub entrypoint: Option<String>,
}

/// How much of a plain file is read at a time, from its end. Most files
/// decide in their last piece. Codex writes records of up to 47 KB, and a
/// turn's start has been seen 542 KB before the end of a file after one
/// minute of work.
pub(crate) const PIECE: u64 = 256 * 1024;

/// How far back from the end a last prompt is looked for. The prompt of a
/// long turn is far behind the record that decides the turn.
const PROMPT_REACH: u64 = 16 * 1024 * 1024;

/// The state of the last turn in a session file. `None` when no record in
/// the file decides: the session has no turn yet.
/// Returns an error if the file cannot be read.
pub fn turn_at_end(file: &SessionFile) -> io::Result<Option<Turn>> {
    Ok(read(file, false)?.turn)
}

/// The turn and the last prompt of a session file. It reads further back
/// than [`turn_at_end`], for the prompt. The preview keeps up to 60 UTF-16
/// units of redacted text, followed by `...` if it was longer.
/// Returns an error if the file cannot be read.
pub fn end_of(file: &SessionFile) -> io::Result<End> {
    end_with_prompt_chars(file, NonZeroU8::new(60).unwrap())
}

pub(crate) fn end_with_prompt_chars(file: &SessionFile, chars: NonZeroU8) -> io::Result<End> {
    let mut end = read(file, true)?;
    end.last_prompt = end.last_prompt.map(|line| {
        crate::events::cut(&crate::redact::redact_str(&line), usize::from(chars.get()))
    });
    Ok(end)
}

fn read(file: &SessionFile, prompt: bool) -> io::Result<End> {
    let mut rules = Rules::new(file.provider, prompt);
    if file.compressed {
        compressed(file, &mut rules)?;
    } else {
        plain(file, &mut rules)?;
    }
    Ok(rules.end)
}

/// Reads backwards from the end, a piece at a time and each byte once,
/// until the rules have what they want or the start of the file is reached.
/// It holds one piece and the line it is putting together, never the file.
fn plain(file: &SessionFile, rules: &mut Rules) -> io::Result<()> {
    let mut source = File::open(&file.path)?;
    let size = source.metadata()?.len();
    // Everything from `at` on has been read.
    let mut at = size;
    // The parts read so far of a line that begins before `at`, the last
    // part first.
    let mut parts: Vec<Vec<u8>> = Vec::new();
    let whole = |first: &[u8], parts: &mut Vec<Vec<u8>>| {
        let mut line = first.to_vec();
        for part in parts.drain(..).rev() {
            line.extend_from_slice(&part);
        }
        line
    };
    while at > 0 && !rules.done() && !rules.far_enough(size - at) {
        let from = at.saturating_sub(PIECE);
        let mut piece = vec![0; (at - from) as usize];
        source.seek(SeekFrom::Start(from))?;
        source.read_exact(&mut piece)?;
        at = from;
        let Some(last_end) = piece.iter().rposition(|byte| *byte == b'\n') else {
            // No line ends in this piece: it is the middle of one line.
            parts.push(piece);
            continue;
        };
        // The line that ends after this piece: its start is here.
        rules.line(&whole(&piece[last_end + 1..], &mut parts));
        // The first line of the piece is cut by `from`, unless the piece
        // starts the file. It waits for the piece before it.
        let first_end = (from > 0)
            .then(|| piece.iter().position(|byte| *byte == b'\n'))
            .flatten();
        let start = first_end.map_or(0, |end| end + 1);
        if start <= last_end {
            for line in piece[start..last_end].rsplit(|byte| *byte == b'\n') {
                if rules.done() {
                    return Ok(());
                }
                rules.line(line);
            }
        }
        if let Some(end) = first_end {
            piece.truncate(end);
            parts.push(piece);
        }
    }
    // The start of the file: what is left is its first line.
    if at == 0 && !rules.done() {
        rules.line(&whole(&[], &mut parts));
    }
    Ok(())
}

/// A compressed stream cannot be read from its end, so it is read through,
/// and the last record that decides is the answer. Only Codex compresses
/// its files, and each of its records decides on its own, so reading
/// forwards gives what reading backwards would. One line is held at a time.
fn compressed(file: &SessionFile, rules: &mut Rules) -> io::Result<()> {
    let mut reader = BufReader::new(zstd::Decoder::new(File::open(&file.path)?)?);
    rules.forwards = true;
    let mut line = Vec::new();
    loop {
        line.clear();
        if reader.read_until(b'\n', &mut line)? == 0 {
            return Ok(());
        }
        rules.line(line.strip_suffix(b"\n").unwrap_or(&line));
    }
}

/// What the lines of a file say. A plain file's lines are given last to
/// first, and the first record that decides is kept. A compressed file's
/// are given first to last, and the last is kept.
struct Rules {
    provider: Provider,
    /// Whether the last prompt is wanted too.
    prompt: bool,
    forwards: bool,
    /// Claude Code: the output of a local command was seen, so the record
    /// before it, the command's name, starts no turn.
    local: bool,
    end: End,
}

impl Rules {
    fn new(provider: Provider, prompt: bool) -> Self {
        Rules {
            provider,
            prompt,
            forwards: false,
            local: false,
            end: End::default(),
        }
    }

    /// Nothing more is wanted from the file.
    fn done(&self) -> bool {
        !self.forwards
            && self.end.turn.is_some()
            && (!self.prompt || self.end.last_prompt.is_some())
    }

    /// The turn is known and the prompt was not found this far back.
    fn far_enough(&self, read: u64) -> bool {
        self.end.turn.is_some() && read >= PROMPT_REACH
    }

    fn decide(&mut self, turn: Turn) {
        if self.forwards || self.end.turn.is_none() {
            self.end.turn = Some(turn);
        }
    }

    fn line(&mut self, line: &[u8]) {
        // A bad byte inside a record does not hide the record.
        let line = String::from_utf8_lossy(line);
        match self.provider {
            Provider::Claude => self.claude(&line),
            Provider::Codex => self.codex(&line),
        }
    }

    fn claude(&mut self, line: &str) {
        // Most lines are neither, and a tool result can be megabytes long.
        // Once the turn is known only a prompt is looked for.
        let user = line.contains(r#""type":"user""#);
        let wanted = if self.end.turn.is_some() {
            user && !line.contains(r#""tool_use_id":""#)
        } else {
            user || line.contains(r#""type":"assistant""#)
        };
        if !wanted {
            return;
        }
        // The last line of a file that is being written can be cut short.
        let Ok(record) = serde_json::from_str::<Value>(line) else {
            return;
        };
        if truthy(record.get("isSidechain")) {
            return;
        }
        let text_at = |key: &str| record.get(key).and_then(Value::as_str).map(str::to_owned);
        if self.end.cwd.is_none() {
            self.end.cwd = text_at("cwd");
        }
        if self.end.entrypoint.is_none() {
            self.end.entrypoint = text_at("entrypoint");
        }
        let message = record.get("message");
        match record.get("type").and_then(Value::as_str) {
            Some("assistant") => {
                // No reason yet: the message is still being written.
                let open = match message.and_then(|message| message.get("stop_reason")) {
                    None | Some(Value::Null | Value::Bool(false)) => true,
                    Some(Value::String(reason)) => {
                        matches!(reason.as_str(), "tool_use" | "pause_turn")
                    }
                    Some(_) => false,
                };
                self.decide(if open { Turn::Open } else { Turn::Closed });
            }
            Some("user") => {
                // No text: tool results.
                let Some(text) = message
                    .and_then(|message| message.get("content"))
                    .and_then(text_of)
                else {
                    return;
                };
                if truthy(record.get("isMeta")) || truthy(record.get("isCompactSummary")) {
                    return;
                }
                if text.starts_with("[Request interrupted") {
                    self.decide(Turn::Closed);
                    return;
                }
                let start = text.trim_start();
                // A local command is two records: its name, then its output.
                if ["<local-command-std", "<bash-input", "<bash-std"]
                    .iter()
                    .any(|tag| start.starts_with(tag))
                {
                    self.local = true;
                    return;
                }
                if self.local && start.starts_with("<command-name>") {
                    self.local = false;
                    return;
                }
                self.decide(Turn::Open);
                // Text in a tag is the CLI's or the harness's, not a
                // person's.
                if self.prompt && self.end.last_prompt.is_none() && !start.starts_with('<') {
                    self.end.last_prompt = Some(first_line(&text).to_owned());
                }
            }
            _ => {}
        }
    }

    fn codex(&mut self, line: &str) {
        // A compressed file is read through, so a line is parsed only when
        // it can say something.
        let event = (self.forwards || self.end.turn.is_none())
            && line.contains(r#""event_msg""#)
            && TASK_EVENTS.iter().any(|event| line.contains(event));
        let prompt = self.prompt
            && (self.forwards || self.end.last_prompt.is_none())
            && line.contains(r#""role":"user""#);
        if !event && !prompt {
            return;
        }
        let Ok(record) = serde_json::from_str::<Value>(line) else {
            return;
        };
        let payload = record.get("payload");
        let kind = payload
            .and_then(|payload| payload.get("type"))
            .and_then(Value::as_str);
        match record.get("type").and_then(Value::as_str) {
            Some("event_msg") if event => match kind {
                Some("task_started") => self.decide(Turn::Open),
                Some("task_complete" | "turn_aborted") => self.decide(Turn::Closed),
                _ => {}
            },
            Some("response_item") if prompt && kind == Some("message") => {
                let payload = payload.expect("a kind comes from a payload");
                if payload.get("role").and_then(Value::as_str) != Some("user") {
                    return;
                }
                let texts: Vec<&str> = payload
                    .get("content")
                    .and_then(Value::as_array)
                    .into_iter()
                    .flatten()
                    .filter(|part| part.get("type").and_then(Value::as_str) == Some("input_text"))
                    .filter_map(|part| part.get("text").and_then(Value::as_str))
                    .collect();
                let text = texts.join("\n");
                let start = text.trim_start();
                if text.trim().is_empty() || CODEX_OWN.iter().any(|own| start.starts_with(own)) {
                    return;
                }
                self.end.last_prompt = Some(first_line(&text).to_owned());
            }
            _ => {}
        }
    }
}

/// The three events that decide a Codex turn.
const TASK_EVENTS: [&str; 3] = ["task_started", "task_complete", "turn_aborted"];

/// How the user messages that Codex writes itself begin.
const CODEX_OWN: [&str; 5] = [
    "<environment_context>",
    "<user_instructions>",
    "<INSTRUCTIONS>",
    "<turn_aborted>",
    "# AGENTS.md instructions",
];

/// The first nonblank line, before redaction or truncation.
fn first_line(text: &str) -> &str {
    text.lines()
        .find(|line| !line.trim().is_empty())
        .unwrap_or("")
        .trim()
}

/// A flag is set unless it is missing, null or false, as the scripts read
/// it.
fn truthy(flag: Option<&Value>) -> bool {
    !matches!(flag, None | Some(Value::Null | Value::Bool(false)))
}

/// The text of a Claude Code message: the content itself, or its text blocks
/// joined. `None` when it has neither.
fn text_of(content: &Value) -> Option<String> {
    match content {
        Value::String(text) => Some(text.clone()),
        Value::Array(blocks) => {
            let texts: Vec<&str> = blocks
                .iter()
                .filter(|block| block.get("type").and_then(Value::as_str) == Some("text"))
                .filter_map(|block| block.get("text").and_then(Value::as_str))
                .collect();
            (!texts.is_empty()).then(|| texts.join("\n"))
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testdir::TestDir;

    // Records as the CLIs write them: compact JSON, one to a line.
    const PROMPT: &str = r#"{"type":"user","message":{"role":"user","content":"Fix the test."}}"#;
    const TOOL_USE: &str = r#"{"type":"assistant","message":{"role":"assistant","stop_reason":"tool_use","content":[{"type":"tool_use","name":"Bash"}]}}"#;
    const TOOL_RESULT: &str = r#"{"type":"user","message":{"role":"user","content":[{"type":"tool_result","content":"ok"}]}}"#;
    const ANSWER: &str = r#"{"type":"assistant","message":{"role":"assistant","stop_reason":"end_turn","content":[{"type":"text","text":"Done."}]}}"#;
    const STREAMING: &str = r#"{"type":"assistant","message":{"role":"assistant","stop_reason":null,"content":[{"type":"text","text":"Do"}]}}"#;
    const INTERRUPTED: &str = r#"{"type":"user","message":{"role":"user","content":[{"type":"text","text":"[Request interrupted by user for tool use]"}]}}"#;
    const META: &str = r#"{"type":"user","isMeta":true,"message":{"role":"user","content":"Caveat: the messages below were generated by the user."}}"#;
    const SUMMARY: &str = r#"{"type":"user","isCompactSummary":true,"message":{"role":"user","content":"This session is being continued."}}"#;
    const SIDECHAIN: &str = r#"{"type":"user","isSidechain":true,"message":{"role":"user","content":"Search the repository."}}"#;
    const COMMAND_NAME: &str = r#"{"type":"user","message":{"role":"user","content":"<command-name>/model</command-name>"}}"#;
    const COMMAND_OUTPUT: &str = r#"{"type":"user","message":{"role":"user","content":"<local-command-stdout>Set model</local-command-stdout>"}}"#;
    const OTHER: &str =
        r#"{"type":"cost-state","note":"a prompt holds \"type\":\"user\" only escaped"}"#;

    const STARTED: &str =
        r#"{"type":"event_msg","payload":{"type":"task_started","turn_id":"t1"}}"#;
    const COMPLETE: &str =
        r#"{"type":"event_msg","payload":{"type":"task_complete","turn_id":"t1"}}"#;
    const ABORTED: &str =
        r#"{"type":"event_msg","payload":{"type":"turn_aborted","reason":"interrupted"}}"#;
    const TOKENS: &str = r#"{"type":"event_msg","payload":{"type":"token_count"}}"#;
    const ITEM: &str = r#"{"type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"an \"event_msg\" in a prompt"}]}}"#;

    fn file(dir: &TestDir, name: &str, lines: &[&str]) -> SessionFile {
        let mut text = lines.join("\n");
        text.push('\n');
        SessionFile::from_path(dir.write(name, text.as_bytes())).expect("a session file")
    }

    fn claude(lines: &[&str]) -> Option<Turn> {
        let dir = TestDir::new();
        turn_at_end(&file(&dir, "s.jsonl", lines)).expect("the file is read")
    }

    fn codex_turn(lines: &[&str]) -> Option<Turn> {
        let dir = TestDir::new();
        turn_at_end(&file(&dir, "rollout-2026-11-28T15-57-33-id.jsonl", lines))
            .expect("the file is read")
    }

    #[test]
    fn claude_a_prompt_opens_a_turn() {
        assert_eq!(claude(&[PROMPT]), Some(Turn::Open));
        assert_eq!(claude(&[PROMPT, ANSWER, PROMPT]), Some(Turn::Open));
    }

    #[test]
    fn claude_a_turn_stays_open_while_tools_run() {
        assert_eq!(claude(&[PROMPT, TOOL_USE]), Some(Turn::Open));
        assert_eq!(claude(&[PROMPT, TOOL_USE, TOOL_RESULT]), Some(Turn::Open));
        assert_eq!(claude(&[PROMPT, STREAMING]), Some(Turn::Open));
    }

    #[test]
    fn claude_an_answer_closes_the_turn() {
        assert_eq!(
            claude(&[PROMPT, TOOL_USE, TOOL_RESULT, ANSWER]),
            Some(Turn::Closed)
        );
    }

    #[test]
    fn claude_an_interruption_closes_the_turn() {
        assert_eq!(
            claude(&[PROMPT, TOOL_USE, TOOL_RESULT, INTERRUPTED]),
            Some(Turn::Closed)
        );
    }

    #[test]
    fn claude_records_that_say_nothing_are_passed_over() {
        assert_eq!(
            claude(&[PROMPT, ANSWER, META, SUMMARY, SIDECHAIN, OTHER]),
            Some(Turn::Closed)
        );
        assert_eq!(claude(&[META, SUMMARY, SIDECHAIN, OTHER]), None);
    }

    #[test]
    fn claude_a_local_command_starts_no_turn() {
        assert_eq!(
            claude(&[PROMPT, ANSWER, COMMAND_NAME, COMMAND_OUTPUT]),
            Some(Turn::Closed)
        );
        assert_eq!(claude(&[COMMAND_NAME, COMMAND_OUTPUT]), None);
    }

    #[test]
    fn claude_a_command_with_no_local_output_is_a_prompt() {
        assert_eq!(claude(&[PROMPT, ANSWER, COMMAND_NAME]), Some(Turn::Open));
    }

    #[test]
    fn codex_the_last_task_event_decides() {
        assert_eq!(codex_turn(&[STARTED]), Some(Turn::Open));
        assert_eq!(codex_turn(&[STARTED, TOKENS, ITEM]), Some(Turn::Open));
        assert_eq!(codex_turn(&[STARTED, COMPLETE]), Some(Turn::Closed));
        assert_eq!(codex_turn(&[STARTED, ABORTED, TOKENS]), Some(Turn::Closed));
        assert_eq!(codex_turn(&[STARTED, COMPLETE, STARTED]), Some(Turn::Open));
    }

    #[test]
    fn a_file_with_no_turn_has_none() {
        assert_eq!(codex_turn(&[TOKENS, ITEM]), None);
        assert_eq!(claude(&[OTHER]), None);
        let dir = TestDir::new();
        let empty = SessionFile::from_path(dir.write("empty.jsonl", b"")).expect("a session file");
        assert_eq!(turn_at_end(&empty).expect("read"), None);
    }

    #[test]
    fn a_last_line_cut_short_is_passed_over() {
        let dir = TestDir::new();
        let text = format!(
            "{STARTED}\n{COMPLETE}\n{{\"type\":\"event_msg\",\"payload\":{{\"type\":\"task_sta"
        );
        let cut = SessionFile::from_path(
            dir.write("rollout-2026-11-28T15-57-33-id.jsonl", text.as_bytes()),
        )
        .expect("a session file");
        assert_eq!(turn_at_end(&cut).expect("read"), Some(Turn::Closed));
    }

    /// A record of `size` bytes that says nothing, as a long tool result is.
    fn filler(size: usize) -> String {
        format!(
            r#"{{"type":"response_item","payload":{{"output":"{}"}}}}"#,
            "x".repeat(size)
        )
    }

    #[test]
    fn the_deciding_record_can_be_far_behind_the_end() {
        // 20 records of 100 KB after the start of the turn: 2 MB, eight
        // times the first piece.
        let long = filler(100 * 1024);
        let mut lines = vec![STARTED, COMPLETE, STARTED];
        lines.extend(std::iter::repeat_n(long.as_str(), 20));
        assert_eq!(codex_turn(&lines), Some(Turn::Open));
    }

    #[test]
    fn one_line_longer_than_every_piece_is_still_read() {
        // A single 3 MB record after the deciding one: the first pieces hold
        // no line end at all.
        let long = filler(3 * 1024 * 1024);
        assert_eq!(codex_turn(&[STARTED, COMPLETE, &long]), Some(Turn::Closed));
        assert_eq!(codex_turn(&[&long]), None);
    }

    fn compressed_file(dir: &TestDir, lines: &[&str]) -> SessionFile {
        let mut text = lines.join("\n");
        text.push('\n');
        let bytes = zstd::encode_all(text.as_bytes(), 3).expect("compressed");
        SessionFile::from_path(dir.write("rollout-2026-07-28T17-47-42-id.jsonl.zst", &bytes))
            .expect("a session file")
    }

    #[test]
    fn a_compressed_file_is_read() {
        let dir = TestDir::new();
        let file = compressed_file(&dir, &[STARTED, TOKENS, COMPLETE, TOKENS]);
        assert!(file.compressed);
        assert_eq!(turn_at_end(&file).expect("read"), Some(Turn::Closed));
        let none = compressed_file(&dir, &[TOKENS]);
        assert_eq!(turn_at_end(&none).expect("read"), None);
    }

    #[test]
    fn a_compressed_file_is_read_through_to_its_last_deciding_record() {
        // 6 MB after the deciding record.
        let dir = TestDir::new();
        let long = filler(1024 * 1024);
        let mut lines = vec![STARTED];
        lines.extend(std::iter::repeat_n(long.as_str(), 6));
        let file = compressed_file(&dir, &lines);
        assert_eq!(turn_at_end(&file).expect("read"), Some(Turn::Open));
    }

    #[test]
    fn flags_and_stop_reasons_are_read_as_the_scripts_read_them() {
        // A flag is set by any value but null and false.
        let side = r#"{"type":"user","isSidechain":1,"message":{"role":"user","content":"x"}}"#;
        let not_side =
            r#"{"type":"user","isSidechain":null,"message":{"role":"user","content":"x"}}"#;
        assert_eq!(claude(&[side]), None);
        assert_eq!(claude(&[not_side]), Some(Turn::Open));
        // No stop reason leaves the turn open. Any other value closes it.
        let none = r#"{"type":"assistant","message":{"role":"assistant","content":[]}}"#;
        let pause = r#"{"type":"assistant","message":{"stop_reason":"pause_turn"}}"#;
        let odd = r#"{"type":"assistant","message":{"stop_reason":7}}"#;
        assert_eq!(claude(&[none]), Some(Turn::Open));
        assert_eq!(claude(&[pause]), Some(Turn::Open));
        assert_eq!(claude(&[odd]), Some(Turn::Closed));
    }

    #[test]
    fn a_bad_byte_in_a_record_does_not_hide_it() {
        let dir = TestDir::new();
        let mut bytes = STARTED.as_bytes().to_vec();
        bytes.extend_from_slice(
            b"\n{\"type\":\"event_msg\",\"payload\":{\"type\":\"task_complete\",\"note\":\"",
        );
        bytes.push(0xff);
        bytes.extend_from_slice(b"\"}}\n");
        let file =
            SessionFile::from_path(dir.write("rollout-2026-11-28T15-57-33-id.jsonl", &bytes))
                .expect("a session file");
        assert_eq!(turn_at_end(&file).expect("read"), Some(Turn::Closed));
    }

    #[test]
    fn lines_are_whole_wherever_a_piece_cuts_them() {
        // Records of every length around the piece size, so that pieces
        // start at a line end, just after one, and in the middle of a line.
        let piece = PIECE as usize;
        for size in [
            piece - 60,
            piece - 59,
            piece - 58,
            piece - 1,
            piece,
            piece + 1,
            2 * piece,
        ] {
            let long = filler(size);
            assert_eq!(
                codex_turn(&[STARTED, COMPLETE, &long, &long]),
                Some(Turn::Closed),
                "{size}"
            );
            assert_eq!(
                codex_turn(&[STARTED, &long, "", &long, ""]),
                Some(Turn::Open),
                "{size}"
            );
            assert_eq!(claude(&[PROMPT, &long, &long]), Some(Turn::Open), "{size}");
        }
    }

    #[test]
    fn a_missing_file_is_an_error() {
        let file = SessionFile::from_path("/nonexistent/s.jsonl").expect("a session file");
        assert!(turn_at_end(&file).is_err());
    }

    // --- the last prompt ----------------------------------------------------

    const CODEX_PROMPT: &str = r#"{"type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"\n  Review the diff.\nThen say so."}]}}"#;
    const CODEX_OWN_TEXT: &str = r#"{"type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"<environment_context>cwd</environment_context>"}]}}"#;
    const CLAUDE_AT: &str = r#"{"type":"user","cwd":"/work/app","entrypoint":"sdk-cli","message":{"role":"user","content":"Second prompt"}}"#;
    const HARNESS: &str = r#"{"type":"user","message":{"role":"user","content":"<task-notification>done</task-notification>"}}"#;

    fn claude_end(lines: &[&str]) -> End {
        let dir = TestDir::new();
        end_of(&file(&dir, "s.jsonl", lines)).expect("the file is read")
    }

    fn codex_end(lines: &[&str]) -> End {
        let dir = TestDir::new();
        end_of(&file(&dir, "rollout-2026-11-28T15-57-33-id.jsonl", lines)).expect("read")
    }

    #[test]
    fn prompt_starts_at_the_first_nonblank_line() {
        assert_eq!(first_line("\n  Fix it.  \nMore"), "Fix it.");
        assert_eq!(first_line(""), "");
    }

    #[test]
    fn claude_the_last_prompt_is_the_last_text_a_person_or_caller_wrote() {
        let end = claude_end(&[PROMPT, ANSWER, CLAUDE_AT, TOOL_USE, TOOL_RESULT, ANSWER]);
        assert_eq!(end.turn, Some(Turn::Closed));
        assert_eq!(end.last_prompt.as_deref(), Some("Second prompt"));
        assert_eq!(end.cwd.as_deref(), Some("/work/app"));
        assert_eq!(end.entrypoint.as_deref(), Some("sdk-cli"));
    }

    #[test]
    fn claude_text_in_a_tag_opens_a_turn_and_is_not_the_prompt() {
        let end = claude_end(&[PROMPT, ANSWER, HARNESS]);
        assert_eq!(end.turn, Some(Turn::Open));
        assert_eq!(end.last_prompt.as_deref(), Some("Fix the test."));
    }

    #[test]
    fn codex_the_last_prompt_is_the_last_user_message_codex_did_not_write() {
        let end = codex_end(&[
            CODEX_OWN_TEXT,
            STARTED,
            CODEX_PROMPT,
            COMPLETE,
            CODEX_OWN_TEXT,
        ]);
        assert_eq!(end.turn, Some(Turn::Closed));
        assert_eq!(end.last_prompt.as_deref(), Some("Review the diff."));
        assert_eq!(codex_end(&[STARTED, CODEX_OWN_TEXT]).last_prompt, None);
    }

    #[test]
    fn the_prompt_of_a_long_turn_is_found_behind_the_record_that_decides() {
        let long = filler(300 * 1024);
        let end = codex_end(&[STARTED, CODEX_PROMPT, &long, &long, &long, COMPLETE]);
        assert_eq!(end.turn, Some(Turn::Closed));
        assert_eq!(end.last_prompt.as_deref(), Some("Review the diff."));
    }

    #[test]
    fn compressed_prompt_previews_count_utf16_units() {
        let dir = TestDir::new();
        let prompt = CODEX_PROMPT.replace("Review the diff.", &"🦀".repeat(130));
        let file = compressed_file(&dir, &[STARTED, &prompt]);
        for (end, expected) in [
            (end_of(&file), format!("{}...", "🦀".repeat(30))),
            (
                end_with_prompt_chars(&file, crate::Query::DEFAULT_PROMPT_CHARS),
                format!("{}...", "🦀".repeat(80)),
            ),
            (
                end_with_prompt_chars(&file, NonZeroU8::MAX),
                format!("{}?...", "🦀".repeat(127)),
            ),
        ] {
            assert_eq!(end.unwrap().last_prompt, Some(expected));
        }
    }

    #[test]
    fn a_compressed_file_gives_its_last_prompt_too() {
        let dir = TestDir::new();
        let other = CODEX_PROMPT.replace("Review the diff.", "First.");
        let file = compressed_file(&dir, &[STARTED, &other, COMPLETE, STARTED, CODEX_PROMPT]);
        let end = end_of(&file).expect("read");
        assert_eq!(end.turn, Some(Turn::Open));
        assert_eq!(end.last_prompt.as_deref(), Some("Review the diff."));
    }
}
