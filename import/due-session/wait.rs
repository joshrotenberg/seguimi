//! Waiting for a session's open turn to end.
//!
//! It only reads: the session file, and who holds the session. So it works
//! on any session, one in a window of the person's included, and needs
//! nothing from whoever started the turn.
//!
//! | The session | What a wait gives |
//! |---|---|
//! | Has no open turn | The last turn, at once |
//! | Has an open turn | That turn, when the file records its end |
//! | Has an open turn and no process | The turn as lost |
//!
//! "No process" is: nothing has the session and the file was last written
//! more than 30 s ago, which the list calls cut off. So a CLI that is
//! killed is reported about 30 s later. A CLI that has ended under `pilot`
//! is no process either, and is reported 2 s after its last write.
//!
//! An open turn is one that has begun, or a prompt that nothing has
//! answered yet.
//!
//! [`Wait::poll`] blocks for no longer than it is told to, as
//! [`Follow::next`] does. The caller owns the timeout. Nothing here starts a
//! thread.

use std::io;
use std::thread;
use std::time::{Duration, Instant, SystemTime};

use crate::follow::history;
use crate::last::{End, Fold};
use crate::status::QUIET_AFTER;
use crate::{Follow, Holders, Host, Item, PastTurn, Roots, SessionFile, status_of};

/// What a wait came to.
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub struct Waited {
    /// How the turn ended. [`End::Open`] when the wait was given up, and
    /// [`End::Lost`] when no process has the session any more. The turn's
    /// own `end` is what the file says, which is open in both cases.
    pub end: End,
    /// `None` for a session with no turn.
    pub turn: Option<PastTurn>,
    /// The turn was open when the wait began.
    pub waited: bool,
}

/// How long one look for events lasts before the holder is thought about.
const STEP: Duration = Duration::from_secs(1);

/// How often the holder is asked for while nothing is being written.
const ASK_HOLDER: Duration = Duration::from_secs(2);

/// How long after the last write a CLI that has ended under `pilot` is
/// taken at its word. By then the follower has read all it wrote.
const SETTLED: Duration = Duration::from_secs(2);

/// A wait on one session.
///
/// The turns come from one reading of the file: what it held when the wait
/// began, and then what the follower reports, in order. The turn waited
/// for is the first to be over after the ones that were over at the start.
pub struct Wait<'a> {
    file: SessionFile,
    roots: &'a Roots,
    host: &'a dyn Host,
    /// `None` for a compressed file: nothing writes to it.
    follow: Option<Follow>,
    fold: Fold,
    /// How many turns were over when the wait began.
    before: usize,
    done: Option<Waited>,
    asked: Option<Instant>,
}

impl<'a> Wait<'a> {
    /// Reads the session. When no turn is open the answer is ready, and
    /// the first [`Wait::poll`] gives it.
    ///
    /// A last line with no line end is not read, here or later: it may
    /// still be being written.
    pub fn open(file: &SessionFile, roots: &'a Roots, host: &'a dyn Host) -> io::Result<Self> {
        let (follow, events) = if file.compressed {
            (None, history(file)?.0)
        } else {
            let (follow, events) = Follow::open_with(file, None, Duration::ZERO)?;
            (Some(follow), events)
        };
        let mut fold = Fold::new(file.provider);
        for event in events {
            fold.push(event);
        }
        let before = fold.done().len();
        let done = fold.current().is_none().then(|| {
            let turn = fold.done().last().cloned();
            Waited {
                end: turn.as_ref().map_or(End::Ended, |turn| turn.end),
                turn,
                waited: false,
            }
        });
        Ok(Wait {
            file: file.clone(),
            roots,
            host,
            follow,
            fold,
            before,
            done,
            asked: None,
        })
    }

    /// The answer, when the turn that was open is over.
    fn over(&self) -> Option<Waited> {
        let turn = self.fold.done().get(self.before)?.clone();
        Some(Waited {
            end: turn.end,
            turn: Some(turn),
            waited: true,
        })
    }

    /// The answer, when no process has the session any more. This runs
    /// `ps`, `lsof` and `tmux`, and takes as long as they take.
    fn lost(&mut self) -> io::Result<Option<Waited>> {
        if self.asked.is_some_and(|asked| asked.elapsed() < ASK_HOLDER) {
            return Ok(None);
        }
        self.asked = Some(Instant::now());
        let holders = Holders::read(self.roots, self.host)?;
        let status = status_of(&self.file, &holders, SystemTime::now())?;
        let quiet_for =
            |time: Duration| status.age.is_some_and(|age| age.as_secs() > time.as_secs());
        let gone = match &status.pilot {
            // The CLI in the pilot's pane has ended.
            Some(pilot) if pilot.live => pilot.dead && quiet_for(SETTLED),
            // Nothing has the session, and a turn that had only just
            // begun would have written something by now.
            _ => status.live.is_none() && quiet_for(QUIET_AFTER),
        };
        Ok(gone.then(|| Waited {
            end: End::Lost,
            turn: self.fold.current(),
            waited: true,
        }))
    }

