//! The rules of the items lifecycle, one test each. The reviewer is the fake
//! `codex`, told what to answer for each review.

mod common;

use std::fs;

use common::{DONE, Machine, SESSION, USER, assert_silent};
use serde_json::json;

/// A repository with `src/order.rs`, followed, with a first turn said.
fn followed() -> Machine {
    let machine = Machine::new();
    fs::create_dir_all(machine.repo().join("src")).unwrap();
    fs::write(
        machine.repo().join("src/order.rs"),
        "fn total() {\n    parse_price();\n}\n",
    )
    .unwrap();
    fs::write(
        machine.repo().join("src/cache.rs"),
        "let cached = prices.get(id);\n",
    )
    .unwrap();
    machine.git(&["add", "."]);
    machine.git(&["commit", "-q", "-m", "order"]);
    // The turns here edit nothing, which an auto follower would review as
    // design. These tests are about items, so the focus is fixed.
    assert_silent(&machine.hook(&machine.payload("claude-session-start")));
    assert!(
        machine
            .seguimi(&["follow", "--focus", "general"])
            .status
            .success()
    );
    machine.say(&[USER]);
    machine
}

fn item(name: &str, file: &str, quote: &str) -> serde_json::Value {
    json!({
        "kind": "finding",
        "title": format!("Point {name}."),
        "detail": "What is wrong.",
        "location": {"file": file, "line": 2, "heading": null, "turn": null},
        "quote": quote,
        "fingerprint": name,
    })
}

fn result(id: &str, status: &str, evidence: Option<&str>) -> serde_json::Value {
    json!({"id": id, "status": status, "evidence": evidence})
}

fn reply(items: &[serde_json::Value], results: &[serde_json::Value]) -> String {
    json!({
        "items": items,
        "results": results,
        "more": false,
        "coverage": {"level": "full", "reason": "read the files", "commands": "ran"},
    })
    .to_string()
}

/// One review with this reply. Returns the outcome.
fn review(machine: &Machine, reply: &str) -> String {
    let number = machine.runs() + 1;
    machine.plan(number, "reply", reply);
    machine.say(&[DONE]);
    machine.stop_and_wait();
    assert_eq!(machine.runs(), number, "the review did not run");
    machine.text("SELECT outcome FROM reviews ORDER BY started_at DESC, rowid DESC LIMIT 1")
}

fn state(machine: &Machine, id: &str) -> String {
    machine.text(&format!(
        "SELECT state || ' ' || coalesce(close_reason, '-') || ' ' || coalesce(closed_by, '-')
         FROM items WHERE id = '{id}'"
    ))
}

fn last_warnings(machine: &Machine) -> String {
    machine.text(
        "SELECT coalesce(warnings_json, '') FROM reviews ORDER BY started_at DESC, rowid DESC LIMIT 1",
    )
}

/// The ID of the item with this fingerprint name that was raised last.
fn id_of(machine: &Machine, name: &str) -> String {
    machine.text(&format!(
        "SELECT id FROM items WHERE fingerprint = 'general:{name}' ORDER BY created_at DESC LIMIT 1"
    ))
}

fn raised(machine: &Machine) -> String {
    let first = item("broken-caller", "src/order.rs", "parse_price();");
    assert_eq!(review(machine, &reply(&[first], &[])), "items");
    id_of(machine, "broken-caller")
}

#[test]
fn fixed_with_evidence_closes_the_item_for_the_reviewer() {
    let machine = followed();
    let id = raised(&machine);
    review(
        &machine,
        &reply(
            &[],
            &[result(
                &id,
                "fixed",
                Some("order.rs:2 now calls parse_amount()"),
            )],
        ),
    );
    assert!(
        machine
            .run_file(2, "stdin")
            .contains(&format!("Yours:\n- {id} "))
    );
    assert_eq!(state(&machine, &id), "closed fixed reviewer");
    assert_eq!(
        machine.text(&format!(
            "SELECT close_evidence FROM items WHERE id = '{id}'"
        )),
        "order.rs:2 now calls parse_amount()"
    );
    let detail = machine.seguimi(&["item", &id]);
    let detail = String::from_utf8(detail.stdout).unwrap();
    assert!(
        detail.contains("Closed by the reviewer. Evidence: order.rs:2 now calls parse_amount()"),
        "{detail}"
    );
}

