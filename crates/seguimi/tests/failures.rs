//! Failed reviews and budgets, end to end with the fake `codex`. Time moves
//! with `SEGUIMI_CLOCK_OFFSET_MS`, so back-off and budgets are checked to the
//! millisecond without waiting.

mod common;

use std::{
    fs, thread,
    time::{Duration, Instant},
};

use common::{DONE, Machine, USER, wait_for};

const USAGE_LIMIT: &str = "You've hit your usage limit. Try again at Dec 14th, 2026 5:31 PM.";
const MINUTE: i64 = 60_000;

fn followed() -> Machine {
    let machine = Machine::new();
    machine.follow();
    machine.say(&[USER]);
    machine
}

fn set_clock(machine: &mut Machine, offset_ms: i64) {
    machine
        .env
        .retain(|(name, _)| *name != "SEGUIMI_CLOCK_OFFSET_MS");
    machine
        .env
        .push(("SEGUIMI_CLOCK_OFFSET_MS", offset_ms.to_string()));
}

/// Ends a turn, with the machine's clock, and waits until the worker is done
/// with everything that is due.
fn turn(machine: &Machine) {
    // A worker that is still there runs on the clock it started with.
    let pid = machine.state().join("worker.pid");
    quiet(machine);
    machine.say(&[DONE]);
    assert!(
        machine
            .hook(&machine.payload("claude-stop"))
            .status
            .success()
    );
    // Wait until nothing runs and nothing is due on the machine's clock.
    let offset = machine
        .env
        .iter()
        .find(|(name, _)| *name == "SEGUIMI_CLOCK_OFFSET_MS")
        .map_or(0, |(_, offset)| offset.parse::<i64>().unwrap());
    // On a timeout, the panic shows the queue.
    let due = format!(
        "SELECT count(*) FROM requests WHERE state = 'running'
           OR (state = 'queued' AND not_before
               <= CAST((julianday('now') - 2440587.5) * 86400000 AS INTEGER) + {offset})"
    );
    let started = Instant::now();
    while machine.count(&due) > 0 {
        assert!(
            started.elapsed() < Duration::from_secs(20),
            "timed out waiting for the due work. offset {offset}, worker {:?}, requests {}",
            fs::read_to_string(&pid).ok(),
            machine.text(
                "SELECT group_concat(state || ' ' || kind || ' ' || not_before || ' '
                   || coalesce(claimed_by, '-'), ', ') FROM requests"
            ),
        );
        thread::sleep(Duration::from_millis(20));
    }
    exited(&pid);
}

/// Waits until no worker runs or is about to: the lock stays free for a
/// while. A worker that a hook started can take a moment to take the lock,
/// and one that leaves removes its pid file just before it lets go.
fn quiet(machine: &Machine) {
    let pid = machine.state().join("worker.pid");
    let lock = machine.state().join("worker.lock");
    let started = Instant::now();
    let mut free_since = Instant::now();
    loop {
        let held = fs::File::open(&lock).is_ok_and(|file| file.try_lock().is_err());
        if held || pid.exists() {
            exited(&pid);
            free_since = Instant::now();
        } else if free_since.elapsed() > Duration::from_millis(300) {
            return;
        }
        assert!(
            started.elapsed() < Duration::from_secs(20),
            "a worker did not stop"
        );
        thread::sleep(Duration::from_millis(20));
    }
}

/// Waits until the worker named in `pid_file` is gone.
fn exited(pid_file: &std::path::Path) {
    let Ok(pid) = fs::read_to_string(pid_file) else {
        return;
    };
    let pid = pid.split_whitespace().next().unwrap_or_default().to_owned();
    wait_for("the worker to exit", || {
        !std::process::Command::new("kill")
            .args(["-0", &pid])
            .stderr(std::process::Stdio::null())
            .status()
            .unwrap()
            .success()
    });
}

fn follower(machine: &Machine) -> String {
    machine.text(
        "SELECT state || ' ' || coalesce(paused_until, '-') || ' ' || failures_in_row
         FROM followers",
    )
}

fn last_review(machine: &Machine) -> String {
    machine.text(
        "SELECT outcome || ' ' || coalesce(failure_kind, '-') FROM reviews
         ORDER BY started_at DESC LIMIT 1",
    )
}

/// `backoff_until` minus the end of the last review.
fn backoff(machine: &Machine) -> i64 {
    machine.count(
        "SELECT f.backoff_until - r.ended_at FROM followers f, reviews r
         WHERE r.started_at = (SELECT max(started_at) FROM reviews)",
    )
}

fn waiting(machine: &Machine) -> (i64, i64) {
    (
        machine.count("SELECT count(*) FROM requests WHERE state = 'queued'"),
        machine.count("SELECT coalesce(max(not_before), 0) FROM requests WHERE state = 'queued'"),
    )
}

