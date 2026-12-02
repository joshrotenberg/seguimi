//! The list: each session with its state, who has it, where it came from and
//! whether it could take a prompt now.
//!
//! The state, first match wins:
//!
//! | State | Meaning |
//! |---|---|
//! | `exited` | The CLI under `pilot` ended and its tmux pane remains |
//! | `taken` | A person has the keyboard in a TUI under `pilot` |
//! | `waiting` | A dialog needs an answer: a TUI under `pilot` is not at its prompt, or Claude Code's own record says it is waiting |
//! | `working` | A process has the session and a turn is open |
//! | `idle` | A process has the session and no turn is open |
//! | `cut-off` | A turn is open and no process has the session: it died |
//! | `at-rest` | No open turn and no process has the session |

use std::cell::RefCell;
use std::collections::HashMap;
use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom};
use std::num::NonZeroU8;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use crate::holder::{
    Host, Live, Pilot, claude_live, claude_records, codex_live, codex_lock, pilots, pilots_for,
};
use crate::turn::PIECE;
use crate::{Provider, Roots, SessionFile, Turn, all, end_of};

/// Status labels for the list command and tool help.
pub const LIST_FIELDS: &str = r#"  state exited  The provider exited but its pilot pane remains.
  state taken  A person has the keyboard in the pilot pane.
  state waiting  The provider needs input or the pilot shows a dialog.
  state working  A busy provider or an open turn held or written recently.
  state idle  A live holder appears ready or inactive.
  state cut-off  An unheld turn is open over 30 seconds after its last write.
  state at-rest  No holder or open turn was found.
  turn open  The latest turn started and has no recorded end.
  turn closed  The latest recorded turn finished or was interrupted.
  turn null  No record establishes the turn state.
  holder null  No live holder was found.
  holder.kind pilot  A live pilot pane holds the session.
  holder.kind tui  A terminal client holds the session.
  holder.kind desktop  A desktop client holds the session.
  holder.kind headless  A noninteractive CLI or SDK holds the session.
  holder.kind server  A Codex app-server has no identified client.
  holder.kind ?  Claude recorded a holder without an entrypoint.
  holder.kind <entrypoint>  Claude reports this entrypoint verbatim.
  refusal turn-open  A turn or headless process already has the session.
  refusal not-at-prompt  The pilot pane is away from its prompt.
  refusal taken  A person controls the pilot pane.
  refusal exited  The provider in the pilot pane has exited.
  refusal open-elsewhere  Another client holds the session.
  refusal null  The accepts field names the available driver."#;

/// What a session is doing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum State {
    /// The CLI exited and its pilot pane remains.
    Exited,
    /// A person has the keyboard in a pilot pane.
    Taken,
    /// The holder is waiting for input.
    Waiting,
    /// A holder or recent turn records indicate ongoing work.
    Working,
    /// A live process holds the session and appears idle.
    Idle,
    /// The file reports an open turn that appears abandoned.
    CutOff,
    /// No turn is open and no process holds the session.
    AtRest,
}

impl std::str::FromStr for State {
    type Err = String;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        Self::ALL
            .into_iter()
            .find(|state| state.name() == value)
            .ok_or_else(|| {
                let valid = Self::ALL.map(Self::name).join(", ");
                format!("unknown session state {value:?} (valid states: {valid})")
            })
    }
}

impl State {
    /// States accepted by the list filter.
    pub const ALL: [Self; 7] = [
        Self::Exited,
        Self::Taken,
        Self::Waiting,
        Self::Working,
        Self::Idle,
        Self::CutOff,
        Self::AtRest,
    ];

    /// Return the state label used in session documents.
    pub fn name(self) -> &'static str {
        match self {
            State::Exited => "exited",
            State::Taken => "taken",
            State::Waiting => "waiting",
            State::Working => "working",
            State::Idle => "idle",
            State::CutOff => "cut-off",
            State::AtRest => "at-rest",
        }
    }
}

/// Where a session came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum Origin {
    /// A pilot state directory names it.
    Pilot,
    /// Claude Code, titled `ask-child:DIR`.
    Ask,
    /// Claude Code, started by `due run --access` and titled `due-child:DIR`.
    Due,
    /// Claude Code, started by `claude -p` or the SDK, with no Due or `ask`
    /// title.
    Headless,
    /// Codex, started by `codex exec`. A Due or `ask` Codex child looks the
    /// same.
    Exec,
    /// A Claude Code or Codex window.
    Yours,
}

impl Origin {
    /// Return the source label used in session documents.
    pub fn name(self) -> &'static str {
        match self {
            Origin::Pilot => "pilot",
            Origin::Ask => "ask",
            Origin::Due => "due",
            Origin::Headless => "headless",
            Origin::Exec => "exec",
            Origin::Yours => "yours",
        }
    }
}

/// A way to run a turn.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum Driver {
    /// One process for the turn. No process has the session.
    Headless,
    /// The prompt is typed into a TUI under `pilot`.
    Tui,
}

impl Driver {
    /// Return the driver label used in session documents.
    pub fn name(self) -> &'static str {
        match self {
            Driver::Headless => "headless",
            Driver::Tui => "tui",
        }
    }
}

/// Why a session cannot take a prompt now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum Refusal {
    /// A turn is already open in it.
    TurnOpen,
    /// Its TUI shows a dialog.
    NotAtPrompt,
    /// A person has the keyboard in its TUI.
    Taken,
    /// The CLI under `pilot` has ended.
    Exited,
    /// A process that is not ours has it.
    OpenElsewhere,
}

