//! The turns of a session as events: a prompt, a turn's start, a tool, a
//! turn's end. One record at a time goes in and the events it makes come
//! out, so the same steps serve a replay of a whole file and a live follow.
//!
//! Claude Code writes one assistant record for each content block. The
//! records of one message share its id and its `stop_reason`: `tool_use`
//! while the turn goes on, `end_turn` or another reason for the message that
//! ends it. The ending message can span several records, so its end is held
//! until a record of another message, a user record, a system record or a
//! short silence shows that it is complete. A tool result with `toolEndsTurn`
//! ends a turn without another message.
//!
//! A prompt is a user record. One that the user sends during a turn is an
//! attachment of type `queued_command` instead. The record after a slash command
//! shows what the command was: one that asks for work is followed by its
//! expanded prompt, and one that manages the session by its output, if it has any.
//!
//! Codex writes `task_started` when a turn begins and `task_complete`, with
//! the last message, when it ends. `turn_aborted` ends an interrupted turn.

use std::{
    path::{Path, PathBuf},
    time::SystemTime,
};

use claude_wrapper::history::{ContentBlock, HistoryEntry, PromptOrigin, TurnEnd};
use codex_wrapper::history::{SessionEntry, SessionRecord};
use serde_json::Value;

use crate::session::Provider;

/// One thing that happened in a session. `at` is the time on the record, in
/// milliseconds since 1970, when the record has one.
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub enum Event {
    /// A prompt was written. `during` is the turn it was sent into, when one
    /// was open.
    Prompt {
        /// Record timestamp, if available.
        at: Option<i64>,
        /// Turn already open when the prompt arrived.
        during: Option<usize>,
        /// The prompt without the reminders and tags the harness wraps it
        /// in.
        text: String,
        /// The first of those tags.
        tag: Option<String>,
        /// How Claude Code's process was started.
        entrypoint: Option<String>,
    },
    /// `trigger` is what Codex says started the turn, such as `composer`
    /// or `exec`.
    Started {
        /// One-based turn number.
        n: usize,
        /// Record timestamp, if available.
        at: Option<i64>,
        /// Codex trigger, when reported.
        trigger: Option<String>,
    },
    /// `input` is what the tool was called with, as JSON or as text.
    Tool {
        /// Native tool name.
        name: String,
        /// Record timestamp, if available.
        at: Option<i64>,
        /// Arguments recorded for the call.
        input: Option<String>,
        /// Native call ID for pairing the call with its result.
        id: Option<String>,
    },
    /// A native tool call returned a result.
    ToolResult {
        /// Native call ID.
        id: String,
        /// Result text or JSON when the transcript carries it.
        output: Option<String>,
    },
    /// A tool call changed a file.
    Edited {
        /// Relative to the session's directory, or absolute.
        path: PathBuf,
    },
    /// Text the model wrote between tool calls, before its answer.
    Note {
        /// Record timestamp, if available.
        at: Option<i64>,
        /// Assistant text before the answer.
        text: String,
    },
    /// The turn finished. `text` is its answer, when it has one. `seen` is
    /// when the follower read the end, in a live follow.
    Ended {
        /// One-based turn number.
        n: usize,
        /// Native completion reason.
        reason: String,
        /// Final answer, if recorded.
        text: Option<String>,
        /// Record timestamp, if available.
        at: Option<i64>,
        /// Elapsed seconds when the start and end are known.
        took_s: Option<f64>,
        /// When a live follower observed the end.
        seen: Option<SystemTime>,
    },
    /// The provider recorded an interrupted turn.
    Interrupted {
        /// One-based turn number.
        n: usize,
        /// Native interruption reason.
        reason: String,
        /// Record timestamp, if available.
        at: Option<i64>,
        /// Elapsed seconds when the start and interruption are known.
        took_s: Option<f64>,
    },
}

/// What a file has held so far.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[non_exhaustive]
pub struct Counts {
    /// Turns started.
    pub turns: usize,
    /// Turns that completed.
    pub ended: usize,
    /// Turns that were interrupted.
    pub interrupted: usize,
    /// Ends with no open turn, and Codex starts over an open one.
    pub stray: usize,
    /// Prompts sent while a turn was open.
    pub steers: usize,
    /// A turn is open now.
    pub open: bool,
    /// A prompt is recorded and nothing has answered it yet.
    pub pending: bool,
}

/// A time as a record writes it, `2026-11-28T15:57:33.123Z`, in
/// milliseconds since 1970.
pub(crate) fn instant(text: &str) -> Option<i64> {
    let bytes = text.as_bytes();
    let shape = b"dddd-dd-ddTdd:dd:dd";
    if bytes.len() < shape.len() + 1
        || !shape.iter().zip(bytes).all(|(shape, byte)| match shape {
            b'd' => byte.is_ascii_digit(),
            other => byte == other,
        })
    {
        return None;
    }
    let number = |from: usize, to: usize| text[from..to].parse::<i64>().ok();
    let (year, month, day) = (number(0, 4)?, number(5, 7)?, number(8, 10)?);
    let (hour, minute, second) = (number(11, 13)?, number(14, 16)?, number(17, 19)?);
    if !(1..=12).contains(&month)
        || !(1..=31).contains(&day)
        || hour > 23
        || minute > 59
        || second > 60
    {
        return None;
    }
    let rest = text[19..].strip_suffix('Z')?;
    let fraction = match rest.strip_prefix('.') {
        None if rest.is_empty() => 0,
        Some(fraction) if !fraction.is_empty() && fraction.bytes().all(|b| b.is_ascii_digit()) => {
            format!("{fraction:0<3}")[..3].parse::<i64>().ok()?
        }
        _ => return None,
    };
    // Days from a date, by Howard Hinnant's algorithm.
    let year = year - i64::from(month <= 2);
    let era = year.div_euclid(400);
    let year_of_era = year.rem_euclid(400);
    let shifted = (month + 9) % 12;
    let day_of_year = (153 * shifted + 2) / 5 + day - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    let days = era * 146_097 + day_of_era - 719_468;
    let seconds = ((days * 24 + hour) * 60 + minute) * 60 + second;
    Some(seconds * 1000 + fraction)
}

