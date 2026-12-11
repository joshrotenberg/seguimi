//! A minimal filter over a Claude Code transcript: prompts, visible assistant
//! text, and tool calls by name and arguments. Everything else is dropped.
//!
//! The file is read line by line from a byte offset and never loaded whole.

use std::{
    fs::File,
    io::{self, BufRead, BufReader, Seek, SeekFrom},
    path::Path,
};

use serde::Deserialize;
use serde_json::Value;

use crate::text::head;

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

/// Reads the transcript from `offset`. An offset past the end, after the
/// file was replaced, starts over.
pub fn read_claude(path: &Path, offset: u64) -> io::Result<Activity> {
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
        if line.len() > MAX_LINE_BYTES
            || !(contains(&line, br#""type":"user""#) || contains(&line, br#""type":"assistant""#))
        {
            continue;
        }
        let Ok(record) = serde_json::from_slice::<Record>(&line) else {
            continue;
        };
        let Some(message) = record.message else {
            continue;
        };
        if record.is_meta || record.is_sidechain {
            continue;
        }
        let blocks = match message.content {
            Content::Text(text) => vec![Block::Text { text }],
            Content::Blocks(blocks) => blocks,
        };
        for block in blocks {
            match (record.kind.as_str(), block) {
                ("user", Block::Text { text }) if !text.trim().is_empty() => {
                    activity
                        .lines
                        .push(format!("user: {}", cut(&text, MAX_TEXT_BYTES)));
                    activity.latest_request = Some(cut(&text, MAX_REQUEST_BYTES));
                }
                ("assistant", Block::Text { text }) if !text.trim().is_empty() => {
                    activity
                        .lines
                        .push(format!("assistant: {}", cut(&text, MAX_TEXT_BYTES)));
                }
                // seguimi's own calls are not the session's work.
                ("assistant", Block::ToolUse { name, input })
                    if !name.starts_with("mcp__seguimi__") =>
                {
                    activity.lines.push(format!(
                        "tool {name}: {}",
                        cut(&input.to_string(), MAX_ARGUMENT_BYTES)
                    ));
                }
                _ => {}
            }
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
}