impl Refusal {
    /// Return the refusal reason used in session documents.
    pub fn name(self) -> &'static str {
        match self {
            Refusal::TurnOpen => "turn-open",
            Refusal::NotAtPrompt => "not-at-prompt",
            Refusal::Taken => "taken",
            Refusal::Exited => "exited",
            Refusal::OpenElsewhere => "open-elsewhere",
        }
    }
}

/// One session in the list.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct Status {
    /// Native CLI, if known.
    pub provider: Option<Provider>,
    /// `None` for a new Codex session under `pilot`, before its first
    /// prompt.
    pub id: Option<String>,
    /// Session record, when the session has one.
    pub file: Option<SessionFile>,
    /// Working directory inferred from available records.
    pub cwd: Option<String>,
    /// Open or closed state of the last recorded turn.
    pub turn: Option<Turn>,
    /// Short first line of the last observed prompt.
    pub last_prompt: Option<String>,
    /// When the file was last written.
    pub written: Option<SystemTime>,
    /// Since the file was last written.
    pub age: Option<Duration>,
    /// The pilot state directory that names the session, live or not.
    pub pilot: Option<Pilot>,
    /// The process that has the session, by the CLI's own record.
    pub live: Option<Live>,
    /// Current state inferred from the file and its holders.
    pub state: State,
    /// How the session appears to have started.
    pub origin: Origin,
    /// The driver a prompt would go through now, or why it cannot go.
    pub accepts: Result<Driver, Refusal>,
}

impl Status {
    /// Who has the session: `pilot`, or the kind the CLI's record gives.
    pub fn holder_kind(&self) -> Option<&str> {
        if self.pilot.as_ref().is_some_and(|pilot| pilot.live) {
            Some("pilot")
        } else {
            self.live.as_ref().map(|live| live.kind.as_str())
        }
    }
}

/// A turn that has only just begun may not have its holder's record yet. For
/// this long after its last write an open turn with no holder is working.
pub(crate) const QUIET_AFTER: Duration = Duration::from_secs(30);

fn state(
    pilot: Option<&Pilot>,
    live: Option<&Live>,
    turn: Option<Turn>,
    age: Option<Duration>,
) -> State {
    let open = turn == Some(Turn::Open);
    if let Some(pilot) = pilot.filter(|pilot| pilot.live) {
        return if pilot.dead {
            State::Exited
        } else if pilot.taken {
            State::Taken
        } else if !pilot.at_prompt {
            State::Waiting
        } else if open {
            State::Working
        } else {
            State::Idle
        };
    }
    match live {
        // Claude Code says what the process is doing.
        Some(Live {
            status: Some(status),
            ..
        }) => match status.as_str() {
            "busy" => State::Working,
            "waiting" => State::Waiting,
            _ => State::Idle,
        },
        // Codex says only that a process has it.
        Some(_) if open => State::Working,
        Some(_) => State::Idle,
        // Whole seconds, as the age is shown.
        None if open && age.is_some_and(|age| age.as_secs() <= QUIET_AFTER.as_secs()) => {
            State::Working
        }
        None if open => State::CutOff,
        None => State::AtRest,
    }
}

fn accepts(pilot: Option<&Pilot>, live: Option<&Live>, state: State) -> Result<Driver, Refusal> {
    if pilot.is_some_and(|pilot| pilot.live) {
        return match state {
            State::Idle => Ok(Driver::Tui),
            State::Working => Err(Refusal::TurnOpen),
            State::Waiting => Err(Refusal::NotAtPrompt),
            State::Taken => Err(Refusal::Taken),
            _ => Err(Refusal::Exited),
        };
    }
    match live {
        Some(live) if live.kind == "headless" => Err(Refusal::TurnOpen),
        Some(_) => Err(Refusal::OpenElsewhere),
        // No process is known, but a turn was written to seconds ago.
        None if state == State::Working => Err(Refusal::TurnOpen),
        None => Ok(Driver::Headless),
    }
}

/// What the start and the end of a file say about where a session came
/// from.
#[derive(Debug, Default)]
struct Marks {
    /// Codex: the directory in the first record.
    cwd: Option<String>,
    /// Codex: `codex_exec`, `codex-tui`, `Codex Desktop`.
    originator: Option<String>,
    /// Codex: another session started this one.
    subagent: bool,
    /// Claude Code: the origin a child's title names (`ask-child:` or
    /// `due-child:`).
    titled: Option<Origin>,
}

/// The value of `"key":"..."` where it first appears, as it is written.
fn field(text: &str, key: &str) -> Option<String> {
    let start = text.find(&format!("\"{key}\":\""))? + key.len() + 4;
    let end = text[start..].find('"')?;
    Some(text[start..start + end].to_owned())
}

const ASK_TITLE: &str = "\"customTitle\":\"ask-child:";
/// The session name `due run --access` gives a Claude worker.
const DUE_TITLE: &str = "\"customTitle\":\"due-child:";

fn titled(text: &str) -> Option<Origin> {
    if text.contains(DUE_TITLE) {
        Some(Origin::Due)
    } else if text.contains(ASK_TITLE) {
        Some(Origin::Ask)
    } else {
        None
    }
}

fn marks(file: &SessionFile) -> io::Result<Marks> {
    let mut start = vec![0; 4096];
    let read = if file.compressed {
        read_some(zstd::Decoder::new(File::open(&file.path)?)?, &mut start)?
    } else {
        read_some(File::open(&file.path)?, &mut start)?
    };
    let start = String::from_utf8_lossy(&start[..read]).into_owned();
    Ok(match file.provider {
        Provider::Codex => Marks {
            cwd: field(&start, "cwd"),
            originator: field(&start, "originator"),
            subagent: start.contains("\"source\":{\"subagent\""),
            titled: None,
        },
        Provider::Claude => {
            let mut origin = titled(&start);
            if origin.is_none() {
                // Claude Code writes the title again as the file grows.
                let mut source = File::open(&file.path)?;
                let size = source.metadata()?.len();
                source.seek(SeekFrom::Start(size.saturating_sub(PIECE)))?;
                let mut end = Vec::new();
                source.read_to_end(&mut end)?;
                origin = titled(&String::from_utf8_lossy(&end));
            }
            Marks {
                titled: origin,
                ..Marks::default()
            }
        }
    })
}

