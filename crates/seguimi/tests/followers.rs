//! Several followers on one session, and which provider reviews.

mod common;

use std::fs;

use common::{DONE, Machine, USER, assert_silent, reply_with_item};

fn start(machine: &Machine) {
    assert_silent(&machine.hook(&machine.payload("claude-session-start")));
}

fn follow(machine: &Machine, args: &[&str]) -> String {
    let mut all = vec!["follow"];
    all.extend_from_slice(args);
    let output = machine.seguimi(&all);
    assert!(output.status.success(), "{output:?}");
    String::from_utf8(output.stdout).unwrap()
}

/// Reviews of the session, oldest first: provider, focus, fresh.
fn reviews(machine: &Machine) -> String {
    machine.text(
        "SELECT group_concat(r, ', ') FROM (SELECT reviewer_provider || ' ' || focus || ' '
           || fresh AS r FROM reviews WHERE outcome != 'skipped' ORDER BY started_at, id)",
    )
}

fn edit(machine: &Machine, file: &str) {
    let path = machine.repo().join(file);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    let old = fs::read_to_string(&path).unwrap_or_default();
    fs::write(&path, format!("{old}one more line\n")).unwrap();
    machine.say(&[USER, DONE]);
}

#[test]
fn two_followers_review_one_after_the_other_after_one_turn() {
    let machine = Machine::new().with_claude();
    start(&machine);
    assert_eq!(
        follow(&machine, &[]),
        "[seguimi] following: codex reviewer, general focus. seguimi unfollow to stop.\n"
    );
    assert_eq!(
        follow(
            &machine,
            &[
                "--focus",
                "writing",
                "--reviewer",
                "claude",
                "--label",
                "docs"
            ]
        ),
        "[seguimi] following (docs): claude reviewer, writing focus. seguimi unfollow to stop.\n"
    );
    assert_eq!(
        machine.text("SELECT group_concat(stagger_ms, ',') FROM followers"),
        "0,20000"
    );
    // A short stagger, for the test.
    machine
        .db()
        .execute(
            "UPDATE followers SET stagger_ms = 300 WHERE stagger_ms > 0",
            [],
        )
        .unwrap();
    edit(&machine, "src/lib.rs");
    machine.plan_of(
        "claude",
        1,
        "reply",
        &reply_with_item("stale-docs", "README.md", "fixture"),
    );
    machine.stop_and_wait();
    assert_eq!(reviews(&machine), "codex general 1, claude writing 1");
    // The second started after the first ended: one at a time per session.
    assert_eq!(
        machine.count(
            "SELECT count(*) FROM reviews a, reviews b
             WHERE a.reviewer_provider = 'codex' AND b.reviewer_provider = 'claude'
               AND b.started_at >= a.ended_at"
        ),
        1
    );
    // The docs item carries its follower's label.
    let output = machine.hook(&machine.payload("claude-user-prompt-submit"));
    let printed = String::from_utf8(output.stdout).unwrap();
    assert!(printed.contains(" (docs) README.md:1 "), "{printed}");
}

#[test]
fn alternate_takes_turns_resumes_each_and_dedupes_across_providers() {
    let machine = Machine::new().with_claude();
    start(&machine);
    assert_eq!(
        follow(&machine, &["--reviewer", "alternate"]),
        "[seguimi] following: claude and codex reviewers taking turns, general focus. seguimi unfollow to stop.\n"
    );
    // Codex names the point one way, Claude another, with the same quote.
    machine.plan(
        1,
        "reply",
        &reply_with_item("old-price", "README.md", "fixture"),
    );
    machine.plan_of(
        "claude",
        1,
        "reply",
        &reply_with_item("stale-price-cache", "README.md", "fixture"),
    );
    for _ in 0..4 {
        edit(&machine, "src/lib.rs");
        machine.stop_and_wait();
    }
    assert_eq!(
        reviews(&machine),
        "codex general 1, claude general 1, codex general 0, claude general 0"
    );
    assert_eq!(machine.runs(), 2);
    assert_eq!(machine.runs_of("claude"), 2);
    // Each provider continues its own conversation.
    assert_eq!(
        machine.run_file(2, "resume").trim(),
        "10000000-0000-4000-8000-000000000001"
    );
    assert_eq!(
        machine.run_file_of("claude", 2, "resume").trim(),
        "30000000-0000-4000-8000-000000000001"
    );
    assert_eq!(machine.count("SELECT count(*) FROM items"), 1);
}

