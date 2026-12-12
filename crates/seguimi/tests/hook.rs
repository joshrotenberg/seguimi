//! The host hook, `follow` and the queue insert, through the real binary.

mod common;

use std::{fs, thread, time::Instant};

use common::{Machine, SESSION, assert_silent};
use seguimi_core::queue::try_worker_lock;

#[test]
fn session_start_registers_the_session_under_its_host() {
    let machine = Machine::new();
    assert_silent(&machine.hook(&machine.payload("claude-session-start")));
    let (provider, transcript, cwd, host): (String, String, String, Option<u32>) = machine
        .db()
        .query_row(
            "SELECT provider, transcript_path, cwd, host_pid FROM sessions WHERE session_id = ?1",
            [SESSION],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )
        .unwrap();
    assert_eq!(provider, "claude");
    assert_eq!(transcript, machine.transcript().to_str().unwrap());
    assert_eq!(cwd, machine.repo().to_str().unwrap());
    // This test process started the hook, so it is the host.
    assert_eq!(host, Some(std::process::id()));
}

#[test]
fn follow_binds_to_the_session_of_its_host_and_pins_the_repository() {
    let machine = Machine::new();
    fs::write(machine.transcript(), "earlier\n").unwrap();
    assert_silent(&machine.hook(&machine.payload("claude-session-start")));

    let output = machine.seguimi(&["follow"]);
    assert!(output.status.success(), "{output:?}");
    assert_eq!(
        String::from_utf8_lossy(&output.stdout),
        "[seguimi] following: codex reviewer, general focus. seguimi unfollow to stop.\n"
    );
    let (session, focus, reviewer, state, commit, offset, key): (
        String,
        String,
        String,
        String,
        String,
        i64,
        String,
    ) = machine
        .db()
        .query_row(
            "SELECT f.session_id, f.focus, f.reviewer, f.state, f.checkpoint_commit,
                    f.transcript_offset, w.key
             FROM followers f JOIN workspaces w ON w.id = f.workspace_id",
            [],
            |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                    row.get(5)?,
                    row.get(6)?,
                ))
            },
        )
        .unwrap();
    assert_eq!(
        (
            session.as_str(),
            focus.as_str(),
            reviewer.as_str(),
            state.as_str()
        ),
        (SESSION, "general", "opposite", "active")
    );
    assert_eq!(commit, machine.git(&["rev-parse", "HEAD"]));
    assert_eq!(offset, 8);
    assert_eq!(key, machine.repo().join(".git").to_str().unwrap());

    // A second follow adds nothing.
    let again = machine.seguimi(&["follow", "--session", SESSION]);
    assert!(again.status.success());
    assert!(String::from_utf8_lossy(&again.stdout).contains("already following"));
    assert_eq!(machine.count("SELECT count(*) FROM followers"), 1);

    // A restarted session is told that it is followed.
    let start = machine.hook(&machine.payload("claude-session-start"));
    assert_eq!(start.status.code(), Some(0));
    assert_eq!(
        String::from_utf8_lossy(&start.stdout),
        "[seguimi] following: codex reviewer, general focus. seguimi unfollow to stop.\n"
    );
}

#[test]
fn follow_says_what_is_missing() {
    let bare = Machine::bare();
    let output = bare.seguimi(&["follow"]);
    assert_eq!(output.status.code(), Some(1));
    let error = String::from_utf8_lossy(&output.stderr);
    assert!(error.contains("seguimi plugin install"), "{error}");
    assert_eq!(error.lines().count(), 1);
    assert!(!bare.db_path().exists());

    let machine = Machine::new();
    let output = machine.seguimi(&["follow"]);
    assert_eq!(output.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&output.stderr).contains("no session found"));
    let output = machine.seguimi(&["follow", "--session", "unknown"]);
    assert!(String::from_utf8_lossy(&output.stderr).contains("no session unknown"));

    // A session outside Git follows its directory.
    let notes = machine.dir.path().canonicalize().unwrap().join("notes");
    std::fs::create_dir_all(&notes).unwrap();
    let payload = machine
        .payload("claude-session-start")
        .replace(machine.repo().to_str().unwrap(), notes.to_str().unwrap());
    assert_silent(&machine.hook(&payload));
    let output = machine.seguimi(&["follow"]);
    assert!(output.status.success(), "{output:?}");
    assert_eq!(
        machine.text("SELECT kind || ' ' || root FROM workspaces"),
        format!("dir {}", notes.display())
    );
}