/// Fills the buffer as far as the source goes.
fn read_some(mut source: impl Read, buffer: &mut [u8]) -> io::Result<usize> {
    let mut filled = 0;
    while filled < buffer.len() {
        match source.read(&mut buffer[filled..])? {
            0 => break,
            n => filled += n,
        }
    }
    Ok(filled)
}

/// What a file says about its session, before anyone is asked who has it.
struct Read1 {
    file: SessionFile,
    turn: Option<Turn>,
    last_prompt: Option<String>,
    cwd: Option<String>,
    entrypoint: Option<String>,
    marks: Marks,
    written: Option<SystemTime>,
}

fn read_file(file: SessionFile, prompt_chars: Option<NonZeroU8>) -> io::Result<Read1> {
    let end = match prompt_chars {
        Some(chars) => crate::turn::end_with_prompt_chars(&file, chars)?,
        None => end_of(&file)?,
    };
    let marks = marks(&file)?;
    Ok(Read1 {
        // A file that went away while it was read is not there.
        written: Some(file.written().ok_or(io::ErrorKind::NotFound)?),
        cwd: match file.provider {
            Provider::Codex => marks.cwd.clone(),
            Provider::Claude => end.cwd,
        },
        turn: end.turn,
        last_prompt: end.last_prompt,
        entrypoint: end.entrypoint,
        marks,
        file,
    })
}

/// Who has each session, asked once for a whole list.
pub struct Holders {
    pilots: Vec<Pilot>,
    live: HashMap<String, Live>,
}

impl Holders {
    /// Reads Claude Code's records, Codex's locks and pilot's state
    /// directories.
    pub fn read(roots: &Roots, host: &dyn Host) -> io::Result<Self> {
        let mut live = claude_live(roots, host);
        live.extend(codex_live(roots, host)?);
        Ok(Holders {
            pilots: pilots(roots, host),
            live,
        })
    }

    fn pilot_of(&self, path: &Path) -> Option<&Pilot> {
        self.pilots
            .iter()
            // Two state directories can name one file. The last one is its.
            .rfind(|pilot| pilot.file.as_deref() == Some(path))
    }
}

struct CheckedHost<'a> {
    host: &'a dyn Host,
    error: RefCell<Option<io::Error>>,
}

impl<'a> CheckedHost<'a> {
    fn new(host: &'a dyn Host) -> Self {
        Self {
            host,
            error: RefCell::new(None),
        }
    }

    fn finish<T>(self, result: io::Result<T>) -> io::Result<T> {
        match self.error.into_inner() {
            Some(error) => Err(error),
            None => result,
        }
    }
}

impl Host for CheckedHost<'_> {
    fn run(&self, program: &str, args: &[&str], utc: bool) -> (bool, String) {
        match self.try_run(program, args, utc) {
            Ok(result) => result,
            Err(error) => {
                self.error.borrow_mut().get_or_insert(error);
                (false, String::new())
            }
        }
    }

    fn try_run(&self, program: &str, args: &[&str], utc: bool) -> io::Result<(bool, String)> {
        self.host
            .try_run(program, args, utc)
            .map_err(|error| io::Error::new(error.kind(), format!("run {program}: {error}")))
    }

    fn missing(&self, program: &str) -> bool {
        self.host.missing(program)
    }

    fn pid_exists(&self, pid: u32) -> io::Result<bool> {
        self.host.pid_exists(pid)
    }
}

fn finish(
    read: Option<Read1>,
    pilot: Option<&Pilot>,
    holders: &Holders,
    now: SystemTime,
) -> Status {
    let (file, turn, last_prompt, cwd, entrypoint, marks, written) = match read {
        Some(read) => (
            Some(read.file),
            read.turn,
            read.last_prompt,
            read.cwd,
            read.entrypoint,
            read.marks,
            read.written,
        ),
        None => (None, None, None, None, None, Marks::default(), None),
    };
    let provider = file
        .as_ref()
        .map(|file| file.provider)
        .or(pilot.and_then(|pilot| pilot.provider));
    let id = file
        .as_ref()
        .map(|file| file.id.clone())
        .or(pilot.and_then(|pilot| pilot.id.clone()));
    let live = id.as_ref().and_then(|id| holders.live.get(id)).cloned();
    let age = written.map(|written| now.duration_since(written).unwrap_or_default());
    let state = state(pilot, live.as_ref(), turn, age);
    let origin = if pilot.is_some() {
        Origin::Pilot
    } else if provider == Some(Provider::Claude) {
        if let Some(origin) = marks.titled {
            origin
        } else if matches!(entrypoint.as_deref(), Some("sdk-cli" | "sdk-ts")) {
            Origin::Headless
        } else {
            Origin::Yours
        }
    } else if marks.originator.as_deref() == Some("codex_exec") {
        Origin::Exec
    } else {
        Origin::Yours
    };
    Status {
        provider,
        id,
        // A running pilot knows the directory it was started in.
        cwd: pilot
            .filter(|pilot| pilot.live)
            .and_then(|pilot| pilot.cwd.clone())
            .or(cwd),
        turn,
        last_prompt,
        written,
        age,
        accepts: accepts(pilot, live.as_ref(), state),
        pilot: pilot.cloned(),
        live,
        state,
        origin,
        file,
    }
}

