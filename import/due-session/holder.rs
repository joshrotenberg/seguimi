//! Who has a session now. Each CLI records it itself, and `pilot` keeps a
//! state directory for each TUI it runs.
//!
//! | | Claude Code | Codex |
//! |---|---|---|
//! | The record | `sessions/<pid>.json` under the configuration directory, naming the session | `thread-writer-locks/<id>.lock`, held open by the process |
//! | Which client | `entrypoint` in the record | The holder's command line, and its parent's |
//! | What it is doing | `status`: idle, busy, waiting, and for what | Not recorded |
//! | After a kill | The record stays behind for a while | The lock file can stay, with no holder |
//!
//! Neither record is documented. Reading them asks the machine: `ps` for a
//! process, `lsof` for who holds a lock, `tmux` for a pilot's TUI. Those
//! calls go through [`Host`], so the rules can be tested without them.

use std::cell::OnceCell;
use std::collections::HashMap;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::process::Command;

use serde_json::Value;

use crate::{Provider, Roots, SessionFile, all};

/// Runs a program and gives whether it succeeded and what it printed.
pub trait Host {
    /// `utc` sets `TZ=UTC` for the program.
    fn run(&self, program: &str, args: &[&str], utc: bool) -> (bool, String);

    /// Runs a probe, preserving errors starting or reading from the program.
    fn try_run(&self, program: &str, args: &[&str], utc: bool) -> io::Result<(bool, String)> {
        Ok(self.run(program, args, utc))
    }

    /// Whether the program cannot be started at all. A probe that cannot
    /// run has not said "nobody".
    fn missing(&self, _program: &str) -> bool {
        false
    }

    /// Whether the process still exists, including a process we cannot signal.
    fn pid_exists(&self, _pid: u32) -> io::Result<bool> {
        Err(io::ErrorKind::Unsupported.into())
    }
}

/// This machine.
#[derive(Debug, Clone, Copy, Default)]
pub struct Machine;

impl Host for Machine {
    fn run(&self, program: &str, args: &[&str], utc: bool) -> (bool, String) {
        self.try_run(program, args, utc).unwrap_or_default()
    }

    fn try_run(&self, program: &str, args: &[&str], utc: bool) -> io::Result<(bool, String)> {
        let mut command = Command::new(program);
        command.args(args);
        if utc {
            command.env("TZ", "UTC");
        }
        let output = command.output()?;
        Ok((
            output.status.success(),
            String::from_utf8_lossy(&output.stdout).into_owned(),
        ))
    }

    fn missing(&self, program: &str) -> bool {
        Command::new(program)
            .arg("-v")
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .is_err()
    }

    #[cfg(unix)]
    fn pid_exists(&self, pid: u32) -> io::Result<bool> {
        let pid = libc::pid_t::try_from(pid)
            .ok()
            .filter(|&pid| pid > 0)
            .ok_or(io::ErrorKind::InvalidInput)?;
        // SAFETY: A positive PID selects one process. Signal 0 checks its existence.
        if unsafe { libc::kill(pid, 0) } == 0 {
            return Ok(true);
        }
        let error = io::Error::last_os_error();
        match error.raw_os_error() {
            Some(libc::ESRCH) => Ok(false),
            Some(libc::EPERM) => Ok(true),
            _ => Err(error),
        }
    }
}

/// A process that has a session, as the CLI's own record gives it.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct Live {
    /// Process ID of the holder.
    pub pid: u32,
    /// `tui`, `desktop`, `headless`, or `server` for a Codex app-server with
    /// no client known. Another value is an entrypoint this does not know.
    pub kind: String,
    /// Claude Code only: `idle`, `busy` or `waiting`.
    pub status: Option<String>,
    /// Claude Code only: what it waits for, such as `sandbox request`.
    pub waiting_for: Option<String>,
}