#[test]
fn stop_queues_one_request_and_starts_the_worker() {
    let machine = Machine::new();
    // Without a follower a turn end queues nothing and starts no worker.
    assert_silent(&machine.hook(&machine.payload("claude-stop")));
    assert_eq!(machine.count("SELECT count(*) FROM requests"), 0);

    machine.follow();
    {
        // While a worker holds the lock, requests wait in the queue.
        let _worker = try_worker_lock(&machine.state()).unwrap().unwrap();
        assert_silent(&machine.hook(&machine.payload("claude-stop")));
        assert_silent(&machine.hook(&machine.payload("claude-stop")));
        assert_eq!(
            machine.count("SELECT count(*) FROM requests WHERE kind = 'stop' AND state = 'queued'"),
            1
        );
        assert_eq!(machine.count("SELECT count(*) FROM requests"), 1);

        // A subagent's turn end is not the session's.
        machine.db().execute("DELETE FROM requests", []).unwrap();
        assert_silent(&machine.hook(&machine.payload("claude-subagent-stop")));
        assert_eq!(machine.count("SELECT count(*) FROM requests"), 0);
    }

    // With the lock free, the hook starts a worker, which takes the request.
    assert_silent(&machine.hook(&machine.payload("claude-stop")));
    machine.wait_idle();
    assert_eq!(machine.count("SELECT count(*) FROM requests"), 1);
    assert_eq!(machine.count("SELECT count(*) FROM reviews"), 1);
}

#[test]
fn twenty_hooks_at_once_queue_one_request() {
    let machine = Machine::new();
    machine.follow();
    let _worker = try_worker_lock(&machine.state()).unwrap().unwrap();
    let payload = machine.payload("claude-stop");
    thread::scope(|scope| {
        let hooks: Vec<_> = (0..20)
            .map(|_| scope.spawn(|| machine.hook(&payload)))
            .collect();
        for hook in hooks {
            assert_silent(&hook.join().unwrap());
        }
    });
    assert_eq!(
        machine.count("SELECT count(*) FROM requests WHERE state = 'queued'"),
        1
    );
    assert_eq!(machine.count("SELECT count(*) FROM requests"), 1);
}

#[test]
fn the_hook_is_silent_and_exits_zero_on_every_failure() {
    let machine = Machine::new();
    machine.follow();
    let stop = machine.payload("claude-stop");

    // Input that is not a payload.
    for stdin in [
        "",
        "not json",
        "{}",
        "[1, 2]",
        r#"{"session_id":"../x","transcript_path":"/t","cwd":"/","hook_event_name":"Stop"}"#,
        r#"{"session_id":"s","transcript_path":"relative","cwd":"/","hook_event_name":"Stop"}"#,
        &stop.replace("\"Stop\"", "\"PreCompact\""),
    ] {
        assert_silent(&machine.hook(stdin));
    }
    assert_eq!(machine.count("SELECT count(*) FROM requests"), 0);

    // A reviewer's own session, and a process tree with seguimi turned off.
    for name in ["SEGUIMI_REVIEWER_DEPTH", "SEGUIMI_DISABLE"] {
        let mut command = machine.command(&["hook", "--provider", "claude"]);
        command.env(name, "1");
        assert_silent(&common::run_with_stdin(command, &stop));
    }
    assert_eq!(machine.count("SELECT count(*) FROM requests"), 0);

    // A database of a newer build, then a corrupt one, then none.
    machine
        .db()
        .pragma_update(None, "user_version", 99)
        .unwrap();
    assert_silent(&machine.hook(&stop));
    for name in ["seguimi.db", "seguimi.db-wal", "seguimi.db-shm"] {
        let _ = fs::remove_file(machine.state().join(name));
    }
    fs::write(
        machine.db_path(),
        "this is not a database, it is a sentence",
    )
    .unwrap();
    assert_silent(&machine.hook(&stop));
    assert_silent(&machine.hook(&machine.payload("claude-session-start")));
    fs::remove_file(machine.db_path()).unwrap();
    assert_silent(&machine.hook(&stop));
    assert!(!machine.db_path().exists());
}

#[test]
fn a_wrong_command_line_exits_with_two() {
    let machine = Machine::new();
    assert_eq!(machine.seguimi(&["hook"]).status.code(), Some(2));
    assert_eq!(
        machine
            .seguimi(&["hook", "--provider", "gemini"])
            .status
            .code(),
        Some(2)
    );
}

/// Run with `cargo test --release -- --ignored hook_p95`.
#[test]
#[ignore = "a timing bench, run by hand on a quiet machine"]
fn hook_p95_is_under_50_ms() {
    let machine = Machine::new();
    machine.follow();
    // A held lock keeps workers out of the measurement. The hook still
    // inserts and probes the lock each time.
    let _worker = try_worker_lock(&machine.state()).unwrap().unwrap();
    let payload = machine.payload("claude-stop");
    let mut times: Vec<_> = (0..200)
        .map(|_| {
            // Each turn end finds an empty queue, so each one inserts and
            // probes the lock, which is the slow path.
            machine.db().execute("DELETE FROM requests", []).unwrap();
            let started = Instant::now();
            assert_silent(&machine.hook(&payload));
            started.elapsed()
        })
        .collect();
    times.sort();
    let (p50, p95) = (times[100], times[190]);
    println!("hook p50 {p50:?}, p95 {p95:?}, max {:?}", times[199]);
    assert!(p95.as_millis() < 50, "p95 {p95:?}");
}