#[test]
fn still_open_cant_tell_and_fixed_without_evidence_change_nothing() {
    let machine = followed();
    let id = raised(&machine);
    for answer in [
        result(&id, "still_open", None),
        result(&id, "cant_tell", None),
        result(&id, "fixed", None),
        result(&id, "fixed", Some("  ")),
    ] {
        review(&machine, &reply(&[], &[answer]));
        assert_eq!(state(&machine, &id), "open - -");
    }
    assert_eq!(
        machine.count(&format!(
            "SELECT quote_missing FROM items WHERE id = '{id}'"
        )),
        0
    );
}

#[test]
fn a_result_for_an_item_of_another_follower_is_ignored() {
    let machine = followed();
    // A second session follows the same repository and raises an item.
    let other = "1f6b2a1e-3c4d-4e5f-8a9b-0c1d2e3f4a5b";
    assert!(
        machine
            .hook(&machine.payload_for("claude-session-start", other))
            .status
            .success()
    );
    let output = machine.seguimi(&["follow", "--session", other, "--provider", "claude"]);
    assert!(output.status.success(), "{output:?}");
    let id = raised(&machine);
    assert_eq!(
        machine.text(&format!(
            "SELECT f.session_id FROM items i JOIN followers f ON f.id = i.follower_id WHERE i.id = '{id}'"
        )),
        SESSION
    );
    // Ending a turn of the other session runs its own reviewer.
    machine.plan(
        2,
        "reply",
        &reply(&[], &[result(&id, "fixed", Some("it is fixed"))]),
    );
    machine.say(&[DONE]);
    assert!(
        machine
            .hook(&machine.payload_for("claude-stop", other))
            .status
            .success()
    );
    machine.wait_idle();
    assert_eq!(machine.runs(), 2);
    // That reviewer saw the item as someone else's, and its answer changed nothing.
    assert!(
        machine
            .run_file(2, "stdin")
            .contains(&format!("Open from other reviewers:\n- {id} "))
    );
    assert_eq!(state(&machine, &id), "open - -");
    assert!(last_warnings(&machine).contains(&format!(
        "Ignored a result for {id}, which is not an open item of this follower."
    )));
}

#[test]
fn an_item_whose_file_is_gone_is_stale() {
    let machine = followed();
    let id = raised(&machine);
    fs::remove_file(machine.repo().join("src/order.rs")).unwrap();
    review(&machine, &reply(&[], &[]));
    assert_eq!(state(&machine, &id), "closed stale reviewer");
    assert_eq!(
        machine.text(&format!("SELECT close_note FROM items WHERE id = '{id}'")),
        "The file is gone."
    );
}

#[test]
fn an_item_whose_quote_is_gone_is_stale_after_two_reviews_that_cannot_tell() {
    let machine = followed();
    let id = raised(&machine);
    // The quote is gone; the first review cannot tell, the second says it is
    // still open, which starts the count again.
    fs::write(
        machine.repo().join("src/order.rs"),
        "fn total() {\n    parse_cost();\n}\n",
    )
    .unwrap();
    review(&machine, &reply(&[], &[result(&id, "cant_tell", None)]));
    assert_eq!(state(&machine, &id), "open - -");
    review(&machine, &reply(&[], &[result(&id, "still_open", None)]));
    assert_eq!(state(&machine, &id), "open - -");
    // Two in a row: one that cannot tell, one with no answer at all.
    review(&machine, &reply(&[], &[result(&id, "cant_tell", None)]));
    assert_eq!(state(&machine, &id), "open - -");
    review(&machine, &reply(&[], &[]));
    assert_eq!(state(&machine, &id), "closed stale reviewer");

    // A quote that is still there, in other whitespace, keeps the item.
    let machine = followed();
    let id = raised(&machine);
    fs::write(
        machine.repo().join("src/order.rs"),
        "fn total() {\n    parse_price();   \n}\n",
    )
    .unwrap();
    review(&machine, &reply(&[], &[]));
    review(&machine, &reply(&[], &[]));
    assert_eq!(state(&machine, &id), "open - -");
}

