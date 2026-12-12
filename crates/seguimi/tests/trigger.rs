//! Mid-turn reviews after a number of tool calls, and what never counts:
//! seguimi's own calls.

mod common;

use common::{DONE, Machine, USER, assert_silent};

fn start(machine: &Machine) {
    assert_silent(&machine.hook(&machine.payload("claude-session-start")));
}

fn prompt(machine: &Machine) {
    machine.hook(&machine.payload("claude-user-prompt-submit"));
}

/// A Claude `PostToolUse` of `tool` with `command`, from the recorded payload.
fn tool(machine: &Machine, name: &str, command: &str) {
    let payload = machine
        .payload("claude-post-tool-use")
        .replace(
            "\"tool_name\": \"Bash\"",
            &format!("\"tool_name\": {name:?}"),
        )
        .replace(
            "\"command\": \"echo hi\"",
            &format!("\"command\": {command:?}"),
        );
    assert_silent(&machine.hook(&payload));
}

fn requests(machine: &Machine) -> String {
    machine.text("SELECT group_concat(kind || ' ' || state, ', ') FROM requests")
}

fn calls(machine: &Machine) -> String {
    machine.text(
        "SELECT tool_calls_since_review || ' ' || turn_tool_calls || ' ' || turn_own_calls
         FROM sessions",
    )
}

#[test]
fn the_nth_tool_call_queues_a_review_of_the_running_turn() {
    let machine = Machine::new();
    start(&machine);
    assert!(
        machine
            .seguimi(&["follow", "--trigger-tools", "3"])
            .status
            .success()
    );
    prompt(&machine);
    machine.say(&[USER]);
    tool(&machine, "Bash", "echo one");
    tool(&machine, "Read", "");
    assert_eq!(requests(&machine), "");
    assert_eq!(calls(&machine), "2 2 0");
    tool(&machine, "Bash", "cargo test");
    machine.wait_idle();
    assert_eq!(requests(&machine), "tools done");
    let prompt = machine.run_file(1, "stdin");
    assert!(
        prompt.contains(
            "Trigger: the session made many tool calls since the last review. The turn is still running."
        ),
        "{prompt}"
    );
    // The count starts again after the review.
    assert_eq!(calls(&machine), "0 3 0");
    // The turn's end is reviewed as usual.
    machine.say(&[DONE]);
    machine.stop_and_wait();
    assert_eq!(requests(&machine), "tools done, stop done");
}

#[test]
fn seguimis_own_calls_never_count_and_a_turn_of_only_them_is_not_reviewed() {
    let machine = Machine::new();
    start(&machine);
    assert!(
        machine
            .seguimi(&["follow", "--trigger-tools", "1"])
            .status
            .success()
    );
    prompt(&machine);
    machine.say(&[USER]);
    tool(&machine, "mcp__seguimi__close", "");
    tool(&machine, "mcp__plugin_seguimi_seguimi__item", "");
    tool(&machine, "Bash", "seguimi close s-7k2q fixed");
    tool(
        &machine,
        "Bash",
        "/Users/me/.local/share/seguimi/bin/seguimi items",
    );
    tool(&machine, "Bash", "bash -lc 'seguimi items'");
    assert_eq!(calls(&machine), "0 0 5");
    assert_eq!(requests(&machine), "");
    // Closing items is the whole turn: no review.
    machine.say(&[DONE]);
    assert_silent(&machine.hook(&machine.payload("claude-stop")));
    assert_eq!(requests(&machine), "");

    // A command that only mentions seguimi is the session's work.
    prompt(&machine);
    tool(&machine, "Bash", "grep seguimi README.md");
    machine.wait_idle();
    assert_eq!(requests(&machine), "tools done");
}

#[test]
fn a_turn_without_tool_calls_is_still_reviewed() {
    let machine = Machine::new();
    machine.follow();
    prompt(&machine);
    machine.say(&[USER, DONE]);
    machine.stop_and_wait();
    assert_eq!(requests(&machine), "stop done");
}

#[test]
fn trigger_tools_defaults_from_config_and_can_be_off() {
    let machine = Machine::new();
    start(&machine);
    assert!(machine.seguimi(&["follow"]).status.success());
    assert_eq!(machine.count("SELECT trigger_tools FROM followers"), 15);
    assert!(
        machine
            .seguimi(&["follow", "--trigger-tools", "off"])
            .status
            .success()
    );
    assert_eq!(
        machine.text("SELECT coalesce(trigger_tools, 'off') FROM followers"),
        "off"
    );
    prompt(&machine);
    for _ in 0..20 {
        tool(&machine, "Bash", "echo hi");
    }
    assert_eq!(requests(&machine), "");
    assert!(
        !machine
            .seguimi(&["follow", "--trigger-tools", "0"])
            .status
            .success()
    );

    let machine = Machine::new();
    let config = machine.dir.path().join(".config/seguimi");
    std::fs::create_dir_all(&config).unwrap();
    std::fs::write(
        config.join("config.toml"),
        "[defaults]\ntrigger_tools = \"off\"\n",
    )
    .unwrap();
    start(&machine);
    assert!(machine.seguimi(&["follow"]).status.success());
    assert_eq!(
        machine.text("SELECT coalesce(trigger_tools, 'off') FROM followers"),
        "off"
    );
}

#[test]
fn a_subagents_tool_calls_count_for_its_session() {
    let machine = Machine::new();
    start(&machine);
    assert!(
        machine
            .seguimi(&["follow", "--trigger-tools", "2"])
            .status
            .success()
    );
    machine.say(&[USER]);
    let before = machine.text("SELECT transcript_path FROM sessions");
    let payload = machine
        .payload("claude-post-tool-use")
        .replace(
            "\"hook_event_name\"",
            "\"agent_id\": \"agent-1\", \"hook_event_name\"",
        )
        .replace(&before, "/tmp/subagent.jsonl");
    assert_silent(&machine.hook(&payload));
    assert_eq!(calls(&machine), "1 1 0");
    assert_eq!(machine.text("SELECT transcript_path FROM sessions"), before);
    // It counts, and the session's own next call starts the review.
    assert_eq!(requests(&machine), "");
    tool(&machine, "Bash", "echo hi");
    machine.wait_idle();
    assert_eq!(requests(&machine), "tools done");
}

#[test]
fn codex_tool_calls_trigger_too() {
    let machine = Machine::new().with_claude();
    assert_silent(&machine.hook_of("codex", &machine.payload("codex-session-start")));
    assert!(
        machine
            .seguimi(&[
                "follow",
                "--session",
                common::SESSION,
                "--provider",
                "codex",
                "--trigger-tools",
                "2",
            ])
            .status
            .success()
    );
    let call = |name: &str, command: &str| {
        let payload = machine
            .payload("codex-post-tool-use")
            .replace("\"TOOL\"", &format!("{name:?}"))
            .replace("\"command\":\"ls\"", &format!("\"command\":{command:?}"));
        assert_silent(&machine.hook_of("codex", &payload));
    };
    // The Codex transcript is not written here, so the work is a file.
    std::fs::write(machine.repo().join("work.rs"), "fn work() {}\n").unwrap();
    call("mcp__seguimi__close", "");
    call("shell", "seguimi items");
    assert_eq!(requests(&machine), "");
    call("shell", "ls");
    call("apply_patch", "");
    machine.wait_idle();
    assert_eq!(requests(&machine), "tools done");
    assert_eq!(machine.runs_of("claude"), 1);
}
