//! Focus: presets, auto choice per review, caller text and pinning.

mod common;

use std::fs;

use common::{DONE, Machine, USER, assert_silent};

const WRITING: &str = "The session wrote prose.";
const GENERAL: &str = "Look for wrong results,";
const DESIGN: &str = "The session edited no files:";

fn follower_focus(machine: &Machine) -> String {
    machine.text(
        "SELECT group_concat(focus || ':' || focus_pinned, ',') FROM
           (SELECT focus, focus_pinned FROM followers ORDER BY created_at)",
    )
}

fn last_review_focus(machine: &Machine) -> String {
    machine.text(
        "SELECT focus || ' ' || fresh FROM reviews WHERE outcome != 'skipped'
         ORDER BY started_at DESC, id DESC LIMIT 1",
    )
}

/// One turn that writes `file`, reviewed.
fn turn_writing(machine: &Machine, file: &str) {
    let path = machine.repo().join(file);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    let old = fs::read_to_string(&path).unwrap_or_default();
    fs::write(&path, format!("{old}one more line\n")).unwrap();
    machine.say(&[USER, DONE]);
    machine.stop_and_wait();
}

#[test]
fn an_auto_follower_switches_with_what_the_session_edited() {
    let machine = Machine::new();
    machine.follow();
    assert_eq!(follower_focus(&machine), "general:0");

    turn_writing(&machine, "README.md");
    assert_eq!(machine.runs(), 1);
    assert_eq!(follower_focus(&machine), "writing:0");
    assert_eq!(last_review_focus(&machine), "writing 1");
    let prompt = machine.run_file(1, "stdin");
    assert!(prompt.contains(WRITING), "{prompt}");
    assert!(!prompt.contains(GENERAL));

    // Still prose: the same conversation goes on.
    turn_writing(&machine, "docs/guide.txt");
    assert_eq!(last_review_focus(&machine), "writing 0");

    // Code: general, in a new conversation.
    turn_writing(&machine, "src/lib.rs");
    assert_eq!(follower_focus(&machine), "general:0");
    assert_eq!(last_review_focus(&machine), "general 1");
    assert_eq!(machine.run_file(3, "resume").trim(), "");
    assert!(machine.run_file(3, "stdin").contains(GENERAL));

    // A turn with no edits after edits keeps the focus and the conversation.
    machine.say(&[USER, DONE]);
    machine.stop_and_wait();
    assert_eq!(follower_focus(&machine), "general:0");
    assert_eq!(last_review_focus(&machine), "general 0");
}

#[test]
fn a_session_that_edits_nothing_gets_design() {
    let machine = Machine::new();
    machine.follow();
    machine.say(&[USER, DONE]);
    machine.stop_and_wait();
    assert_eq!(follower_focus(&machine), "design:0");
    assert_eq!(last_review_focus(&machine), "design 1");
    assert!(machine.run_file(1, "stdin").contains(DESIGN));
    // Its first edit moves it.
    turn_writing(&machine, "src/lib.rs");
    assert_eq!(follower_focus(&machine), "general:0");
}

#[test]
fn a_set_focus_is_pinned() {
    let machine = Machine::new();
    assert_silent(&machine.hook(&machine.payload("claude-session-start")));
    let output = machine.seguimi(&["follow", "--focus", "writing"]);
    assert_eq!(
        String::from_utf8(output.stdout).unwrap(),
        "[seguimi] following: codex reviewer, writing focus. seguimi unfollow to stop.\n"
    );
    turn_writing(&machine, "src/lib.rs");
    assert_eq!(follower_focus(&machine), "writing:1");
    assert_eq!(last_review_focus(&machine), "writing 1");
    assert!(machine.run_file(1, "stdin").contains(WRITING));
}

#[test]
fn caller_text_goes_in_the_focus_block_and_alone_is_custom() {
    let machine = Machine::new();
    assert_silent(&machine.hook(&machine.payload("claude-session-start")));
    let output = machine.seguimi(&["follow", "--focus-text", "Only the SQL in src/db."]);
    assert!(output.status.success(), "{output:?}");
    assert_eq!(follower_focus(&machine), "custom:1");
    turn_writing(&machine, "src/db.rs");
    let prompt = machine.run_file(1, "stdin");
    assert!(
        prompt.contains("The caller's focus:\n```text\nOnly the SQL in src/db.\n```\n"),
        "{prompt}"
    );
    assert!(!prompt.contains(GENERAL));

    // Bad requests fail and change nothing.
    for args in [
        &["follow", "--focus", "custom"][..],
        &["follow", "--focus", "security"],
    ] {
        assert!(!machine.seguimi(args).status.success());
    }
    assert_eq!(follower_focus(&machine), "custom:1");
}

#[test]
fn an_auto_follower_keeps_its_focus_when_a_pinned_one_has_the_new_one() {
    let machine = Machine::new();
    assert_silent(&machine.hook(&machine.payload("claude-session-start")));
    assert!(
        machine
            .seguimi(&["follow", "--focus", "writing"])
            .status
            .success()
    );
    assert!(machine.seguimi(&["follow"]).status.success());
    assert_eq!(follower_focus(&machine), "writing:1,general:0");
    // Not 20 seconds apart, for the test.
    machine
        .db()
        .execute("UPDATE followers SET stagger_ms = 0", [])
        .unwrap();
    turn_writing(&machine, "README.md");
    assert_eq!(follower_focus(&machine), "writing:1,general:0");
    // Unfollow by focus: auto names the unpinned one.
    let output = machine.seguimi(&["unfollow", "--focus", "auto"]);
    assert_eq!(
        String::from_utf8(output.stdout).unwrap(),
        "[seguimi] stopped 1 follower.\n"
    );
    assert_eq!(
        machine.text("SELECT state FROM followers WHERE focus_pinned = 1"),
        "active"
    );
}

#[test]
fn config_sets_the_focus_of_a_session_it_follows() {
    let machine = Machine::new();
    fs::write(
        machine.repo().join(".seguimi.toml"),
        "[follow]\nenabled = true\n[defaults]\nfocus = \"design\"\n",
    )
    .unwrap();
    let output = machine.hook(&machine.payload("claude-session-start"));
    assert_eq!(
        String::from_utf8(output.stdout).unwrap(),
        "[seguimi] following: codex reviewer, design focus. seguimi unfollow to stop.\n"
    );
    assert_eq!(follower_focus(&machine), "design:1");
}

#[test]
fn items_of_an_earlier_auto_focus_are_still_delivered() {
    let machine = Machine::new();
    machine.follow();
    fs::write(
        machine.repo().join("README.md"),
        "The tool needs Rust 1.40.\n",
    )
    .unwrap();
    machine.say(&[USER, DONE]);
    machine.plan(
        1,
        "reply",
        &common::reply_with_item("wrong version", "README.md", "Rust 1.40"),
    );
    machine.stop_and_wait();
    assert_eq!(machine.text("SELECT focus FROM items"), "writing");
    // The next turn edits code, so the follower is general now.
    turn_writing(&machine, "src/lib.rs");
    assert_eq!(follower_focus(&machine), "general:0");
    let output = machine.hook(&machine.payload("claude-user-prompt-submit"));
    let printed = String::from_utf8(output.stdout).unwrap();
    assert!(printed.contains("README.md:2"), "{printed}");
}
