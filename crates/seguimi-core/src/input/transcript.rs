//! The filter over a host transcript, Claude Code's or Codex's.
//!
//! Kept: the user's prompts, visible assistant text, tool calls by name and
//! arguments, and a short part of tool results. Dropped: thinking, blobs,
//! images, attachments, what a file read returned, seguimi's own calls, and
//! every record that is not part of the conversation.
//!
//! The file is read line by line from a byte offset, with the line readers of
//! the wrapper crates, and never loaded whole.

use std::{
    collections::HashMap,
    fs::File,
    io::{self, Read, Seek, SeekFrom},
    path::Path,
};

use memchr::memmem;
use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::{session::Provider, text::head};

const MAX_LINE_BYTES: usize = 4 * 1024 * 1024;
const MAX_TEXT_BYTES: usize = 4 * 1024;
const MAX_ARGUMENT_BYTES: usize = 2 * 1024;
const MAX_REQUEST_BYTES: usize = 8 * 1024;
const MAX_RESULT_LINE_BYTES: usize = 200;
/// Lines kept from the end of a build or test result.
const BUILD_LINES: usize = 20;
/// Lines kept from the start of any other result.
const OTHER_LINES: usize = 5;
/// The bytes before an offset that identify it.
const ANCHOR_BYTES: u64 = 256;
/// Commands whose result is a build or a test run.
const BUILD_COMMANDS: [&str; 9] = [
    "cargo", "npm", "pnpm", "yarn", "pytest", "go test", "go build", "mix", "make",
];
/// Commands that only show a file.
const READ_COMMANDS: [&str; 7] = ["cat", "head", "tail", "sed", "nl", "less", "bat"];

#[derive(Debug, Default, PartialEq, Eq)]
pub struct Activity {
    /// One entry per kept record part, oldest first.
    pub lines: Vec<String>,
    /// The last prompt of the user in the part that was read.
    pub latest_request: Option<String>,
    /// Where the next read starts: after the last complete line.
    pub offset: u64,
    /// A hash of the bytes before `offset`, to notice a rewritten file.
    pub anchor: String,
    /// The file was not the one the offset was taken from, so the read
    /// started over and kept what follows the last prompt.
    pub reset: bool,
    /// The number of the last turn read: turns are counted by user prompts
    /// from the start of the transcript.
    pub turns: u32,
    /// Files that the session's tool calls wrote, as the calls name them,
    /// oldest first. Relative paths are relative to the session's cwd.
    pub written: Vec<String>,
}

/// How a read treats what it finds.
#[derive(Clone, Copy, Debug, Default)]
pub struct Options<'a> {
    /// The anchor saved with the offset.
    pub anchor: Option<&'a str>,
    /// The diff shows the content of edits, so calls keep only the path and
    /// a line count.
    pub reduce_edits: bool,
    /// The turns before the offset.
    pub first_turn: u32,
}

fn cut(text: &str, limit: usize) -> String {
    let kept = head(text.trim(), limit);
    if kept.len() < text.trim().len() {
        format!("{kept} [cut]")
    } else {
        kept.to_owned()
    }
}

/// seguimi's own tool calls are not the session's work.
pub fn own_tool(name: &str) -> bool {
    name.starts_with("mcp__seguimi__") || name.starts_with("mcp__plugin_seguimi_")
}

/// What becomes of a tool's result.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Shown {
    /// What a file read returned is in the workspace already.
    Nothing,
    /// The end: where a build or a test run says how it went.
    End,
    Start,
}

/// The first words of each command in a shell line, without what only sets
/// it up.
fn commands(line: &str) -> impl Iterator<Item = String> + '_ {
    line.split(['\n', ';', '|'])
        .flat_map(|part| part.split("&&"))
        .map(|part| {
            part.split_whitespace()
                .skip_while(|word| {
                    matches!(*word, "rtk" | "env" | "time" | "sudo" | "exec" | "command")
                        || (word.contains('=') && !word.starts_with('-'))
                })
                .take(2)
                .collect::<Vec<_>>()
                .join(" ")
        })
        .filter(|command| !command.is_empty())
}

fn starts(command: &str, with: &str) -> bool {
    command == with
        || command
            .strip_prefix(with)
            .is_some_and(|rest| rest.starts_with(' '))
}

fn shown(tool: &str, command: Option<&str>) -> Shown {
    if matches!(tool, "Read" | "NotebookRead" | "view_image") {
        return Shown::Nothing;
    }
    let Some(command) = command else {
        return Shown::Start;
    };
    let commands: Vec<String> = commands(command).collect();
    if commands
        .iter()
        .any(|command| BUILD_COMMANDS.iter().any(|build| starts(command, build)))
    {
        Shown::End
    } else if !commands.is_empty()
        && commands.iter().all(|command| {
            let first = command.split(' ').next().unwrap_or_default();
            READ_COMMANDS.contains(&first)
        })
    {
        Shown::Nothing
    } else {
        Shown::Start
    }
}

