//! Who is followed, by config and by the session's own controls.

mod common;

use std::{fs, path::PathBuf, process::Command};

use common::{DONE, Machine, USER, assert_silent, run_with_stdin, wait_for};

const LINE: &str =
    "[seguimi] following: codex reviewer, general focus. seguimi unfollow to stop.\n";

fn config_dir(machine: &Machine) -> PathBuf {
    machine.dir.path().join(".config/seguimi")
}

fn user_file(machine: &Machine, text: &str) {
    fs::create_dir_all(config_dir(machine)).unwrap();
    fs::write(config_dir(machine).join("config.toml"), text).unwrap();
}

fn shared_file(machine: &Machine, text: &str) {
    fs::write(machine.repo().join(".seguimi.toml"), text).unwrap();
}

fn private_file(machine: &Machine, text: &str) {
    let key = machine.git(&["rev-parse", "--path-format=absolute", "--git-common-dir"]);
    let path = seguimi_core::config::private_file(&config_dir(machine), &key);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, text).unwrap();
}

/// A user glob that matches the machine's repository.
fn glob(machine: &Machine) -> String {
    let parent = machine.repo().canonicalize().unwrap();
    format!(
        "[follow]\nauto = [{:?}]\n",
        format!("{}/*", parent.parent().unwrap().display())
    )
}

fn start(machine: &Machine) -> String {
    let output = machine.hook(&machine.payload("claude-session-start"));
    assert!(output.status.success());
    String::from_utf8(output.stdout).unwrap()
}

fn followers(machine: &Machine) -> String {
    machine.text("SELECT group_concat(state, ',') FROM followers")
}

#[test]
fn nothing_is_followed_without_config() {
    let machine = Machine::new();
    assert_eq!(start(&machine), "");
    assert_eq!(followers(&machine), "");
}

#[test]
fn a_user_glob_follows_the_session_at_start() {
    let machine = Machine::new();
    user_file(&machine, &glob(&machine));
    assert_eq!(start(&machine), LINE);
    assert_eq!(followers(&machine), "active");
    // A second start of the same session adds nothing.
    assert_eq!(start(&machine), LINE);
    assert_eq!(machine.count("SELECT count(*) FROM followers"), 1);
}

#[test]
fn the_shared_file_beats_the_user_glob() {
    let machine = Machine::new();
    user_file(&machine, &glob(&machine));
    shared_file(&machine, "[follow]\nenabled = false\n");
    assert_eq!(start(&machine), "");
    assert_eq!(followers(&machine), "");
}

#[test]
fn the_shared_file_alone_follows() {
    let machine = Machine::new();
    shared_file(&machine, "[follow]\nenabled = true\n");
    assert_eq!(start(&machine), LINE);
}

#[test]
fn the_private_file_beats_the_shared_file_both_ways() {
    let machine = Machine::new();
    shared_file(&machine, "[follow]\nenabled = true\n");
    private_file(&machine, "[follow]\nenabled = false\n");
    assert_eq!(start(&machine), "");

    let machine = Machine::new();
    shared_file(&machine, "[follow]\nenabled = false\n");
    private_file(&machine, "[follow]\nenabled = true\n");
    assert_eq!(start(&machine), LINE);
}

#[test]
fn an_unfollow_beats_config_for_the_rest_of_the_session() {
    let machine = Machine::new();
    user_file(&machine, &glob(&machine));
    assert_eq!(start(&machine), LINE);
    let output = machine.seguimi(&["unfollow"]);
    assert_eq!(
        String::from_utf8(output.stdout).unwrap(),
        "[seguimi] stopped 1 follower.\n"
    );
    // The session starts again (a resume) and config would follow it.
    assert_eq!(start(&machine), "");
    assert_eq!(followers(&machine), "stopped");
    // An explicit follow is the session's choice too.
    assert!(machine.seguimi(&["follow"]).status.success());
    assert_eq!(followers(&machine), "active");
}