/// Strip leading wrapper reminders while leaving markup in the user's own text
/// and command arguments intact.
fn without_reminders(said: &str) -> &str {
    let mut plain = trim(said);
    while let Some((_, rest)) = plain
        .strip_prefix("<system-reminder>")
        .and_then(|text| text.split_once("</system-reminder>"))
    {
        plain = trim(rest);
    }
    plain
}

/// Decode Claude's known harness records and slash commands. Other markup
/// can be part of a user's prompt and is preserved.
fn claude_prompt_source(said: &str) -> (Option<String>, String) {
    let plain = without_reminders(said);
    if plain.is_empty() {
        return (Some("system-reminder".to_owned()), String::new());
    }
    // A slash command record starts with its command tags in either order.
    if let Some((command, args)) = claude_command(plain) {
        let text = if args.is_empty() {
            command.to_owned()
        } else {
            format!("{command} {args}")
        };
        return (None, text);
    }
    let tag = plain
        .strip_prefix('<')
        .and_then(|opening| opening.split_once('>'))
        .and_then(|(opening, _)| opening.split_ascii_whitespace().next())
        .filter(|tag| CLAUDE_HARNESS.contains(tag));
    let Some(tag) = tag else {
        return (None, plain.to_owned());
    };
    let summary = plain.find("<summary>").and_then(|start| {
        let inner = &plain[start + "<summary>".len()..];
        inner
            .find("</summary>")
            .map(|end| trim(&inner[..end]).to_owned())
    });
    let text = summary.unwrap_or_else(|| {
        // Each tag becomes a space, and runs of white space one space.
        let mut out = String::new();
        let mut rest = plain;
        while let Some(open) = rest.find('<') {
            match rest[open + 1..].find('>') {
                Some(close) if close > 0 => {
                    out.push_str(&rest[..open]);
                    out.push(' ');
                    rest = &rest[open + close + 2..];
                }
                _ => {
                    out.push_str(&rest[..=open]);
                    rest = &rest[open + 1..];
                }
            }
        }
        out.push_str(rest);
        out.split_ascii_whitespace().collect::<Vec<_>>().join(" ")
    });
    (Some(tag.to_owned()), text)
}

/// A text without the white space at its ends. A non-breaking space can be part
/// of what the user wrote, and stays.
fn trim(text: &str) -> &str {
    text.trim_matches(|c: char| {
        c.is_whitespace() && !matches!(c, '\u{a0}' | '\u{2007}' | '\u{202f}')
    })
}

struct Open {
    n: usize,
    started: Option<i64>,
    codex_prompt_seen: bool,
}

struct Pending {
    at: Option<i64>,
    offset: u64,
    /// An assistant record has come after it.
    followed: bool,
}

/// The end of a Claude Code turn that may not be complete yet.
struct Ending {
    message: Option<String>,
    reason: String,
    texts: Vec<String>,
    at: Option<i64>,
    seen: Option<SystemTime>,
}

/// The state between records.
pub(crate) struct Steps {
    provider: Provider,
    line_offset: u64,
    started_offset: Option<u64>,
    turns: usize,
    ended: usize,
    interrupted: usize,
    stray: usize,
    steers: usize,
    open: Option<Open>,
    pending: Option<Pending>,
    /// Claude Code: the prompts since the last assistant record, and whether
    /// each was a queued one.
    unanswered: Vec<(bool, String)>,
    /// Claude Code: the prompt of a slash command, until the next record shows
    /// whether it asked for work.
    command: Option<Event>,
    /// Claude Code: the calls of the turn that edit a file, by ID.
    edits: Vec<(String, PathBuf)>,
    ending: Option<Ending>,
    /// Codex: the final answer, for a `task_complete` that carries none.
    last: Option<String>,
    /// The directory in the latest record that names one.
    cwd: Option<PathBuf>,
}

impl Steps {
    pub(crate) fn new(provider: Provider) -> Self {
        Steps {
            provider,
            line_offset: 0,
            started_offset: None,
            turns: 0,
            ended: 0,
            interrupted: 0,
            stray: 0,
            steers: 0,
            open: None,
            pending: None,
            unanswered: Vec::new(),
            command: None,
            edits: Vec::new(),
            ending: None,
            last: None,
            cwd: None,
        }
    }

    pub(crate) fn counts(&self) -> Counts {
        Counts {
            turns: self.turns,
            ended: self.ended,
            interrupted: self.interrupted,
            stray: self.stray,
            steers: self.steers,
            open: self.open.is_some(),
            pending: self.open.is_none()
                && self
                    .pending
                    .as_ref()
                    .is_some_and(|pending| !pending.followed),
        }
    }

    /// The open turn's number.
    pub(crate) fn open_turn(&self) -> Option<usize> {
        self.open.as_ref().map(|open| open.n)
    }

    pub(crate) fn has_ending(&self) -> bool {
        self.ending.is_some()
    }

    pub(crate) fn mark_seen(&mut self, now: SystemTime) {
        if let Some(ending) = &mut self.ending
            && ending.seen.is_none()
        {
            ending.seen = Some(now);
        }
    }

    fn start(&mut self, at: Option<i64>, trigger: Option<String>, events: &mut Vec<Event>) {
        let n = self.turns + 1;
        // A prompt that the turn before answered did not start this one.
        let pending = self.pending.take().filter(|pending| !pending.followed);
        let started = pending.as_ref().and_then(|pending| pending.at).or(at);
        self.started_offset = Some(pending.map_or(self.line_offset, |pending| pending.offset));
        self.turns = n;
        self.edits.clear();
        self.open = Some(Open {
            n,
            started,
            codex_prompt_seen: false,
        });
        events.push(Event::Started {
            n,
            at: started,
            trigger,
        });
    }

