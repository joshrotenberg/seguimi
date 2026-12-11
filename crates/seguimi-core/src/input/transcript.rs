//! A minimal filter over a host transcript, Claude Code's or Codex's: prompts,
//! visible assistant text, and tool calls by name and arguments. Everything
//! else is dropped.
//!
//! The file is read line by line from a byte offset and never loaded whole.

use std::{
    fs::File,
    io::{self, BufRead, BufReader, Seek, SeekFrom},
    path::Path,
};

use serde::Deserialize;
use serde_json::Value;

use crate::{session::Provider, text::head};

const MAX_LINE_BYTES: usize = 4 * 1024 * 1024;
const MAX_TEXT_BYTES: usize = 4 * 1024;
const MAX_ARGUMENT_BYTES: usize = 2 * 1024;
const MAX_REQUEST_BYTES: usize = 8 * 1024;

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Record {
    #[serde(rename = "type")]
    kind: String,
    #[serde(default)]
    is_meta: bool,
    #[serde(default)]
    is_sidechain: bool,
    message: Option<Message>,
}

#[derive(Deserialize)]
struct Message {
    content: Content,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum Content {
    Text(String),
    Blocks(Vec<Block>),
}

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum Block {
    Text {
        text: String,
    },
    ToolUse {
        name: String,
        #[serde(default)]
        input: Value,
    },
    #[serde(other)]
    Other,
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct Activity {
    /// One entry per kept record part, oldest first.
    pub lines: Vec<String>,
    /// The last prompt of the user in the part that was read.
    pub latest_request: Option<String>,
    /// Where the next read starts: after the last complete line.
    pub offset: u64,
}

fn contains(line: &[u8], needle: &[u8]) -> bool {
    line.windows(needle.len()).any(|window| window == needle)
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
fn own_tool(name: &str) -> bool {
    name.starts_with("mcp__seguimi__") || name.starts_with("mcp__plugin_seguimi_")
}

impl Activity {
    fn user(&mut self, text: &str) {
        self.lines
            .push(format!("user: {}", cut(text, MAX_TEXT_BYTES)));
        self.latest_request = Some(cut(text, MAX_REQUEST_BYTES));
    }

    fn assistant(&mut self, text: &str) {
        self.lines
            .push(format!("assistant: {}", cut(text, MAX_TEXT_BYTES)));
    }

    fn tool(&mut self, name: &str, arguments: &str) {
        self.lines.push(format!(
            "tool {name}: {}",
            cut(arguments, MAX_ARGUMENT_BYTES)
        ));
    }

    fn claude(&mut self, line: &[u8]) {
        if !(contains(line, br#""type":"user""#) || contains(line, br#""type":"assistant""#)) {
            return;
        }
        let Ok(record) = serde_json::from_slice::<Record>(line) else {
            return;
        };
        let Some(message) = record.message else {
            return;
        };
        if record.is_meta || record.is_sidechain {
            return;
        }
        let blocks = match message.content {
            Content::Text(text) => vec![Block::Text { text }],
            Content::Blocks(blocks) => blocks,
        };
        for block in blocks {
            match (record.kind.as_str(), block) {
                ("user", Block::Text { text }) if !text.trim().is_empty() => self.user(&text),
                ("assistant", Block::Text { text }) if !text.trim().is_empty() => {
                    self.assistant(&text);
                }
                ("assistant", Block::ToolUse { name, input }) if !own_tool(&name) => {
                    self.tool(&name, &input.to_string());
                }
                _ => {}
            }
        }
    }

    /// One record of a Codex rollout. Only `response_item` records hold the
    /// conversation.
    fn codex(&mut self, line: &[u8]) {
        if !contains(line, br#""type":"response_item""#) {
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
                let name = format!(
                    "{}{}",
                    payload["namespace"].as_str().unwrap_or_default(),
                    payload["name"].as_str().unwrap_or(kind)
                );
                if own_tool(&name) {
                    return;
                }
                let arguments = ["arguments", "input", "action"]
                    .into_iter()
                    .map(|key| &payload[key])
                    .find(|value| !value.is_null());
                let arguments = match arguments {
                    Some(Value::String(text)) => text.clone(),
                    Some(other) => other.to_string(),
                    None => String::new(),
                };
                self.tool(&name, &arguments);
            }
            _ => {}
        }
    }
}

/// Reads a Claude Code transcript from `offset`.
pub fn read_claude(path: &Path, offset: u64) -> io::Result<Activity> {
    read(Provider::Claude, path, offset)
}

/// Reads the transcript of a session of `provider` from `offset`. An offset
/// past the end, after the file was replaced, starts over.
pub fn read(provider: Provider, path: &Path, offset: u64) -> io::Result<Activity> {
    let mut file = File::open(path)?;
    let offset = if offset > file.metadata()?.len() {
        0
    } else {
        offset
    };
    file.seek(SeekFrom::Start(offset))?;
    let mut reader = BufReader::new(file);
    let mut activity = Activity {
        offset,
        ..Activity::default()
    };
    let mut line = Vec::new();
    loop {
        line.clear();
        let read = reader.read_until(b'\n', &mut line)?;
        // A line without its end is still being written.
        if read == 0 || line.last() != Some(&b'\n') {
            break;
        }
        activity.offset += read as u64;
        if line.len() > MAX_LINE_BYTES {
            continue;
        }
        match provider {
            Provider::Claude => activity.claude(&line),
            Provider::Codex => activity.codex(&line),
        }
    }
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

    #[test]
    fn keeps_prompts_text_and_tool_calls() {
        let file = file(&[
            r#"{"type":"queue-operation","operation":"enqueue"}"#,
            r#"{"type":"user","message":{"role":"user","content":"Rename the function."}}"#,
            r#"{"type":"assistant","message":{"content":[{"type":"thinking","thinking":"secret thoughts"}]}}"#,
            r#"{"type":"assistant","message":{"content":[{"type":"tool_use","id":"t1","name":"Edit","input":{"file_path":"src/a.rs"}}]}}"#,
            r#"{"type":"user","message":{"content":[{"type":"tool_result","tool_use_id":"t1","content":"file body"}]}}"#,
            r#"{"type":"assistant","message":{"content":[{"type":"tool_use","id":"t2","name":"mcp__seguimi__close","input":{}}]}}"#,
            r#"{"type":"user","isMeta":true,"message":{"content":"Message from a peer."}}"#,
            r#"{"type":"assistant","isSidechain":true,"message":{"content":[{"type":"text","text":"subagent"}]}}"#,
            r#"{"type":"attachment","attachment":{"type":"user"}}"#,
            "not json",
            r#"{"type":"assistant","message":{"content":[{"type":"text","text":"Done."}]}}"#,
        ]);
        let activity = read_claude(file.path(), 0).unwrap();
        assert_eq!(
            activity.lines,
            [
                "user: Rename the function.",
                r#"tool Edit: {"file_path":"src/a.rs"}"#,
                "assistant: Done.",
            ]
        );
        assert_eq!(
            activity.latest_request.as_deref(),
            Some("Rename the function.")
        );
        assert_eq!(activity.offset, file.path().metadata().unwrap().len());
    }

    #[test]
    fn reads_from_the_offset_and_stops_before_a_partial_line() {
        let first = r#"{"type":"user","message":{"content":"one"}}"#;
        let mut file = file(&[first]);
        let offset = read_claude(file.path(), 0).unwrap().offset;
        assert_eq!(offset, first.len() as u64 + 1);
        file.write_all(
            concat!(
                r#"{"type":"user","message":{"content":"two"}}"#,
                "\n",
                r#"{"type":"user","message":{"content":"thr"#
            )
            .as_bytes(),
        )
        .unwrap();
        let activity = read_claude(file.path(), offset).unwrap();
        assert_eq!(activity.lines, ["user: two"]);
        let again = read_claude(file.path(), activity.offset).unwrap();
        assert!(again.lines.is_empty());
        assert_eq!(again.offset, activity.offset);
        // A file that was replaced by a shorter one starts over.
        assert_eq!(read_claude(file.path(), 1 << 40).unwrap().lines.len(), 2);
    }

    #[test]
    fn long_parts_are_cut() {
        let long = "x".repeat(10_000);
        let file = file(&[&format!(
            r#"{{"type":"assistant","message":{{"content":[{{"type":"text","text":"{long}"}}]}}}}"#
        )]);
        let activity = read_claude(file.path(), 0).unwrap();
        assert!(activity.lines[0].len() < 4200);
        assert!(activity.lines[0].ends_with("[cut]"));
    }

    #[test]
    fn a_codex_rollout_keeps_prompts_text_and_tool_calls() {
        let file = file(&[
            r#"{"type":"session_meta","payload":{"id":"x","type":"response_item"}}"#,
            r#"{"type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"  <environment_context>x"}]}}"#,
            r#"{"type":"turn_context","payload":{"cwd":"/work"}}"#,
            r#"{"type":"response_item","payload":{"type":"message","role":"developer","content":[{"type":"input_text","text":"rules"}]}}"#,
            r#"{"type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"Rename it."}]}}"#,
            r#"{"type":"response_item","payload":{"type":"reasoning","summary":[{"type":"summary_text","text":"thinking"}]}}"#,
            r#"{"type":"response_item","payload":{"type":"custom_tool_call","name":"apply_patch","input":"*** Begin Patch"}}"#,
            r#"{"type":"response_item","payload":{"type":"local_shell_call","id":"l1","action":{"command":["ls"]}}}"#,
            r#"{"type":"response_item","payload":{"type":"function_call","name":"exec_command","arguments":"{\"cmd\":\"cargo test\"}","call_id":"c1"}}"#,
            r#"{"type":"response_item","payload":{"type":"function_call_output","call_id":"c1","output":"secret output"}}"#,
            r#"{"type":"response_item","payload":{"type":"function_call","name":"close","namespace":"mcp__seguimi__","arguments":"{}","call_id":"c2"}}"#,
            r#"{"type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"<hook_prompt id=\"1\">[seguimi] s-1</hook_prompt>"}]}}"#,
            r#"{"type":"response_item","payload":{"type":"message","role":"assistant","content":[{"type":"output_text","text":"Renamed."}]}}"#,
        ]);
        let activity = read(Provider::Codex, file.path(), 0).unwrap();
        assert_eq!(
            activity.lines,
            [
                "user: Rename it.",
                "tool apply_patch: *** Begin Patch",
                r#"tool local_shell_call: {"command":["ls"]}"#,
                r#"tool exec_command: {"cmd":"cargo test"}"#,
                "assistant: Renamed.",
            ]
        );
        assert_eq!(activity.latest_request.as_deref(), Some("Rename it."));
        assert_eq!(activity.offset, file.as_file().metadata().unwrap().len());
    }

    #[test]
    fn the_plugin_names_of_seguimis_tools_are_dropped_too() {
        let file = file(&[
            r#"{"type":"assistant","message":{"content":[{"type":"tool_use","id":"t","name":"mcp__plugin_seguimi_seguimi__close","input":{}}]}}"#,
            r#"{"type":"assistant","message":{"content":[{"type":"tool_use","id":"t","name":"mcp__seguimi__item","input":{}}]}}"#,
            r#"{"type":"assistant","message":{"content":[{"type":"tool_use","id":"t","name":"Read","input":{}}]}}"#,
        ]);
        assert_eq!(
            read_claude(file.path(), 0).unwrap().lines,
            ["tool Read: {}"]
        );
    }
}
