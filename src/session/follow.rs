//! Follow new transcript events or replay a bounded suffix.

use std::collections::VecDeque;
use std::io;
use std::path::Path;
use std::time::{Duration, Instant, SystemTime};

use claude_wrapper::history::TranscriptLines;
use codex_wrapper::history as codex;

use crate::session::events::Steps;
use crate::session::{Counts, Event, Provider, SessionFile};

/// The complete lines of a transcript, with their offsets.
pub(super) enum Lines {
    Claude(TranscriptLines),
    Codex(codex::Lines),
}

impl Lines {
    pub(super) fn at_offset(file: &SessionFile, offset: u64) -> io::Result<Self> {
        regular(file)?;
        Ok(match file.provider {
            Provider::Claude => Self::Claude(TranscriptLines::at_offset(&file.path, offset)?),
            Provider::Codex => Self::Codex(codex::Lines::at_offset(&file.path, offset)?),
        })
    }

    fn before_end(file: &SessionFile, bytes: u64) -> io::Result<Self> {
        regular(file)?;
        Ok(match file.provider {
            Provider::Claude => Self::Claude(TranscriptLines::before_end(&file.path, bytes)?),
            Provider::Codex => Self::Codex(codex::Lines::before_end(&file.path, bytes)?),
        })
    }

    /// Cut longer lines instead of holding them. A cut record does not parse.
    pub(super) fn max_line_bytes(self, bytes: usize) -> Self {
        match self {
            Self::Claude(lines) => Self::Claude(lines.max_line_bytes(bytes)),
            Self::Codex(lines) => Self::Codex(lines.max_line_bytes(bytes)),
        }
    }

    /// Where the next line starts.
    fn offset(&self) -> u64 {
        match self {
            Self::Claude(lines) => lines.offset(),
            Self::Codex(lines) => lines.offset(),
        }
    }
}

impl Iterator for Lines {
    type Item = io::Result<(u64, Vec<u8>)>;

    fn next(&mut self) -> Option<Self::Item> {
        Some(match self {
            Self::Claude(lines) => lines.next()?.map(|line| (line.offset, line.bytes)),
            Self::Codex(lines) => lines.next()?.map(|line| (line.offset, line.bytes)),
        })
    }
}

/// Opening a pipe could wait forever.
fn regular(file: &SessionFile) -> io::Result<()> {
    if !file.path.metadata()?.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "not a regular file",
        ));
    }
    Ok(())
}

/// The lines in the last bytes of a transcript. An unfinished last record is
/// left for the live follower, unless the transcript is compressed.
struct Tail {
    lines: Vec<(u64, Vec<u8>)>,
    start: u64,
    end: u64,
}

/// Read at most the last `limit` bytes, starting on a record boundary.
pub fn transcript_tail(file: &SessionFile, limit: usize) -> io::Result<(Vec<u8>, u64)> {
    let tail = tail(file, Lines::before_end(file, limit as u64)?, false)?;
    let lines: Vec<_> = tail.lines.into_iter().map(|(_, line)| line).collect();
    Ok((lines.concat(), tail.start))
}

/// Read at most `limit` bytes of the first record.
pub fn first_record(file: &SessionFile, limit: usize) -> io::Result<Vec<u8>> {
    let mut lines = Lines::at_offset(file, 0)?.max_line_bytes(limit);
    let first = lines.next().transpose()?;
    Ok(first.map(|(_, line)| line).unwrap_or_default())
}

/// Read the first user prompt, stopping before the rest of the transcript. A
/// record over 1 MiB is passed over.
pub fn first_prompt(file: &SessionFile) -> io::Result<Option<String>> {
    let mut steps = Steps::new(file.provider);
    let mut events = Vec::new();
    for line in Lines::at_offset(file, 0)?.max_line_bytes(1024 * 1024) {
        let (offset, line) = line?;
        steps.line(offset, &line, &mut events);
        let prompt = events.drain(..).find_map(|event| match event {
            Event::Prompt {
                text, tag: None, ..
            } => Some(text),
            _ => None,
        });
        if prompt.is_some() {
            return Ok(prompt);
        }
    }
    Ok(None)
}