    /// Ends the open turn. An end with no open turn is counted as stray.
    fn close(
        &mut self,
        event: impl FnOnce(usize, Option<f64>) -> Event,
        at: Option<i64>,
        events: &mut Vec<Event>,
    ) -> bool {
        self.ending = None;
        match self.open.take() {
            Some(open) => {
                let took_s = open
                    .started
                    .zip(at)
                    .map(|(from, to)| (to - from) as f64 / 1000.0);
                events.push(event(open.n, took_s));
                true
            }
            None => {
                self.stray += 1;
                false
            }
        }
    }

    /// Ends the turn whose end was held. Called on a record of another
    /// message, on a silence, and at the end of a replay.
    pub(crate) fn flush(&mut self, events: &mut Vec<Event>) {
        if let Some(ending) = self.ending.take() {
            let Ending {
                reason,
                texts,
                at,
                seen,
                ..
            } = ending;
            let text = Some(texts.join("\n\n"));
            if self.close(
                |n, took_s| Event::Ended {
                    n,
                    reason,
                    text,
                    at,
                    took_s,
                    seen,
                },
                at,
                events,
            ) {
                self.ended += 1;
            }
        }
    }

    /// What the line at `offset` makes happen.
    pub(crate) fn line(&mut self, offset: u64, line: &[u8], events: &mut Vec<Event>) {
        self.line_offset = offset;
        let line = String::from_utf8_lossy(line);
        match self.provider {
            Provider::Claude => {
                if let Ok(entry) = HistoryEntry::from_line(&line) {
                    self.claude(&entry, events);
                }
            }
            Provider::Codex => {
                if let Ok(entry) = SessionEntry::from_line(&line) {
                    self.codex(&entry, events);
                }
            }
        }
    }

    pub(crate) fn cwd(&self) -> Option<&Path> {
        self.cwd.as_deref()
    }

    fn note_cwd(&mut self, cwd: Option<&Path>) {
        if let Some(cwd) = cwd
            && cwd.is_absolute()
            && self.cwd.as_deref() != Some(cwd)
        {
            self.cwd = Some(cwd.to_owned());
        }
    }

    /// Where the prompt is that waits for a turn.
    pub(crate) fn pending_offset(&self) -> Option<u64> {
        let pending = self.pending.as_ref().filter(|pending| !pending.followed);
        pending
            .filter(|_| self.open.is_none())
            .map(|pending| pending.offset)
    }

    pub(crate) fn context_offset(&self) -> Option<u64> {
        self.pending_offset().or(self.started_offset)
    }

    /// Passes on a slash command, once `entry` after it shows what it was. One that
    /// manages the session is tagged, so that it leaves the latest ask alone.
    fn claude_command_done(&mut self, entry: &HistoryEntry, events: &mut Vec<Event>) {
        let asked = match entry {
            HistoryEntry::Assistant { .. } => self.open.is_none(),
            HistoryEntry::User { .. } => {
                // The note before the output of the next command is no prompt.
                entry.is_meta() == Some(true)
                    && entry
                        .text()
                        .is_none_or(|text| claude_prompt_source(&text).0.is_none())
            }
            // The output of some commands is a system record.
            HistoryEntry::Other { raw, .. }
                if raw.get("subtype").and_then(Value::as_str) == Some("local_command") =>
            {
                false
            }
            _ if entry.queued_mode().is_some() => false,
            _ => return,
        };
        if let Some(mut command) = self.command.take() {
            if let Event::Prompt { tag, text, .. } = &mut command
                && !asked
                && !CLAUDE_ASKS.iter().any(|ask| text.starts_with(ask))
            {
                *tag = Some("session-command".to_owned());
            }
            events.push(command);
        }
    }