/// The working directory recorded by the provider, without probing for holders.
pub fn session_cwd(file: &SessionFile) -> io::Result<Option<String>> {
    match file.provider {
        Provider::Codex => Ok(marks(file)?.cwd),
        Provider::Claude => Ok(end_of(file)?.cwd),
    }
}

/// The status of one session file.
pub fn status_of(file: &SessionFile, holders: &Holders, now: SystemTime) -> io::Result<Status> {
    let read = read_file(file.clone(), None)?;
    Ok(finish(
        Some(read),
        holders.pilot_of(&file.path),
        holders,
        now,
    ))
}

/// Reads one session's status, probing only holders that could have its file.
///
/// Returns an error if a relevant probe cannot run or a Claude process cannot
/// be confirmed.
pub fn status_of_checked(
    file: &SessionFile,
    roots: &Roots,
    host: &dyn Host,
    now: SystemTime,
) -> io::Result<Status> {
    let checked = CheckedHost::new(host);
    let holders = (|| {
        let live = match file.provider {
            Provider::Claude => claude_records(roots, &checked, Some(&file.id))?,
            Provider::Codex => codex_lock(roots, &checked, &file.id)?,
        };
        Ok(Holders {
            live,
            pilots: pilots_for(roots, &checked, file)?,
        })
    })();
    status_of(file, &checked.finish(holders)?, now)
}

/// A session file that could not be read.
#[derive(Debug)]
#[non_exhaustive]
pub struct Unread {
    /// Session record that could not be read.
    pub file: SessionFile,
    /// Underlying read failure.
    pub error: io::Error,
}

impl std::fmt::Display for Unread {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.file.path.display(), self.error)
    }
}

impl std::error::Error for Unread {}