fn result_text(tool: &str, status: &str, output: &str, shown: Shown) -> Option<String> {
    let lines: Vec<&str> = output
        .lines()
        .map(str::trim_end)
        .filter(|line| !line.trim().is_empty())
        .collect();
    let (kept, cut_note) = match shown {
        Shown::Nothing => return None,
        Shown::End => {
            let from = lines.len().saturating_sub(BUILD_LINES);
            (
                &lines[from..],
                (from > 0).then(|| format!("[{from} earlier lines cut]")),
            )
        }
        Shown::Start => {
            let to = lines.len().min(OTHER_LINES);
            (
                &lines[..to],
                (to < lines.len()).then(|| format!("[{} more lines cut]", lines.len() - to)),
            )
        }
    };
    let mut text = format!("result of {tool}{status}:");
    if shown == Shown::End
        && let Some(note) = &cut_note
    {
        text.push_str(&format!("\n  {note}"));
    }
    for line in kept {
        text.push_str(&format!("\n  {}", cut(line, MAX_RESULT_LINE_BYTES)));
    }
    if shown == Shown::Start
        && let Some(note) = &cut_note
    {
        text.push_str(&format!("\n  {note}"));
    }
    Some(text)
}

fn count_lines(text: Option<&str>) -> usize {
    text.map_or(0, |text| text.lines().count())
}

/// An edit as its path and size, when the diff shows the rest.
fn reduced_edit(tool: &str, input: &Value) -> Option<String> {
    let path = input["file_path"]
        .as_str()
        .or_else(|| input["notebook_path"].as_str())?;
    match tool {
        "Write" => Some(format!(
            "{path} ({} lines written)",
            count_lines(input["content"].as_str())
        )),
        "Edit" => Some(format!(
            "{path} (-{} +{} lines)",
            count_lines(input["old_string"].as_str()),
            count_lines(input["new_string"].as_str())
        )),
        "MultiEdit" => {
            let edits = input["edits"].as_array().map_or(&[][..], Vec::as_slice);
            let sum = |key: &str| -> usize {
                edits
                    .iter()
                    .map(|edit| count_lines(edit[key].as_str()))
                    .sum()
            };
            Some(format!(
                "{path} (-{} +{} lines)",
                sum("old_string"),
                sum("new_string")
            ))
        }
        "NotebookEdit" => Some(path.to_owned()),
        _ => None,
    }
}

/// The files a Codex patch adds, updates, deletes or moves to.
fn patch_files(patch: &str) -> impl Iterator<Item = String> + '_ {
    patch.lines().filter_map(|line| {
        [
            "*** Add File: ",
            "*** Update File: ",
            "*** Delete File: ",
            "*** Move to: ",
        ]
        .into_iter()
        .find_map(|mark| Some(line.strip_prefix(mark)?.trim().to_owned()))
        .filter(|path| !path.is_empty())
    })
}

/// A Codex patch as its files and size.
fn reduced_patch(patch: &str) -> String {
    let mut files = Vec::new();
    let (mut added, mut removed) = (0, 0);
    for line in patch.lines() {
        let file = [
            ("*** Add File: ", "add"),
            ("*** Update File: ", "update"),
            ("*** Delete File: ", "delete"),
        ]
        .into_iter()
        .find_map(|(mark, verb)| Some(format!("{verb} {}", line.strip_prefix(mark)?.trim())));
        match file {
            Some(file) => files.push(file),
            None if line.starts_with('+') => added += 1,
            None if line.starts_with('-') => removed += 1,
            None => {}
        }
    }
    format!("{} (+{added} -{removed} lines)", files.join(", "))
}

/// A tool call that may still get its result.
struct Call {
    tool: String,
    shown: Shown,
}

struct Filter<'a> {
    activity: Activity,
    options: Options<'a>,
    calls: HashMap<String, Call>,
}