    fn claude(&mut self, entry: &HistoryEntry, events: &mut Vec<Event>) {
        if entry.is_sidechain() == Some(true) {
            return;
        }
        let queued = entry.queued_mode();
        if let HistoryEntry::Other { type_tag, .. } = entry
            && type_tag != "system"
            && queued.is_none()
        {
            return;
        }
        self.note_cwd(entry.cwd().map(Path::new));
        self.claude_command_done(entry, events);
        let at = entry.timestamp().and_then(instant);
        match entry {
            HistoryEntry::Assistant { .. } => {
                let id = entry.message_id();
                if let Some(ending) = &self.ending
                    && ending.message.as_deref() != id
                {
                    self.flush(events);
                }
                if self.open.is_none() {
                    self.start(at, None, events);
                }
                self.unanswered.clear();
                // A prompt sent during a turn has now had an assistant record.
                if let Some(pending) = &mut self.pending {
                    pending.followed = true;
                }
                let ends = entry.turn_end().and(entry.stop_reason());
                if let Some(reason) = ends {
                    let ending = self.ending.get_or_insert_with(|| Ending {
                        message: id.map(str::to_owned),
                        reason: String::new(),
                        texts: Vec::new(),
                        at: None,
                        seen: None,
                    });
                    ending.reason = reason.to_owned();
                    ending.at = at;
                }
                for block in entry.content() {
                    match block {
                        ContentBlock::ToolCall {
                            id, name, input, ..
                        } => {
                            let path = input.and_then(|input| claude_edit(name?, input));
                            self.edits.extend(id.map(str::to_owned).zip(path));
                            events.push(Event::Tool {
                                name: name.unwrap_or_default().to_owned(),
                                at,
                                id: id.map(str::to_owned),
                                input: input.filter(|input| !input.is_null()).map(Value::to_string),
                            });
                        }
                        ContentBlock::Text(text) => match &mut self.ending {
                            // Text in the ending message is the answer.
                            Some(ending) if ends.is_some() => ending.texts.push(text.to_owned()),
                            _ if trim(text).is_empty() => {}
                            _ => events.push(Event::Note {
                                at,
                                text: text.to_owned(),
                            }),
                        },
                        _ => {}
                    }
                }
            }
            HistoryEntry::User { .. } => {
                self.flush(events);
                let mut failed = false;
                for block in entry.content() {
                    if let ContentBlock::ToolResult {
                        tool_use_id,
                        content,
                        is_error,
                        ..
                    } = block
                    {
                        failed |= is_error;
                        events.extend(tool_use_id.map(|id| Event::ToolResult {
                            id: id.to_owned(),
                            output: tool_value(content),
                        }));
                        let edit = self
                            .edits
                            .iter()
                            .position(|(id, _)| Some(&**id) == tool_use_id);
                        if let Some((_, path)) = edit.map(|edit| self.edits.remove(edit))
                            && !is_error
                        {
                            events.push(Event::Edited { path });
                        }
                    }
                }
                // The session goes on after an error.
                if self.open.is_some() && !failed && entry.turn_end() == Some(TurnEnd::ToolResult) {
                    self.ending = Some(Ending {
                        message: None,
                        reason: "tool".to_owned(),
                        texts: Vec::new(),
                        at,
                        seen: None,
                    });
                    self.flush(events);
                }
                if entry.is_meta() == Some(true) || entry.is_compact_summary() {
                    return;
                }
                let Some(said) = entry.text() else { return };
                if !said.starts_with("[Request interrupted") {
                    self.claude_prompt(entry, &said, false, events);
                    return;
                }
                // A prompt interrupted before any assistant record has no turn
                // yet. It gets one here, so the interruption is reported.
                if self.open.is_none()
                    && let Some(pending) = &self.pending
                    && !pending.followed
                {
                    self.start(at, None, events);
                }
                if self.open.is_some() {
                    self.close(
                        |n, took_s| Event::Interrupted {
                            n,
                            reason: "interrupted".to_owned(),
                            at,
                            took_s,
                        },
                        at,
                        events,
                    );
                    self.interrupted += 1;
                }
                self.pending = None;
                self.unanswered.clear();
            }
            // Task notifications and messages of other agents are queued too.
            _ if queued.is_some() => {
                if queued == Some("prompt")
                    && entry.prompt_origin() == Some(PromptOrigin::Human)
                    && let Some(said) = entry.text()
                {
                    self.flush(events);
                    self.claude_prompt(entry, &said, true, events);
                }
            }
            _ => self.flush(events),
        }
    }

    fn claude_prompt(
        &mut self,
        entry: &HistoryEntry,
        said: &str,
        queued: bool,
        events: &mut Vec<Event>,
    ) {
        // The same prompt in both kinds of record counts once.
        let plain = without_reminders(said);
        if let Some(same) = self
            .unanswered
            .iter()
            .position(|(other, text)| *other != queued && text == plain)
        {
            self.unanswered.remove(same);
            return;
        }
        self.unanswered.push((queued, plain.to_owned()));
        let at = entry.timestamp().and_then(instant);
        self.pending = Some(Pending {
            at,
            offset: self.line_offset,
            followed: false,
        });
        if self.open.is_some() {
            self.steers += 1;
        }
        let (tag, text) = claude_prompt_source(said);
        let prompt = Event::Prompt {
            at,
            during: self.open_turn(),
            text,
            tag,
            entrypoint: entry.entrypoint().map(str::to_owned),
        };
        if claude_command(plain).is_some() {
            self.command = Some(prompt);
        } else {
            events.push(prompt);
        }
    }

    fn codex(&mut self, entry: &SessionEntry, events: &mut Vec<Event>) {
        let kind = entry.payload_type();
        if matches!(
            kind,
            Some("tool_search_call" | "tool_search_output" | "web_search_call")
        ) {
            return;
        }
        events.extend(codex_edits(&entry.payload).map(|path| Event::Edited { path }));
        let at = entry.timestamp.as_deref().and_then(instant);
        match entry.record() {
            Some(SessionRecord::TurnContext { cwd, .. }) => self.note_cwd(cwd.as_deref()),
            Some(SessionRecord::TurnStarted { trigger, .. }) => {
                if self.open.take().is_some() {
                    self.stray += 1;
                }
                self.last = None;
                self.start(at, trigger, events);
            }
            Some(SessionRecord::TurnComplete {
                last_agent_message, ..
            }) => {
                let text = last_agent_message.or(self.last.clone());
                if self.close(
                    |n, took_s| Event::Ended {
                        n,
                        reason: "task_complete".to_owned(),
                        text,
                        at,
                        took_s,
                        seen: None,
                    },
                    at,
                    events,
                ) {
                    self.ended += 1;
                }
            }
            Some(SessionRecord::TurnAborted { reason, .. }) => {
                let reason = reason.unwrap_or_else(|| "aborted".to_owned());
                if self.close(
                    |n, took_s| Event::Interrupted {
                        n,
                        reason,
                        at,
                        took_s,
                    },
                    at,
                    events,
                ) {
                    self.interrupted += 1;
                }
            }
            Some(SessionRecord::Message {
                role, text, phase, ..
            }) => match role.as_str() {
                "user" => {
                    let plain = trim(&text);
                    if plain.is_empty()
                        || CODEX_OWN.iter().any(|own| plain.starts_with(own))
                        || (plain.starts_with("<hook_prompt ") && plain.ends_with("</hook_prompt>"))
                    {
                        return;
                    }
                    let during = self.open.as_mut().and_then(|open| {
                        std::mem::replace(&mut open.codex_prompt_seen, true).then_some(open.n)
                    });
                    if during.is_some() {
                        self.steers += 1;
                    }
                    events.push(Event::Prompt {
                        at,
                        during,
                        text: plain.to_owned(),
                        tag: None,
                        entrypoint: None,
                    });
                }
                "assistant" if phase.as_deref() == Some("final_answer") => self.last = Some(text),
                "assistant" => events.push(Event::Note { at, text }),
                _ => {}
            },
            Some(SessionRecord::ToolCall {
                call_id,
                name,
                namespace,
                input,
                ..
            }) => events.push(Event::Tool {
                // An MCP tool's server is in the namespace.
                name: match namespace {
                    Some(space) => format!("{}__{name}", space.trim_end_matches('_')),
                    None if kind == Some("local_shell_call") => "local_shell_call".to_owned(),
                    None => name,
                },
                at,
                id: call_id,
                input: tool_value(&input),
            }),
            Some(SessionRecord::ToolResult {
                call_id: Some(id),
                output,
                ..
            }) => events.push(Event::ToolResult {
                id,
                output: tool_value(&output),
            }),
            _ => {}
        }
    }
}

