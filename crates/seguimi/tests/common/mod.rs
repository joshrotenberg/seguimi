//! A scratch machine for one test: a state directory, a Git repository and a
//! transcript file. Nothing here touches the real home directory.

#![allow(dead_code)]

use std::{
    fs,
    io::Write,
    path::{Path, PathBuf},
    process::{Command, Output, Stdio},
    thread,
    time::{Duration, Instant},
};

use rusqlite::Connection;
use tempfile::TempDir;

pub const SESSION: &str = "0f6b2a1e-3c4d-4e5f-8a9b-0c1d2e3f4a5b";

pub struct Machine {
    pub dir: TempDir,
    /// Extra environment for every seguimi process of this machine.
    pub env: Vec<(&'static str, String)>,
}

impl Machine {
    /// A machine with a database and a repository with one commit.
    pub fn new() -> Self {
        let machine = Self::bare();
        assert!(
            machine
                .seguimi(&["plugin", "install", "--no-register"])
                .status
                .success()
        );
        machine
    }

    /// The same without a database.
    pub fn bare() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let machine = Self {
            dir,
            env: Vec::new(),
        };
        fs::create_dir_all(machine.repo()).unwrap();
        // The only `codex` these tests can reach is the fake one.
        fs::create_dir_all(machine.bin()).unwrap();
        let fake = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fakes/codex");
        fs::copy(fake, machine.bin().join("codex")).unwrap();
        fs::write(machine.transcript(), "").unwrap();
        machine.git(&["init", "-q", "-b", "main"]);
        fs::write(machine.repo().join("README.md"), "# fixture\n").unwrap();
        machine.git(&["add", "."]);
        machine.git(&["commit", "-q", "-m", "seed"]);
        machine
    }

    /// Puts the fake `claude` on this machine's `PATH`.
    pub fn with_claude(self) -> Self {
        let fake = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fakes/claude");
        fs::copy(fake, self.bin().join("claude")).unwrap();
        self
    }

    /// Like [`Machine::plan`], for the fake reviewer of `provider`.
    pub fn plan_of(&self, provider: &str, number: usize, directive: &str, text: &str) {
        let directory = self.dir.path().join(provider);
        fs::create_dir_all(&directory).unwrap();
        fs::write(
            directory.join(format!("plan-{number}")),
            format!("{directive}\n{text}"),
        )
        .unwrap();
    }

    /// Like [`Machine::run_file`], for the fake reviewer of `provider`.
    pub fn run_file_of(&self, provider: &str, number: usize, name: &str) -> String {
        let path = self
            .dir
            .path()
            .join(format!("{provider}/run-{number}/{name}"));
        fs::read_to_string(&path).unwrap_or_else(|error| panic!("{}: {error}", path.display()))
    }

    pub fn runs_of(&self, provider: &str) -> usize {
        (1..)
            .take_while(|number| {
                self.dir
                    .path()
                    .join(format!("{provider}/run-{number}/ready"))
                    .exists()
            })
            .count()
    }

    /// Runs the hook of `provider` with `stdin`.
    pub fn hook_of(&self, provider: &str, stdin: &str) -> Output {
        run_with_stdin(self.command(&["hook", "--provider", provider]), stdin)
    }

    pub fn bin(&self) -> PathBuf {
        self.dir.path().join("bin")
    }

    /// Says what run `number` of the fake Codex does: `reply`, `fail` or
    /// `hang`, with the reply or error text.
    pub fn plan(&self, number: usize, directive: &str, text: &str) {
        let directory = self.dir.path().join("codex");
        fs::create_dir_all(&directory).unwrap();
        fs::write(
            directory.join(format!("plan-{number}")),
            format!("{directive}\n{text}"),
        )
        .unwrap();
    }

    /// What run `number` of the fake Codex recorded under `name`.
    pub fn run_file(&self, number: usize, name: &str) -> String {
        let path = self.dir.path().join(format!("codex/run-{number}/{name}"));
        fs::read_to_string(&path).unwrap_or_else(|error| panic!("{}: {error}", path.display()))
    }

    pub fn runs(&self) -> usize {
        (1..)
            .take_while(|number| {
                self.dir
                    .path()
                    .join(format!("codex/run-{number}/ready"))
                    .exists()
            })
            .count()
    }

    /// Appends records to the session's transcript.
    pub fn say(&self, lines: &[&str]) {
        let mut file = fs::File::options()
            .append(true)
            .open(self.transcript())
            .unwrap();
        for line in lines {
            writeln!(file, "{line}").unwrap();
        }
    }

    pub fn state(&self) -> PathBuf {
        self.dir.path().join("state")
    }

    pub fn repo(&self) -> PathBuf {
        // The real path, as Git reports it.
        self.dir.path().canonicalize().unwrap().join("repo")
    }

    pub fn transcript(&self) -> PathBuf {
        self.dir.path().join("transcript.jsonl")
    }

    pub fn db_path(&self) -> PathBuf {
        self.state().join("seguimi.db")
    }

    pub fn db(&self) -> Connection {
        Connection::open(self.db_path()).unwrap()
    }

