//! Follow new transcript events or replay a bounded suffix.

use std::collections::VecDeque;
use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom};
use std::path::Path;
use std::time::{Duration, Instant, SystemTime};

use crate::session::events::Steps;
use crate::session::{Counts, Event, SessionFile};

fn read_from(file: &SessionFile, offset: u64, limit: Option<u64>) -> io::Result<(Vec<u8>, u64)> {
    let mut source = File::open(&file.path)?;
    let size = source.metadata()?.len();
    let end = limit.map_or(size, |limit| size.min(limit));
    if size < offset {
        // What was read is no longer what the file holds, so the turns
        // counted so far are not its turns.
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "the file is shorter than it was",
        ));
    }
    if end <= offset {
        return Ok((Vec::new(), offset));
    }
    let mut bytes = vec![0; (end - offset) as usize];
    source.seek(SeekFrom::Start(offset))?;
    source.read_exact(&mut bytes)?;
    match bytes.iter().rposition(|byte| *byte == b'\n') {
        Some(last) => {
            bytes.truncate(last + 1);
            let next = offset + bytes.len() as u64;
            Ok((bytes, next))
        }
        None => Ok((Vec::new(), offset)),
    }
}

fn feed(steps: &mut Steps, bytes: &[u8], events: &mut Vec<Event>) {
    for line in bytes.split(|byte| *byte == b'\n') {
        if !line.is_empty() {
            steps.line(&String::from_utf8_lossy(line), events);
        }
    }
}

/// Read at most the last `limit` bytes, starting on a record boundary.
/// A plain transcript's unfinished final record is left for the live follower.
pub fn transcript_tail(file: &SessionFile, limit: usize) -> io::Result<(Vec<u8>, u64)> {
    if !file.path.metadata()?.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "not a regular file",
        ));
    }
    let source = File::open(&file.path)?;
    let capacity = limit.saturating_add(1);
    let (mut bytes, mut start) = if file.compressed {
        let mut reader = zstd::Decoder::new(source)?;
        let mut bytes = VecDeque::new();
        let mut buffer = [0; 8192];
        let mut dropped = 0;
        loop {
            let count = reader.read(&mut buffer)?;
            if count == 0 {
                break;
            }
            bytes.extend(&buffer[..count]);
            let excess = bytes.len().saturating_sub(capacity);
            bytes.drain(..excess);
            dropped += excess as u64;
        }
        (Vec::from(bytes), dropped)
    } else {
        let mut source = source;
        let size = source.metadata()?.len();
        let start = size.saturating_sub(capacity as u64);
        source.seek(SeekFrom::Start(start))?;
        let mut bytes = Vec::with_capacity((size - start) as usize);
        source.take(size - start).read_to_end(&mut bytes)?;
        (bytes, start)
    };

    if start > 0 || bytes.len() > limit {
        let skip = bytes
            .iter()
            .position(|byte| *byte == b'\n')
            .map_or(bytes.len(), |index| index + 1);
        bytes.drain(..skip);
        start += skip as u64;
    }
    if !file.compressed {
        bytes.truncate(
            bytes
                .iter()
                .rposition(|byte| *byte == b'\n')
                .map_or(0, |index| index + 1),
        );
    }
    Ok((bytes, start))
}

/// Read the first user prompt, stopping before the rest of the transcript.
pub fn first_prompt(file: &SessionFile) -> io::Result<Option<String>> {
    if !file.path.metadata()?.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "not a regular file",
        ));
    }
    let mut steps = Steps::new(file.provider);
    let mut events = Vec::new();
    let mut prompt = None;
    file.lines_from(0, 1024 * 1024, |line, complete| {
        if complete {
            steps.line(&String::from_utf8_lossy(line), &mut events);
            prompt = events.drain(..).find_map(|event| match event {
                Event::Prompt {
                    text, tag: None, ..
                } => Some(text),
                _ => None,
            });
        }
        if prompt.is_some() {
            std::ops::ControlFlow::Break(())
        } else {
            std::ops::ControlFlow::Continue(())
        }
    })?;
    Ok(prompt)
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
    let (bytes, start) = tail(file, limit, at_turn)?;
    let mut steps = Steps::new(file.provider);
    let mut events = Vec::new();
    feed(&mut steps, &bytes, &mut events);
    steps.flush(&mut events);
    Ok((events, start, start + bytes.len() as u64))
}

fn tail(file: &SessionFile, limit: usize, at_turn: bool) -> io::Result<(Vec<u8>, u64)> {
    let (mut bytes, start) = transcript_tail(file, limit)?;
    if !at_turn {
        return Ok((bytes, start));
    }
    let mut steps = Steps::for_turn_starts(file.provider);
    let mut events = Vec::new();
    let mut position = start;
    let mut last_user = None;
    for line in bytes.split_inclusive(|byte| *byte == b'\n') {
        steps.line_at(&String::from_utf8_lossy(line), position, &mut events);
        if events
            .drain(..)
            .any(|event| matches!(event, Event::Prompt { tag: None, .. }))
        {
            // A prompt in an open turn belongs to that turn.
            let turn = steps.open_turn().and(steps.context_offset());
            last_user = Some(turn.unwrap_or(position));
        }
        position += line.len() as u64;
    }
    // A harness-only turn can begin after the last genuine ask.
    let from = steps.context_offset().unwrap_or(start);
    let from = from.min(last_user.unwrap_or(from));
    bytes.drain(..(from - start) as usize);
    Ok((bytes, from))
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
        let (bytes, start) = tail(file, limit, at_turn)?;
        let mut steps = Steps::new(file.provider);
        let mut events = Vec::new();
        let offset = start + bytes.len() as u64;
        let from = position.unwrap_or(start).max(start);
        if from > offset || (from > start && bytes[(from - start) as usize - 1] != b'\n') {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "saved position is outside the complete transcript records",
            ));
        }
        let (before, after) = bytes.split_at((from - start) as usize);
        if !before.is_empty() {
            feed(&mut steps, before, &mut events);
            steps.flush(&mut events);
            events.clear();
        }
        feed(&mut steps, after, &mut events);
        if position.is_none() {
            steps.flush(&mut events);
        }
        Ok((
            Self {
                file: file.clone(),
                steps,
                offset,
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
        let window = Some(self.offset.saturating_add(PIECE));
        let (mut bytes, mut offset) = match read_from(&self.file, self.offset, window) {
            // Nothing more can come from a missing file.
            Err(error) if error.kind() == io::ErrorKind::NotFound && self.settled() => {
                let mut events = Vec::new();
                self.steps.flush(&mut events);
                self.ready.extend(events);
                return Ok(());
            }
            read => read?,
        };
        if offset == self.offset
            && self.file.path.metadata()?.len() > self.offset.saturating_add(PIECE)
        {
            (bytes, offset) = read_from(&self.file, self.offset, None)?;
        }
        // One time for everything this read brought.
        let (seen, now) = (SystemTime::now(), Instant::now());
        self.offset = offset;
        let mut events = Vec::new();
        if !bytes.is_empty() {
            feed(&mut self.steps, &bytes, &mut events);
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
    fn a_compressed_file_is_not_followed() {
        let dir = TestDir::new();
        let bytes = zstd::encode_all(&b"{}\n"[..], 3).expect("compressed");
        let file =
            SessionFile::from_path(dir.write("rollout-2026-07-28T17-47-42-id.jsonl.zst", &bytes))
                .expect("a session file");
        assert!(Follow::open_tail(&file, 8192).is_err());
    }
}