/// The file that a tool call of Claude Code edits.
fn claude_edit(name: &str, input: &Value) -> Option<PathBuf> {
    let key = match name {
        "Edit" | "MultiEdit" | "Write" => "file_path",
        "NotebookEdit" => "notebook_path",
        _ => return None,
    };
    input[key].as_str().map(PathBuf::from)
}

/// The files that a patch changed in Codex, in either form that it records.
fn codex_edits(payload: &Value) -> impl Iterator<Item = PathBuf> {
    let item = &payload["item"];
    let changes = match payload["type"].as_str() {
        Some("patch_apply_end") if payload["success"] == true => payload["changes"].as_object(),
        Some("item_completed") if item["type"] == "FileChange" && item["status"] == "completed" => {
            item["changes"].as_object()
        }
        _ => None,
    };
    changes.into_iter().flatten().map(|(path, _)| path.into())
}

/// The command and arguments of a slash command record. Only the elements
/// that open the message count, and only harness output may follow them, so a
/// user's own text around quoted command tags is kept.
fn claude_command(plain: &str) -> Option<(&str, &str)> {
    fn element<'a>(text: &'a str, open: &str, close: &str) -> Option<(&'a str, &'a str)> {
        text.strip_prefix(open)?.split_once(close)
    }
    let mut rest = plain;
    let (mut command, mut args) = (None, "");
    loop {
        if let Some((name, after)) = element(rest, "<command-name>", "</command-name>") {
            command = command.or(Some(trim(name)));
            rest = trim(after);
        } else if let Some((_, after)) = element(rest, "<command-message>", "</command-message>") {
            rest = trim(after);
        } else if let Some((text, after)) = rest
            .strip_prefix("<command-args>")
            .and_then(|text| text.rsplit_once("</command-args>"))
        {
            args = trim(text);
            rest = trim(after);
        } else {
            let harness = rest.is_empty()
                || CLAUDE_HARNESS
                    .iter()
                    .any(|tag| rest.starts_with(&format!("<{tag}>")));
            return command.filter(|_| harness).map(|command| (command, args));
        }
    }
}

fn tool_value(value: &Value) -> Option<String> {
    match value {
        Value::Null => None,
        Value::String(text) => Some(text.clone()),
        other => Some(other.to_string()),
    }
}

/// Commands that print something and then start work on their arguments.
const CLAUDE_ASKS: [&str; 2] = ["/goal ", "/plan "];

const CLAUDE_HARNESS: &[&str] = &[
    "task-notification",
    "bash-input",
    "local-command-stdout",
    "local-command-stderr",
    "local-command-caveat",
    "system-reminder",
    "bash-stdout",
    "bash-stderr",
];

/// How the user messages that Codex writes itself begin.
const CODEX_OWN: [&str; 6] = [
    "<environment_context>",
    "<user_instructions>",
    "<INSTRUCTIONS>",
    "<turn_aborted>",
    "<user_shell_command>",
    "# AGENTS.md instructions",
];

#[cfg(test)]
mod tests {
    use super::*;

    fn run(provider: Provider, lines: &[&str]) -> (Vec<Event>, Counts) {
        let mut steps = Steps::new(provider);
        let mut events = Vec::new();
        for line in lines {
            steps.line(0, line.as_bytes(), &mut events);
        }
        steps.flush(&mut events);
        (events, steps.counts())
    }

    fn names(events: &[Event]) -> Vec<String> {
        events
            .iter()
            .map(|event| match event {
                Event::Prompt { text, during, .. } => {
                    let head = text.lines().next().unwrap_or_default();
                    match during {
                        Some(n) => format!("prompt during {n}: {head}"),
                        None => format!("prompt: {head}"),
                    }
                }
                Event::Started { n, .. } => format!("start {n}"),
                Event::Tool { name, .. } => format!("tool {name}"),
                Event::ToolResult { id, .. } => format!("tool result {id}"),
                Event::Edited { path } => format!("edited {}", path.display()),
                Event::Note { text, .. } => format!("note {text}"),
                Event::Ended {
                    n, reason, text, ..
                } => format!("ended {n} {reason}: {}", text.as_deref().unwrap_or("-")),
                Event::Interrupted { n, reason, .. } => format!("interrupted {n} {reason}"),
            })
            .collect()
    }

    #[test]
    fn a_time_is_read_to_the_millisecond() {
        assert_eq!(instant("1970-01-01T00:00:00Z"), Some(0));
        assert_eq!(instant("2000-02-29T00:00:00.007Z"), Some(951_782_400_007));
        assert_eq!(instant("2026-11-28T00:36:26.631Z"), Some(1_795_826_186_631));
        assert_eq!(
            instant("2026-11-28T00:36:26.6319999Z"),
            Some(1_795_826_186_631)
        );
        assert_eq!(instant("2026-11-28T00:36:26.5Z"), Some(1_795_826_186_500));
        for bad in [
            "",
            "2026-11-28",
            "2026-11-28T00:36:26",
            "2026-13-28T00:36:26Z",
            "2026-11-28T00:36:26.Z",
        ] {
            assert_eq!(instant(bad), None, "{bad}");
        }
    }