    pub fn git(&self, args: &[&str]) -> String {
        let output = Command::new("git")
            .current_dir(self.repo())
            .args(args)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_SYSTEM", "/dev/null")
            .env("GIT_AUTHOR_NAME", "t")
            .env("GIT_AUTHOR_EMAIL", "t@example.com")
            .env("GIT_COMMITTER_NAME", "t")
            .env("GIT_COMMITTER_EMAIL", "t@example.com")
            .output()
            .unwrap();
        assert!(output.status.success(), "git {args:?}: {output:?}");
        String::from_utf8(output.stdout).unwrap().trim().to_owned()
    }

    pub fn command(&self, args: &[&str]) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_seguimi"));
        command
            .args(args)
            .env("SEGUIMI_STATE_DIR", self.state())
            .env("HOME", self.dir.path())
            .env(
                "PATH",
                format!("{}:/usr/bin:/bin", self.bin().to_str().unwrap()),
            )
            // A worker that a hook starts leaves soon after its work.
            .env("SEGUIMI_WORKER_IDLE_MS", "300")
            .env_remove("CODEX_HOME")
            .env_remove("CLAUDE_CONFIG_DIR")
            .env_remove("XDG_STATE_HOME")
            .env_remove("XDG_DATA_HOME")
            .env_remove("XDG_CONFIG_HOME")
            .env_remove("SEGUIMI_CONFIG_DIR")
            .env_remove("SEGUIMI_REVIEWER_DEPTH")
            .env_remove("SEGUIMI_DISABLE");
        for (name, value) in &self.env {
            command.env(name, value);
        }
        command
    }

    pub fn seguimi(&self, args: &[&str]) -> Output {
        self.command(args).output().unwrap()
    }

    /// A recorded payload with this machine's session, transcript and repository.
    pub fn payload(&self, name: &str) -> String {
        self.payload_for(name, SESSION)
    }

    pub fn payload_for(&self, name: &str, session: &str) -> String {
        let path = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/payloads")
            .join(format!("{name}.json"));
        fs::read_to_string(path)
            .unwrap()
            .replace("SESSION", session)
            .replace("TRANSCRIPT", self.transcript().to_str().unwrap())
            .replace("CWD", self.repo().to_str().unwrap())
    }

    /// Runs the Claude hook with `stdin`.
    pub fn hook(&self, stdin: &str) -> Output {
        run_with_stdin(self.command(&["hook", "--provider", "claude"]), stdin)
    }

    /// Registers the session and follows it.
    pub fn follow(&self) {
        assert_silent(&self.hook(&self.payload("claude-session-start")));
        let output = self.seguimi(&["follow"]);
        assert!(output.status.success(), "{output:?}");
    }

    /// Ends a turn and waits until its review is over.
    pub fn stop_and_wait(&self) {
        assert_silent(&self.hook(&self.payload("claude-stop")));
        self.wait_idle();
    }

    /// Waits until no request is queued or running.
    pub fn wait_idle(&self) {
        wait_for("the queue to drain", || {
            self.count("SELECT count(*) FROM requests WHERE state IN ('queued', 'running')") == 0
        });
    }

    pub fn text(&self, sql: &str) -> String {
        self.db()
            .query_row(sql, [], |row| row.get::<_, Option<String>>(0))
            .unwrap()
            .unwrap_or_default()
    }

    pub fn count(&self, sql: &str) -> i64 {
        self.db().query_row(sql, [], |row| row.get(0)).unwrap()
    }
}

pub fn run_with_stdin(mut command: Command, stdin: &str) -> Output {
    let mut child = command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    // A hook may exit without reading its input, as in a reviewer session.
    let written = child.stdin.take().unwrap().write_all(stdin.as_bytes());
    if let Err(error) = written {
        assert_eq!(error.kind(), std::io::ErrorKind::BrokenPipe, "{error}");
    }
    child.wait_with_output().unwrap()
}

/// The hook contract on any path that has nothing to say.
pub fn assert_silent(output: &Output) {
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    assert!(output.stdout.is_empty(), "{output:?}");
    assert!(output.stderr.is_empty(), "{output:?}");
}

pub const USER: &str =
    r#"{"type":"user","message":{"role":"user","content":"Rename parse_price to parse_amount."}}"#;
pub const EDIT: &str = r#"{"type":"assistant","message":{"content":[{"type":"tool_use","id":"t1","name":"Edit","input":{"file_path":"src/price.rs"}}]}}"#;
pub const DONE: &str =
    r#"{"type":"assistant","message":{"content":[{"type":"text","text":"Renamed it."}]}}"#;

/// A reply with one item on `file`.
pub fn reply_with_item(name: &str, file: &str, quote: &str) -> String {
    format!(
        r#"{{"items":[{{"kind":"finding","title":"The caller still uses the old name.","detail":"order.rs calls parse_price, which no longer exists.","location":{{"file":"{file}","line":2,"heading":null,"turn":null}},"quote":"{quote}","fingerprint":"{name}"}}],"results":[],"more":false,"coverage":{{"level":"full","reason":"read both files","commands":"ran"}}}}"#
    )
}

/// Waits until `done` holds, for up to ten seconds.
pub fn wait_for(what: &str, mut done: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while !done() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        thread::sleep(Duration::from_millis(20));
    }
}