#[test]
fn a_point_raised_again_after_its_fix_is_a_regression() {
    let machine = followed();
    let old = raised(&machine);
    review(
        &machine,
        &reply(&[], &[result(&old, "fixed", Some("calls parse_amount()"))]),
    );
    assert_eq!(state(&machine, &old), "closed fixed reviewer");
    // The fix is gone. The point comes back under another name, with the same
    // quote and file.
    review(
        &machine,
        &reply(
            &[item(
                "caller-broken-again",
                "src/order.rs",
                "parse_price();",
            )],
            &[],
        ),
    );
    let new = id_of(&machine, "caller-broken-again");
    assert_ne!(new, old);
    assert_eq!(state(&machine, &new), "open - -");
    assert_eq!(
        machine.text(&format!(
            "SELECT regression_of FROM items WHERE id = '{new}'"
        )),
        old
    );
    let output = machine.hook(&machine.payload("claude-user-prompt-submit"));
    let said = String::from_utf8(output.stdout).unwrap();
    assert!(
        said.contains(&format!(
            "[seguimi] {new} src/order.rs:2 regression of {old}: Point caller-broken-again. (seguimi item {new})"
        )),
        "{said}"
    );
    let detail = String::from_utf8(machine.seguimi(&["item", &new]).stdout).unwrap();
    assert!(detail.contains(&format!(
        "A regression of {old}, which was closed as fixed."
    )));
}

#[test]
fn a_point_deferred_as_not_now_is_held_back_for_a_day() {
    let machine = followed();
    let old = raised(&machine);
    let output = machine.seguimi(&["close", &old, "not_now"]);
    assert!(output.status.success(), "{output:?}");
    let again = || item("broken-caller", "src/order.rs", "parse_price();");
    assert_eq!(review(&machine, &reply(&[again()], &[])), "empty");
    assert!(last_warnings(&machine).contains(&format!(
        "Dropped an item that {old} deferred as not_now less than a day ago: Point broken-caller."
    )));
    assert_eq!(machine.count("SELECT count(*) FROM items"), 1);
    // A day later the same point is raised as new.
    machine
        .db()
        .execute("UPDATE items SET closed_at = closed_at - 86400000", [])
        .unwrap();
    assert_eq!(review(&machine, &reply(&[again()], &[])), "items");
    let new = id_of(&machine, "broken-caller");
    assert_ne!(new, old);
    assert_eq!(
        machine.text(&format!(
            "SELECT coalesce(regression_of, '-') FROM items WHERE id = '{new}'"
        )),
        "-"
    );
}

#[test]
fn an_open_point_is_known_by_either_fingerprint() {
    let machine = followed();
    let id = raised(&machine);
    // The same name at another place, and the same quote and file under
    // another name, are both the open item.
    let same_name = item("broken-caller", "src/cache.rs", "prices.get(id)");
    let same_quote = item("old-name-in-caller", "src/order.rs", "parse_price();");
    assert_eq!(
        review(&machine, &reply(&[same_name, same_quote], &[])),
        "empty"
    );
    assert_eq!(machine.count("SELECT count(*) FROM items"), 1);
    // Another quote under another name is a new point.
    review(
        &machine,
        &reply(
            &[item("stale-cache", "src/cache.rs", "prices.get(id)")],
            &[],
        ),
    );
    assert_eq!(
        machine.count("SELECT count(*) FROM items WHERE state = 'open'"),
        2
    );
    assert_eq!(state(&machine, &id), "open - -");
}

#[test]
fn a_closed_item_is_not_reopened() {
    let machine = followed();
    let id = raised(&machine);
    assert!(machine.seguimi(&["close", &id, "stale"]).status.success());
    let output = machine.seguimi(&["close", &id, "fixed"]);
    assert_eq!(output.status.code(), Some(1));
    // A stale item that comes back is a new item, not a regression.
    review(
        &machine,
        &reply(
            &[item("broken-caller", "src/order.rs", "parse_price();")],
            &[],
        ),
    );
    let new = id_of(&machine, "broken-caller");
    assert_ne!(new, id);
    assert_eq!(state(&machine, &id), "closed stale agent");
    assert_eq!(
        machine.text(&format!(
            "SELECT coalesce(regression_of, '-') FROM items WHERE id = '{new}'"
        )),
        "-"
    );
}