    const P1: &str = r#"{"type":"user","timestamp":"2026-11-28T10:00:00.000Z","message":{"content":"Fix the test.\nPlease."}}"#;
    const TOOL: &str = r#"{"type":"assistant","timestamp":"2026-11-28T10:00:02.000Z","message":{"id":"m1","stop_reason":"tool_use","content":[{"type":"text","text":"Looking."},{"type":"tool_use","name":"Bash"}]}}"#;
    const RESULT: &str = r#"{"type":"user","timestamp":"2026-11-28T10:00:03.000Z","message":{"content":[{"type":"tool_result","content":"ok"}]}}"#;
    const END_A: &str = r#"{"type":"assistant","timestamp":"2026-11-28T10:00:05.000Z","message":{"id":"m2","stop_reason":"end_turn","content":[{"type":"text","text":"Done."}]}}"#;
    const END_B: &str = r#"{"type":"assistant","timestamp":"2026-11-28T10:00:05.500Z","message":{"id":"m2","stop_reason":"end_turn","content":[{"type":"text","text":"All green."}]}}"#;
    const INTERRUPT: &str = r#"{"type":"user","timestamp":"2026-11-28T10:00:04.000Z","message":{"content":[{"type":"text","text":"[Request interrupted by user]"}]}}"#;
    const STEER: &str = r#"{"type":"user","timestamp":"2026-11-28T10:00:02.500Z","message":{"content":"Also the docs."}}"#;

