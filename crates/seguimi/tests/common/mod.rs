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
}

impl Machine {
    /// A machine with a database and a repository with one commit.
    pub fn new() -> Self {
        let machine = Self::bare();
        assert!(machine.seguimi(&["plugin", "install"]).status.success());
        machine
    }

    /// The same without a database.
    pub fn bare() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let machine = Self { dir };
        fs::create_dir_all(machine.repo()).unwrap();
        fs::write(machine.transcript(), "").unwrap();
        machine.git(&["init", "-q", "-b", "main"]);
        fs::write(machine.repo().join("README.md"), "# fixture\n").unwrap();
        machine.git(&["add", "."]);
        machine.git(&["commit", "-q", "-m", "seed"]);
        machine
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
            .env_remove("XDG_STATE_HOME")
            .env_remove("SEGUIMI_REVIEWER_DEPTH")
            .env_remove("SEGUIMI_DISABLE");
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
    child
        .stdin
        .take()
        .unwrap()
        .write_all(stdin.as_bytes())
        .unwrap();
    child.wait_with_output().unwrap()
}

/// The hook contract on any path that has nothing to say.
pub fn assert_silent(output: &Output) {
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    assert!(output.stdout.is_empty(), "{output:?}");
    assert!(output.stderr.is_empty(), "{output:?}");
}

/// Waits until `done` holds, for up to ten seconds.
pub fn wait_for(what: &str, mut done: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while !done() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        thread::sleep(Duration::from_millis(20));
    }
}
