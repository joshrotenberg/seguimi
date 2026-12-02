//! Following a session: its events as they are written, or a replay of what
//! the file holds.
//!
//! [`Follow::next`] blocks, and for no longer than it is told to. With no
//! event in that time it returns `None`, so a caller can stop, check a
//! deadline, or ask again. Nothing here starts a thread.

use std::collections::VecDeque;
use std::fs::File;
use std::io::{self, BufRead, BufReader, Read, Seek, SeekFrom};
use std::thread;
use std::time::{Duration, Instant, SystemTime};

use crate::events::Steps;
use crate::{Counts, Event, SessionFile};

/// What a follower hands back.
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub enum Item {
    /// A decoded event from the session file.
    Event(Event),
    /// A turn is open and nothing has been written for `idle`.
    Quiet {
        /// Time since the last observed activity.
        idle: Duration,
        /// Number of the turn that is still open.
        turn: usize,
    },
}

/// The whole lines of a file from `offset`, up to `limit` when one is given,
/// and where the next read begins. A last line with no line end yet is left
/// for the next read.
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
                Event::Prompt { text, .. } => Some(text),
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
    for line in bytes.split_inclusive(|byte| *byte == b'\n') {
        steps.line_at(&String::from_utf8_lossy(line), position, &mut events);
        events.clear();
        position += line.len() as u64;
    }
    let from = steps.context_offset().unwrap_or(start);
    bytes.drain(..(from - start) as usize);
    Ok((bytes, from))
}

/// Everything a file holds, as events, and its counts. A turn whose end was
/// still held at the end of the file is ended.
///
/// `from` reads from that byte on. A compressed file is read through and
/// takes no `from`. A last line with no line end is left out, as a follower
/// leaves it: it may still be being written.
pub fn replay(file: &SessionFile, from: Option<u64>) -> io::Result<(Vec<Event>, Counts)> {
    read_all(file, from, false)
}

/// As [`replay`], with a last line that has no line end read too. History
/// is read this way: a record that is whole counts, and one that is cut
/// short does not parse and says nothing.
pub(crate) fn history(file: &SessionFile) -> io::Result<(Vec<Event>, Counts)> {
    read_all(file, None, true)
}

fn read_all(
    file: &SessionFile,
    from: Option<u64>,
    last_line: bool,
) -> io::Result<(Vec<Event>, Counts)> {
    let mut steps = Steps::new(file.provider);
    let mut events = Vec::new();
    if file.compressed {
        if from.is_some() {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "a compressed file has no byte positions to start from",
            ));
        }
        let mut reader = BufReader::new(zstd::Decoder::new(File::open(&file.path)?)?);
        let mut line = Vec::new();
        loop {
            line.clear();
            if reader.read_until(b'\n', &mut line)? == 0 {
                break;
            }
            // Nothing is writing to a compressed file, so its last line is
            // whole with or without a line end.
            feed(&mut steps, &line, &mut events);
        }
    } else {
        // What the file holds now, a piece at a time, so a large file is
        // not held whole and a growing one is not chased.
        let size = file.path.metadata()?.len();
        let mut offset = from.unwrap_or(0);
        while offset < size {
            let (bytes, next) =
                read_from(file, offset, Some(size.min(offset.saturating_add(PIECE))))?;
            if next > offset {
                feed(&mut steps, &bytes, &mut events);
                offset = next;
                continue;
            }
            // No line ends in this piece: one line is longer than a piece.
            let (bytes, next) = read_from(file, offset, Some(size))?;
            feed(&mut steps, &bytes, &mut events);
            if next == offset {
                break;
            }
            offset = next;
        }
        if last_line && offset < size {
            let mut rest = vec![0; (size - offset) as usize];
            let mut source = File::open(&file.path)?;
            source.seek(SeekFrom::Start(offset))?;
            source.read_exact(&mut rest)?;
            feed(&mut steps, &rest, &mut events);
        }
    }
    steps.flush(&mut events);
    Ok((events, steps.counts()))
}

const PIECE: u64 = 8 * 1024 * 1024;

/// How often a follower looks at the file.
const LOOK: Duration = Duration::from_millis(200);

/// How long after the last write a held end is taken as complete.
const SETTLE: Duration = Duration::from_millis(400);