fn squeeze(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Session id to what Claude Code records about the process that has it.
///
/// A record whose process is gone, or whose pid now belongs to another
/// process, is left out: a killed process leaves its record behind. The
/// record gives the start time of its process in UTC, and `ps` is asked for
/// the same.
pub fn claude_live(roots: &Roots, host: &dyn Host) -> HashMap<String, Live> {
    claude_records(roots, host, None).unwrap_or_default()
}

pub(crate) fn claude_records(
    roots: &Roots,
    host: &dyn Host,
    session: Option<&str>,
) -> io::Result<HashMap<String, Live>> {
    let mut live = HashMap::new();
    let read = match fs::read_dir(&roots.claude_records) {
        Ok(read) => read,
        Err(error) if session.is_none() || error.kind() == io::ErrorKind::NotFound => {
            return Ok(live);
        }
        Err(error) => return Err(error),
    };
    for entry in read.flatten() {
        let path = entry.path();
        if path.extension().is_none_or(|extension| extension != "json") {
            continue;
        }
        let Some(record) = fs::read(&path)
            .ok()
            .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
        else {
            continue;
        };
        let text = |key: &str| record.get(key).and_then(Value::as_str).map(str::to_owned);
        let (Some(id), Some(pid)) = (
            text("sessionId"),
            record
                .get("pid")
                .and_then(Value::as_u64)
                .and_then(|pid| u32::try_from(pid).ok()),
        ) else {
            continue;
        };
        if session.is_some_and(|session| session != id || pid == 0 || i32::try_from(pid).is_err()) {
            continue;
        }
        let args = ["-o", "lstart=", "-p", &pid.to_string()];
        let (found, started) = if session.is_some() {
            host.try_run("ps", &args, true)?
        } else {
            host.run("ps", &args, true)
        };
        let started = squeeze(&started);
        if session.is_some() && started.is_empty() {
            let message = format!(
                "ps could not see the process (PID {pid}) named by the Claude session record for {id}"
            );
            match host.pid_exists(pid) {
                Ok(false) => continue,
                Ok(true) => return Err(io::Error::other(message)),
                Err(error) => {
                    return Err(io::Error::new(error.kind(), format!("{message}: {error}")));
                }
            }
        }
        let recorded = text("procStart").map(|start| squeeze(&start));
        if !found || started.is_empty() || recorded.as_deref() != Some(started.as_str()) {
            continue;
        }
        let kind = match text("entrypoint").as_deref() {
            Some("cli") => "tui".to_owned(),
            Some("claude-desktop") => "desktop".to_owned(),
            Some("sdk-cli" | "sdk-ts") => "headless".to_owned(),
            Some(other) => other.to_owned(),
            None => "?".to_owned(),
        };
        live.insert(
            id,
            Live {
                pid,
                kind,
                status: text("status"),
                waiting_for: text("waitingFor"),
            },
        );
    }
    Ok(live)
}

/// The session id in a lock's path: `.../<36 characters of an id>.lock`.
fn lock_id(path: &str) -> Option<&str> {
    let stem = path.strip_suffix(".lock")?;
    let (_, id) = stem.rsplit_once('/')?;
    (id.len() == 36
        && id
            .bytes()
            .all(|byte| byte == b'-' || byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte)))
    .then_some(id)
}

/// Whether a command line has `word` as a word of its own.
fn has_word(command: &str, word: &str) -> bool {
    command.split_whitespace().any(|part| part == word)
}

/// Whether a command line runs `codex`: the word itself or the end of a
/// path.
fn runs_codex(command: &str) -> bool {
    command
        .split_whitespace()
        .enumerate()
        .any(|(i, part)| (i == 0 && part == "codex") || part.ends_with("/codex"))
}

