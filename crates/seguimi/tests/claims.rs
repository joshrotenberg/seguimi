//! Claimed fixes: an agent's `fixed` close waits for the item's reviewer,
//! which confirms it with evidence or finds it still open.

mod common;

use std::fs;

use common::{DONE, EDIT, Machine, USER, assert_silent, reply_with_item};

const HEADING: &str = "Review items are claims from another model. Verify before acting. Close with seguimi close <id> <reason>.";

fn stdout(output: &std::process::Output) -> String {
    assert!(output.status.success(), "{output:?}");
    String::from_utf8(output.stdout.clone()).unwrap()
}

/// A followed session with one open finding, which the agent then claims
/// fixed.
fn claimed() -> (Machine, String) {
    let machine = Machine::new();
    machine.follow();
    fs::write(
        machine.repo().join("order.rs"),
        "fn total() {\n    parse_price();\n}\n",
    )
    .unwrap();
    machine.say(&[USER, EDIT, DONE]);
    machine.plan(
        1,
        "reply",
        &reply_with_item("broken caller", "order.rs", "parse_price();"),
    );
    machine.stop_and_wait();
    let id = machine.text("SELECT id FROM items");
    let prompt = stdout(&machine.hook(&machine.payload("claude-user-prompt-submit")));
    assert!(prompt.contains(&id), "{prompt}");
    assert_eq!(
        stdout(&machine.seguimi(&["close", &id, "fixed", "--note", "Renamed the call."])),
        format!("claimed {id} fixed. Its reviewer confirms it at its next review.\n")
    );
    assert_eq!(machine.text("SELECT state FROM items"), "claimed");
    (machine, id)
}

/// The next turn: the agent's fix, and a review that answers `result` about
/// the item.
fn next_review(machine: &Machine, id: &str, status: &str, evidence: &str) {
    fs::write(
        machine.repo().join("order.rs"),
        "fn total() {\n    parse_amount();\n}\n",
    )
    .unwrap();
    machine.say(&[USER, EDIT, DONE]);
    machine.plan(
        2,
        "reply",
        &format!(
            r#"{{"items":[],"results":[{{"id":"{id}","status":"{status}","evidence":{evidence}}}],"more":false,"coverage":{{"level":"full","reason":"read order.rs","commands":"ran"}}}}"#
        ),
    );
    machine.stop_and_wait();
    let input = machine.run_file(2, "stdin");
    assert!(
        input.contains(&format!(
            "- {id} [general:broken-caller] order.rs:2 The caller still uses the old name. (the agent says it fixed this: fixed with evidence, or still_open)"
        )),
        "{input}"
    );
}

#[test]
fn the_reviewer_confirms_a_claimed_fix_with_evidence() {
    let (machine, id) = claimed();
    // A claim is not shown again, reminded or counted as open.
    assert_eq!(
        stdout(&machine.hook(&machine.payload("claude-user-prompt-submit"))),
        ""
    );
    let status = stdout(&machine.seguimi(&["status"]));
    assert!(
        status.contains("  open 0 findings, 0 notes, 1 claimed fixed; 0 suppressions here"),
        "{status}"
    );
    next_review(
        &machine,
        &id,
        "fixed",
        r#""order.rs:2 now calls parse_amount()""#,
    );
    assert_eq!(
        machine.text(
            "SELECT state || ' ' || close_reason || ' ' || closed_by || ' ' || close_note || ' / ' || close_evidence FROM items"
        ),
        "closed fixed reviewer Renamed the call. / order.rs:2 now calls parse_amount()"
    );
    let log = stdout(&machine.seguimi(&["log"]));
    assert!(
        log.contains(&format!(" claimed {id} note=Renamed the call.")),
        "{log}"
    );
    assert!(log.contains(&format!(" closed {id} review ")), "{log}");
    assert!(log.contains("reason=fixed by=reviewer"), "{log}");
}

#[test]
fn a_claim_the_reviewer_finds_still_open_is_open_and_shown_again_once() {
    let (machine, id) = claimed();
    next_review(
        &machine,
        &id,
        "still_open",
        r#""helpers.rs:9 still calls parse_price()""#,
    );
    assert_eq!(
        machine.text("SELECT state || ' ' || reopened || ' ' || reopen_note FROM items"),
        "open 1 helpers.rs:9 still calls parse_price()"
    );
    assert_eq!(
        stdout(&machine.hook(&machine.payload("claude-user-prompt-submit"))),
        format!(
            "{HEADING}\n[seguimi] {id} order.rs:2 still open after the claimed fix: The caller still uses the old name. (seguimi item {id})\n"
        )
    );
    assert_eq!(
        stdout(&machine.hook(&machine.payload("claude-user-prompt-submit"))),
        ""
    );
    let detail = stdout(&machine.seguimi(&["item", &id]));
    assert!(
        detail.contains(
            "\nReopened: a reviewer found the claimed fix still open. helpers.rs:9 still calls parse_price()\n"
        ),
        "{detail}"
    );
    let stats = stdout(&machine.seguimi(&["stats", "--json"]));
    let stats: serde_json::Value = serde_json::from_str(&stats).unwrap();
    assert_eq!(stats["rows"][0]["reopened"], 1);
    assert_eq!(stats["rows"][0]["open"], 1);
}

#[test]
fn a_claim_stays_while_the_reviewer_cannot_tell() {
    let (machine, id) = claimed();
    next_review(&machine, &id, "cant_tell", "null");
    assert_eq!(machine.text("SELECT state FROM items"), "claimed");
    // A person may still close it for good.
    machine
        .db()
        .execute("UPDATE sessions SET host_pid = 1, host_start = 1", [])
        .unwrap();
    assert_eq!(
        stdout(&machine.seguimi(&["close", &id, "fixed"])),
        format!("closed {id} (fixed)\n")
    );
    assert_eq!(
        machine.text("SELECT state || ' ' || closed_by FROM items"),
        "closed human"
    );
}

#[test]
fn a_humans_fix_is_final_and_a_claim_stands_without_a_reviewer() {
    // A person's fixed close is final at once.
    let machine = Machine::new();
    machine.follow();
    fs::write(
        machine.repo().join("order.rs"),
        "fn total() {\n    parse_price();\n}\n",
    )
    .unwrap();
    machine.say(&[USER, EDIT, DONE]);
    machine.plan(
        1,
        "reply",
        &reply_with_item("broken caller", "order.rs", "parse_price();"),
    );
    machine.stop_and_wait();
    let id = machine.text("SELECT id FROM items");
    let db = machine.db();
    db.execute("UPDATE sessions SET host_pid = 1, host_start = 1", [])
        .unwrap();
    stdout(&machine.seguimi(&["close", &id, "fixed"]));
    assert_eq!(
        machine.text("SELECT state || ' ' || closed_by FROM items"),
        "closed human"
    );

    // Unfollowing leaves no reviewer to confirm a claim, so it stands.
    let (machine, _) = claimed();
    assert!(machine.seguimi(&["unfollow"]).status.success());
    assert_eq!(
        machine.text("SELECT state || ' ' || close_reason || ' ' || closed_by FROM items"),
        "closed fixed agent"
    );
    assert_silent(&machine.hook(&machine.payload("claude-user-prompt-submit")));
}