/// Runs the start hook under a parent process whose command line has `arg`,
/// so that the parent is the host the hook finds.
fn start_under(machine: &Machine, arg: &str) -> String {
    let mut command = Command::new("python3");
    let seguimi = machine.command(&["hook", "--provider", "claude"]);
    command
        .args([
            "-c",
            "import subprocess, sys; sys.exit(subprocess.call(sys.argv[2:]))",
            arg,
        ])
        .arg(seguimi.get_program())
        .args(seguimi.get_args());
    command.env_clear();
    for (name, value) in seguimi.get_envs() {
        if let Some(value) = value {
            command.env(name, value);
        }
    }
    let output = run_with_stdin(command, &machine.payload("claude-session-start"));
    assert!(output.status.success(), "{output:?}");
    String::from_utf8(output.stdout).unwrap()
}

#[test]
fn headless_sessions_are_skipped_unless_the_user_says_otherwise() {
    let machine = Machine::new();
    user_file(&machine, &glob(&machine));
    assert_eq!(start_under(&machine, "-p"), "");
    assert_eq!(machine.count("SELECT headless FROM sessions"), 1);
    assert_eq!(followers(&machine), "");

    let machine = Machine::new();
    user_file(
        &machine,
        &format!("{}skip_headless = false\n", glob(&machine)),
    );
    assert_eq!(start_under(&machine, "-p"), LINE);

    // An interactive host is followed.
    let machine = Machine::new();
    user_file(&machine, &glob(&machine));
    assert_eq!(start_under(&machine, "--resume"), LINE);
    assert_eq!(machine.count("SELECT headless FROM sessions"), 0);
}

#[test]
fn reviewer_sessions_are_never_followed() {
    let mut machine = Machine::new();
    user_file(&machine, &glob(&machine));
    machine.env.push(("SEGUIMI_REVIEWER_DEPTH", "1".to_owned()));
    assert_eq!(start(&machine), "");
    assert_eq!(machine.count("SELECT count(*) FROM sessions"), 0);
    for args in [
        &["follow"][..],
        &["unfollow"],
        &["pause", "--minutes", "5"],
        &["resume"],
    ] {
        let output = machine.seguimi(args);
        assert!(!output.status.success());
        assert!(
            String::from_utf8_lossy(&output.stderr).contains("reviewer"),
            "{output:?}"
        );
    }
    // SEGUIMI_DISABLE turns the hooks off too.
    machine
        .env
        .retain(|(name, _)| *name != "SEGUIMI_REVIEWER_DEPTH");
    machine.env.push(("SEGUIMI_DISABLE", "1".to_owned()));
    assert_eq!(start(&machine), "");
    assert_eq!(machine.count("SELECT count(*) FROM sessions"), 0);
}

#[test]
fn a_pause_holds_reviews_and_resume_releases_them() {
    let machine = Machine::new();
    machine.follow();
    machine.say(&[USER, DONE]);
    let output = machine.seguimi(&["pause", "--minutes", "30"]);
    assert_eq!(
        String::from_utf8(output.stdout).unwrap(),
        "[seguimi] paused 1 follower for 30 minutes. seguimi resume to resume.\n"
    );
    assert_eq!(followers(&machine), "paused");
    assert!(
        !machine
            .seguimi(&["pause", "--minutes", "481"])
            .status
            .success()
    );

    // The worker the turn starts holds its request until the end of the pause.
    assert_silent(&machine.hook(&machine.payload("claude-stop")));
    let until = machine.count("SELECT paused_until FROM followers");
    wait_for("the request to wait for the pause", || {
        machine.count("SELECT coalesce(max(not_before), 0) FROM requests WHERE state = 'queued'")
            == until
    });
    assert_eq!(machine.runs(), 0);

    let output = machine.seguimi(&["resume"]);
    assert_eq!(
        String::from_utf8(output.stdout).unwrap(),
        "[seguimi] resumed 1 follower.\n"
    );
    assert_eq!(followers(&machine), "active");
    assert!(machine.seguimi(&["worker", "--once"]).status.success());
    wait_for("the review", || machine.runs() == 1);
    machine.wait_idle();
}