/// What kind of process holds a Codex lock, from its command line and its
/// parent's.
///
/// A TUI started with flags holds its own lock. A TUI started as plain
/// `codex` is a client of an app-server it starts, and the server holds the
/// locks. The desktop app has a server of its own, inside its application
/// bundle. A server whose TUI was quit lives on for a while with no client.
fn codex_kind(host: &dyn Host, pid: &str) -> String {
    let ps = |what: &str, pid: &str| {
        host.run("ps", &["-o", &format!("{what}="), "-p", pid], false)
            .1
            .trim()
            .to_owned()
    };
    let command = ps("command", pid);
    if !command.contains("app-server") {
        return if has_word(&command, "exec") {
            "headless"
        } else {
            "tui"
        }
        .to_owned();
    }
    if command.contains(".app/") {
        return "desktop".to_owned();
    }
    let parent = ps("ppid", pid);
    let client =
        !parent.is_empty() && ps("tty", &parent) != "??" && runs_codex(&ps("command", &parent));
    if client { "tui" } else { "server" }.to_owned()
}

/// Session id to the process that holds its Codex writer lock.
///
/// `lsof` is asked once for the whole directory. A lock file with no holder
/// says nothing: Codex leaves some behind. With locks to read and no `lsof`
/// to read them, it is an error: "not known" must not read as "nobody".
pub fn codex_live(roots: &Roots, host: &dyn Host) -> io::Result<HashMap<String, Live>> {
    if !roots.codex_locks.is_dir() {
        return Ok(HashMap::new());
    }
    let directory = roots.codex_locks.to_string_lossy();
    read_codex_locks(host, &["-F", "pn", "+D", &directory], None)
}

pub(crate) fn codex_lock(
    roots: &Roots,
    host: &dyn Host,
    id: &str,
) -> io::Result<HashMap<String, Live>> {
    let filename = format!("{id}.lock");
    if lock_id(&format!("/{filename}")) != Some(id) {
        return Ok(HashMap::new());
    }
    let path = roots.codex_locks.join(filename);
    if !path.try_exists()? {
        return Ok(HashMap::new());
    }
    read_codex_locks(host, &["-F", "pn", "--", &path.to_string_lossy()], Some(id))
}

fn read_codex_locks(
    host: &dyn Host,
    args: &[&str],
    session: Option<&str>,
) -> io::Result<HashMap<String, Live>> {
    if host.missing("lsof") {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            "lsof is not installed, so who holds a Codex session is not known",
        ));
    }
    let (_, listing) = host.run("lsof", args, false);
    let mut live = HashMap::new();
    let mut pid: Option<&str> = None;
    for line in listing.lines() {
        if let Some(process) = line.strip_prefix('p') {
            pid = Some(process);
        } else if let (Some(process), Some(id)) = (pid, lock_id(line)) {
            if session.is_some_and(|session| session != id) {
                continue;
            }
            let Ok(number) = process.parse::<u32>() else {
                continue;
            };
            live.insert(
                id.to_owned(),
                Live {
                    pid: number,
                    kind: codex_kind(host, process),
                    status: None,
                    waiting_for: None,
                },
            );
        }
    }
    Ok(live)
}

/// A TUI that `pilot` runs, from its state directory and its tmux server.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct Pilot {
    /// Working directory recorded by pilot, if available.
    pub cwd: Option<String>,
    /// Provider recorded by pilot, if recognized.
    pub provider: Option<Provider>,
    /// Native session ID, if recorded.
    pub id: Option<String>,
    /// The session's file, when the session has one yet.
    pub file: Option<PathBuf>,
    /// Its tmux server is running.
    pub live: bool,
    /// The CLI in it has ended and the pane remains.
    pub dead: bool,
    /// A person has the keyboard.
    pub taken: bool,
    /// How many people are watching, read-only.
    pub watching: usize,
    /// The TUI shows its composer and no dialog.
    pub at_prompt: bool,
}

const MARKS: [char; 2] = ['❯', '›'];

fn is_space(c: char) -> bool {
    c.is_whitespace() || c == '\u{a0}'
}

fn screen_lines(screen: &str) -> Vec<&str> {
    screen
        .lines()
        .filter(|line| !line.trim().is_empty())
        .collect()
}