#[test]
fn transient_failures_back_off_5_then_15_minutes_and_success_resets() {
    let mut machine = followed();
    machine.plan(1, "fail", USAGE_LIMIT);
    turn(&machine);
    assert_eq!(last_review(&machine), "failed usage_limit");
    assert_eq!(follower(&machine), "active - 1");
    assert_eq!(backoff(&machine), 5 * MINUTE);
    let until = machine.count("SELECT backoff_until FROM followers");

    // A minute before the end (the test itself takes real time), the next
    // turn waits and is not dropped.
    set_clock(&mut machine, 4 * MINUTE);
    turn(&machine);
    assert_eq!(machine.runs(), 1);
    assert_eq!(waiting(&machine), (1, until));

    // At the end it runs. Another failure waits 15 minutes.
    set_clock(&mut machine, 5 * MINUTE);
    machine.plan(2, "fail", "stream disconnected before completion");
    turn(&machine);
    assert_eq!(machine.runs(), 2);
    assert_eq!(last_review(&machine), "failed other");
    assert_eq!(follower(&machine), "active - 2");
    assert_eq!(backoff(&machine), 15 * MINUTE);

    // A timeout counts too: the third waits an hour.
    set_clock(&mut machine, 20 * MINUTE);
    machine
        .env
        .push(("SEGUIMI_REVIEW_TIMEOUT_MS", "500".into()));
    machine.plan(3, "hang", "");
    turn(&machine);
    assert_eq!(last_review(&machine), "failed timeout");
    assert_eq!(backoff(&machine), 60 * MINUTE);

    // A review that works ends the back-off.
    set_clock(&mut machine, 80 * MINUTE);
    turn(&machine);
    assert_eq!(machine.runs(), 4);
    assert_eq!(last_review(&machine), "empty -");
    assert_eq!(follower(&machine), "active - 0");
    assert_eq!(
        machine.text("SELECT coalesce(backoff_until, 'none') FROM followers"),
        "none"
    );
}

#[test]
fn a_permanent_failure_pauses_the_follower_until_it_is_followed_again() {
    for (text, kind) in [
        ("Not logged in · Please run /login", "signin"),
        (
            "Error: sandbox is required but not available: bubblewrap not found",
            "no_sandbox",
        ),
        ("", "missing_cli"),
    ] {
        let machine = followed();
        if kind == "missing_cli" {
            fs::remove_file(machine.bin().join("codex")).unwrap();
        } else {
            machine.plan(1, "fail", text);
        }
        turn(&machine);
        assert_eq!(last_review(&machine), format!("failed {kind}"));
        assert_eq!(follower(&machine), "paused - 1", "{kind}");
        assert_eq!(
            machine.text("SELECT kind || ' ' || json_extract(data_json, '$.failure') FROM events WHERE kind = 'paused'"),
            format!("paused {kind}")
        );
        // Turns that follow do not queue reviews that would fail the same way.
        turn(&machine);
        assert_eq!(machine.count("SELECT count(*) FROM reviews"), 1, "{kind}");
        assert_eq!(
            machine.count("SELECT count(*) FROM requests WHERE state = 'queued'"),
            0
        );

        // Following again resumes it, and its work is reviewed.
        if kind == "missing_cli" {
            let fake = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fakes/codex");
            fs::copy(fake, machine.bin().join("codex")).unwrap();
        }
        let output = machine.seguimi(&["follow"]);
        assert!(output.status.success(), "{output:?}");
        assert_eq!(follower(&machine), "active - 0");
        turn(&machine);
        assert_eq!(last_review(&machine), "empty -", "{kind}");
    }
}

#[test]
fn a_used_workspace_budget_defers_the_review_and_never_drops_it() {
    let mut machine = followed();
    // Twelve reviews of this workspace started in the last hour, the oldest
    // ten minutes ago.
    let follower = machine.text("SELECT id FROM followers");
    let now = machine.count("SELECT CAST((julianday('now') - 2440587.5) * 86400000 AS INTEGER)");
    let oldest = now - 10 * MINUTE;
    for n in 0..12 {
        machine
            .db()
            .execute(
                "INSERT INTO reviews (id, request_id, follower_id, reviewer_provider, fresh, focus,
                   scope_json, outcome, started_at)
                 VALUES (?1, 'q', ?2, 'codex', 1, 'general', '{}', 'empty', ?3)",
                rusqlite::params![format!("old{n:02}"), follower, oldest + n * 1000],
            )
            .unwrap();
    }
    turn(&machine);
    assert_eq!(machine.runs(), 0);
    assert_eq!(waiting(&machine), (1, oldest + 60 * MINUTE));
    // More turns join the waiting request.
    turn(&machine);
    assert_eq!(waiting(&machine).0, 1);

    set_clock(&mut machine, 50 * MINUTE + 5000);
    turn(&machine);
    assert_eq!(machine.runs(), 1);
    assert_eq!(waiting(&machine).0, 0);
    assert_eq!(last_review(&machine), "empty -");
}