#[test]
fn an_unfollow_drops_queued_work() {
    let machine = Machine::new();
    machine.follow();
    machine.say(&[USER, DONE]);
    machine.seguimi(&["pause", "--minutes", "30"]);
    assert_silent(&machine.hook(&machine.payload("claude-stop")));
    assert_eq!(
        machine.count("SELECT count(*) FROM requests WHERE state = 'queued'"),
        1
    );
    machine.seguimi(&["unfollow"]);
    assert_eq!(
        machine.count("SELECT count(*) FROM requests WHERE state = 'queued'"),
        0
    );
    assert_eq!(
        String::from_utf8(machine.seguimi(&["resume"]).stdout).unwrap(),
        "[seguimi] no paused follower.\n"
    );
}

#[test]
fn a_timed_pause_ends_by_itself() {
    let mut machine = Machine::new();
    machine.follow();
    machine.say(&[USER, DONE]);
    machine.seguimi(&["pause", "--minutes", "1"]);
    machine
        .env
        .push(("SEGUIMI_CLOCK_OFFSET_MS", (2 * 60_000).to_string()));
    machine.stop_and_wait();
    assert_eq!(machine.runs(), 1);
    assert_eq!(followers(&machine), "active");
}

#[test]
fn the_worker_takes_budgets_and_the_reviewer_model_from_config() {
    let machine = Machine::new();
    user_file(
        &machine,
        "[budget]\nworkspace_reviews_per_hour = 1\n[reviewer.codex]\nmodel = \"gpt-test\"\neffort = \"high\"\n",
    );
    // The shared file may not raise the user's budget.
    shared_file(&machine, "[budget]\nworkspace_reviews_per_hour = 50\n");
    machine.follow();
    machine.say(&[USER, DONE]);
    machine.stop_and_wait();
    assert_eq!(machine.runs(), 1);
    let argv = machine.run_file(1, "argv");
    assert!(argv.contains("gpt-test"), "{argv}");
    assert!(argv.contains("model_reasoning_effort=high"), "{argv}");

    // The second turn waits for the hour to pass.
    machine.say(&[DONE]);
    assert_silent(&machine.hook(&machine.payload("claude-stop")));
    let first = machine.count("SELECT started_at FROM reviews");
    wait_for("the request to wait for the budget", || {
        machine.count("SELECT coalesce(max(not_before), 0) FROM requests WHERE state = 'queued'")
            == first + 60 * 60_000
    });
    assert_eq!(machine.runs(), 1);
}

#[test]
fn feedback_adds_a_line_for_a_followed_session() {
    let machine = Machine::new();
    user_file(&machine, &glob(&machine));
    // Off by default, and a shared file cannot turn it on.
    shared_file(&machine, "[feedback]\nenabled = true\n");
    assert_eq!(start(&machine), LINE);

    user_file(
        &machine,
        &format!("{}[feedback]\nenabled = true\n", glob(&machine)),
    );
    let output = start(&machine);
    let (first, feedback) = output.split_once('\n').unwrap();
    assert_eq!(format!("{first}\n"), LINE);
    assert!(feedback.starts_with("[seguimi] feedback on: "), "{output}");
    assert!(
        feedback.contains("an issue in joshrotenberg/seguimi ")
            && feedback.contains("build 0.1.0 (")
            && feedback.ends_with("Do not file it yourself.\n"),
        "{output}"
    );

    // seguimi follow says it too.
    let follow = machine.seguimi(&["follow"]);
    assert!(follow.status.success(), "{follow:?}");
    assert_eq!(
        String::from_utf8(follow.stdout).unwrap(),
        format!("{LINE}It was already following.\n{feedback}")
    );
}