    #[test]
    fn claude_a_turn_runs_from_its_prompt_to_its_last_message() {
        let (events, counts) = run(Provider::Claude, &[P1, TOOL, RESULT, END_A, END_B]);
        assert_eq!(
            names(&events),
            [
                "prompt: Fix the test.",
                "start 1",
                "note Looking.",
                "tool Bash",
                "ended 1 end_turn: Done.\n\nAll green.",
            ]
        );
        assert_eq!(
            counts,
            Counts {
                turns: 1,
                ended: 1,
                ..Counts::default()
            }
        );
        // The turn starts when its prompt was written and ends with the
        // last record of the ending message.
        assert!(matches!(
            events[1],
            Event::Started {
                at: Some(1_795_860_000_000),
                ..
            }
        ));
        match &events[4] {
            Event::Ended { took_s, .. } => assert_eq!(*took_s, Some(5.5)),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn claude_an_end_is_held_until_another_record_shows_it_is_complete() {
        let mut steps = Steps::new(Provider::Claude);
        let mut events = Vec::new();
        for line in [P1, END_A] {
            steps.line(0, line.as_bytes(), &mut events);
        }
        assert_eq!(names(&events), ["prompt: Fix the test.", "start 1"]);
        assert!(steps.has_ending());
        assert!(steps.counts().open);
        steps.line(0, P1.as_bytes(), &mut events);
        assert_eq!(names(&events)[2], "ended 1 end_turn: Done.");
    }

    #[test]
    fn claude_an_interruption_ends_the_turn_and_one_before_any_answer_gets_a_turn() {
        let (events, counts) = run(Provider::Claude, &[P1, TOOL, INTERRUPT]);
        assert_eq!(names(&events)[4], "interrupted 1 interrupted");
        assert_eq!(
            (counts.turns, counts.interrupted, counts.open),
            (1, 1, false)
        );

        let (events, counts) = run(Provider::Claude, &[P1, INTERRUPT]);
        assert_eq!(
            names(&events),
            [
                "prompt: Fix the test.",
                "start 1",
                "interrupted 1 interrupted"
            ]
        );
        assert_eq!(
            (counts.turns, counts.interrupted, counts.pending),
            (1, 1, false)
        );
    }

    #[test]
    fn claude_a_prompt_during_a_turn_is_a_steer_and_one_alone_is_pending() {
        let (events, counts) = run(Provider::Claude, &[P1, TOOL, STEER, END_A]);
        assert_eq!(names(&events)[4], "prompt during 1: Also the docs.");
        assert_eq!((counts.turns, counts.steers, counts.ended), (1, 1, 1));

        let (_, counts) = run(Provider::Claude, &[P1]);
        assert_eq!(
            (counts.turns, counts.open, counts.pending),
            (0, false, true)
        );
    }

    #[test]
    fn claude_a_system_record_ends_a_held_turn_and_a_subagents_record_says_nothing() {
        let (events, counts) = run(
            Provider::Claude,
            &[
                P1,
                END_A,
                r#"{"type":"system","subtype":"x"}"#,
                r#"{"type":"user","isSidechain":true,"message":{"content":"sub"}}"#,
            ],
        );
        assert_eq!(names(&events).len(), 3);
        assert_eq!((counts.ended, counts.stray), (1, 0));
    }

    fn queued(mode: &str, origin: &str, prompt: Value) -> String {
        serde_json::json!({
            "type": "attachment",
            "timestamp": "2026-11-28T10:00:03.500Z",
            "attachment": {
                "type": "queued_command",
                "prompt": prompt,
                "commandMode": mode,
                "origin": {"kind": origin},
            },
        })
        .to_string()
    }

    #[test]
    fn claude_a_message_queued_during_a_turn_is_a_steer() {
        let first = queued("prompt", "human", "Also the docs.".into());
        let second = queued(
            "prompt",
            "human",
            serde_json::json!([
                {"type": "text", "text": "<system-reminder>From the host.</system-reminder>"},
                {"type": "image"},
                {"type": "text", "text": "And the tests."},
            ]),
        );
        let (events, counts) = run(
            Provider::Claude,
            &[P1, TOOL, RESULT, &first, &second, END_A],
        );
        let steers: Vec<_> = events[4..6]
            .iter()
            .map(|event| match event {
                Event::Prompt {
                    at,
                    during,
                    text,
                    tag: None,
                    ..
                } => (*at, *during, text.as_str()),
                other => panic!("{other:?}"),
            })
            .collect();
        let at = Some(1_795_860_003_500);
        assert_eq!(
            steers,
            [
                (at, Some(1), "Also the docs."),
                (at, Some(1), "And the tests."),
            ]
        );
        assert_eq!((counts.turns, counts.steers, counts.ended), (1, 2, 1));
    }

    #[test]
    fn claude_a_queued_record_that_is_not_from_the_user_says_nothing() {
        let mut steps = Steps::new(Provider::Claude);
        let mut events = Vec::new();
        for line in [P1, END_A] {
            steps.line(0, line.as_bytes(), &mut events);
        }
        for (mode, origin) in [
            ("task-notification", "task-notification"),
            ("prompt", "peer"),
            ("bash", "human"),
        ] {
            steps.line(
                0,
                queued(mode, origin, "Not an ask.".into()).as_bytes(),
                &mut events,
            );
        }
        assert_eq!(events.len(), 2);
        assert!(steps.has_ending());
    }

    #[test]
    fn claude_a_prompt_in_both_kinds_of_record_counts_once() {
        let steer = queued("prompt", "human", "Also the docs.".into());
        for both in [[&steer, STEER], [STEER, &steer]] {
            let (_, counts) = run(Provider::Claude, &[P1, TOOL, both[0], both[1], END_A]);
            assert_eq!(counts.steers, 1);
        }
        // The user can send the same text again.
        for again in [
            vec![P1, TOOL, &steer, &steer, END_A],
            vec![P1, TOOL, &steer, TOOL, STEER, END_A],
        ] {
            assert_eq!(run(Provider::Claude, &again).1.steers, 2);
        }
    }

    #[test]
    fn claude_a_steer_that_was_answered_does_not_start_the_next_turn() {
        let next = r#"{"type":"assistant","timestamp":"2026-11-28T11:00:00.000Z","message":{"id":"m3","stop_reason":"tool_use","content":[]}}"#;
        let (events, _) = run(Provider::Claude, &[P1, TOOL, STEER, END_A, next]);
        assert!(matches!(
            events.last(),
            Some(Event::Started {
                n: 2,
                at: Some(1_795_863_600_000),
                ..
            })
        ));
    }

    #[test]
    fn claude_a_tool_result_can_end_the_turn() {
        let result = r#"{"type":"user","toolEndsTurn":true,"message":{"content":[{"type":"tool_result","content":"ok"}]}}"#;
        let (events, counts) = run(Provider::Claude, &[P1, TOOL, result, RESULT, P1]);
        assert_eq!(
            names(&events)[4..],
            ["ended 1 tool: ", "prompt: Fix the test."]
        );
        assert_eq!((counts.ended, counts.stray, counts.steers), (1, 0, 0));

        let failed = result.replace(r#""content":"ok""#, r#""is_error":true"#);
        let (_, counts) = run(Provider::Claude, &[P1, TOOL, &failed, END_A]);
        assert_eq!((counts.turns, counts.ended), (1, 1));
    }

    #[test]
    fn claude_the_record_after_a_command_shows_whether_it_asked_for_work() {
        const COMMAND: &str =
            r#"{"type":"user","message":{"content":"<command-name>/any</command-name>"}}"#;
        const OUTPUT: &str = r#"{"type":"user","message":{"content":"<local-command-stdout></local-command-stdout>"}}"#;
        const CAVEAT: &str = r#"{"type":"user","isMeta":true,"message":{"content":"<local-command-caveat>Not a prompt.</local-command-caveat>"}}"#;
        const EXPANDED: &str =
            r#"{"type":"user","isMeta":true,"message":{"content":"Do the work."}}"#;
        const SYSTEM: &str = r#"{"type":"system","subtype":"x"}"#;
        const PRINTED: &str = r#"{"type":"system","subtype":"local_command","content":"<local-command-stdout>Done.</local-command-stdout>"}"#;
        for (before, after, asked) in [
            (None, vec![EXPANDED], Some(true)),
            (None, vec![SYSTEM, EXPANDED], Some(true)),
            (None, vec![END_A], Some(true)),
            (None, vec![OUTPUT], Some(false)),
            (None, vec![PRINTED, EXPANDED], Some(false)),
            // Without output, the next command or prompt follows.
            (None, vec![CAVEAT, COMMAND], Some(false)),
            (None, vec![P1], Some(false)),
            // The answer belongs to the turn that was already running.
            (Some(TOOL), vec![END_A], Some(false)),
            // Nothing is passed on while the next record is missing.
            (None, vec![], None),
            (None, vec![SYSTEM], None),
        ] {
            let lines: Vec<_> = before.into_iter().chain([COMMAND]).chain(after).collect();
            let found = run(Provider::Claude, &lines)
                .0
                .into_iter()
                .find_map(|event| match event {
                    Event::Prompt { text, tag, .. } if text == "/any" => Some(tag.is_none()),
                    _ => None,
                });
            assert_eq!(found, asked, "{lines:?}");
        }

        let goal = COMMAND.replace(
            "/any</command-name>",
            "/goal</command-name><command-args>Fix it.</command-args>",
        );
        let (events, _) = run(Provider::Claude, &[&goal, OUTPUT]);
        assert_eq!(names(&events)[0], "prompt: /goal Fix it.");
        assert!(matches!(&events[0], Event::Prompt { tag: None, .. }));
    }

    const STARTED: &str = r#"{"type":"event_msg","timestamp":"2026-11-28T10:00:00.000Z","payload":{"type":"task_started"}}"#;
    const PROMPT: &str = r#"{"type":"response_item","timestamp":"2026-11-28T10:00:00.100Z","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"Review the diff."}]}}"#;
    const OWN: &str = r#"{"type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"  <environment_context>x"}]}}"#;
    const CALL: &str = r#"{"type":"response_item","timestamp":"2026-11-28T10:00:01.000Z","payload":{"type":"custom_tool_call","name":"exec"}}"#;
    const SHELL: &str = r#"{"type":"response_item","payload":{"type":"local_shell_call"}}"#;
    const FINAL: &str = r#"{"type":"response_item","payload":{"type":"message","role":"assistant","phase":"final_answer","content":[{"type":"output_text","text":"No findings."}]}}"#;
    const COMPLETE: &str = r#"{"type":"event_msg","timestamp":"2026-11-28T10:00:09.000Z","payload":{"type":"task_complete","last_agent_message":"No findings at all."}}"#;
    const COMPLETE_BARE: &str = r#"{"type":"event_msg","timestamp":"2026-11-28T10:00:09.000Z","payload":{"type":"task_complete"}}"#;
    const ABORTED: &str =
        r#"{"type":"event_msg","payload":{"type":"turn_aborted","reason":"interrupted"}}"#;

    #[test]
    fn codex_a_turn_runs_from_task_started_to_task_complete() {
        let (events, counts) = run(
            Provider::Codex,
            &[OWN, STARTED, PROMPT, CALL, SHELL, FINAL, COMPLETE],
        );
        assert_eq!(
            names(&events),
            [
                "start 1",
                "prompt: Review the diff.",
                "tool exec",
                "tool local_shell_call",
                "ended 1 task_complete: No findings at all.",
            ]
        );
        assert_eq!((counts.turns, counts.ended, counts.open), (1, 1, false));
        match &events[4] {
            Event::Ended { took_s, .. } => assert_eq!(*took_s, Some(9.0)),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn codex_skips_a_hook_block_but_keeps_a_question_after_it() {
        let hook = "<hook_prompt hook_run_id=\"stop:4\">Hook text</hook_prompt>";
        let question = format!("{hook}\nWhat does this mean?");
        let message = |text: String| {
            serde_json::json!({"type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":text}]}})
                .to_string()
        };
        let block = message(format!("  {hook}\n"));
        let pasted = message(question.clone());
        let (events, _) = run(Provider::Codex, &[&block, &pasted]);
        assert!(matches!(&events[..], [Event::Prompt { text, .. }] if text == &question));
    }

    #[test]
    fn codex_the_final_answer_stands_in_when_the_end_carries_none() {
        let (events, _) = run(Provider::Codex, &[STARTED, FINAL, COMPLETE_BARE]);
        assert_eq!(names(&events)[1], "ended 1 task_complete: No findings.");
    }

    #[test]
    fn codex_aborts_strays_and_open_turns_are_counted() {
        let (events, counts) = run(
            Provider::Codex,
            &[STARTED, ABORTED, ABORTED, STARTED, STARTED],
        );
        assert_eq!(
            names(&events),
            ["start 1", "interrupted 1 interrupted", "start 2", "start 3"]
        );
        assert_eq!(
            counts,
            Counts {
                turns: 3,
                interrupted: 1,
                // an abort with no turn, and a start over an open turn
                stray: 2,
                open: true,
                ..Counts::default()
            }
        );
    }

    #[test]
    fn a_prompt_says_who_wrote_it() {
        let by = |said: &str| claude_prompt_source(said);
        assert_eq!(by("  Fix it.  "), (None, "Fix it.".to_owned()));
        assert_eq!(by("Fix it.\u{a0}\n"), (None, "Fix it.\u{a0}".to_owned()));
        assert_eq!(
            by("<system-reminder>be brief</system-reminder>\nFix it."),
            (None, "Fix it.".to_owned())
        );
        assert_eq!(
            by("<system-reminder>only this</system-reminder>"),
            (Some("system-reminder".to_owned()), String::new())
        );
        let pasted = "<pasted_content id=\"1\">log</pasted_content>";
        assert_eq!(by(pasted), (None, pasted.to_owned()));
        assert_eq!(
            by("<task-notification><id>7</id><summary> Build done </summary></task-notification>"),
            (
                Some("task-notification".to_owned()),
                "Build done".to_owned()
            )
        );
        assert_eq!(
            by("<command-name>/model</command-name>\n  <command-args>opus</command-args>"),
            (None, "/model opus".to_owned())
        );
        assert_eq!(
            by(
                "<command-name>/compact</command-name>\n<command-message>compact</command-message>\n<command-args></command-args>"
            ),
            (None, "/compact".to_owned())
        );
        assert_eq!(
            by("<command-message>review</command-message>\n<command-name>/review</command-name>"),
            (None, "/review".to_owned())
        );
        for tag in [
            "task-notification",
            "bash-input",
            "local-command-stdout",
            "local-command-stderr",
            "local-command-caveat",
            "system-reminder",
            "bash-stdout",
            "bash-stderr",
        ] {
            let record = format!("<{tag}>temporary output</{tag}>");
            assert_eq!(by(&record).0.as_deref(), Some(tag));
        }
        let quoted = "<command-message>copy</command-message> is in my log, then <command-name>/copy</command-name>. Why?";
        assert_eq!(by(quoted), (None, quoted.to_owned()));
        let asked = "<command-name>/copy</command-name>\n<command-args></command-args>\nWhy did this break?";
        assert_eq!(by(asked), (None, asked.to_owned()));
        for markup in [
            "<section class=\"example\">Please review this HTML.</section>",
            "<local-command-stdout-preview>pasted XML</local-command-stdout-preview>",
            "<?xml version=\"1.0\"?><item />",
            "<item><system-reminder>literal example</system-reminder></item>",
        ] {
            assert_eq!(by(markup), (None, markup.to_owned()));
        }
        assert_eq!(
            by("<command-name>/fix-issue</command-name><command-args>123  <item /></command-args>"),
            (None, "/fix-issue 123  <item />".to_owned())
        );
    }
}