fn composer<'a>(lines: &[&'a str]) -> Option<&'a str> {
    lines
        .iter()
        .rev()
        .find(|line| line.trim_start_matches(is_space).starts_with(MARKS))?
        .strip_prefix(MARKS)
        .map(|after| after.trim_start_matches(is_space))
}

fn dialog_footer(lines: &[&str]) -> bool {
    lines.iter().any(|line| {
        let line = line.to_lowercase();
        [
            "esc to cancel",
            "enter to confirm",
            "press enter to continue",
            "enter to select",
        ]
        .iter()
        .any(|phrase| line.contains(phrase))
    })
}

/// As in `pilot`: the lowest marked line is the composer, at the left edge,
/// with no numbered option after the mark and no dialog footer on screen.
pub fn at_prompt(screen: &str) -> bool {
    let lines = screen_lines(screen);
    let bottom = &lines[lines.len().saturating_sub(8)..];
    let Some(option) = composer(bottom) else {
        return false;
    };
    let digits = option.trim_start_matches(|c: char| c.is_ascii_digit());
    let numbered = digits.len() < option.len()
        && digits
            .strip_prefix('.')
            .is_some_and(|rest| rest.starts_with(is_space));
    !numbered && !dialog_footer(bottom)
}

/// The lowest visible composer line, including its mark, unless a dialog owns the keys.
pub fn composer_line(screen: &str) -> Option<&str> {
    let lines = screen_lines(screen);
    let bottom = &lines[lines.len().saturating_sub(8)..];
    if dialog_footer(bottom) {
        return None;
    }
    lines
        .iter()
        .rev()
        .copied()
        .find(|line| line.trim_start_matches(is_space).starts_with(MARKS))
        .filter(|line| line.starts_with(MARKS))
}

fn pilot_value(directory: &Path, name: &str) -> Option<String> {
    fs::read_to_string(directory.join(name))
        .ok()
        .map(|text| text.trim().to_owned())
        .filter(|text| !text.is_empty())
}

fn file_of_pilot(files: &[SessionFile], id: &str, provider: Provider) -> Option<PathBuf> {
    files
        .iter()
        .filter(|file| file.provider == provider && file.id == id && !file.compressed)
        .reduce(|known, file| if file.supersedes(known) { file } else { known })
        .map(|file| file.path.clone())
}

fn pilot(
    directory: &Path,
    locate: impl FnOnce(&str, Provider) -> Option<PathBuf>,
    host: &dyn Host,
    session: Option<&SessionFile>,
) -> Option<Pilot> {
    let get = |name| pilot_value(directory, name);
    let provider = get("provider").and_then(|name| name.parse::<Provider>().ok());
    let id = get("session-id");
    let by_id = || locate(id.as_deref()?, provider?);
    let file = match provider {
        Some(Provider::Codex) => get("session-file").map(PathBuf::from).or_else(by_id),
        Some(Provider::Claude) => by_id(),
        None => None,
    };
    if session.is_some_and(|session| Some(session.path.as_path()) != file.as_deref()) {
        return None;
    }
    let socket = format!(
        "pilot-{}",
        directory.file_name().unwrap_or_default().to_string_lossy()
    );
    let tmux = |args: &[&str]| {
        let mut all = vec!["-L", socket.as_str()];
        all.extend_from_slice(args);
        host.run("tmux", &all, false)
    };
    let live = tmux(&["has-session", "-t", "pilot"]).0;
    let pane = get("pane");
    let dead = match (&pane, live) {
        (Some(pane), true) => {
            tmux(&["display-message", "-p", "-t", pane, "#{pane_dead}"])
                .1
                .trim()
                == "1"
        }
        _ => false,
    };
    // Who is attached. When tmux will not say, the keyboard may be taken.
    let (asked, clients): (bool, Vec<String>) = if live {
        let (listed, out) = tmux(&["list-clients", "-t", "pilot", "-F", "#{client_readonly}"]);
        let clients = out
            .lines()
            .filter(|line| !line.trim().is_empty())
            .map(str::to_owned)
            .collect();
        (listed, if listed { clients } else { Vec::new() })
    } else {
        (true, Vec::new())
    };
    let screen = match (&pane, live && !dead) {
        (Some(pane), true) => Some(tmux(&["capture-pane", "-p", "-t", pane]).1),
        _ => None,
    };
    Some(Pilot {
        cwd: get("cwd"),
        provider,
        id,
        file,
        live,
        dead,
        taken: !asked || clients.iter().any(|readonly| readonly == "0"),
        watching: clients.iter().filter(|readonly| *readonly == "1").count(),
        at_prompt: screen.as_deref().is_some_and(at_prompt),
    })
}