/// Decode a bounded suffix and report the starting and ending byte offsets.
pub fn replay_tail(file: &SessionFile, limit: usize) -> io::Result<(Vec<Event>, u64, u64)> {
    decode_tail(file, limit, false)
}

/// Replay no more than `limit` bytes, starting at the latest turn boundary in the suffix.
pub fn replay_turn_tail(file: &SessionFile, limit: usize) -> io::Result<(Vec<Event>, u64, u64)> {
    decode_tail(file, limit, true)
}

fn decode_tail(
    file: &SessionFile,
    limit: usize,
    at_turn: bool,
) -> io::Result<(Vec<Event>, u64, u64)> {
    let tail = tail(file, Lines::before_end(file, limit as u64)?, at_turn)?;
    let mut steps = Steps::new(file.provider);
    let mut events = Vec::new();
    for (offset, line) in &tail.lines {
        steps.line(*offset, line, &mut events);
    }
    steps.flush(&mut events);
    Ok((events, tail.start, tail.end))
}

fn tail(file: &SessionFile, mut reader: Lines, at_turn: bool) -> io::Result<Tail> {
    let lines: Vec<_> = reader.by_ref().collect::<io::Result<_>>()?;
    let end = reader.offset();
    // Not the offset before reading: a record that the reader started inside may
    // have grown since.
    let start = lines.first().map_or(end, |(offset, _)| *offset);
    let mut tail = Tail { lines, start, end };
    if !at_turn {
        return Ok(tail);
    }
    let mut steps = Steps::new(file.provider);
    let mut events = Vec::new();
    let mut last_user = None;
    for (offset, line) in &tail.lines {
        steps.line(*offset, line, &mut events);
        if events
            .drain(..)
            .any(|event| matches!(event, Event::Prompt { tag: None, .. }))
        {
            // A prompt in an open turn belongs to that turn.
            let turn = steps.open_turn().and(steps.context_offset());
            last_user = turn.or(steps.pending_offset()).or(Some(*offset));
        }
    }
    // A harness-only turn can begin after the last genuine ask.
    let from = steps.context_offset().unwrap_or(start);
    tail.start = from.min(last_user.unwrap_or(from));
    tail.lines.retain(|(offset, _)| *offset >= tail.start);
    Ok(tail)
}

const PIECE: u64 = 8 * 1024 * 1024;

/// How long after the last write a held end is taken as complete.
const SETTLE: Duration = Duration::from_millis(400);

/// A follower of one session file.
pub struct Follow {
    file: SessionFile,
    steps: Steps,
    offset: u64,
    ready: VecDeque<Event>,
    /// When the file was last seen to grow.
    active: Instant,
}

impl Follow {
    /// Follow new records after recovering context from a bounded suffix.
    /// Returns the replayed events and the byte offset where the suffix began.
    pub fn open_tail(file: &SessionFile, limit: usize) -> io::Result<(Self, Vec<Event>, u64)> {
        Self::open_suffix(file, limit, None, false)
    }

    /// Follow after replaying the latest turn from a bounded transcript suffix.
    pub fn open_turn_tail(file: &SessionFile, limit: usize) -> io::Result<(Self, Vec<Event>, u64)> {
        Self::open_suffix(file, limit, None, true)
    }

    /// Recover new events from a bounded suffix after a reviewed byte position.
    /// Earlier lines inside the suffix prime the parser without yielding events.
    /// If the position is older than the suffix, return the suffix's start.
    pub fn open_tail_after(
        file: &SessionFile,
        limit: usize,
        position: u64,
    ) -> io::Result<(Self, Vec<Event>, u64)> {
        Self::open_suffix(file, limit, Some(position), false)
    }

