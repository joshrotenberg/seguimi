//! One-off reviews: `seguimi review-now`, outside any follower.

mod common;

use std::fs;

use common::{DONE, Machine, USER, assert_silent, reply_with_item};

fn start(machine: &Machine) {
    assert_silent(&machine.hook(&machine.payload("claude-session-start")));
}

fn review_now(machine: &Machine, args: &[&str]) -> String {
    let mut all = vec!["review-now"];
    all.extend_from_slice(args);
    let output = machine.seguimi(&all);
    assert!(output.status.success(), "{output:?}");
    String::from_utf8(output.stdout).unwrap()
}

fn write(machine: &Machine, file: &str, text: &str) {
    let path = machine.repo().join(file);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, text).unwrap();
}

fn commit(machine: &Machine, message: &str) {
    machine.git(&["add", "."]);
    machine.git(&["commit", "-q", "-m", message]);
}

#[test]
fn wait_returns_the_items_of_a_diff_review() {
    let machine = Machine::new();
    start(&machine);
    write(&machine, "a.rs", "fn a() {}\nfn parse_price() {}\n");
    machine.plan(
        1,
        "reply",
        &reply_with_item("old-name", "a.rs", "fn parse_price"),
    );
    let out = review_now(&machine, &["--scope", "diff", "--wait"]);
    let lines: Vec<&str> = out.lines().collect();
    assert!(
        lines[0].starts_with("review ") && lines[0].ends_with(" done: 1 new item."),
        "{out}"
    );
    assert!(
        lines[2].starts_with("[seguimi] s-") && lines[2].contains("a.rs:2"),
        "{out}"
    );
    let prompt = machine.run_file(1, "stdin");
    assert!(
        prompt.contains("Trigger: someone asked for a review. The turn has ended. Focus: general.")
            && prompt.contains("Scope: the working tree against HEAD.")
            && prompt.contains("New file a.rs"),
        "{prompt}"
    );
    assert_eq!(
        machine.text("SELECT coalesce(follower_id, 'none') || ' ' || focus FROM items"),
        "none general"
    );
    assert_eq!(
        machine.text(
            "SELECT coalesce(follower_id, 'none') || ' ' || fresh || ' ' || scope_json FROM reviews"
        ),
        format!(
            "none 1 {{\"workspace\":\"{}\",\"scope\":\"diff\"}}",
            machine.text("SELECT id FROM workspaces")
        )
    );
    // It was shown with the answer, so the next prompt does not repeat it.
    let output = machine.hook(&machine.payload("claude-user-prompt-submit"));
    assert!(!String::from_utf8_lossy(&output.stdout).contains("[seguimi] s-"));
}

#[test]
fn without_wait_the_items_come_with_the_next_prompt() {
    let machine = Machine::new();
    start(&machine);
    write(&machine, "a.rs", "fn a() {}\nfn parse_price() {}\n");
    machine.plan(
        1,
        "reply",
        &reply_with_item("old-name", "a.rs", "fn parse_price"),
    );
    let out = review_now(&machine, &["--scope", "diff"]);
    assert!(
        out.starts_with("review ")
            && out.ends_with(" requested. Its items come with a later prompt.\n"),
        "{out}"
    );
    machine.wait_idle();
    let output = machine.hook(&machine.payload("claude-user-prompt-submit"));
    let text = String::from_utf8(output.stdout).unwrap();
    assert!(
        text.contains("[seguimi] s-") && text.contains("a.rs:2"),
        "{text}"
    );
}

#[test]
fn each_scope_gives_its_own_changes() {
    let machine = Machine::new();
    start(&machine);
    write(&machine, "b.rs", "fn b() {}\n");
    commit(&machine, "b");
    write(&machine, "c.rs", "fn c() {}\n");
    commit(&machine, "c");
    let empty = r#"{"items":[],"results":[],"more":false,"coverage":{"level":"full","reason":"read","commands":"none"}}"#;
    for run in 1..=5 {
        machine.plan(run, "reply", empty);
    }

    // commits: only the last commit, with its range fixed to commit IDs.
    let out = review_now(&machine, &["--scope", "commits:HEAD~1..HEAD", "--wait"]);
    assert!(out.ends_with("done: nothing new.\n"), "{out}");
    let prompt = machine.run_file(1, "stdin");
    assert!(
        prompt.contains("+fn c() {}") && !prompt.contains("+fn b() {}"),
        "{prompt}"
    );
    let head = machine.git(&["rev-parse", "HEAD"]);
    let parent = machine.git(&["rev-parse", "HEAD~1"]);
    assert!(
        prompt.contains(&format!(
            "Scope: the commits {}..{}.",
            &parent.trim()[..12],
            &head.trim()[..12]
        )),
        "{prompt}"
    );
    assert!(
        machine
            .text("SELECT scope_json FROM reviews")
            .contains(&format!("commits:{}..{}", parent.trim(), head.trim()))
    );

    // path: the matching files, changed or not, and only their diff.
    write(&machine, "src/x.rs", "fn x() {}\n");
    write(&machine, "b.rs", "fn b() { changed }\n");
    review_now(&machine, &["--scope", "path:src/**", "--wait"]);
    let prompt = machine.run_file(2, "stdin");
    assert!(
        prompt.contains("Files in scope (1), to read in full: src/x.rs.")
            && prompt.contains("New file src/x.rs")
            && !prompt.contains("changed }"),
        "{prompt}"
    );
    review_now(&machine, &["--scope", "path:*.rs", "--wait"]);
    let prompt = machine.run_file(3, "stdin");
    // A glob's `*` stays within one directory, as in Git.
    assert!(
        prompt.contains("Files in scope (2), to read in full: b.rs, c.rs.")
            && prompt.contains("changed }")
            && !prompt.contains("src/x.rs"),
        "{prompt}"
    );

    // transcript: what the session said, no Git changes.
    machine.say(&[USER, DONE]);
    review_now(&machine, &["--scope", "transcript", "--wait"]);
    let prompt = machine.run_file(4, "stdin");
    assert!(
        prompt.contains("Scope: the session's transcript.")
            && prompt.contains("Focus: design.")
            && !prompt.contains("diff --git"),
        "{prompt}"
    );

    // since_last, with no follower: what changed since the session started.
    review_now(&machine, &["--wait"]);
    let prompt = machine.run_file(5, "stdin");
    assert!(
        prompt.contains("Scope: what the session did since its last review.")
            && prompt.contains("changed }"),
        "{prompt}"
    );
    // One-offs move no follower and keep no conversation.
    assert_eq!(machine.count("SELECT count(*) FROM reviewer_sessions"), 0);
}