fn pilot_directories(roots: &Roots) -> io::Result<Vec<PathBuf>> {
    let read = match fs::read_dir(&roots.pilot_state) {
        Ok(read) => read,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error),
    };
    let mut directories: Vec<PathBuf> = read
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| path.is_dir())
        .collect();
    directories.sort();
    Ok(directories)
}

/// One [`Pilot`] for each pilot state directory, in the order of their
/// names, with what its tmux server says.
pub fn pilots(roots: &Roots, host: &dyn Host) -> Vec<Pilot> {
    let directories = pilot_directories(roots).unwrap_or_default();
    if directories.is_empty() {
        return Vec::new();
    }
    let files = all(roots);
    directories
        .iter()
        .filter_map(|directory| {
            pilot(
                directory,
                |id, provider| file_of_pilot(&files, id, provider),
                host,
                None,
            )
        })
        .collect()
}

pub(crate) fn pilots_for(
    roots: &Roots,
    host: &dyn Host,
    file: &SessionFile,
) -> io::Result<Vec<Pilot>> {
    let files = OnceCell::new();
    let locate = |id: &str, provider| {
        if id != file.id || provider != file.provider || file.compressed {
            return None;
        }
        // Resolve duplicate files in the same order as the full survey.
        file_of_pilot(files.get_or_init(|| all(roots)), id, provider)
    };
    Ok(pilot_directories(roots)?
        .iter()
        .filter_map(|directory| pilot(directory, locate, host, Some(file)))
        .collect())
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::testdir::TestDir;

    /// A machine that answers from a table of command lines.
    #[derive(Default)]
    pub(crate) struct Fake(pub Vec<(String, bool, String)>, pub Vec<String>);

    impl Fake {
        pub(crate) fn says(mut self, command: &str, output: &str) -> Self {
            self.0.push((command.to_owned(), true, output.to_owned()));
            self
        }

        /// The program is not installed.
        pub(crate) fn without(mut self, program: &str) -> Self {
            self.1.push(program.to_owned());
            self
        }

        pub(crate) fn fails(mut self, command: &str) -> Self {
            self.0.push((command.to_owned(), false, String::new()));
            self
        }
    }

    impl Host for Fake {
        fn run(&self, program: &str, args: &[&str], utc: bool) -> (bool, String) {
            let line = format!(
                "{}{program} {}",
                if utc { "TZ=UTC " } else { "" },
                args.join(" ")
            );
            self.0
                .iter()
                .find(|(command, _, _)| *command == line)
                .map(|(_, ok, out)| (*ok, out.clone()))
                .unwrap_or((false, String::new()))
        }

        fn missing(&self, program: &str) -> bool {
            self.1.iter().any(|missing| missing == program)
        }
    }

    pub(crate) fn roots(dir: &TestDir) -> Roots {
        Roots::new(
            &dir.path().join(".claude"),
            &dir.path().join(".codex"),
            &dir.path().join("pilot"),
        )
    }

    const ID: &str = "f9a6880b-48aa-4aa3-a81b-f6e7f07c8fb1";
    const CODEX: &str = "01a22497-bb5c-75e3-848e-ac796bcf919b";

    fn record(pid: u32, entrypoint: &str, status: &str) -> String {
        format!(
            r#"{{"pid":{pid},"sessionId":"{ID}","procStart":"Sat Nov 28  23:56:12 2026","status":"{status}","waitingFor":"sandbox request","entrypoint":"{entrypoint}"}}"#
        )
    }

    #[test]
    fn claude_a_record_whose_process_started_when_it_says_is_live() {
        let dir = TestDir::new();
        dir.write(
            ".claude/sessions/4242.json",
            record(4242, "claude-desktop", "waiting").as_bytes(),
        );
        let host =
            Fake::default().says("TZ=UTC ps -o lstart= -p 4242", "Sat Nov 28 23:56:12 2026\n");
        let live = claude_live(&roots(&dir), &host);
        assert_eq!(
            live.get(ID),
            Some(&Live {
                pid: 4242,
                kind: "desktop".to_owned(),
                status: Some("waiting".to_owned()),
                waiting_for: Some("sandbox request".to_owned()),
            })
        );
    }

    #[test]
    fn claude_a_record_left_behind_is_not_live() {
        let dir = TestDir::new();
        dir.write(
            ".claude/sessions/4242.json",
            record(4242, "cli", "busy").as_bytes(),
        );
        dir.write(".claude/sessions/notes.txt", b"not a record");
        dir.write(".claude/sessions/bad.json", b"{");
        // The process is gone.
        let gone = Fake::default().fails("TZ=UTC ps -o lstart= -p 4242");
        assert!(claude_live(&roots(&dir), &gone).is_empty());
        // The pid belongs to another process now.
        let reused =
            Fake::default().says("TZ=UTC ps -o lstart= -p 4242", "Sun Nov 29 01:00:00 2026\n");
        assert!(claude_live(&roots(&dir), &reused).is_empty());
    }

    #[test]
    fn claude_the_entrypoint_names_the_client() {
        for (entrypoint, kind) in [
            ("cli", "tui"),
            ("claude-desktop", "desktop"),
            ("sdk-cli", "headless"),
            ("sdk-ts", "headless"),
            ("new-thing", "new-thing"),
        ] {
            let dir = TestDir::new();
            dir.write(
                ".claude/sessions/7.json",
                record(7, entrypoint, "idle").as_bytes(),
            );
            let host =
                Fake::default().says("TZ=UTC ps -o lstart= -p 7", "Sat Nov 28 23:56:12 2026");
            assert_eq!(
                claude_live(&roots(&dir), &host)[ID].kind,
                kind,
                "{entrypoint}"
            );
        }
    }

    #[test]
    fn a_lock_path_ends_in_a_session_id() {
        assert_eq!(
            lock_id(&format!("n/x/thread-writer-locks/{CODEX}.lock")),
            Some(CODEX)
        );
        assert_eq!(lock_id("n/x/thread-writer-locks/.coordination.lock"), None);
        assert_eq!(lock_id(&format!("n/x/{CODEX}.txt")), None);
        assert_eq!(lock_id("p4204"), None);
    }

    fn codex_host(command: &str, parent: Option<(&str, &str)>) -> Fake {
        let mut host = Fake::default()
            .says("ps -o command= -p 4204", command)
            .says("ps -o ppid= -p 4204", "4181\n");
        if let Some((tty, parent)) = parent {
            host = host
                .says("ps -o tty= -p 4181", tty)
                .says("ps -o command= -p 4181", parent);
        }
        host
    }

    #[test]
    fn codex_the_holder_is_named_by_its_command_line() {
        let server =
            "/Users/x/.codex/packages/app-server-daemon/bin/codex app-server --listen unix://";
        for (host, kind) in [
            (
                codex_host("codex --disable plugins -c approval_policy=\"never\"", None),
                "tui",
            ),
            (
                codex_host("codex --disable plugins exec resume 01a2 -", None),
                "headless",
            ),
            // "exec" has to be a word of its own
            (codex_host("codex --model exec-preview", None), "tui"),
            (
                codex_host(
                    "/Applications/ChatGPT.app/Contents/Resources/codex-cli/CodexCLI.app/Contents/MacOS/codex app-server",
                    None,
                ),
                "desktop",
            ),
            (codex_host(server, Some(("ttys003", "codex"))), "tui"),
            (
                codex_host(server, Some(("ttys003", "/opt/homebrew/bin/codex resume"))),
                "tui",
            ),
            // its TUI was quit: the parent is launchd, with no terminal
            (codex_host(server, Some(("??", "/sbin/launchd"))), "server"),
            (codex_host(server, Some(("ttys003", "zsh"))), "server"),
        ] {
            assert_eq!(codex_kind(&host, "4204"), kind);
        }
    }

    #[test]
    fn codex_each_lock_a_process_holds_is_a_live_session() {
        let dir = TestDir::new();
        dir.write(&format!(".codex/thread-writer-locks/{CODEX}.lock"), b"");
        let roots = roots(&dir);
        let locks = roots.codex_locks.to_string_lossy().into_owned();
        let other = "01a22498-08ef-7fe2-90db-a865a9d19863";
        let listing = format!(
            "p4204\nf38\nn{locks}/{CODEX}.lock\nf77\nn{locks}/{other}.lock\nn{locks}/.coordination.lock\np86842\nn{locks}/unrelated.txt\n"
        );
        let host = Fake::default()
            .says(&format!("lsof -F pn +D {locks}"), &listing)
            .says("ps -o command= -p 4204", "codex --disable plugins");
        let live = codex_live(&roots, &host).expect("lsof is there");
        assert_eq!(live.len(), 2);
        assert_eq!(live[CODEX].pid, 4204);
        assert_eq!(live[CODEX].kind, "tui");
        assert_eq!(live[other].pid, 4204);
        assert_eq!(live[CODEX].status, None);
    }

    #[test]
    fn codex_no_lock_directory_means_nobody() {
        let dir = TestDir::new();
        assert!(
            codex_live(&roots(&dir), &Fake::default())
                .expect("no locks")
                .is_empty()
        );
    }

    #[test]
    fn codex_locks_with_no_lsof_to_read_them_is_an_error() {
        let dir = TestDir::new();
        dir.write(&format!(".codex/thread-writer-locks/{CODEX}.lock"), b"");
        let error = codex_live(&roots(&dir), &Fake::default().without("lsof"))
            .expect_err("not known is not nobody");
        assert_eq!(error.kind(), io::ErrorKind::NotFound);
    }

    #[test]
    fn at_prompt_is_the_composer_with_no_dialog() {
        assert!(at_prompt(
            "some output\n────\n❯ Try \"create a util\"\n────\n  ⏵⏵ don't ask on\n"
        ));
        assert!(at_prompt(
            "• done\n› Ask Codex to do anything\n  ? for shortcuts\n"
        ));
        // a choice in a dialog
        assert!(!at_prompt(
            "Do you trust this folder?\n❯ 1. Yes, proceed\n  2. No, exit\n"
        ));
        assert!(!at_prompt("Allow this command?\n  ❯ Yes\n    No\n"));
        assert!(!at_prompt("❯ \n  Esc to cancel · Enter to confirm\n"));
        // working: no composer on screen
        assert!(!at_prompt("• Running sleep 60\n  esc to interrupt\n"));
        assert!(!at_prompt(""));
    }

    fn pilot_dir(dir: &TestDir, name: &str, files: &[(&str, &str)]) {
        for (file, text) in files {
            dir.write(&format!("pilot/{name}/{file}"), text.as_bytes());
        }
    }

    #[test]
    fn a_pilot_is_read_from_its_state_directory_and_its_tmux_server() {
        let dir = TestDir::new();
        let file = dir.write(&format!(".claude/projects/-work/{ID}.jsonl"), b"{}\n");
        pilot_dir(
            &dir,
            "7a07afe2",
            &[
                ("cwd", "/work\n"),
                ("provider", "claude\n"),
                ("session-id", ID),
                ("pane", "%0\n"),
            ],
        );
        let host = Fake::default()
            .says("tmux -L pilot-7a07afe2 has-session -t pilot", "")
            .says(
                "tmux -L pilot-7a07afe2 display-message -p -t %0 #{pane_dead}",
                "0\n",
            )
            .says(
                "tmux -L pilot-7a07afe2 list-clients -t pilot -F #{client_readonly}",
                "1\n1\n",
            )
            .says("tmux -L pilot-7a07afe2 capture-pane -p -t %0", "❯ \n");
        let found = pilots(&roots(&dir), &host);
        assert_eq!(
            found,
            [Pilot {
                cwd: Some("/work".to_owned()),
                provider: Some(Provider::Claude),
                id: Some(ID.to_owned()),
                file: Some(file),
                live: true,
                dead: false,
                taken: false,
                watching: 2,
                at_prompt: true,
            }]
        );
    }

    #[test]
    fn a_pilot_that_is_stopped_taken_or_exited_says_so() {
        let dir = TestDir::new();
        pilot_dir(
            &dir,
            "aaaa",
            &[
                ("provider", "codex"),
                ("session-file", "/x/rollout.jsonl"),
                ("pane", "%1"),
            ],
        );
        // not running: tmux has no such server
        let stopped = pilots(&roots(&dir), &Fake::default());
        assert!(!stopped[0].live);
        assert_eq!(
            stopped[0].file.as_deref(),
            Some(Path::new("/x/rollout.jsonl"))
        );
        assert_eq!(stopped[0].id, None);

        let taken = Fake::default()
            .says("tmux -L pilot-aaaa has-session -t pilot", "")
            .says(
                "tmux -L pilot-aaaa display-message -p -t %1 #{pane_dead}",
                "0",
            )
            .says(
                "tmux -L pilot-aaaa list-clients -t pilot -F #{client_readonly}",
                "0\n",
            )
            .says("tmux -L pilot-aaaa capture-pane -p -t %1", "› Ask Codex\n");
        let found = pilots(&roots(&dir), &taken);
        assert!(found[0].taken && found[0].at_prompt && found[0].watching == 0);

        let exited = Fake::default()
            .says("tmux -L pilot-aaaa has-session -t pilot", "")
            .says(
                "tmux -L pilot-aaaa display-message -p -t %1 #{pane_dead}",
                "1",
            );
        let found = pilots(&roots(&dir), &exited);
        assert!(found[0].live && found[0].dead && !found[0].at_prompt);
    }

    #[test]
    fn a_pilot_whose_clients_tmux_will_not_list_may_be_taken() {
        let dir = TestDir::new();
        pilot_dir(&dir, "aaaa", &[("provider", "codex"), ("pane", "%1")]);
        let host = Fake::default()
            .says("tmux -L pilot-aaaa has-session -t pilot", "")
            .says(
                "tmux -L pilot-aaaa display-message -p -t %1 #{pane_dead}",
                "0",
            )
            .fails("tmux -L pilot-aaaa list-clients -t pilot -F #{client_readonly}")
            .says(
                "tmux -L pilot-aaaa capture-pane -p -t %1",
                "\u{203a} Ask Codex\n",
            );
        let found = pilots(&roots(&dir), &host);
        assert!(found[0].live && found[0].at_prompt);
        assert!(found[0].taken, "nobody said the keyboard is free");
    }

    #[test]
    fn no_pilot_directory_means_no_pilots() {
        let dir = TestDir::new();
        assert!(pilots(&roots(&dir), &Fake::default()).is_empty());
    }
}