impl Filter<'_> {
    fn user(&mut self, text: &str) {
        if self.activity.reset {
            // Only what follows the last prompt is known to be new.
            self.activity.lines.clear();
            self.calls.clear();
        }
        self.activity.turns += 1;
        self.activity.lines.push(format!(
            "user (turn {}): {}",
            self.activity.turns,
            cut(text, MAX_TEXT_BYTES)
        ));
        self.activity.latest_request = Some(cut(text, MAX_REQUEST_BYTES));
    }

    fn assistant(&mut self, text: &str) {
        self.activity
            .lines
            .push(format!("assistant: {}", cut(text, MAX_TEXT_BYTES)));
    }

    fn call(&mut self, id: Option<&str>, tool: &str, arguments: &str, command: Option<&str>) {
        if own_tool(tool) {
            return;
        }
        self.activity.lines.push(format!(
            "tool {tool}: {}",
            cut(arguments, MAX_ARGUMENT_BYTES)
        ));
        if let Some(id) = id {
            self.calls.insert(
                id.to_owned(),
                Call {
                    tool: tool.to_owned(),
                    shown: shown(tool, command),
                },
            );
        }
    }

    fn result(&mut self, id: Option<&str>, status: &str, output: &str) {
        // The result of a call that was dropped, or made before this read, is
        // dropped too.
        let Some(call) = id.and_then(|id| self.calls.remove(id)) else {
            return;
        };
        if let Some(text) = result_text(&call.tool, status, output, call.shown) {
            self.activity.lines.push(text);
        }
    }

    fn claude(&mut self, line: &[u8]) {
        // Most of a transcript's bytes are records that are not looked at.
        let has = |needle: &[u8]| memmem::find(line, needle).is_some();
        let queued = has(br#""queued_command""#);
        if !has(br#""type":"user""#) && !has(br#""type":"assistant""#) && !queued {
            return;
        }
        let Ok(record) = serde_json::from_slice::<Value>(line) else {
            return;
        };
        let kind = record["type"].as_str().unwrap_or_default();
        if record["isSidechain"] == true {
            return;
        }
        // A prompt that the user sent while the turn was running.
        if kind == "attachment" {
            let attachment = &record["attachment"];
            if attachment["type"] == "queued_command"
                && attachment["commandMode"] == "prompt"
                && attachment["origin"]["kind"] != "task-notification"
                && let Some(text) = attachment["prompt"].as_str().and_then(claude_prompt)
            {
                self.user(&text);
            }
            return;
        }
        if !matches!(kind, "user" | "assistant")
            || record["isMeta"] == true
            || record["isCompactSummary"] == true
            // Text that the host wrote in the user's place.
            || record["turnOrigin"] == "host_synthetic"
        {
            return;
        }
        let content = &record["message"]["content"];
        let text_block;
        let blocks = match content {
            Value::String(text) => {
                text_block = [serde_json::json!({"type": "text", "text": text})];
                &text_block[..]
            }
            Value::Array(blocks) => blocks.as_slice(),
            _ => return,
        };
        for block in blocks {
            match (kind, block["type"].as_str()) {
                ("user", Some("text")) => {
                    let text = block["text"].as_str().unwrap_or_default();
                    if text.trim().starts_with("[Request interrupted by user") {
                        // Part of what happened, and not a request.
                        self.activity
                            .lines
                            .push("user: (interrupted the turn)".to_owned());
                    } else if let Some(text) = claude_prompt(text) {
                        self.user(&text);
                    }
                }
                ("user", Some("tool_result")) => {
                    let output = match &block["content"] {
                        Value::String(text) => text.clone(),
                        Value::Array(parts) => parts
                            .iter()
                            .filter_map(|part| part["text"].as_str())
                            .collect::<Vec<_>>()
                            .join("\n"),
                        _ => String::new(),
                    };
                    let status = if block["is_error"] == true {
                        " (failed)"
                    } else {
                        ""
                    };
                    self.result(block["tool_use_id"].as_str(), status, &output);
                }
                ("assistant", Some("text")) => {
                    let text = block["text"].as_str().unwrap_or_default();
                    if !text.trim().is_empty() {
                        self.assistant(text);
                    }
                }
                ("assistant", Some("tool_use")) => {
                    let tool = block["name"].as_str().unwrap_or("tool");
                    let input = &block["input"];
                    if matches!(tool, "Write" | "Edit" | "MultiEdit" | "NotebookEdit")
                        && let Some(path) = input["file_path"]
                            .as_str()
                            .or_else(|| input["notebook_path"].as_str())
                    {
                        self.activity.written.push(path.to_owned());
                    }
                    let arguments = self
                        .options
                        .reduce_edits
                        .then(|| reduced_edit(tool, input))
                        .flatten()
                        .unwrap_or_else(|| input.to_string());
                    self.call(
                        block["id"].as_str(),
                        tool,
                        &arguments,
                        input["command"].as_str(),
                    );
                }
                _ => {}
            }
        }
    }

    /// One record of a Codex rollout. Only `response_item` records hold the
    /// conversation.
    fn codex(&mut self, line: &[u8]) {
        if memmem::find(line, br#""type":"response_item""#).is_none() {
            return;
        }
        let Ok(record) = serde_json::from_slice::<Value>(line) else {
            return;
        };
        if record["type"] != "response_item" {
            return;
        }
        let payload = &record["payload"];
        match payload["type"].as_str() {
            Some("message") => {
                let text: Vec<&str> = payload["content"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|part| part["text"].as_str())
                    .collect();
                let text = text.join("\n");
                let text = text.trim();
                match payload["role"].as_str() {
                    // Codex puts its own context and hook output in user
                    // messages, in tags.
                    Some("user") if !text.is_empty() && !text.starts_with('<') => self.user(text),
                    Some("assistant") if !text.is_empty() => self.assistant(text),
                    _ => {}
                }
            }
            Some(kind @ ("function_call" | "custom_tool_call" | "local_shell_call")) => {
                let tool = format!(
                    "{}{}",
                    payload["namespace"].as_str().unwrap_or_default(),
                    payload["name"].as_str().unwrap_or(kind)
                );
                let arguments = ["arguments", "input", "action"]
                    .into_iter()
                    .map(|key| &payload[key])
                    .find(|value| !value.is_null());
                let arguments = match arguments {
                    Some(Value::String(text)) => text.clone(),
                    Some(other) => other.to_string(),
                    None => String::new(),
                };
                // The arguments of a function call are JSON in a string.
                let parsed: Value = serde_json::from_str(&arguments).unwrap_or_default();
                let command = match &parsed["command"] {
                    Value::Array(words) => Some(
                        words
                            .iter()
                            .filter_map(Value::as_str)
                            .collect::<Vec<_>>()
                            .join(" "),
                    ),
                    Value::String(command) => Some(command.clone()),
                    _ => parsed["cmd"].as_str().map(str::to_owned),
                };
                if tool == "apply_patch" {
                    // A function call carries the patch as `input` in JSON.
                    let patch = parsed["input"].as_str().unwrap_or(&arguments);
                    self.activity.written.extend(patch_files(patch));
                }
                let arguments = if self.options.reduce_edits && tool == "apply_patch" {
                    reduced_patch(&arguments)
                } else {
                    arguments
                };
                self.call(
                    payload["call_id"].as_str().or(payload["id"].as_str()),
                    &tool,
                    &arguments,
                    command.as_deref(),
                );
            }
            Some(
                "function_call_output" | "custom_tool_call_output" | "local_shell_call_output",
            ) => {
                let output = match &payload["output"] {
                    Value::String(text) => text.clone(),
                    Value::Array(parts) => parts
                        .iter()
                        .filter_map(|part| part["text"].as_str())
                        .collect::<Vec<_>>()
                        .join("\n"),
                    _ => String::new(),
                };
                let (status, output) = codex_output(&output);
                self.result(payload["call_id"].as_str(), &status, &output);
            }
            _ => {}
        }
    }
}

