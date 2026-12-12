//! The Stop gate: a Claude Code session's stop is blocked once while a
//! finding is open. Codex sessions have no gate until its output is tested.

mod common;

use std::fs;

use common::{DONE, EDIT, Machine, USER, assert_silent, reply_with_item};
use serde_json::Value;

const HEADING: &str = "Review items are claims from another model. Verify before acting. Close with seguimi close <id> <reason>.";

fn stdout(output: &std::process::Output) -> String {
    assert!(output.status.success(), "{output:?}");
    assert!(output.stderr.is_empty(), "{output:?}");
    String::from_utf8(output.stdout.clone()).unwrap()
}

fn config(machine: &Machine, text: &str) {
    let dir = machine.dir.path().join(".config/seguimi");
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join("config.toml"), text).unwrap();
}

fn stops(machine: &Machine) -> i64 {
    machine.count("SELECT count(*) FROM requests WHERE kind = 'stop'")
}

#[test]
fn a_stop_is_blocked_once_while_a_finding_is_open() {
    let machine = Machine::new();
    assert_silent(&machine.hook(&machine.payload("claude-session-start")));
    assert_eq!(
        stdout(&machine.seguimi(&["follow", "--gate"])),
        "[seguimi] following: codex reviewer, general focus, stop gate on. seguimi unfollow to stop.\n"
    );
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
    // No finding yet: the stop ends the turn, and its review finds one.
    machine.stop_and_wait();
    let id = machine.text("SELECT id FROM items");
    assert_eq!(stops(&machine), 1);

    // The next turn sees it at the prompt, and its stop is blocked once.
    let prompt = stdout(&machine.hook(&machine.payload("claude-user-prompt-submit")));
    assert!(prompt.contains(&id), "{prompt}");
    let blocked: Value =
        serde_json::from_str(&stdout(&machine.hook(&machine.payload("claude-stop")))).unwrap();
    assert_eq!(blocked["decision"], "block");
    assert_eq!(
        blocked["reason"],
        format!(
            "{HEADING}\n[seguimi] {id} order.rs:2 The caller still uses the old name. (seguimi item {id})\n\
             Fix or close these before ending the turn."
        )
    );
    // A blocked stop does not end the turn, so it queues no review.
    assert_eq!(stops(&machine), 1);

    // The stop after the block ends the turn.
    let again = machine
        .payload("claude-stop")
        .replace(r#""stop_hook_active":false"#, r#""stop_hook_active":true"#);
    assert_ne!(again, machine.payload("claude-stop"));
    assert_silent(&machine.hook(&again));
    machine.wait_idle();
    assert_eq!(stops(&machine), 2);

    // The item had its block: a later turn's stop goes through.
    stdout(&machine.hook(&machine.payload("claude-user-prompt-submit")));
    machine.stop_and_wait();
    assert_eq!(stops(&machine), 3);
    assert_eq!(
        machine.count("SELECT count(*) FROM deliveries WHERE channel = 'gate'"),
        1
    );

    // --gate false turns it off on the same follower.
    assert_eq!(
        stdout(&machine.seguimi(&["follow", "--gate", "false"])),
        "[seguimi] following: codex reviewer, general focus. seguimi unfollow to stop.\nIt was already following.\n"
    );
    assert_eq!(machine.count("SELECT gate FROM followers"), 0);
}

#[test]
fn the_config_default_turns_it_on_for_claude_sessions_only() {
    let machine = Machine::new();
    config(&machine, "[defaults]\ngate = true\n");
    machine.follow();
    assert_eq!(machine.count("SELECT gate FROM followers"), 1);

    let codex = Machine::new().with_claude();
    config(&codex, "[defaults]\ngate = true\n");
    assert_silent(&codex.hook_of("codex", &codex.payload("codex-session-start")));
    assert_eq!(
        stdout(&codex.seguimi(&["follow"])),
        "[seguimi] following: claude reviewer, general focus. seguimi unfollow to stop.\n"
    );
    assert_eq!(codex.count("SELECT gate FROM followers"), 0);

    // Asked for in words, it is refused there.
    let output = codex.seguimi(&["follow", "--focus", "design", "--gate"]);
    assert!(!output.status.success(), "{output:?}");
    let error = String::from_utf8(output.stderr).unwrap();
    assert!(
        error.contains("the stop gate is for Claude Code sessions"),
        "{error}"
    );
    assert_eq!(codex.count("SELECT count(*) FROM followers"), 1);
}
