//! A point closed as wrong is suppressed: the fake reviewer raises it again
//! and it is never delivered, until a person removes the suppression. And a
//! follower with wrong closes in a row slows down.

mod common;

use common::{DONE, Machine, USER, assert_silent, reply_with_item};
use serde_json::Value;

const QUOTE: &str = "parse_price();";

fn raise(machine: &Machine, run: usize, name: &str, quote: &str) {
    machine.plan(run, "reply", &reply_with_item(name, "a.rs", quote));
    machine.say(&[DONE]);
    machine.stop_and_wait();
}

fn prompt(machine: &Machine) -> String {
    let output = machine.hook(&machine.payload("claude-user-prompt-submit"));
    String::from_utf8(output.stdout).unwrap()
}

#[test]
fn a_suppressed_point_is_never_delivered_again() {
    let machine = Machine::new();
    assert_silent(&machine.hook(&machine.payload("claude-session-start")));
    let output = machine.seguimi(&["follow", "--focus", "general"]);
    assert!(output.status.success(), "{output:?}");
    machine.say(&[USER]);
    raise(&machine, 1, "broken-caller", QUOTE);
    let id = machine.text("SELECT id FROM items");
    assert!(prompt(&machine).contains(&id));

    let output = machine.seguimi(&["close", &id, "wrong", "--note", "The caller is generated."]);
    assert!(output.status.success(), "{output:?}");
    let output = machine.seguimi(&["suppressions", "--json"]);
    let listed: Value = serde_json::from_slice(&output.stdout).unwrap();
    let suppression = listed["suppressions"][0]["id"].as_str().unwrap().to_owned();
    assert_eq!(listed["suppressions"][0]["source_item"], id.as_str());
    assert_eq!(
        listed["suppressions"][0]["note"],
        "The caller is generated."
    );
    let text = String::from_utf8(machine.seguimi(&["suppressions"]).stdout).unwrap();
    assert_eq!(
        text,
        format!(
            "{suppression} general a.rs:2 The caller still uses the old name. (from {id}): \
             The caller is generated.\n"
        )
    );

    // The same name, then the same quote under another name.
    raise(&machine, 2, "broken-caller", "something else");
    raise(&machine, 3, "stale-call", QUOTE);
    assert_eq!(machine.count("SELECT count(*) FROM items"), 1);
    assert_eq!(
        machine.text("SELECT group_concat(suppressed) FROM reviews"),
        "0,1,1"
    );
    assert_eq!(
        machine.text("SELECT group_concat(outcome) FROM reviews"),
        "items,empty,empty"
    );
    assert_silent(&machine.hook(&machine.payload("claude-user-prompt-submit")));
    let body = machine.run_file(3, "stdin");
    assert!(
        body.contains("Closed as wrong; do not raise these again:\n- [general:broken-caller]"),
        "{body}"
    );

    // Not from inside the session.
    let output = machine.seguimi(&["unsuppress", &suppression]);
    assert!(!output.status.success());
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("unsuppress is for a person"),
        "{output:?}"
    );
    assert_eq!(
        machine.count("SELECT count(*) FROM suppressions WHERE removed_at IS NULL"),
        1
    );

    // As a person removes it, the point is raised again.
    machine
        .db()
        .execute("UPDATE suppressions SET removed_at = 1", [])
        .unwrap();
    raise(&machine, 4, "broken-caller", QUOTE);
    let new = machine.text("SELECT id FROM items WHERE state = 'open'");
    assert_ne!(new, id);
    assert!(prompt(&machine).contains(&new));
}

#[test]
fn three_wrong_closes_slow_the_follower_down_until_a_fix() {
    let machine = Machine::new();
    assert_silent(&machine.hook(&machine.payload("claude-session-start")));
    let output = machine.seguimi(&["follow", "--focus", "general", "--trigger-tools", "1"]);
    assert!(output.status.success(), "{output:?}");
    machine.say(&[USER]);
    // The first review raises one more point, which stays open while its
    // quote is in the file.
    std::fs::write(machine.repo().join("b.rs"), "call_keep();\n").unwrap();
    let one = reply_with_item("one", "a.rs", "call_one();");
    let keep = reply_with_item("keep", "b.rs", "call_keep();");
    let item = |reply: &str| {
        let value: Value = serde_json::from_str(reply).unwrap();
        value["items"][0].to_string()
    };
    let both = one.replacen(
        &format!("[{}]", item(&one)),
        &format!("[{},{}]", item(&one), item(&keep)),
        1,
    );
    machine.plan(1, "reply", &both);
    machine.say(&[DONE]);
    machine.stop_and_wait();
    let open = |name: &str| {
        machine.text(&format!(
            "SELECT id FROM items WHERE state = 'open' AND fingerprint = 'general:{name}'"
        ))
    };
    let wrong = |name: &str| {
        let output = machine.seguimi(&["close", &open(name), "wrong", "--note", "Intended."]);
        assert!(output.status.success(), "{output:?}");
    };
    wrong("one");
    raise(&machine, 2, "two", "call_two();");
    wrong("two");
    raise(&machine, 3, "three", "call_three();");
    wrong("three");
    assert_eq!(machine.count("SELECT wrong_streak FROM followers"), 3);

    // A tool call no longer queues a review, and a turn end waits 20
    // minutes after the last review.
    // The call shows the open finding, which no prompt has shown yet.
    let tool = machine.payload("claude-post-tool-use");
    let output = machine.hook(&tool);
    assert!(String::from_utf8_lossy(&output.stdout).contains(&open("keep")));
    assert_eq!(
        machine.count("SELECT count(*) FROM requests WHERE state = 'queued'"),
        0
    );
    machine.say(&[DONE]);
    assert_silent(&machine.hook(&machine.payload("claude-stop")));
    let held = "SELECT count(*) FROM requests
                WHERE state = 'queued' AND not_before >=
                  (SELECT max(started_at) FROM reviews) + 20 * 60 * 1000";
    common::wait_for("the turn end to be held back", || machine.count(held) == 1);
    assert_eq!(machine.count("SELECT count(*) FROM reviews"), 3);

    // A fix ends it: the next tool call wakes the worker, and the held
    // review runs.
    let output = machine.seguimi(&["close", &open("keep"), "fixed"]);
    assert!(output.status.success(), "{output:?}");
    assert_eq!(machine.count("SELECT wrong_streak FROM followers"), 0);
    machine.plan(4, "reply", &reply_with_item("four", "c.rs", "call_four();"));
    assert_silent(&machine.hook(&tool));
    machine.wait_idle();
    assert_eq!(machine.count("SELECT count(*) FROM reviews"), 4);
}