/// A prompt of a Claude Code user record. Text in tags is the host's own,
/// except a slash command, which is kept as the user typed it.
fn claude_prompt(text: &str) -> Option<String> {
    let text = text.trim();
    if text.is_empty() || text.starts_with("[seguimi]") {
        return None;
    }
    if !text.starts_with('<') {
        return Some(text.to_owned());
    }
    let between = |tag: &str| {
        let start = text.find(&format!("<{tag}>"))? + tag.len() + 2;
        let end = text[start..].find(&format!("</{tag}>"))? + start;
        Some(text[start..end].trim())
    };
    let name = between("command-name")?;
    let arguments = between("command-args").unwrap_or_default();
    Some(format!("{name} {arguments}").trim().to_owned())
}

/// The exit code and the text of a Codex tool output, in either of its forms.
fn codex_output(output: &str) -> (String, String) {
    if let Ok(value) = serde_json::from_str::<Value>(output)
        && value.is_object()
    {
        let status = value["metadata"]["exit_code"]
            .as_i64()
            .map(|code| format!(" (exit {code})"))
            .unwrap_or_default();
        let text = value["output"].as_str().unwrap_or_default().to_owned();
        return (status, text);
    }
    const MARK: &str = "Process exited with code ";
    let status = output
        .find(MARK)
        .and_then(|at| {
            let digits: String = output[at + MARK.len()..]
                .chars()
                .take_while(|character| character.is_ascii_digit() || *character == '-')
                .collect();
            digits.parse::<i64>().ok()
        })
        .map(|code| format!(" (exit {code})"))
        .unwrap_or_default();
    let text = output
        .split_once("\nOutput:\n")
        .map_or(output, |(_, text)| text);
    (status, text.to_owned())
}