    fn open_suffix(
        file: &SessionFile,
        limit: usize,
        position: Option<u64>,
        at_turn: bool,
    ) -> io::Result<(Self, Vec<Event>, u64)> {
        if file.compressed {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "cannot follow a compressed session",
            ));
        }
        let reader = Lines::before_end(file, limit as u64)?;
        Self::open_lines(file, reader, position, at_turn)
    }

    fn open_lines(
        file: &SessionFile,
        reader: Lines,
        position: Option<u64>,
        at_turn: bool,
    ) -> io::Result<(Self, Vec<Event>, u64)> {
        let Tail { lines, start, end } = tail(file, reader, at_turn)?;
        let from = position.unwrap_or(start).max(start);
        let (before, after) = lines.split_at(lines.partition_point(|(offset, _)| *offset < from));
        if from != after.first().map_or(end, |(offset, _)| *offset) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "saved position is outside the complete transcript records",
            ));
        }
        let mut steps = Steps::new(file.provider);
        let mut events = Vec::new();
        for (offset, line) in before {
            steps.line(*offset, line, &mut events);
        }
        if !before.is_empty() {
            steps.flush(&mut events);
            events.clear();
        }
        for (offset, line) in after {
            steps.line(*offset, line, &mut events);
        }
        if position.is_none() {
            steps.flush(&mut events);
        }
        Ok((
            Self {
                file: file.clone(),
                steps,
                offset: end,
                ready: VecDeque::new(),
                active: Instant::now(),
            },
            events,
            from,
        ))
    }

    /// What the file has held so far.
    pub fn counts(&self) -> Counts {
        self.steps.counts()
    }

    /// The directory in the latest record that names one.
    pub fn cwd(&self) -> Option<&Path> {
        self.steps.cwd()
    }

    /// The byte offset after the complete lines read so far. Returns `None`
    /// while anything decoded from those lines is still to be delivered: queued
    /// items, or a turn ending held until the file settles.
    pub fn position(&self) -> Option<u64> {
        (self.ready.is_empty() && !self.steps.has_ending()).then_some(self.offset)
    }

    /// Whether a held turn ending has waited long enough.
    fn settled(&self) -> bool {
        self.steps.has_ending() && self.active.elapsed() > SETTLE
    }

    /// Looks at the file once and queues what it finds. It reads one piece
    /// at most, unless a single line is longer than that.
    fn look(&mut self) -> io::Result<()> {
        let mut events = Vec::new();
        let size = match self.file.path.metadata() {
            // Nothing more can come from a missing file.
            Err(error) if error.kind() == io::ErrorKind::NotFound && self.settled() => {
                self.steps.flush(&mut events);
                self.ready.extend(events);
                return Ok(());
            }
            metadata => metadata?.len(),
        };
        let start = self.offset;
        if size < start {
            // What was read is no longer what the file holds, so the turns
            // counted so far are not its turns.
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "the file is shorter than it was",
            ));
        }
        if size > start {
            let mut lines = Lines::at_offset(&self.file, start)?;
            self.offset = lines.offset();
            while let Some(line) = lines.next() {
                let (offset, line) = match line {
                    Ok(line) => line,
                    // The next look reports it, after the events so far.
                    Err(_) if self.offset > start => break,
                    Err(error) => return Err(error),
                };
                if offset > start && lines.offset() > start + PIECE {
                    break;
                }
                self.steps.line(offset, &line, &mut events);
                self.offset = lines.offset();
            }
        }
        // One time for everything this read brought.
        let (seen, now) = (SystemTime::now(), Instant::now());
        if self.offset > start {
            self.steps.mark_seen(seen);
            self.active = now;
        } else if self.settled() {
            self.steps.flush(&mut events);
        }
        for mut event in events {
            // An end is seen when the read that brought it was made.
            if let Event::Ended { seen: when, .. } = &mut event
                && when.is_none()
            {
                *when = Some(seen);
            }
            self.ready.push_back(event);
        }
        Ok(())
    }

    /// Return a queued event or look for new complete records once.
    pub fn next(&mut self) -> io::Result<Option<Event>> {
        if self.ready.is_empty() {
            self.look()?;
        }
        Ok(self.ready.pop_front())
    }
}