#[test]
fn a_new_model_starts_a_new_conversation() {
    let machine = Machine::new();
    start(&machine);
    follow(&machine, &[]);
    edit(&machine, "src/lib.rs");
    machine.stop_and_wait();
    edit(&machine, "src/lib.rs");
    machine.stop_and_wait();
    assert!(!machine.run_file(2, "resume").trim().is_empty());
    let config = machine.dir.path().join(".config/seguimi");
    fs::create_dir_all(&config).unwrap();
    fs::write(
        config.join("config.toml"),
        "[reviewer.codex]\nmodel = \"gpt-other\"\n",
    )
    .unwrap();
    edit(&machine, "src/lib.rs");
    machine.stop_and_wait();
    assert_eq!(machine.run_file(3, "resume").trim(), "");
    assert_eq!(
        reviews(&machine),
        "codex general 1, codex general 0, codex general 1"
    );
}

#[test]
fn fallback_same_lets_the_host_provider_review_when_the_other_is_missing() {
    let machine = Machine::new().with_claude();
    fs::remove_file(machine.bin().join("codex")).unwrap();
    start(&machine);
    follow(&machine, &[]);
    let config = machine.dir.path().join(".config/seguimi");
    fs::create_dir_all(&config).unwrap();
    fs::write(
        config.join("config.toml"),
        "[defaults]\nfallback = \"same\"\n",
    )
    .unwrap();
    edit(&machine, "src/lib.rs");
    machine.stop_and_wait();
    assert_eq!(reviews(&machine), "claude general 1");
    assert_eq!(machine.text("SELECT state FROM followers"), "active");
    let warnings = machine.text("SELECT warnings_json FROM reviews");
    assert!(warnings.contains("The codex reviewer is"), "{warnings}");

    // Without it, the follower pauses (2.4).
    fs::write(config.join("config.toml"), "").unwrap();
    edit(&machine, "src/lib.rs");
    machine.stop_and_wait();
    assert_eq!(
        machine.text(
            "SELECT outcome || ' ' || failure_kind FROM reviews ORDER BY started_at DESC LIMIT 1"
        ),
        "failed missing_cli"
    );
}

#[test]
fn follower_tables_in_config_follow_with_each() {
    let machine = Machine::new();
    fs::write(
        machine.repo().join(".seguimi.toml"),
        "[follow]\nenabled = true\n\n[[follower]]\nfocus = \"auto\"\n\n[[follower]]\nfocus = \"writing\"\nreviewer = \"claude\"\nlabel = \"docs\"\n",
    )
    .unwrap();
    let output = machine.hook(&machine.payload("claude-session-start"));
    assert_eq!(
        String::from_utf8(output.stdout).unwrap(),
        "[seguimi] following: codex reviewer, general focus. seguimi unfollow to stop.\n\
         [seguimi] following (docs): claude reviewer, writing focus. seguimi unfollow to stop.\n"
    );
    assert_eq!(
        machine.text(
            "SELECT group_concat(focus || ' ' || reviewer || ' ' || coalesce(label, '-'), ', ')
             FROM followers"
        ),
        "general opposite -, writing claude docs"
    );
}

#[test]
fn bad_reviewer_or_label_is_refused() {
    let machine = Machine::new();
    start(&machine);
    for args in [
        &["follow", "--reviewer", "gemini"][..],
        &["follow", "--label", "two words"],
    ] {
        assert!(!machine.seguimi(args).status.success());
    }
    assert_eq!(machine.count("SELECT count(*) FROM followers"), 0);
}