/// The end of the file at `path` and the anchor of that offset.
pub fn end(path: &Path) -> io::Result<(u64, String)> {
    let mut file = File::open(path)?;
    let offset = file.metadata()?.len();
    Ok((offset, anchor(&mut file, offset)?))
}

/// A hash of the bytes before `offset`.
fn anchor(file: &mut File, offset: u64) -> io::Result<String> {
    let from = offset.saturating_sub(ANCHOR_BYTES);
    file.seek(SeekFrom::Start(from))?;
    let mut bytes = Vec::new();
    file.take(offset - from).read_to_end(&mut bytes)?;
    Ok(Sha256::digest(&bytes)[..8]
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect())
}

/// Reads a Claude Code transcript from `offset`.
pub fn read_claude(path: &Path, offset: u64) -> io::Result<Activity> {
    read(Provider::Claude, path, offset, Options::default())
}

/// Reads the transcript of a session of `provider` from `offset`. If the
/// file is shorter than the offset, or the bytes before the offset are not
/// the ones that were there, the file was replaced: the read starts over and
/// keeps what follows the last prompt.
pub fn read(
    provider: Provider,
    path: &Path,
    offset: u64,
    options: Options<'_>,
) -> io::Result<Activity> {
    let mut file = File::open(path)?;
    let known = offset <= file.metadata()?.len()
        && match options.anchor {
            Some(expected) if offset > 0 => anchor(&mut file, offset)? == expected,
            _ => true,
        };
    let offset = if known { offset } else { 0 };
    let mut filter = Filter {
        activity: Activity {
            reset: !known,
            turns: options.first_turn,
            ..Activity::default()
        },
        options,
        calls: HashMap::new(),
    };
    // The readers of the wrapper crates hold one line at a time, pass over
    // the rest of a line that is too long, and leave a line that is still
    // being written for the next read.
    macro_rules! feed {
        ($lines:expr, $record:ident) => {{
            let mut lines = $lines.max_line_bytes(MAX_LINE_BYTES);
            for line in &mut lines {
                let line = line?;
                if line.bytes.last() == Some(&b'\n') {
                    filter.$record(&line.bytes);
                }
            }
            lines.offset()
        }};
    }
    let reached = match provider {
        Provider::Claude => feed!(
            claude_wrapper::history::TranscriptLines::at_offset(path, offset)?,
            claude
        ),
        Provider::Codex => feed!(
            codex_wrapper::history::Lines::at_offset(path, offset)?,
            codex
        ),
    };
    let mut activity = filter.activity;
    activity.offset = reached;
    activity.anchor = anchor(&mut file, reached)?;
    Ok(activity)
}

#[cfg(test)]
mod tests {
    use std::io::Write;

    use super::*;

    fn file(lines: &[&str]) -> tempfile::NamedTempFile {
        let mut file = tempfile::NamedTempFile::new().unwrap();
        for line in lines {
            writeln!(file, "{line}").unwrap();
        }
        file
    }

    fn claude(lines: &[&str]) -> Vec<String> {
        read_claude(file(lines).path(), 0).unwrap().lines
    }

    #[test]
    fn keeps_prompts_text_and_tool_calls() {
        let file = file(&[
            r#"{"type":"queue-operation","operation":"enqueue"}"#,
            r#"{"type":"user","isMeta":true,"message":{"role":"user","content":"<local-command-caveat>x"}}"#,
            r#"{"type":"user","message":{"role":"user","content":"Rename parse_price."}}"#,
            r#"{"type":"assistant","message":{"content":[{"type":"thinking","thinking":"secret thought"}]}}"#,
            r#"{"type":"assistant","message":{"content":[{"type":"text","text":"On it."},{"type":"tool_use","id":"t1","name":"Edit","input":{"file_path":"src/a.rs"}}]}}"#,
            r#"{"type":"user","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"t0","content":"from before this read"}]}}"#,
            r#"{"type":"assistant","isSidechain":true,"message":{"content":[{"type":"text","text":"subagent"}]}}"#,
            r#"{"type":"assistant","message":{"content":[{"type":"tool_use","id":"t2","name":"mcp__seguimi__close","input":{"id":"s-1"}}]}}"#,
            r#"{"type":"user","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"t2","content":"closed"}]}}"#,
            r#"{"type":"user","message":{"role":"user","content":[{"type":"text","text":"<system-reminder>host text</system-reminder>"},{"type":"image","source":{"data":"AAAA"}}]}}"#,
            r#"{"type":"user","message":{"role":"user","content":"<command-message>review</command-message>\n<command-name>/review</command-name>\n<command-args>the diff</command-args>"}}"#,
            r#"{"type":"system","subtype":"turn_duration"}"#,
            "not json",
        ]);
        let activity = read_claude(file.path(), 0).unwrap();
        assert_eq!(
            activity.lines,
            [
                "user (turn 1): Rename parse_price.",
                "assistant: On it.",
                r#"tool Edit: {"file_path":"src/a.rs"}"#,
                "user (turn 2): /review the diff",
            ]
        );
        assert_eq!(activity.latest_request.as_deref(), Some("/review the diff"));
        assert_eq!(activity.offset, file.as_file().metadata().unwrap().len());
        assert!(!activity.reset);
    }