#[cfg(test)]
mod recorded;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::testdir::TestDir;
    use std::io::Write;

    const STARTED: &str = r#"{"type":"event_msg","timestamp":"2026-11-28T10:00:00.000Z","payload":{"type":"task_started"}}"#;
    const PROMPT: &str = r#"{"type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"Review."}]}}"#;
    const COMPLETE: &str = r#"{"type":"event_msg","timestamp":"2026-11-28T10:00:09.000Z","payload":{"type":"task_complete","last_agent_message":"Done."}}"#;
    const P1: &str = r#"{"type":"user","message":{"content":"Fix it."}}"#;
    const END: &str = r#"{"type":"assistant","message":{"id":"m1","stop_reason":"end_turn","content":[{"type":"text","text":"Fixed."}]}}"#;

    const NAME: &str = "rollout-2026-11-28T15-57-33-id.jsonl";

    fn write(dir: &TestDir, name: &str, lines: &[&str]) -> SessionFile {
        let mut text = lines.join("\n");
        if !lines.is_empty() {
            text.push('\n');
        }
        SessionFile::from_path(dir.write(name, text.as_bytes())).expect("a session file")
    }

    fn append(file: &SessionFile, text: &str) {
        let mut out = std::fs::OpenOptions::new()
            .append(true)
            .open(&file.path)
            .expect("the file opens");
        out.write_all(text.as_bytes()).expect("written");
    }

    #[test]
    fn bounded_replay_leaves_partial_records_out_and_flushes_a_held_claude_end() {
        let dir = TestDir::new();
        let file = write(&dir, NAME, &[STARTED, PROMPT, COMPLETE, STARTED]);
        append(&file, &STARTED[..40]);
        let (events, _, position) = replay_tail(&file, 4096).unwrap();
        assert_eq!(events.len(), 4);
        assert_eq!(position, file.path.metadata().unwrap().len() - 40);

        let claude = write(&dir, "s.jsonl", &[P1, END]);
        let (events, _, _) = replay_tail(&claude, 4096).unwrap();
        assert!(matches!(events.last(), Some(Event::Ended { .. })));
    }

    #[test]
    fn bounded_suffix_skips_older_records_and_leaves_partial_tail_for_following() {
        let dir = TestDir::new();
        let old = "x".repeat(8192);
        let last_turn = format!("{STARTED}\n{PROMPT}\n{COMPLETE}\n");
        let partial = &STARTED[..20];
        let file = write(&dir, NAME, &[&old, STARTED, PROMPT, COMPLETE]);
        append(&file, partial);
        let limit = last_turn.len() + partial.len();
        let (mut live, events, start) = Follow::open_tail(&file, limit).unwrap();
        assert_eq!(start, (old.len() + 1) as u64);
        assert_eq!(events.len(), 3);
        assert_eq!(live.position(), Some(start + last_turn.len() as u64));
        append(&file, &format!("{}\n", &STARTED[20..]));
        assert!(matches!(live.next().unwrap(), Some(Event::Started { .. })));

        let text = format!("{old}\n{last_turn}");
        let archive = SessionFile::from_path(dir.write(
            "rollout-2026-07-28T17-47-42-id.jsonl.zst",
            &zstd::encode_all(text.as_bytes(), 3).unwrap(),
        ))
        .unwrap();
        let (events, start, end) = replay_tail(&archive, last_turn.len()).unwrap();
        assert_eq!(events.len(), 3);
        assert_eq!(start, (old.len() + 1) as u64);
        assert_eq!(end, text.len() as u64);
    }

    #[test]
    fn catch_up_uses_earlier_records_for_context_without_replaying_them() {
        let dir = TestDir::new();
        let file = write(&dir, NAME, &[STARTED, PROMPT]);
        let saved = file.path.metadata().unwrap().len();
        append(&file, &format!("{COMPLETE}\n"));

        let (follow, events, start) = Follow::open_tail_after(&file, 8192, saved).unwrap();
        assert_eq!(start, saved);
        assert!(matches!(events.as_slice(), [Event::Ended { .. }]));
        assert_eq!(follow.counts().ended, 1);
        assert_eq!(follow.position(), Some(saved + COMPLETE.len() as u64 + 1));

        let (_, events, start) =
            Follow::open_tail_after(&file, 8192, follow.position().unwrap()).unwrap();
        assert!(start > saved);
        assert!(events.is_empty());
        assert!(Follow::open_tail_after(&file, 8192, saved - 1).is_err());
    }

    #[test]
    fn a_claude_command_waits_for_its_next_record_also_after_a_restart() {
        const COMMAND: &str =
            r#"{"type":"user","message":{"content":"<command-name>/any</command-name>"}}"#;
        const EXPANDED: &str =
            r#"{"type":"user","isMeta":true,"message":{"content":"Do the work."}}"#;
        let dir = TestDir::new();
        let file = write(&dir, "s.jsonl", &[P1, END, COMMAND]);
        let command = (P1.len() + END.len() + 2) as u64;
        let saved = file.path.metadata().unwrap().len();
        let (mut live, _, _) = Follow::open_tail(&file, 8192).unwrap();
        assert!(live.next().unwrap().is_none());
        assert_eq!(live.position(), Some(saved));

        append(&file, &format!("{EXPANDED}\n"));
        let asked = |event: &Event| matches!(event, Event::Prompt { text, tag: None, .. } if text == "/any");
        assert!(asked(&live.next().unwrap().unwrap()));
        let (_, events, _) = Follow::open_tail_after(&file, 8192, saved).unwrap();
        assert!(matches!(events.as_slice(), [event] if asked(event)));
        assert_eq!(replay_turn_tail(&file, 8192).unwrap().1, command);
    }

    #[test]
    fn a_queued_claude_prompt_after_the_saved_position_is_a_steer() {
        const TOOL: &str =
            r#"{"type":"assistant","message":{"id":"m0","stop_reason":"tool_use","content":[]}}"#;
        const QUEUED: &str = r#"{"type":"attachment","attachment":{"type":"queued_command","commandMode":"prompt","origin":{"kind":"human"},"prompt":"And this."}}"#;
        let dir = TestDir::new();
        let file = write(&dir, "s.jsonl", &[P1, END, P1, TOOL]);
        let saved = file.path.metadata().unwrap().len();
        append(&file, &format!("{QUEUED}\n{TOOL}\n"));

        let (follow, events, _) = Follow::open_tail_after(&file, 8192, saved).unwrap();
        assert!(matches!(
            events.as_slice(),
            [Event::Prompt { during: Some(2), text, .. }] if text == "And this."
        ));
        let (_, events, _) =
            Follow::open_tail_after(&file, 8192, follow.position().unwrap()).unwrap();
        assert!(events.is_empty());

        // The turn of the latest ask starts at its first prompt, also after a turn
        // that the harness started.
        let turn = (P1.len() + END.len() + 2) as u64;
        assert_eq!(replay_turn_tail(&file, 8192).unwrap().1, turn);
        const TASK: &str = r#"{"type":"user","message":{"content":"<task-notification>Done</task-notification>"}}"#;
        append(&file, &format!("{END}\n{TASK}\n{TOOL}\n"));
        assert_eq!(replay_turn_tail(&file, 8192).unwrap().1, turn);

        let codex = write(
            &dir,
            NAME,
            &[
                STARTED, COMPLETE, STARTED, PROMPT, COMPLETE, STARTED, COMPLETE,
            ],
        );
        let turn = (STARTED.len() + COMPLETE.len() + 2) as u64;
        assert_eq!(replay_turn_tail(&codex, 8192).unwrap().1, turn);
    }

    #[test]
    fn position_waits_for_queued_items_and_excludes_partial_lines() {
        let dir = TestDir::new();
        let file = write(&dir, NAME, &[]);
        let (mut follow, _, _) = Follow::open_tail(&file, 8192).expect("follow");
        assert_eq!(follow.position(), Some(0));
        append(
            &file,
            &format!("{STARTED}\n{PROMPT}\n{COMPLETE}\n{}", &STARTED[..40]),
        );
        assert!(follow.next().unwrap().is_some());
        assert_eq!(follow.position(), None);
        while follow.next().unwrap().is_some() {}
        let complete_bytes = STARTED.len() + PROMPT.len() + COMPLETE.len() + 3;
        assert_eq!(follow.position(), Some(complete_bytes as u64));
    }

    #[test]
    fn a_follower_reports_only_what_is_written_after_it_starts() {
        let dir = TestDir::new();
        let file = write(&dir, NAME, &[STARTED, COMPLETE]);
        let (mut follow, _, _) = Follow::open_tail(&file, 8192).expect("open");
        assert_eq!(follow.counts().turns, 1);
        assert_eq!(follow.next().expect("look"), None);

        append(&file, &format!("{STARTED}\n{COMPLETE}\n"));
        let first = follow.next().expect("look");
        assert!(
            matches!(first, Some(Event::Started { n: 2, .. })),
            "{first:?}"
        );
        let second = follow.next().expect("look");
        assert!(
            matches!(&second, Some(Event::Ended { n: 2, text: Some(text), .. }) if text == "Done."),
            "{second:?}"
        );
        assert_eq!(follow.next().expect("look"), None);
    }

    #[test]
    fn a_follower_given_a_position_reports_what_came_after_it() {
        let dir = TestDir::new();
        let file = write(&dir, NAME, &[STARTED, COMPLETE]);
        let size = file.path.metadata().expect("size").len();
        // The turn ended before the follower started.
        append(&file, &format!("{STARTED}\n{COMPLETE}\n"));
        let (_, events, _) = Follow::open_tail_after(&file, 8192, size).expect("open");
        assert!(matches!(
            events.as_slice(),
            [Event::Started { n: 2, .. }, Event::Ended { .. }]
        ));
    }

    #[test]
    fn a_line_is_reported_when_its_end_is_written() {
        let dir = TestDir::new();
        let file = write(&dir, NAME, &[]);
        let (mut follow, _, _) = Follow::open_tail(&file, 8192).expect("open");
        append(&file, &STARTED[..30]);
        assert_eq!(follow.next().expect("look"), None);
        append(&file, &format!("{}\n", &STARTED[30..]));
        assert!(follow.next().expect("look").is_some());
    }

    #[test]
    fn claude_a_held_end_is_given_after_a_short_silence_with_when_it_was_seen() {
        let dir = TestDir::new();
        let file = write(&dir, "s.jsonl", &[]);
        let (mut follow, _, _) = Follow::open_tail(&file, 8192).expect("open");
        append(&file, &format!("{P1}\n{END}\n"));
        assert!(matches!(follow.next().unwrap(), Some(Event::Prompt { .. })));
        assert!(matches!(
            follow.next().unwrap(),
            Some(Event::Started { .. })
        ));
        assert!(follow.next().unwrap().is_none());
        assert_eq!(follow.position(), None);
        // Advance the observation time without blocking a test thread.
        follow.active -= SETTLE + Duration::from_millis(1);
        match follow.next().unwrap().expect("held end") {
            Event::Ended { text, seen, .. } => {
                assert_eq!(text.as_deref(), Some("Fixed."));
                assert!(seen.is_some());
            }
            other => panic!("{other:?}"),
        }
        assert_eq!(follow.position(), Some(file.path.metadata().unwrap().len()));
    }

    #[test]
    fn claude_a_held_end_is_given_when_the_file_disappears() {
        let dir = TestDir::new();
        let file = write(&dir, "s.jsonl", &[]);
        let (mut follow, _, _) = Follow::open_tail(&file, 8192).expect("open");
        append(&file, &format!("{P1}\n{END}\n"));
        while follow.next().unwrap().is_some() {}
        std::fs::remove_file(&file.path).expect("removed");
        assert!(follow.next().is_err());
        follow.active -= SETTLE + Duration::from_millis(1);
        assert!(matches!(follow.next().unwrap(), Some(Event::Ended { .. })));
        assert!(follow.position().is_some());
        assert!(follow.next().is_err());
    }

    #[test]
    fn a_file_that_shrinks_ends_the_follow() {
        let dir = TestDir::new();
        let file = write(&dir, NAME, &[STARTED, COMPLETE]);
        let (mut follow, _, _) = Follow::open_tail(&file, 8192).expect("open");
        std::fs::write(&file.path, format!("{STARTED}\n")).expect("rewritten");
        assert!(follow.next().is_err());
    }

    #[test]
    fn a_compressed_replay_takes_its_last_line_and_no_position() {
        let dir = TestDir::new();
        let text = format!("{STARTED}\n{COMPLETE}");
        let bytes = zstd::encode_all(text.as_bytes(), 3).expect("compressed");
        let name = "rollout-2026-07-28T17-47-42-id.jsonl.zst";
        let file = SessionFile::from_path(dir.write(name, &bytes)).expect("a session file");
        let (events, _, position) = replay_tail(&file, 4096).unwrap();
        assert!(matches!(events.last(), Some(Event::Ended { .. })));
        assert_eq!(position, text.len() as u64);
    }

    #[test]
    fn a_record_can_grow_while_the_file_is_opened_inside_it() {
        for (name, record, next) in [("s.jsonl", END, P1), (NAME, STARTED, PROMPT)] {
            for added in ["more", "more\n", &format!("more\n{next}\n")] {
                for at_turn in [false, true] {
                    let dir = TestDir::new();
                    let file = write(&dir, name, &[record]);
                    append(&file, &record[..40]);
                    let reader = Lines::before_end(&file, 10).unwrap();
                    append(&file, added);
                    let (follow, _, start) =
                        Follow::open_lines(&file, reader, None, at_turn).unwrap();
                    let size = file.path.metadata().unwrap().len();
                    assert_eq!(follow.position(), Some(size));
                    assert_eq!(
                        start,
                        size - if added.len() > 5 {
                            next.len() as u64 + 1
                        } else {
                            0
                        }
                    );
                }
            }
        }
    }

    #[test]
    fn a_record_over_the_limit_is_passed_over() {
        let long = "x".repeat(5 * 1024 * 1024);
        for (name, prompt) in [("s.jsonl", P1), (NAME, PROMPT)] {
            let dir = TestDir::new();
            let text = if name == NAME { "Review." } else { "Fix it." };
            let file = write(&dir, name, &[&prompt.replace(text, &long), prompt]);
            assert_eq!(first_prompt(&file).unwrap().as_deref(), Some(text));
            assert_eq!(first_record(&file, 64).unwrap().len(), 64);
        }
        let meta =
            format!(r#"{{"type":"session_meta","payload":{{"cwd":"/work","text":"{long}"}}}}"#);
        let dir = TestDir::new();
        let file = write(&dir, NAME, &[&meta]);
        assert_eq!(crate::session::session_cwd(&file, 4096).unwrap(), None);
    }

    #[test]
    fn a_compressed_file_is_not_followed() {
        let dir = TestDir::new();
        let bytes = zstd::encode_all(&b"{}\n"[..], 3).expect("compressed");
        let file =
            SessionFile::from_path(dir.write("rollout-2026-07-28T17-47-42-id.jsonl.zst", &bytes))
                .expect("a session file");
        assert!(Follow::open_tail(&file, 8192).is_err());
    }
}