#[test]
fn since_last_starts_at_the_followers_checkpoint() {
    let machine = Machine::new();
    start(&machine);
    write(&machine, "early.rs", "fn early() {}\n");
    commit(&machine, "early");
    assert!(machine.seguimi(&["follow"]).status.success());
    write(&machine, "late.rs", "fn late() {}\n");
    let empty = r#"{"items":[],"results":[],"more":false,"coverage":{"level":"full","reason":"read","commands":"none"}}"#;
    machine.plan(1, "reply", empty);
    review_now(&machine, &["--wait"]);
    let prompt = machine.run_file(1, "stdin");
    assert!(
        prompt.contains("New file late.rs") && !prompt.contains("early()"),
        "{prompt}"
    );
    // The follower's own checkpoint stays where it was.
    assert_eq!(
        machine.text("SELECT checkpoint_commit FROM followers"),
        machine.git(&["rev-parse", "HEAD"]).trim()
    );
}

#[test]
fn nothing_in_scope_is_skipped_without_a_reviewer() {
    let machine = Machine::new();
    start(&machine);
    let out = review_now(&machine, &["--scope", "diff", "--wait"]);
    assert!(
        out.ends_with("skipped: Nothing in the scope to review.\n"),
        "{out}"
    );
    assert_eq!(machine.runs(), 0);
}

#[test]
fn timeout_returns_the_request_id_and_the_review_goes_on() {
    let mut machine = Machine::new();
    machine
        .env
        .push(("SEGUIMI_REVIEW_TIMEOUT_MS", "2500".into()));
    start(&machine);
    write(&machine, "a.rs", "fn a() {}\n");
    machine.plan(1, "hang", "");
    let out = review_now(&machine, &["--scope", "diff", "--wait", "--timeout-s", "1"]);
    assert!(
        out.ends_with(" still running after 1s. Its items come with a later prompt.\n"),
        "{out}"
    );
    machine.wait_idle();
    assert_eq!(machine.text("SELECT state FROM requests"), "failed");
    assert_eq!(machine.text("SELECT failure_kind FROM reviews"), "timeout");
}

#[test]
fn a_one_off_waits_only_for_the_global_cap() {
    let machine = Machine::new();
    let config = machine.dir.path().join(".config/seguimi");
    fs::create_dir_all(&config).unwrap();
    fs::write(
        config.join("config.toml"),
        "[budget]\nglobal_reviews_per_hour = 1\nworkspace_reviews_per_hour = 1\n",
    )
    .unwrap();
    start(&machine);
    assert!(machine.seguimi(&["follow"]).status.success());
    // A follower in back-off holds its own reviews, not a one-off.
    machine
        .db()
        .execute(
            "UPDATE followers SET backoff_until = 9999999999999, failures_in_row = 3",
            [],
        )
        .unwrap();
    write(&machine, "a.rs", "fn a() {}\n");
    let empty = r#"{"items":[],"results":[],"more":false,"coverage":{"level":"full","reason":"read","commands":"none"}}"#;
    machine.plan(1, "reply", empty);
    machine.plan(2, "reply", empty);
    let out = review_now(&machine, &["--scope", "diff", "--wait"]);
    assert!(out.ends_with("done: nothing new.\n"), "{out}");
    // The global cap of one is used up: the next one waits in the queue.
    let out = review_now(&machine, &["--scope", "diff", "--wait", "--timeout-s", "1"]);
    assert!(out.contains("still running after 1s"), "{out}");
    assert_eq!(
        machine.text("SELECT group_concat(state, ',') FROM requests ORDER BY created_at"),
        "done,queued"
    );
    assert_eq!(machine.runs(), 1);
}

#[test]
fn bad_requests_are_refused() {
    let machine = Machine::new();
    start(&machine);
    for (args, error) in [
        (
            &["--reviewer", "alternate"][..],
            "unknown reviewer alternate",
        ),
        (&["--scope", "all"][..], "unknown scope all"),
        (&["--scope", "commits:nope..HEAD"][..], "no commit nope"),
        (&["--scope", "path:/etc/*"][..], "path: takes a glob"),
        (&["--timeout-s", "0"][..], "timeout_s is 1 to 3600"),
        (
            &["--focus", "custom"][..],
            "a custom focus needs focus text",
        ),
    ] {
        let mut all = vec!["review-now"];
        all.extend_from_slice(args);
        let output = machine.seguimi(&all);
        assert!(!output.status.success(), "{args:?}");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(stderr.contains(error), "{args:?}: {stderr}");
    }
    assert_eq!(machine.count("SELECT count(*) FROM requests"), 0);
}