    #[test]
    fn results_keep_the_end_of_a_build_and_the_start_of_the_rest() {
        let long: String = (1..=30).map(|n| format!("line {n}\\n")).collect();
        let call = |id: &str, name: &str, input: &str| {
            format!(
                r#"{{"type":"assistant","message":{{"content":[{{"type":"tool_use","id":"{id}","name":"{name}","input":{input}}}]}}}}"#
            )
        };
        let result = |id: &str, error: bool| {
            format!(
                r#"{{"type":"user","message":{{"content":[{{"type":"tool_result","tool_use_id":"{id}","is_error":{error},"content":"{long}"}}]}}}}"#
            )
        };
        let lines = [
            call("a", "Bash", r#"{"command":"cd app && RUSTFLAGS=-D cargo test --all"}"#),
            result("a", true),
            call("b", "Bash", r#"{"command":"git status"}"#),
            result("b", false),
            call("c", "Read", r#"{"file_path":"src/a.rs"}"#),
            result("c", false),
            call("d", "Bash", r#"{"command":"cat src/a.rs | head -5"}"#),
            result("d", false),
            call("e", "Grep", r#"{"pattern":"x"}"#),
            r#"{"type":"user","message":{"content":[{"type":"tool_result","tool_use_id":"e","content":[{"type":"text","text":"a.rs:1:x"}]}]}}"#.to_owned(),
        ];
        let lines: Vec<&str> = lines.iter().map(String::as_str).collect();
        let kept = claude(&lines);
        assert_eq!(kept.len(), 8, "{kept:#?}");
        let build: Vec<&str> = kept[1].lines().collect();
        assert_eq!(build[0], "result of Bash (failed):");
        assert_eq!(build[1], "  [10 earlier lines cut]");
        assert_eq!((build[2], build[21]), ("  line 11", "  line 30"));
        assert_eq!(
            kept[3],
            "result of Bash:\n  line 1\n  line 2\n  line 3\n  line 4\n  line 5\n  [25 more lines cut]"
        );
        // What a file read returned is not kept, by tool or by command.
        assert_eq!(kept[4], r#"tool Read: {"file_path":"src/a.rs"}"#);
        assert!(kept[5].starts_with("tool Bash: "));
        assert_eq!(kept[7], "result of Grep:\n  a.rs:1:x");
    }

    #[test]
    fn edits_are_reduced_when_the_diff_shows_them() {
        let lines = [
            r#"{"type":"assistant","message":{"content":[{"type":"tool_use","id":"a","name":"Write","input":{"file_path":"a.rs","content":"one\ntwo\nthree\n"}}]}}"#,
            r#"{"type":"assistant","message":{"content":[{"type":"tool_use","id":"b","name":"Edit","input":{"file_path":"b.rs","old_string":"x","new_string":"y\nz"}}]}}"#,
            r#"{"type":"assistant","message":{"content":[{"type":"tool_use","id":"c","name":"MultiEdit","input":{"file_path":"c.rs","edits":[{"old_string":"a\nb","new_string":"c"},{"old_string":"d","new_string":"e"}]}}]}}"#,
            r#"{"type":"assistant","message":{"content":[{"type":"tool_use","id":"d","name":"Bash","input":{"command":"ls"}}]}}"#,
        ];
        let file = file(&lines);
        let options = Options {
            reduce_edits: true,
            ..Options::default()
        };
        let reduced = read(Provider::Claude, file.path(), 0, options).unwrap();
        assert_eq!(
            reduced.lines,
            [
                "tool Write: a.rs (3 lines written)",
                "tool Edit: b.rs (-1 +2 lines)",
                "tool MultiEdit: c.rs (-3 +2 lines)",
                r#"tool Bash: {"command":"ls"}"#,
            ]
        );
        let whole = read_claude(file.path(), 0).unwrap();
        assert!(whole.lines[0].contains("one\\ntwo"));

        let patch = r#"{"type":"response_item","payload":{"type":"custom_tool_call","name":"apply_patch","call_id":"p","input":"*** Begin Patch\n*** Update File: src/a.rs\n@@\n-old\n+new\n+more\n*** Add File: b.rs\n+x\n*** End Patch"}}"#;
        let file = self::file(&[patch]);
        assert_eq!(
            read(Provider::Codex, file.path(), 0, options)
                .unwrap()
                .lines,
            ["tool apply_patch: update src/a.rs, add b.rs (+3 -1 lines)"]
        );
    }

    #[test]
    fn reads_from_the_offset_and_stops_before_a_partial_line() {
        let mut file = file(&[r#"{"type":"user","message":{"content":"one"}}"#]);
        let first = read_claude(file.path(), 0).unwrap();
        assert_eq!(first.lines, ["user (turn 1): one"]);
        file.write_all(
            concat!(
                r#"{"type":"user","message":{"content":"two"}}"#,
                "\n",
                r#"{"type":"user","message":{"content":"thr"#
            )
            .as_bytes(),
        )
        .unwrap();
        let options = Options {
            anchor: Some(&first.anchor),
            ..Options::default()
        };
        let second = read(Provider::Claude, file.path(), first.offset, options).unwrap();
        assert_eq!(second.lines, ["user (turn 1): two"]);
        assert!(!second.reset);
        // Nothing new: the same offset and anchor come back.
        let options = Options {
            anchor: Some(&second.anchor),
            ..Options::default()
        };
        let third = read(Provider::Claude, file.path(), second.offset, options).unwrap();
        assert!(third.lines.is_empty());
        assert_eq!(
            (third.offset, &third.anchor),
            (second.offset, &second.anchor)
        );
    }

    #[test]
    fn a_replaced_file_starts_over_from_the_last_prompt() {
        let old = file(&[
            r#"{"type":"user","message":{"content":"the old session, a longer line"}}"#,
            r#"{"type":"assistant","message":{"content":[{"type":"text","text":"old"}]}}"#,
        ]);
        let before = read_claude(old.path(), 0).unwrap();
        let new = file(&[
            r#"{"type":"user","message":{"content":"first prompt of the new file"}}"#,
            r#"{"type":"assistant","message":{"content":[{"type":"text","text":"answer one"}]}}"#,
            r#"{"type":"user","message":{"content":"second prompt"}}"#,
            r#"{"type":"assistant","message":{"content":[{"type":"text","text":"answer two, long enough to pass the old offset"}]}}"#,
        ]);
        // Same length or longer, other bytes before the offset.
        let options = Options {
            anchor: Some(&before.anchor),
            ..Options::default()
        };
        let after = read(Provider::Claude, new.path(), before.offset, options).unwrap();
        assert!(after.reset);
        assert_eq!(
            after.lines,
            [
                "user (turn 2): second prompt",
                "assistant: answer two, long enough to pass the old offset"
            ]
        );
        // A file that is shorter than the offset is replaced too.
        let short = read_claude(old.path(), 1_000_000).unwrap();
        assert!(short.reset);
        assert_eq!(short.lines.len(), 2);
    }

    #[test]
    fn long_parts_are_cut() {
        let text = "x".repeat(10_000);
        let line = format!(
            r#"{{"type":"assistant","message":{{"content":[{{"type":"text","text":"{text}"}},{{"type":"tool_use","id":"t","name":"Write","input":{{"content":"{text}"}}}}]}}}}"#
        );
        let lines = claude(&[&line]);
        assert_eq!(
            lines[0].len(),
            "assistant: ".len() + MAX_TEXT_BYTES + " [cut]".len()
        );
        assert!(lines[1].len() < MAX_ARGUMENT_BYTES + 40);
    }

    #[test]
    fn a_codex_rollout_keeps_prompts_text_calls_and_short_results() {
        let file = file(&[
            r#"{"type":"session_meta","payload":{"id":"x","type":"response_item"}}"#,
            r#"{"type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"  <environment_context>x"}]}}"#,
            r#"{"type":"turn_context","payload":{"cwd":"/work"}}"#,
            r#"{"type":"response_item","payload":{"type":"message","role":"developer","content":[{"type":"input_text","text":"rules"}]}}"#,
            r#"{"type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"Rename it."}]}}"#,
            r#"{"type":"response_item","payload":{"type":"reasoning","summary":[{"type":"summary_text","text":"thinking"}]}}"#,
            r#"{"type":"response_item","payload":{"type":"custom_tool_call","name":"apply_patch","call_id":"p1","input":"*** Begin Patch"}}"#,
            r#"{"type":"response_item","payload":{"type":"custom_tool_call_output","call_id":"p1","output":"{\"output\":\"Success. Updated the files.\\n\",\"metadata\":{\"exit_code\":0}}"}}"#,
            r#"{"type":"response_item","payload":{"type":"local_shell_call","id":"l1","action":{"command":["ls"]}}}"#,
            r#"{"type":"response_item","payload":{"type":"function_call","name":"exec_command","arguments":"{\"cmd\":\"cargo test\"}","call_id":"c1"}}"#,
            r#"{"type":"response_item","payload":{"type":"function_call_output","call_id":"c1","output":"Chunk ID: 1\nWall time: 2 s\nProcess exited with code 101\nOutput:\ntest a ... FAILED\n"}}"#,
            r#"{"type":"response_item","payload":{"type":"function_call","name":"exec_command","arguments":"{\"cmd\":\"sed -n 1,9p a.rs\"}","call_id":"c3"}}"#,
            r#"{"type":"response_item","payload":{"type":"function_call_output","call_id":"c3","output":"file content"}}"#,
            r#"{"type":"response_item","payload":{"type":"function_call","name":"close","namespace":"mcp__seguimi__","arguments":"{}","call_id":"c2"}}"#,
            r#"{"type":"response_item","payload":{"type":"function_call_output","call_id":"c2","output":"closed"}}"#,
            r#"{"type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"<hook_prompt id=\"1\">[seguimi] s-1</hook_prompt>"}]}}"#,
            r#"{"type":"response_item","payload":{"type":"message","role":"assistant","content":[{"type":"output_text","text":"Renamed."}]}}"#,
        ]);
        let activity = read(Provider::Codex, file.path(), 0, Options::default()).unwrap();
        assert_eq!(
            activity.lines,
            [
                "user (turn 1): Rename it.",
                "tool apply_patch: *** Begin Patch",
                "result of apply_patch (exit 0):\n  Success. Updated the files.",
                r#"tool local_shell_call: {"command":["ls"]}"#,
                r#"tool exec_command: {"cmd":"cargo test"}"#,
                "result of exec_command (exit 101):\n  test a ... FAILED",
                r#"tool exec_command: {"cmd":"sed -n 1,9p a.rs"}"#,
                "assistant: Renamed.",
            ]
        );
        assert_eq!(activity.latest_request.as_deref(), Some("Rename it."));
    }

    #[test]
    fn the_plugin_names_of_seguimis_tools_are_dropped_too() {
        let lines = claude(&[
            r#"{"type":"assistant","message":{"content":[{"type":"tool_use","id":"t","name":"mcp__plugin_seguimi_seguimi__close","input":{}}]}}"#,
            r#"{"type":"assistant","message":{"content":[{"type":"tool_use","id":"t","name":"mcp__seguimi__item","input":{}}]}}"#,
            r#"{"type":"assistant","message":{"content":[{"type":"tool_use","id":"t","name":"Read","input":{}}]}}"#,
        ]);
        assert_eq!(lines, ["tool Read: {}"]);
    }

    #[test]
    fn two_mebibytes_of_blobs_are_read_fast() {
        let mut file = tempfile::NamedTempFile::new().unwrap();
        let blob = "A".repeat(60_000);
        let mut size = 0;
        let mut turns = 0;
        while size < 2 * 1024 * 1024 {
            let records = [
                format!(r#"{{"type":"api-request","body":"{blob}"}}"#),
                format!(r#"{{"type":"attachment","attachment":{{"data":"{blob}"}}}}"#),
                r#"{"type":"user","message":{"content":"next step"}}"#.to_owned(),
                format!(
                    r#"{{"type":"assistant","message":{{"content":[{{"type":"tool_use","id":"r{turns}","name":"Read","input":{{"file_path":"a.rs"}}}}]}}}}"#
                ),
                format!(
                    r#"{{"type":"user","message":{{"content":[{{"type":"tool_result","tool_use_id":"r{turns}","content":"{blob}"}}]}},"toolUseResult":{{"file":"{blob}"}}}}"#
                ),
            ];
            for record in records {
                size += record.len() + 1;
                writeln!(file, "{record}").unwrap();
            }
            turns += 1;
        }
        let started = std::time::Instant::now();
        let activity = read_claude(file.path(), 0).unwrap();
        let took = started.elapsed();
        assert_eq!(activity.lines.len(), turns * 2);
        // No file-read result and no blob is in the input.
        assert!(activity.lines.iter().all(|line| line.len() < 200));
        // The limit is 200 ms for an optimized build. A debug build gets more.
        let limit = if cfg!(debug_assertions) { 2000 } else { 200 };
        assert!(took.as_millis() < limit, "took {took:?}");
    }
}