    /// The answer, waiting no longer than `wait` for it. `None` when the
    /// turn is still open after that time.
    pub fn poll(&mut self, wait: Duration) -> io::Result<Option<Waited>> {
        // A time too far off to add is no deadline.
        let deadline = Instant::now().checked_add(wait);
        loop {
            if let Some(done) = &self.done {
                return Ok(Some(done.clone()));
            }
            let left = deadline
                .map_or(STEP, |deadline| {
                    deadline.saturating_duration_since(Instant::now())
                })
                .min(STEP);
            let quiet = match &mut self.follow {
                Some(follow) => match follow.next(left)? {
                    Some(Item::Event(event)) => {
                        self.fold.push(event);
                        false
                    }
                    Some(Item::Quiet { .. }) => false,
                    None => true,
                },
                None => {
                    thread::sleep(left);
                    true
                }
            };
            self.done = self.over();
            if self.done.is_none() && quiet {
                self.done = self.lost()?;
            }
            if self.done.is_none() && deadline.is_some_and(|deadline| Instant::now() >= deadline) {
                return Ok(None);
            }
        }
    }

    /// The answer for a wait that is given up: the turn as it was last
    /// seen, and [`End::Open`]. Nothing is read and nothing is touched.
    pub fn give_up(&self) -> Waited {
        self.done.clone().unwrap_or_else(|| Waited {
            end: End::Open,
            turn: self.fold.current(),
            waited: true,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::holder::tests::Fake;
    use crate::testdir::TestDir;
    use std::io::Write;

    const P1: &str =
        r#"{"type":"user","timestamp":"2026-11-28T10:00:00.000Z","message":{"content":"Fix it."}}"#;
    const WORK: &str = r#"{"type":"assistant","timestamp":"2026-11-28T10:00:02.000Z","message":{"id":"m1","stop_reason":"tool_use","content":[{"type":"tool_use","name":"Bash","input":{"command":"ls"}}]}}"#;
    const END: &str = r#"{"type":"assistant","timestamp":"2026-11-28T10:00:05.000Z","message":{"id":"m2","stop_reason":"end_turn","content":[{"type":"text","text":"Fixed."}]}}"#;
    const P2: &str = r#"{"type":"user","timestamp":"2026-11-28T10:01:00.000Z","message":{"content":"And the docs."}}"#;
    const STOPPED: &str = r#"{"type":"user","timestamp":"2026-11-28T10:00:04.000Z","message":{"content":[{"type":"text","text":"[Request interrupted by user for tool use]"}]}}"#;

    const STARTED: &str = r#"{"type":"event_msg","timestamp":"2026-11-28T10:00:00.000Z","payload":{"type":"task_started"}}"#;
    const ASKED: &str = r#"{"type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"Review."}]}}"#;
    const COMPLETE: &str = r#"{"type":"event_msg","timestamp":"2026-11-28T10:00:09.000Z","payload":{"type":"task_complete","last_agent_message":"Done."}}"#;

    const CLAUDE: &str = ".claude/projects/-work/7a07afe2-0000-4000-8000-000000000001.jsonl";
    const CODEX: &str = ".codex/sessions/2026/11/28/rollout-2026-11-28T10-00-00-019ac2f4-7b1e-7c53-9a41-0d2f6e8b1c77.jsonl";

    const SHORT: Duration = Duration::from_millis(50);
    const LONG: Duration = Duration::from_secs(5);

    fn roots(dir: &TestDir) -> Roots {
        Roots::new(
            &dir.path().join(".claude"),
            &dir.path().join(".codex"),
            &dir.path().join("pilot"),
        )
    }

    fn write(dir: &TestDir, name: &str, lines: &[&str]) -> SessionFile {
        let mut text = lines.join("\n");
        text.push('\n');
        SessionFile::from_path(dir.write(name, text.as_bytes())).expect("a session file")
    }

    fn append(file: &SessionFile, line: &str) {
        let mut out = std::fs::OpenOptions::new()
            .append(true)
            .open(&file.path)
            .expect("the file opens");
        out.write_all(format!("{line}\n").as_bytes())
            .expect("written");
    }

    /// Makes the file read as last written a minute ago.
    fn age(file: &SessionFile) {
        let out = std::fs::OpenOptions::new()
            .append(true)
            .open(&file.path)
            .expect("the file opens");
        out.set_modified(SystemTime::now() - Duration::from_secs(60))
            .expect("the time is set");
    }

    #[test]
    fn a_session_with_no_open_turn_gives_its_last_turn_at_once() {
        let dir = TestDir::new();
        let (roots, host) = (roots(&dir), Fake::default());
        let file = write(&dir, CLAUDE, &[P1, WORK, END]);
        let mut wait = Wait::open(&file, &roots, &host).expect("opened");
        let done = wait.poll(Duration::ZERO).expect("read").expect("ready");
        assert_eq!((done.end, done.waited), (End::Ended, false));
        assert_eq!(
            done.turn.and_then(|turn| turn.answer).as_deref(),
            Some("Fixed.")
        );
    }

    #[test]
    fn a_session_with_no_turn_is_ended_with_no_turn() {
        let dir = TestDir::new();
        let (roots, host) = (roots(&dir), Fake::default());
        let file = write(&dir, CLAUDE, &[r#"{"type":"summary"}"#]);
        let mut wait = Wait::open(&file, &roots, &host).expect("opened");
        let done = wait.poll(Duration::ZERO).expect("read").expect("ready");
        assert_eq!(
            (done.end, done.turn, done.waited),
            (End::Ended, None, false)
        );
    }

    #[test]
    fn an_open_turn_is_waited_for_until_the_file_records_its_end() {
        let dir = TestDir::new();
        let (roots, host) = (roots(&dir), Fake::default());
        let file = write(&dir, CODEX, &[STARTED, ASKED]);
        let mut wait = Wait::open(&file, &roots, &host).expect("opened");
        assert_eq!(wait.poll(SHORT).expect("read"), None);
        append(&file, COMPLETE);
        let done = wait.poll(LONG).expect("read").expect("over");
        assert_eq!((done.end, done.waited), (End::Ended, true));
        let turn = done.turn.expect("a turn");
        assert_eq!((turn.n, turn.answer.as_deref()), (1, Some("Done.")));
        // Asked again, it says the same.
        assert_eq!(
            wait.poll(Duration::ZERO).expect("read").map(|d| d.end),
            Some(End::Ended)
        );
    }

    #[test]
    fn claude_an_end_is_given_once_it_has_settled() {
        let dir = TestDir::new();
        let (roots, host) = (roots(&dir), Fake::default());
        let file = write(&dir, CLAUDE, &[P1, WORK]);
        let mut wait = Wait::open(&file, &roots, &host).expect("opened");
        append(&file, END);
        let done = wait.poll(LONG).expect("read").expect("over");
        assert_eq!(done.end, End::Ended);
        assert_eq!(
            done.turn.and_then(|turn| turn.answer).as_deref(),
            Some("Fixed.")
        );
    }

    #[test]
    fn a_prompt_nothing_has_answered_is_an_open_turn() {
        let dir = TestDir::new();
        let (roots, host) = (roots(&dir), Fake::default());
        let file = write(&dir, CLAUDE, &[P1, WORK, END, P2]);
        let mut wait = Wait::open(&file, &roots, &host).expect("opened");
        assert_eq!(wait.poll(SHORT).expect("read"), None);
        append(&file, WORK);
        append(&file, END);
        let done = wait.poll(LONG).expect("read").expect("over");
        let turn = done.turn.expect("a turn");
        assert_eq!((done.end, turn.n), (End::Ended, 2));
        assert_eq!(turn.prompt.as_deref(), Some("And the docs."));
    }

    #[test]
    fn an_interrupt_ends_the_wait_as_interrupted() {
        let dir = TestDir::new();
        let (roots, host) = (roots(&dir), Fake::default());
        let file = write(&dir, CLAUDE, &[P1, WORK]);
        let mut wait = Wait::open(&file, &roots, &host).expect("opened");
        append(&file, STOPPED);
        let done = wait.poll(LONG).expect("read").expect("over");
        assert_eq!(done.end, End::Interrupted);
        assert_eq!(done.turn.and_then(|turn| turn.answer), None);
    }

    #[test]
    fn the_turn_that_was_open_is_given_when_another_has_begun() {
        let dir = TestDir::new();
        let (roots, host) = (roots(&dir), Fake::default());
        let file = write(&dir, CODEX, &[STARTED, ASKED]);
        let mut wait = Wait::open(&file, &roots, &host).expect("opened");
        append(&file, COMPLETE);
        append(&file, STARTED);
        append(&file, ASKED);
        let done = wait.poll(LONG).expect("read").expect("over");
        assert_eq!(done.end, End::Ended);
        assert_eq!(done.turn.map(|turn| turn.n), Some(1));
    }

    #[test]
    fn an_open_turn_that_no_process_has_is_lost() {
        let dir = TestDir::new();
        let (roots, host) = (roots(&dir), Fake::default());
        let file = write(&dir, CODEX, &[STARTED, ASKED]);
        // Written to just now: it may only just have begun.
        let mut wait = Wait::open(&file, &roots, &host).expect("opened");
        assert_eq!(wait.poll(SHORT).expect("read"), None);
        age(&file);
        let done = wait.poll(LONG).expect("read").expect("lost");
        assert_eq!((done.end, done.waited), (End::Lost, true));
        assert_eq!(done.turn.map(|turn| turn.end), Some(End::Open));
    }

    #[test]
    fn a_wait_that_is_given_up_reads_open() {
        let dir = TestDir::new();
        let (roots, host) = (roots(&dir), Fake::default());
        let file = write(&dir, CODEX, &[STARTED, ASKED]);
        let mut wait = Wait::open(&file, &roots, &host).expect("opened");
        assert_eq!(wait.poll(SHORT).expect("read"), None);
        let done = wait.give_up();
        assert_eq!((done.end, done.waited), (End::Open, true));
        assert_eq!(
            done.turn.and_then(|turn| turn.prompt).as_deref(),
            Some("Review.")
        );
    }

    #[test]
    fn a_compressed_file_with_an_open_turn_is_lost_once_it_is_old() {
        let dir = TestDir::new();
        let (roots, host) = (roots(&dir), Fake::default());
        let text = format!("{STARTED}\n{ASKED}\n");
        let packed = zstd::encode_all(text.as_bytes(), 0).expect("compressed");
        let path = dir.write(&format!("{CODEX}.zst"), &packed);
        let file = SessionFile::from_path(path).expect("a session file");
        // Written just now, it gets the grace an open turn gets.
        let mut wait = Wait::open(&file, &roots, &host).expect("opened");
        assert_eq!(wait.poll(SHORT).expect("read"), None);
        age(&file);
        let done = wait.poll(LONG).expect("read").expect("lost");
        assert_eq!((done.end, done.waited), (End::Lost, true));
    }

    #[test]
    fn a_prompt_no_turn_took_up_is_lost_once_the_file_is_old() {
        let dir = TestDir::new();
        let (roots, host) = (roots(&dir), Fake::default());
        // The list reads this file as having no open turn.
        let file = write(&dir, CODEX, &[STARTED, ASKED, COMPLETE, ASKED]);
        let mut wait = Wait::open(&file, &roots, &host).expect("opened");
        assert_eq!(wait.poll(SHORT).expect("read"), None);
        age(&file);
        let done = wait.poll(LONG).expect("read").expect("lost");
        assert_eq!(done.end, End::Lost);
        assert_eq!(done.turn.map(|turn| turn.n), Some(2));
    }

    #[test]
    fn claude_an_answer_in_two_blocks_is_given_whole() {
        let dir = TestDir::new();
        let (roots, host) = (roots(&dir), Fake::default());
        let file = write(&dir, CLAUDE, &[P1, WORK, END, P2]);
        let mut wait = Wait::open(&file, &roots, &host).expect("opened");
        // The first block of the last message, and then nothing for a
        // while shorter than the time an end is held for.
        append(
            &file,
            r#"{"type":"assistant","timestamp":"2026-11-28T10:01:05.000Z","message":{"id":"m3","stop_reason":"end_turn","content":[{"type":"text","text":"One."}]}}"#,
        );
        assert_eq!(wait.poll(Duration::from_millis(100)).expect("read"), None);
        append(
            &file,
            r#"{"type":"assistant","timestamp":"2026-11-28T10:01:06.000Z","message":{"id":"m3","stop_reason":"end_turn","content":[{"type":"text","text":"Two."}]}}"#,
        );
        let done = wait.poll(LONG).expect("read").expect("over");
        let answer = done.turn.and_then(|turn| turn.answer).unwrap_or_default();
        assert!(answer.contains("Two."), "{answer}");
    }

    #[test]
    fn a_line_with_no_end_is_not_read_until_it_has_one() {
        let dir = TestDir::new();
        let (roots, host) = (roots(&dir), Fake::default());
        let file = write(&dir, CODEX, &[STARTED, ASKED]);
        let mut out = std::fs::OpenOptions::new()
            .append(true)
            .open(&file.path)
            .expect("the file opens");
        out.write_all(COMPLETE.as_bytes()).expect("written");
        let mut wait = Wait::open(&file, &roots, &host).expect("opened");
        assert_eq!(wait.poll(SHORT).expect("read"), None);
        out.write_all(b"\n").expect("written");
        let done = wait.poll(LONG).expect("read").expect("over");
        assert_eq!(done.end, End::Ended);
    }

    #[test]
    fn the_longest_wait_there_is_does_not_overflow() {
        let dir = TestDir::new();
        let (roots, host) = (roots(&dir), Fake::default());
        let file = write(&dir, CODEX, &[STARTED, ASKED]);
        let mut wait = Wait::open(&file, &roots, &host).expect("opened");
        append(&file, COMPLETE);
        let done = wait.poll(Duration::MAX).expect("read").expect("over");
        assert_eq!(done.end, End::Ended);
    }
}