/// A follower of one session file.
pub struct Follow {
    file: SessionFile,
    steps: Steps,
    offset: u64,
    ready: VecDeque<Item>,
    /// When the file was last seen to grow.
    active: Instant,
    /// How many times this silence has been reported.
    noted: u32,
    quiet_after: Duration,
}

impl Follow {
    /// Starts following. What the file holds already is read without being
    /// reported, so the state is right: whether a turn is open, and how
    /// many came before.
    ///
    /// "Already" is the end of the file, or byte `from`. A caller that is
    /// about to send a prompt notes the file's size first and passes it:
    /// without that, a turn that ends before the follower starts is taken
    /// for history and never reported.
    ///
    /// `quiet_after` is how long an open turn may write nothing before
    /// [`Item::Quiet`] is given, and again after each further such time.
    pub fn open(file: &SessionFile, from: Option<u64>, quiet_after: Duration) -> io::Result<Self> {
        Self::open_with(file, from, quiet_after).map(|(follow, _)| follow)
    }

    /// As [`Follow::open`], with the events of what the file held already.
    /// What the follower gives afterwards carries straight on from them.
    pub fn open_with(
        file: &SessionFile,
        from: Option<u64>,
        quiet_after: Duration,
    ) -> io::Result<(Self, Vec<Event>)> {
        if file.compressed {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "a compressed session is at rest: there is nothing to follow",
            ));
        }
        // A pipe or a socket could be opened and never answer.
        if !file.path.metadata()?.is_file() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "not a regular file",
            ));
        }
        let mut steps = Steps::new(file.provider);
        let mut history = Vec::new();
        let (bytes, offset) = read_from(file, 0, from)?;
        feed(&mut steps, &bytes, &mut history);
        steps.flush(&mut history);
        let follow = Follow {
            file: file.clone(),
            steps,
            offset,
            ready: VecDeque::new(),
            active: Instant::now(),
            noted: 0,
            quiet_after,
        };
        Ok((follow, history))
    }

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
                noted: 0,
                quiet_after: Duration::ZERO,
            },
            events,
            from,
        ))
    }

    /// What the file has held so far.
    pub fn counts(&self) -> Counts {
        self.steps.counts()
    }

    /// The byte offset after the complete lines read so far. Returns `None`
    /// while decoded items from those lines are still queued for delivery.
    pub fn position(&self) -> Option<u64> {
        self.ready.is_empty().then_some(self.offset)
    }

    /// Looks at the file once and queues what it finds. It reads one piece
    /// at most, unless a single line is longer than that.
    fn look(&mut self) -> io::Result<()> {
        let window = Some(self.offset.saturating_add(PIECE));
        let (mut bytes, mut offset) = read_from(&self.file, self.offset, window)?;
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
            self.noted = 0;
        } else {
            let idle = now.duration_since(self.active);
            if self.steps.has_ending() && idle > SETTLE {
                self.steps.flush(&mut events);
            }
            // A zero interval asks for no notices.
            let due = (!self.quiet_after.is_zero())
                .then(|| self.quiet_after.checked_mul(self.noted + 1))
                .flatten();
            if let (Some(turn), false, Some(due)) =
                (self.steps.open_turn(), self.steps.has_ending(), due)
                && events.is_empty()
                && idle >= due
            {
                self.noted += 1;
                self.ready.push_back(Item::Quiet { idle, turn });
            }
        }
        for mut event in events {
            // An end is seen when the read that brought it was made.
            if let Event::Ended { seen: when, .. } = &mut event
                && when.is_none()
            {
                *when = Some(seen);
            }
            self.ready.push_back(Item::Event(event));
        }
        Ok(())
    }

    /// The next thing that happens, waiting no longer than `wait` for it.
    /// `None` when nothing happened in that time.
    pub fn next(&mut self, wait: Duration) -> io::Result<Option<Item>> {
        let deadline = Instant::now() + wait;
        loop {
            if let Some(item) = self.ready.pop_front() {
                return Ok(Some(item));
            }
            self.look()?;
            if let Some(item) = self.ready.pop_front() {
                return Ok(Some(item));
            }
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Ok(None);
            }
            thread::sleep(left.min(LOOK));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testdir::TestDir;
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

    const SHORT: Duration = Duration::from_millis(50);
    const LONG: Duration = Duration::from_secs(5);

    #[test]
    fn replay_gives_every_event_and_the_counts() {
        let dir = TestDir::new();
        let file = write(&dir, NAME, &[STARTED, PROMPT, COMPLETE, STARTED]);
        let (events, counts) = replay(&file, None).expect("read");
        assert_eq!(events.len(), 4);
        assert_eq!((counts.turns, counts.ended, counts.open), (2, 1, true));
    }

    #[test]
    fn replay_leaves_a_last_line_with_no_end_and_can_start_part_way() {
        let dir = TestDir::new();
        let file = write(&dir, NAME, &[STARTED, COMPLETE]);
        append(&file, &STARTED[..40]);
        let (_, counts) = replay(&file, None).expect("read");
        assert_eq!((counts.turns, counts.open), (1, false));
        // From after the first line: an end with no start is stray.
        let (events, counts) = replay(&file, Some(STARTED.len() as u64 + 1)).expect("read");
        assert!(events.is_empty());
        assert_eq!((counts.turns, counts.stray), (0, 1));
    }

    #[test]
    fn replay_reads_a_compressed_file_and_ends_a_held_claude_turn() {
        let dir = TestDir::new();
        let text = format!("{STARTED}\n{COMPLETE}\n");
        let bytes = zstd::encode_all(text.as_bytes(), 3).expect("compressed");
        let name = "rollout-2026-07-28T17-47-42-id.jsonl.zst";
        let file = SessionFile::from_path(dir.write(name, &bytes)).expect("a session file");
        assert_eq!(replay(&file, None).expect("read").1.ended, 1);

        let claude = write(&dir, "s.jsonl", &[P1, END]);
        let (events, counts) = replay(&claude, None).expect("read");
        assert!(matches!(events.last(), Some(Event::Ended { .. })));
        assert_eq!((counts.ended, counts.open), (1, false));
    }

    #[test]
    fn history_reads_a_whole_last_line_that_has_no_line_end() {
        let dir = TestDir::new();
        let file = write(&dir, NAME, &[STARTED]);
        append(&file, COMPLETE);
        assert_eq!(replay(&file, None).expect("read").1.ended, 0);
        assert_eq!(history(&file).expect("read").1.ended, 1);
        // One that is cut short says nothing.
        append(&file, &format!("\n{}", &STARTED[..40]));
        assert_eq!(history(&file).expect("read").1.turns, 1);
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
        assert!(matches!(
            live.next(Duration::ZERO).unwrap(),
            Some(Item::Event(Event::Started { .. }))
        ));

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
    fn position_waits_for_queued_items_and_excludes_partial_lines() {
        let dir = TestDir::new();
        let file = write(&dir, NAME, &[]);
        let mut follow = Follow::open(&file, None, Duration::ZERO).expect("follow");
        assert_eq!(follow.position(), Some(0));
        append(
            &file,
            &format!("{STARTED}\n{PROMPT}\n{COMPLETE}\n{}", &STARTED[..40]),
        );
        assert!(follow.next(Duration::ZERO).unwrap().is_some());
        assert_eq!(follow.position(), None);
        while follow.next(Duration::ZERO).unwrap().is_some() {}
        let complete_bytes = STARTED.len() + PROMPT.len() + COMPLETE.len() + 3;
        assert_eq!(follow.position(), Some(complete_bytes as u64));
    }

    #[test]
    fn a_follower_reports_only_what_is_written_after_it_starts() {
        let dir = TestDir::new();
        let file = write(&dir, NAME, &[STARTED, COMPLETE]);
        let mut follow = Follow::open(&file, None, LONG).expect("open");
        assert_eq!(follow.counts().turns, 1);
        assert_eq!(follow.next(SHORT).expect("look"), None);

        append(&file, &format!("{STARTED}\n{COMPLETE}\n"));
        let first = follow.next(LONG).expect("look");
        assert!(
            matches!(first, Some(Item::Event(Event::Started { n: 2, .. }))),
            "{first:?}"
        );
        let second = follow.next(LONG).expect("look");
        assert!(
            matches!(&second, Some(Item::Event(Event::Ended { n: 2, text: Some(text), .. })) if text == "Done."),
            "{second:?}"
        );
        assert_eq!(follow.next(SHORT).expect("look"), None);
    }

    #[test]
    fn a_follower_given_a_position_reports_what_came_after_it() {
        let dir = TestDir::new();
        let file = write(&dir, NAME, &[STARTED, COMPLETE]);
        let size = file.path.metadata().expect("size").len();
        // The turn ended before the follower started.
        append(&file, &format!("{STARTED}\n{COMPLETE}\n"));
        let mut follow = Follow::open(&file, Some(size), LONG).expect("open");
        assert!(matches!(
            follow.next(LONG).expect("look"),
            Some(Item::Event(Event::Started { n: 2, .. }))
        ));
    }

    #[test]
    fn a_line_is_reported_when_its_end_is_written() {
        let dir = TestDir::new();
        let file = write(&dir, NAME, &[]);
        let mut follow = Follow::open(&file, None, LONG).expect("open");
        append(&file, &STARTED[..30]);
        assert_eq!(follow.next(SHORT).expect("look"), None);
        append(&file, &format!("{}\n", &STARTED[30..]));
        assert!(follow.next(LONG).expect("look").is_some());
    }

    #[test]
    fn claude_a_held_end_is_given_after_a_short_silence_with_when_it_was_seen() {
        let dir = TestDir::new();
        let file = write(&dir, "s.jsonl", &[]);
        let mut follow = Follow::open(&file, None, LONG).expect("open");
        append(&file, &format!("{P1}\n{END}\n"));
        let mut seen = Vec::new();
        while let Some(item) = follow.next(Duration::from_secs(2)).expect("look") {
            seen.push(item);
        }
        assert_eq!(seen.len(), 3, "{seen:?}");
        match &seen[2] {
            Item::Event(Event::Ended { text, seen, .. }) => {
                assert_eq!(text.as_deref(), Some("Fixed."));
                assert!(seen.is_some());
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn an_open_turn_that_writes_nothing_is_reported_as_quiet_again_and_again() {
        let dir = TestDir::new();
        let file = write(&dir, NAME, &[STARTED]);
        let mut follow = Follow::open(&file, None, Duration::from_millis(300)).expect("open");
        for _ in 0..2 {
            match follow.next(LONG).expect("look") {
                Some(Item::Quiet { turn: 1, idle }) => assert!(idle >= Duration::from_millis(300)),
                other => panic!("{other:?}"),
            }
        }
    }

    #[test]
    fn next_returns_within_its_bound_when_nothing_happens() {
        let dir = TestDir::new();
        let file = write(&dir, NAME, &[STARTED, COMPLETE]);
        let mut follow = Follow::open(&file, None, LONG).expect("open");
        let begun = Instant::now();
        assert_eq!(follow.next(Duration::from_millis(250)).expect("look"), None);
        let took = begun.elapsed();
        assert!(
            took >= Duration::from_millis(250) && took < Duration::from_secs(2),
            "{took:?}"
        );
    }

    #[test]
    fn a_file_that_shrinks_ends_the_follow() {
        let dir = TestDir::new();
        let file = write(&dir, NAME, &[STARTED, COMPLETE]);
        let mut follow = Follow::open(&file, None, LONG).expect("open");
        std::fs::write(&file.path, format!("{STARTED}\n")).expect("rewritten");
        assert!(follow.next(SHORT).is_err());
    }

    #[test]
    fn a_zero_quiet_interval_gives_no_notices() {
        let dir = TestDir::new();
        let file = write(&dir, NAME, &[STARTED]);
        let mut follow = Follow::open(&file, None, Duration::ZERO).expect("open");
        assert_eq!(follow.next(Duration::from_millis(500)).expect("look"), None);
    }

    #[test]
    fn a_compressed_replay_takes_its_last_line_and_no_position() {
        let dir = TestDir::new();
        let text = format!("{STARTED}\n{COMPLETE}");
        let bytes = zstd::encode_all(text.as_bytes(), 3).expect("compressed");
        let name = "rollout-2026-07-28T17-47-42-id.jsonl.zst";
        let file = SessionFile::from_path(dir.write(name, &bytes)).expect("a session file");
        assert_eq!(replay(&file, None).expect("read").1.ended, 1);
        assert!(replay(&file, Some(10)).is_err());
    }

    #[test]
    fn a_compressed_file_is_not_followed() {
        let dir = TestDir::new();
        let bytes = zstd::encode_all(&b"{}\n"[..], 3).expect("compressed");
        let file =
            SessionFile::from_path(dir.write("rollout-2026-07-28T17-47-42-id.jsonl.zst", &bytes))
                .expect("a session file");
        assert!(Follow::open(&file, None, LONG).is_err());
    }
}