/// A file that went away between the listing and the read is `None`: Codex
/// compresses and moves its files. Any other error stops the list.
fn read_listed(file: SessionFile, prompt_chars: NonZeroU8) -> Result<Option<Read1>, Unread> {
    match read_file(file.clone(), Some(prompt_chars)) {
        Ok(read) => Ok(Some(read)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(Unread { file, error }),
    }
}

/// Which sessions to list.
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub struct Query {
    /// Maximum matching non-pilot sessions, newest first. Matching pilots are additional.
    pub count: usize,
    /// Only sessions written this lately. `None` for any time.
    pub within: Option<Duration>,
    /// Only sessions in this directory.
    pub here: Option<PathBuf>,
    /// Also files with nothing in them yet and sessions another session
    /// started: every session file there is.
    pub every_file: bool,
    /// Include sessions in any of these states. An empty filter includes all states.
    pub states: Vec<State>,
    /// Omit the session with this exact native ID.
    pub exclude: Option<String>,
    /// UTF-16 units of redacted prompt text to show, before the truncation marker.
    pub prompt_chars: NonZeroU8,
}

impl Query {
    /// Default length of a list prompt preview in UTF-16 units.
    pub const DEFAULT_PROMPT_CHARS: NonZeroU8 = NonZeroU8::new(160).unwrap();

    /// List up to `count` matching recent sessions in addition to matching pilot sessions.
    pub fn new(count: usize) -> Self {
        Self {
            count,
            within: None,
            here: None,
            every_file: false,
            states: Vec::new(),
            exclude: None,
            prompt_chars: Self::DEFAULT_PROMPT_CHARS,
        }
    }
}

/// The list: every session a pilot holds, in any directory, then the
/// sessions written lately, newest first.
///
/// A file with no turn and no prompt has nothing in it yet and is left out,
/// and so is a session another Codex session started. A file that went away
/// between the listing and the read is left out too: Codex compresses and
/// moves its files. Any other error fails the list.
pub fn sessions(
    roots: &Roots,
    holders: &Holders,
    query: &Query,
    now: SystemTime,
) -> Result<Vec<Status>, Unread> {
    let matches = |status: &Status| {
        query
            .here
            .as_ref()
            .is_none_or(|dir| status.cwd.as_deref().map(Path::new) == Some(dir.as_path()))
            && (query.states.is_empty() || query.states.contains(&status.state))
            && query
                .exclude
                .as_ref()
                .is_none_or(|id| status.id.as_ref() != Some(id))
    };
    let mut list = Vec::new();
    let mut held: Vec<PathBuf> = Vec::new();
    for pilot in holders.pilots.iter().filter(|pilot| pilot.live) {
        let read = match pilot.file.as_ref().and_then(SessionFile::from_path) {
            Some(file) => read_listed(file, query.prompt_chars)?,
            None => None,
        };
        if let Some(read) = &read {
            held.push(read.file.path.clone());
        }
        let status = finish(read, Some(pilot), holders, now);
        if matches(&status) {
            list.push(status);
        }
    }

    let mut files: Vec<(SessionFile, SystemTime)> = all(roots)
        .into_iter()
        .filter(|file| query.exclude.as_ref() != Some(&file.id) && !held.contains(&file.path))
        .filter_map(|file| file.written().map(|written| (file, written)))
        .filter(|(_, written)| {
            query
                .within
                .is_none_or(|within| now.duration_since(*written).unwrap_or_default() <= within)
        })
        .collect();
    files.sort_by_key(|(_, written)| std::cmp::Reverse(*written));
    let mut taken = 0;
    for (file, _) in files {
        if taken == query.count {
            break;
        }
        let Some(read) = read_listed(file, query.prompt_chars)? else {
            continue;
        };
        let nothing = read.turn.is_none() && read.last_prompt.is_none();
        if !query.every_file && (read.marks.subagent || nothing) {
            continue;
        }
        let pilot = holders.pilot_of(&read.file.path);
        let status = finish(Some(read), pilot, holders, now);
        if matches(&status) {
            list.push(status);
            taken += 1;
        }
    }
    Ok(list)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::holder::tests::{Fake, roots};
    use crate::testdir::TestDir;

    fn pilot(live: bool) -> Pilot {
        Pilot {
            cwd: Some("/work".to_owned()),
            provider: Some(Provider::Claude),
            id: None,
            file: None,
            live,
            dead: false,
            taken: false,
            watching: 0,
            at_prompt: true,
        }
    }

    fn live(kind: &str, status: Option<&str>) -> Live {
        Live {
            pid: 7,
            kind: kind.to_owned(),
            status: status.map(str::to_owned),
            waiting_for: None,
        }
    }

    const OPEN: Option<Turn> = Some(Turn::Open);
    const CLOSED: Option<Turn> = Some(Turn::Closed);
    const NOW: Option<Duration> = Some(Duration::from_secs(5));
    const OLD: Option<Duration> = Some(Duration::from_secs(600));

    #[test]
    fn a_session_under_pilot_reads_its_state_from_the_tui() {
        let at = |change: fn(&mut Pilot), turn| {
            let mut p = pilot(true);
            change(&mut p);
            let s = state(Some(&p), None, turn, OLD);
            (s, accepts(Some(&p), None, s))
        };
        assert_eq!(at(|_| {}, CLOSED), (State::Idle, Ok(Driver::Tui)));
        assert_eq!(at(|_| {}, OPEN), (State::Working, Err(Refusal::TurnOpen)));
        assert_eq!(
            at(|p| p.at_prompt = false, OPEN),
            (State::Waiting, Err(Refusal::NotAtPrompt))
        );
        assert_eq!(
            at(|p| p.taken = true, CLOSED),
            (State::Taken, Err(Refusal::Taken))
        );
        assert_eq!(
            at(|p| p.dead = true, CLOSED),
            (State::Exited, Err(Refusal::Exited))
        );
    }

    #[test]
    fn a_stopped_pilot_holds_nothing() {
        let p = pilot(false);
        let s = state(Some(&p), None, CLOSED, OLD);
        assert_eq!(
            (s, accepts(Some(&p), None, s)),
            (State::AtRest, Ok(Driver::Headless))
        );
    }

    #[test]
    fn claude_says_what_its_process_is_doing() {
        for (status, want) in [
            ("busy", State::Working),
            ("waiting", State::Waiting),
            ("idle", State::Idle),
        ] {
            // The record decides, whatever the file says.
            let desktop = live("desktop", Some(status));
            let s = state(None, Some(&desktop), CLOSED, OLD);
            assert_eq!(s, want);
            assert_eq!(
                accepts(None, Some(&desktop), s),
                Err(Refusal::OpenElsewhere)
            );
        }
        let headless = live("headless", Some("busy"));
        assert_eq!(
            accepts(None, Some(&headless), State::Working),
            Err(Refusal::TurnOpen)
        );
    }

    #[test]
    fn codex_says_only_that_a_process_has_it() {
        let tui = live("tui", None);
        assert_eq!(state(None, Some(&tui), OPEN, OLD), State::Working);
        assert_eq!(state(None, Some(&tui), CLOSED, OLD), State::Idle);
        let server = live("server", None);
        assert_eq!(
            accepts(None, Some(&server), State::Idle),
            Err(Refusal::OpenElsewhere)
        );
    }

    #[test]
    fn with_no_holder_the_file_and_its_age_decide() {
        let at = |turn, age| {
            let s = state(None, None, turn, age);
            (s, accepts(None, None, s))
        };
        assert_eq!(at(CLOSED, OLD), (State::AtRest, Ok(Driver::Headless)));
        assert_eq!(at(None, OLD), (State::AtRest, Ok(Driver::Headless)));
        // A turn that only just began may not have its record yet.
        assert_eq!(at(OPEN, NOW), (State::Working, Err(Refusal::TurnOpen)));
        assert_eq!(
            at(OPEN, Some(QUIET_AFTER)),
            (State::Working, Err(Refusal::TurnOpen))
        );
        // A turn cut off can take a prompt.
        assert_eq!(at(OPEN, OLD), (State::CutOff, Ok(Driver::Headless)));
    }

    #[test]
    fn a_field_is_read_as_it_is_written() {
        let start = r#"{"type":"session_meta","payload":{"id":"x","cwd":"/work/app","originator":"codex_exec"}}"#;
        assert_eq!(field(start, "cwd").as_deref(), Some("/work/app"));
        assert_eq!(field(start, "originator").as_deref(), Some("codex_exec"));
        assert_eq!(field(start, "missing"), None);
    }

    const CLAUDE_ID: &str = "f9a6880b-48aa-4aa3-a81b-f6e7f07c8fb1";
    const CODEX_ID: &str = "01a22497-bb5c-75e3-848e-ac796bcf919b";
    const SUB_ID: &str = "01a22498-08ef-7fe2-90db-a865a9d19863";

    /// A Claude Code session `ask` started, a Codex session a window
    /// started, a Codex subagent, and a file with nothing in it yet.
    fn machine() -> TestDir {
        let dir = TestDir::new();
        dir.write(
            &format!(".claude/projects/-work-app/{CLAUDE_ID}.jsonl"),
            br#"{"type":"custom-title","customTitle":"ask-child:app"}
{"type":"user","cwd":"/work/app","entrypoint":"sdk-cli","message":{"role":"user","content":"Review the diff."}}
{"type":"assistant","cwd":"/work/app","entrypoint":"sdk-cli","message":{"stop_reason":"end_turn","content":[{"type":"text","text":"No findings."}]}}
"#,
        );
        dir.write(
            &format!(".codex/sessions/2026/11/28/rollout-2026-11-28T15-57-33-{CODEX_ID}.jsonl"),
            br#"{"type":"session_meta","payload":{"id":"x","cwd":"/work/lib","originator":"codex-tui","source":"vscode"}}
{"type":"event_msg","payload":{"type":"task_started"}}
{"type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"Look at the PR."}]}}
"#,
        );
        dir.write(
            &format!(".codex/sessions/2026/11/28/rollout-2026-11-28T15-57-53-{SUB_ID}.jsonl"),
            br#"{"type":"session_meta","payload":{"id":"y","cwd":"/work/lib","originator":"codex-tui","source":{"subagent":{"thread_spawn":{}}}}}
{"type":"event_msg","payload":{"type":"task_started"}}
"#,
        );
        dir.write(
            ".claude/projects/-work-app/0b1e2f3a-48aa-4aa3-a81b-f6e7f07c8fb1.jsonl",
            b"{\"type\":\"session-owner\"}\n",
        );
        dir
    }

    #[test]
    fn a_claude_worker_started_by_due_run_has_the_due_origin() {
        let dir = TestDir::new();
        dir.write(
            &format!(".claude/projects/-work-app/{CLAUDE_ID}.jsonl"),
            br#"{"type":"custom-title","customTitle":"due-child:app"}
{"type":"user","cwd":"/work/app","entrypoint":"sdk-cli","message":{"role":"user","content":"Review the diff."}}
{"type":"assistant","cwd":"/work/app","entrypoint":"sdk-cli","message":{"stop_reason":"end_turn","content":[{"type":"text","text":"No findings."}]}}
"#,
        );
        let list = sessions(
            &roots(&dir),
            &Holders::read(&roots(&dir), &Fake::default()).expect("holders"),
            &query(),
            SystemTime::UNIX_EPOCH,
        )
        .expect("a list");
        let claude = by_id(&list, CLAUDE_ID);
        assert_eq!(claude.origin, Origin::Due);
        assert_eq!(claude.origin.name(), "due");
    }

    fn query() -> Query {
        Query {
            within: Some(Duration::from_secs(86400)),
            ..Query::new(20)
        }
    }

    fn by_id<'a>(list: &'a [Status], id: &str) -> &'a Status {
        list.iter()
            .find(|status| status.id.as_deref() == Some(id))
            .expect("the session is listed")
    }

    #[test]
    fn the_list_has_each_session_with_what_its_file_says() {
        let dir = machine();
        let list = sessions(
            &roots(&dir),
            &Holders::read(&roots(&dir), &Fake::default()).expect("holders"),
            &query(),
            SystemTime::UNIX_EPOCH,
        )
        .expect("a list");
        // The subagent and the empty file are left out.
        assert_eq!(list.len(), 2);

        let claude = by_id(&list, CLAUDE_ID);
        assert_eq!(claude.provider, Some(Provider::Claude));
        assert_eq!(claude.cwd.as_deref(), Some("/work/app"));
        assert_eq!(claude.turn, CLOSED);
        assert_eq!(claude.last_prompt.as_deref(), Some("Review the diff."));
        assert_eq!(claude.origin, Origin::Ask);
        assert_eq!(claude.state, State::AtRest);
        assert_eq!(claude.accepts, Ok(Driver::Headless));
        assert_eq!(claude.holder_kind(), None);

        let codex = by_id(&list, CODEX_ID);
        assert_eq!(codex.cwd.as_deref(), Some("/work/lib"));
        assert_eq!(codex.origin.name(), "yours");
        assert_eq!(codex.last_prompt.as_deref(), Some("Look at the PR."));
        assert_eq!(codex.origin, Origin::Yours);
        // Written a moment ago, open, and nobody has it yet.
        assert_eq!(codex.state, State::Working);
        assert_eq!(codex.accepts, Err(Refusal::TurnOpen));
    }

    #[test]
    fn the_list_is_cut_by_age_count_and_directory() {
        let dir = machine();
        let roots = roots(&dir);
        let list = |query: &Query, now| {
            sessions(
                &roots,
                &Holders::read(&roots, &Fake::default()).expect("holders"),
                query,
                now,
            )
            .expect("a list")
        };
        let later = SystemTime::now() + Duration::from_secs(2 * 86400);
        assert_eq!(list(&query(), later).len(), 0);
        assert_eq!(
            list(
                &Query {
                    within: None,
                    ..query()
                },
                later
            )
            .len(),
            2
        );
        // An open turn written two days ago is cut off.
        let old = list(
            &Query {
                within: None,
                ..query()
            },
            later,
        );
        assert_eq!(by_id(&old, CODEX_ID).state, State::CutOff);
        assert_eq!(
            list(
                &Query {
                    count: 1,
                    ..query()
                },
                SystemTime::now()
            )
            .len(),
            1
        );
        let every = Query {
            every_file: true,
            ..query()
        };
        assert_eq!(list(&every, SystemTime::now()).len(), 4);
        let here = Query {
            here: Some(PathBuf::from("/work/lib")),
            ..query()
        };
        let only = list(&here, SystemTime::now());
        assert_eq!(only.len(), 1);
        assert_eq!(only[0].id.as_deref(), Some(CODEX_ID));
    }

    #[test]
    fn a_holder_changes_the_state_and_the_answer() {
        let dir = machine();
        let roots = roots(&dir);
        dir.write(&format!(".codex/thread-writer-locks/{CODEX_ID}.lock"), b"");
        dir.write(
            ".claude/sessions/4242.json",
            format!(r#"{{"pid":4242,"sessionId":"{CLAUDE_ID}","procStart":"Sat Nov 28 23:56:12 2026","status":"idle","entrypoint":"claude-desktop"}}"#).as_bytes(),
        );
        let locks = roots.codex_locks.to_string_lossy().into_owned();
        let host = Fake::default()
            .says("TZ=UTC ps -o lstart= -p 4242", "Sat Nov 28 23:56:12 2026")
            .says(
                &format!("lsof -F pn +D {locks}"),
                &format!("p99\nn{locks}/{CODEX_ID}.lock\n"),
            )
            .says("ps -o command= -p 99", "codex exec resume x -");
        let list = sessions(
            &roots,
            &Holders::read(&roots, &host).expect("holders"),
            &query(),
            SystemTime::now(),
        )
        .expect("a list");

        let claude = by_id(&list, CLAUDE_ID);
        assert_eq!(claude.state, State::Idle);
        assert_eq!(claude.holder_kind(), Some("desktop"));
        assert_eq!(claude.accepts, Err(Refusal::OpenElsewhere));

        let codex = by_id(&list, CODEX_ID);
        assert_eq!(codex.state, State::Working);
        assert_eq!(codex.holder_kind(), Some("headless"));
        assert_eq!(codex.live.as_ref().map(|live| live.pid), Some(99));
        assert_eq!(codex.accepts, Err(Refusal::TurnOpen));
    }

    #[test]
    fn a_session_under_pilot_comes_first_whatever_its_age() {
        let dir = machine();
        let roots = roots(&dir);
        let file = roots
            .claude_projects
            .join(format!("-work-app/{CLAUDE_ID}.jsonl"));
        for (name, text) in [
            ("cwd", "/work/app"),
            ("provider", "claude"),
            ("session-id", CLAUDE_ID),
            ("pane", "%0"),
        ] {
            dir.write(&format!("pilot/7a07afe2/{name}"), text.as_bytes());
        }
        let host = Fake::default()
            .says("tmux -L pilot-7a07afe2 has-session -t pilot", "")
            .says(
                "tmux -L pilot-7a07afe2 display-message -p -t %0 #{pane_dead}",
                "0",
            )
            .says(
                "tmux -L pilot-7a07afe2 list-clients -t pilot -F #{client_readonly}",
                "",
            )
            .says("tmux -L pilot-7a07afe2 capture-pane -p -t %0", "❯ \n");
        let later = SystemTime::now() + Duration::from_secs(2 * 86400);
        let holders = Holders::read(&roots, &host).expect("holders");
        let idle = Query {
            states: vec![State::Idle],
            ..query()
        };
        let list = sessions(&roots, &holders, &idle, later).expect("a list");
        assert_eq!(list.len(), 1);
        let held = &list[0];
        assert_eq!(held.file.as_ref().map(|file| file.path.clone()), Some(file));
        assert_eq!(held.origin, Origin::Pilot);
        assert_eq!(held.state, State::Idle);
        assert_eq!(held.accepts, Ok(Driver::Tui));
        assert_eq!(held.holder_kind(), Some("pilot"));

        for filter in [
            Query {
                exclude: Some(CLAUDE_ID.to_owned()),
                ..query()
            },
            Query {
                states: vec![State::Working],
                ..query()
            },
        ] {
            assert!(
                sessions(&roots, &holders, &filter, later)
                    .unwrap()
                    .is_empty()
            );
        }

        // Stopped, the pilot still marks where the session came from.
        let list = sessions(
            &roots,
            &Holders::read(&roots, &Fake::default()).expect("holders"),
            &query(),
            SystemTime::now(),
        )
        .expect("a list");
        let was = by_id(&list, CLAUDE_ID);
        assert_eq!(was.origin, Origin::Pilot);
        assert_eq!(was.state, State::AtRest);
        assert_eq!(was.accepts, Ok(Driver::Headless));
        // Its directory is the file's again, not the one the pilot noted.
        dir.write("pilot/7a07afe2/cwd", b"/somewhere/else");
        let list = sessions(
            &roots,
            &Holders::read(&roots, &Fake::default()).expect("holders"),
            &query(),
            SystemTime::now(),
        )
        .expect("a list");
        assert_eq!(by_id(&list, CLAUDE_ID).cwd.as_deref(), Some("/work/app"));
    }

    #[test]
    fn holders_are_not_read_without_lsof() {
        let dir = machine();
        let roots = roots(&dir);
        dir.write(&format!(".codex/thread-writer-locks/{CODEX_ID}.lock"), b"");
        let host = Fake::default().without("lsof");
        let file = crate::find(&roots, CODEX_ID).unwrap();
        assert!(Holders::read(&roots, &host).is_err());
        assert_eq!(
            status_of_checked(&file, &roots, &host, SystemTime::UNIX_EPOCH)
                .unwrap_err()
                .kind(),
            io::ErrorKind::NotFound,
        );
    }

    #[test]
    fn checked_status_matches_a_full_survey() {
        let dir = machine();
        let roots = roots(&dir);
        let claude = crate::find(&roots, CLAUDE_ID).unwrap();
        let codex = crate::find(&roots, CODEX_ID).unwrap();
        let now = SystemTime::UNIX_EPOCH;
        let compare = |host: &Fake, file: &SessionFile| {
            let holders = Holders::read(&roots, host).unwrap();
            let status = status_of_checked(file, &roots, host, now).unwrap();
            assert_eq!(status, status_of(file, &holders, now).unwrap());
            status
        };
        let empty_host = Fake::default();
        assert_eq!(compare(&empty_host, &claude).state, State::AtRest);
        assert_eq!(compare(&empty_host, &codex).state, State::Working);

        std::fs::write(
            &claude.path,
            "{\"type\":\"user\",\"message\":{\"content\":\"Review this.\"}}\n",
        )
        .unwrap();
        std::fs::write(
            &codex.path,
            "{\"type\":\"event_msg\",\"payload\":{\"type\":\"task_complete\"}}\n",
        )
        .unwrap();
        assert_eq!(compare(&empty_host, &claude).state, State::Working);
        assert_eq!(compare(&empty_host, &codex).state, State::AtRest);

        dir.write(
            ".claude/sessions/4242.json",
            format!(r#"{{"pid":4242,"sessionId":"{CLAUDE_ID}","procStart":"Sat Nov 28 23:56:12 2026","status":"busy","entrypoint":"sdk-cli"}}"#).as_bytes(),
        );
        let lock = dir.write(&format!(".codex/thread-writer-locks/{CODEX_ID}.lock"), b"");
        let unheld_lock = Fake::default()
            .fails(&format!("lsof -F pn +D {}", roots.codex_locks.display()))
            .fails(&format!("lsof -F pn -- {}", lock.display()));
        let unheld = compare(&unheld_lock, &codex);
        assert!(unheld.live.is_none());
        assert_eq!(unheld.accepts, Ok(Driver::Headless));

        let reused_pid =
            Fake::default().says("TZ=UTC ps -o lstart= -p 4242", "Sat Nov 28 23:57:12 2026");
        assert!(compare(&reused_pid, &claude).live.is_none());

        let listing = format!("p99\nn{}\n", lock.display());
        let host = Fake::default()
            .says("TZ=UTC ps -o lstart= -p 4242", "Sat Nov 28 23:56:12 2026")
            .says(
                &format!("lsof -F pn +D {}", roots.codex_locks.display()),
                &listing,
            )
            .says(&format!("lsof -F pn -- {}", lock.display()), &listing)
            .says("ps -o command= -p 99", "codex");
        assert_eq!(compare(&host, &claude).holder_kind(), Some("headless"));
        assert_eq!(compare(&host, &codex).holder_kind(), Some("tui"));

        dir.write("pilot/claude/provider", b"claude");
        dir.write("pilot/claude/session-id", CLAUDE_ID.as_bytes());
        dir.write("pilot/codex/provider", b"codex");
        dir.write(
            "pilot/codex/session-file",
            codex.path.to_str().unwrap().as_bytes(),
        );
        let host = host
            .says("tmux -L pilot-claude has-session -t pilot", "")
            .says(
                "tmux -L pilot-claude list-clients -t pilot -F #{client_readonly}",
                "",
            )
            .says("tmux -L pilot-codex has-session -t pilot", "")
            .says(
                "tmux -L pilot-codex list-clients -t pilot -F #{client_readonly}",
                "",
            );
        assert_eq!(compare(&host, &claude).holder_kind(), Some("pilot"));
        assert_eq!(compare(&host, &codex).holder_kind(), Some("pilot"));
    }

    struct NoProbes;
    impl Host for NoProbes {
        fn run(&self, program: &str, args: &[&str], _: bool) -> (bool, String) {
            panic!("unexpected probe {program} {args:?}");
        }

        fn missing(&self, program: &str) -> bool {
            panic!("unexpected tool check for {program}");
        }

        fn pid_exists(&self, pid: u32) -> io::Result<bool> {
            panic!("unexpected PID probe for {pid}");
        }
    }

    #[test]
    fn checked_status_treats_impossible_claude_pids_as_stale() {
        let dir = machine();
        let roots = roots(&dir);
        let file = crate::find(&roots, CLAUDE_ID).unwrap();
        for pid in [-1, 0, i64::from(i32::MAX) + 1, i64::from(u32::MAX) + 1] {
            dir.write(
                &format!(".claude/sessions/{pid}.json"),
                format!(r#"{{"pid":{pid},"sessionId":"{CLAUDE_ID}"}}"#).as_bytes(),
            );
        }
        let status = status_of_checked(&file, &roots, &NoProbes, SystemTime::UNIX_EPOCH).unwrap();
        assert!(status.live.is_none());
        assert_eq!(status.accepts, Ok(Driver::Headless));
    }

    #[test]
    fn checked_status_does_not_probe_unrelated_records_locks_or_pilots() {
        let dir = machine();
        let roots = roots(&dir);
        dir.write(
            ".claude/sessions/42.json",
            br#"{"sessionId":"another","pid":42}"#,
        );
        dir.write(&format!(".codex/thread-writer-locks/{SUB_ID}.lock"), b"");
        dir.write("pilot/unrelated/provider", b"claude");
        dir.write("pilot/unrelated/session-id", b"another");
        for id in [CLAUDE_ID, CODEX_ID] {
            let file = crate::find(&roots, id).unwrap();
            let status =
                status_of_checked(&file, &roots, &NoProbes, SystemTime::UNIX_EPOCH).unwrap();
            assert!(status.live.is_none());
            assert!(status.pilot.is_none());
        }
    }

    #[test]
    fn the_grace_for_a_new_turn_is_counted_in_whole_seconds() {
        let half = Some(Duration::from_millis(30_500));
        assert_eq!(state(None, None, OPEN, half), State::Working);
        assert_eq!(
            state(None, None, OPEN, Some(Duration::from_secs(31))),
            State::CutOff
        );
    }

    #[test]
    fn status_of_reads_one_session() {
        let dir = machine();
        let roots = roots(&dir);
        let file = crate::find(&roots, "01a22497").expect("found");
        let holders = Holders::read(&roots, &Fake::default()).expect("holders");
        let later = SystemTime::now() + Duration::from_secs(3600);
        let status = status_of(&file, &holders, later).expect("read");
        assert_eq!(status.state, State::CutOff);
        assert_eq!(status.accepts, Ok(Driver::Headless));
    }
}
