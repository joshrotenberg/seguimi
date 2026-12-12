//! Delivery and close: item lines from the prompt hook, the item commands
//! and the MCP tools.

mod common;

use std::{
    fs,
    io::{BufRead, BufReader, Write},
    process::{Child, ChildStdin, ChildStdout, Stdio},
    thread,
};

use common::{DONE, EDIT, Machine, USER, assert_silent, reply_with_item};
use serde_json::{Value, json};

/// A followed session with one open item from a review.
fn with_item() -> (Machine, String) {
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
    assert!(id.starts_with("s-"), "{id}");
    (machine, id)
}

fn stdout(output: &std::process::Output) -> String {
    assert!(output.status.success(), "{output:?}");
    assert!(output.stderr.is_empty(), "{output:?}");
    String::from_utf8(output.stdout.clone()).unwrap()
}

fn prompt(machine: &Machine) -> String {
    stdout(&machine.hook(&machine.payload("claude-user-prompt-submit")))
}

#[test]
fn a_tool_call_shows_a_new_finding_as_context() {
    let (machine, id) = with_item();
    let output = stdout(&machine.hook(&machine.payload("claude-post-tool-use")));
    let value: serde_json::Value = serde_json::from_str(&output).unwrap();
    assert_eq!(value["hookSpecificOutput"]["hookEventName"], "PostToolUse");
    assert_eq!(
        value["hookSpecificOutput"]["additionalContext"],
        format!(
            "Review items are claims from another model. Verify before acting. Close with seguimi close <id> <reason>.\n\
             [seguimi] {id} order.rs:2 The caller still uses the old name. (seguimi item {id})"
        )
    );
    // Shown once: not by the next call, nor by the prompt.
    assert_eq!(
        stdout(&machine.hook(&machine.payload("claude-post-tool-use"))),
        ""
    );
    assert_eq!(prompt(&machine), "");

    // A new session start counts it, and items filters by kind.
    let start = stdout(&machine.hook(&machine.payload("claude-session-start")));
    assert!(
        start.ends_with("[seguimi] 1 open finding here (seguimi items)\n"),
        "{start}"
    );
    let list = |kind: &str| {
        let mut command = machine.command(&["items", "--kind", kind]);
        command.current_dir(machine.repo());
        String::from_utf8(command.output().unwrap().stdout).unwrap()
    };
    assert!(list("finding").starts_with(&format!("{id} open finding")));
    assert_eq!(list("note"), "No open items.\n");
}

#[test]
fn a_reminder_counts_user_prompts_not_stops() {
    let (machine, id) = with_item();
    assert!(prompt(&machine).contains(&id));
    for _ in 0..2 {
        machine.stop_and_wait();
        assert_eq!(prompt(&machine), "");
    }
    machine.stop_and_wait();
    assert_eq!(
        prompt(&machine),
        format!(
            "Review items are claims from another model. Verify before acting. Close with seguimi close <id> <reason>.\n\
             [seguimi] {id} reminder: still open after 3 turns. (seguimi item {id})\n"
        )
    );
    assert_eq!(machine.count("SELECT prompts FROM sessions"), 4);
}

#[test]
fn the_prompt_hook_prints_an_item_once() {
    let (machine, id) = with_item();
    assert_eq!(
        prompt(&machine),
        format!(
            "Review items are claims from another model. Verify before acting. Close with seguimi close <id> <reason>.\n\
             [seguimi] {id} order.rs:2 The caller still uses the old name. (seguimi item {id})\n"
        )
    );
    assert_eq!(prompt(&machine), "");
    assert_eq!(machine.count("SELECT count(*) FROM deliveries"), 1);
    assert_eq!(
        machine.text("SELECT channel || ' ' || provider FROM deliveries"),
        "prompt claude"
    );

    // A session without a follower gets nothing, and a reviewer never does.
    let other = "0e5f2a7c-1b44-4c0b-9a52-6d1f1f0c9b11";
    let output = machine.hook(&machine.payload_for("claude-user-prompt-submit", other));
    assert_silent(&output);
    let mut reviewer = machine.command(&["hook", "--provider", "claude"]);
    reviewer.env("SEGUIMI_REVIEWER_DEPTH", "1");
    assert_silent(&common::run_with_stdin(
        reviewer,
        &machine.payload("claude-user-prompt-submit"),
    ));
}

#[test]
fn hooks_at_the_same_time_print_an_item_once() {
    let (machine, id) = with_item();
    // More items, so every hook has several lines to claim.
    for index in 0..4 {
        machine
            .db()
            .execute(
                "INSERT INTO items (id, workspace_id, follower_id, review_id, focus, kind, rank,
                   title, detail, location_kind, location_json, quote, fingerprint, snippet_hash,
                   state, created_at)
                 SELECT 's-zz0' || ?1, workspace_id, follower_id, review_id, focus, kind, rank,
                   ?2, detail, location_kind, location_json, quote, 'f' || ?1, 'h' || ?1, 'open',
                   created_at + ?1
                 FROM items WHERE id = ?3",
                (index, "long title ".repeat(40), &id),
            )
            .unwrap();
    }
    let payload = machine.payload("claude-user-prompt-submit");
    let outputs: Vec<String> = thread::scope(|scope| {
        let hooks: Vec<_> = (0..16)
            .map(|_| scope.spawn(|| machine.hook(&payload)))
            .collect();
        hooks
            .into_iter()
            .map(|hook| stdout(&hook.join().unwrap()))
            .collect()
    });
    let mut lines: Vec<&str> = outputs
        .iter()
        .flat_map(|output| output.lines())
        // Each hook is a prompt, so later ones remind of what earlier ones
        // printed.
        .filter(|line| line.starts_with("[seguimi] s-") && !line.contains(" reminder: "))
        .collect();
    // Three lines per follower at a time, so two hooks printed the five.
    assert_eq!(lines.len(), 5, "{outputs:?}");
    lines.sort_unstable();
    lines.dedup();
    assert_eq!(lines.len(), 5, "an item printed twice: {outputs:?}");
    for line in outputs.iter().flat_map(|output| output.lines()) {
        assert!(line.chars().count() <= 150, "{line}");
    }
    assert_eq!(
        machine.count("SELECT count(*) FROM deliveries WHERE channel = 'prompt'"),
        5
    );
    assert_eq!(prompt(&machine), "");
}

#[test]
fn items_are_read_and_closed_from_the_command_line() {
    let (machine, id) = with_item();
    let run = |args: &[&str]| {
        let mut command = machine.command(args);
        command.current_dir(machine.repo());
        command.output().unwrap()
    };
    assert_eq!(
        stdout(&run(&["items"])),
        format!("{id} open finding order.rs:2 The caller still uses the old name.\n")
    );
    let list: Value = serde_json::from_str(&stdout(&run(&["items", "--json"]))).unwrap();
    assert_eq!(list["items"][0]["id"], id.as_str());
    assert_eq!(list["items"][0]["location"], "order.rs:2");

    let item = stdout(&run(&["item", &id]));
    assert!(item.contains("order.rs calls parse_price, which no longer exists."));
    assert!(item.contains("Quote from order.rs:2:\nparse_price();"));
    assert!(item.contains("This is a claim from another model."));
    let item: Value = serde_json::from_str(&stdout(&run(&["item", &id, "--json"]))).unwrap();
    assert_eq!(item["quote"], "parse_price();");
    assert_eq!(item["state"], "open");

    // `wrong` needs a note, and an unknown reason or item is an error.
    for (args, message) in [
        (vec!["close", &id, "wrong"], "needs a note"),
        (vec!["close", &id, "wrong", "--note", " "], "needs a note"),
        (vec!["close", &id, "later"], "unknown reason"),
        (vec!["close", "s-none", "fixed"], "no item s-none."),
        (vec!["item", "s-none"], "no item s-none."),
    ] {
        let output = run(&args);
        assert_eq!(output.status.code(), Some(1), "{args:?}");
        assert!(output.stdout.is_empty());
        let error = String::from_utf8(output.stderr).unwrap();
        assert!(
            error.starts_with("seguimi: ") && error.contains(message),
            "{error}"
        );
        assert_eq!(error.lines().count(), 1);
    }
    assert_eq!(machine.text("SELECT state FROM items"), "open");

    let closed = stdout(&run(&[
        "close",
        &id,
        "wrong",
        "--note",
        "order.rs was updated too.",
    ]));
    assert_eq!(closed, format!("closed {id} (wrong)\n"));
    assert_eq!(
        machine.text("SELECT state || ' ' || close_reason || ' ' || closed_by || ' ' || close_note FROM items"),
        "closed wrong agent order.rs was updated too."
    );
    let again = run(&["close", &id, "fixed"]);
    assert!(
        String::from_utf8(again.stderr)
            .unwrap()
            .contains("already closed (wrong)")
    );
    assert_eq!(stdout(&run(&["items"])), "No open items.\n");
    assert!(stdout(&run(&["items", "--state", "closed"])).contains("closed (wrong) finding"));
    // A closed item is not delivered.
    assert_eq!(prompt(&machine), "");
}

#[test]
fn a_close_outside_a_host_session_is_a_humans() {
    let (machine, id) = with_item();
    // The session now belongs to another process, so this one is no host.
    machine
        .db()
        .execute("UPDATE sessions SET host_pid = 1, host_start = 1", [])
        .unwrap();
    stdout(&machine.seguimi(&["close", &id, "not_now"]));
    assert_eq!(
        machine.text("SELECT close_reason || ' ' || closed_by FROM items"),
        "not_now human"
    );
    // Outside the repository, the list is of every workspace.
    assert!(stdout(&machine.seguimi(&["items", "--state", "all"])).starts_with(&id));
}

struct Server {
    child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
    next: u64,
}

impl Server {
    fn start(machine: &Machine, reviewer: bool) -> Self {
        let mut command = machine.command(&["mcp"]);
        command
            .current_dir(machine.repo())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        if reviewer {
            command.env("SEGUIMI_REVIEWER_DEPTH", "1");
        }
        let mut child = command.spawn().unwrap();
        let mut server = Self {
            stdin: child.stdin.take().unwrap(),
            stdout: BufReader::new(child.stdout.take().unwrap()),
            child,
            next: 1,
        };
        let hello = server.request(
            "initialize",
            json!({
                "protocolVersion": "2025-06-18",
                "capabilities": {},
                "clientInfo": {"name": "test", "version": "0"}
            }),
        );
        assert_eq!(hello["result"]["serverInfo"]["name"], "seguimi", "{hello}");
        server.send(&json!({"jsonrpc": "2.0", "method": "notifications/initialized"}));
        server
    }

    fn send(&mut self, message: &Value) {
        writeln!(self.stdin, "{message}").unwrap();
        self.stdin.flush().unwrap();
    }

    fn request(&mut self, method: &str, params: Value) -> Value {
        let id = self.next;
        self.next += 1;
        self.send(&json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}));
        loop {
            let mut line = String::new();
            assert_ne!(
                self.stdout.read_line(&mut line).unwrap(),
                0,
                "the server left"
            );
            let message: Value = serde_json::from_str(&line).unwrap();
            if message["id"] == id {
                return message;
            }
        }
    }

    /// The text, the structured content and whether the call is an error.
    fn call(&mut self, name: &str, arguments: Value) -> (String, Value, bool) {
        let reply = self.request("tools/call", json!({"name": name, "arguments": arguments}));
        let result = &reply["result"];
        assert!(result.is_object(), "{reply}");
        (
            result["content"][0]["text"]
                .as_str()
                .unwrap_or_default()
                .to_owned(),
            result["structuredContent"].clone(),
            result["isError"].as_bool().unwrap_or(false),
        )
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[test]
fn an_mcp_close_needs_a_read_since_the_item_was_shown() {
    let (machine, id) = with_item();
    let mut server = Server::start(&machine, false);
    let close = json!({"id": id, "reason": "not_now"});
    let (text, _, error) = server.call("close", close.clone());
    assert!(error, "{text}");
    assert_eq!(text, format!("read {id} with item before closing it."));
    let (text, _, error) = server.call("close", json!({"id": "s-none", "reason": "not_now"}));
    assert!(error && text == "no item s-none.", "{text}");

    // Read, then shown again: the read is old.
    assert!(!server.call("item", json!({"id": id})).2);
    let shown = stdout(&machine.hook(&machine.payload("claude-user-prompt-submit")));
    assert!(shown.contains(&id), "{shown}");
    machine
        .db()
        .execute(
            "UPDATE deliveries SET delivered_at = delivered_at + 1000",
            [],
        )
        .unwrap();
    let (text, _, error) = server.call("close", close.clone());
    assert!(error, "{text}");
    assert_eq!(
        text,
        format!("{id} was shown again after you read it: read it with item before closing it.")
    );
    assert_eq!(machine.text("SELECT state FROM items"), "open");

    // Now the delivery is older than the next read.
    machine
        .db()
        .execute(
            "UPDATE deliveries SET delivered_at = delivered_at - 2000",
            [],
        )
        .unwrap();
    assert!(!server.call("item", json!({"id": id})).2);
    let (text, _, error) = server.call("close", close);
    assert!(!error, "{text}");
    assert_eq!(text, format!("closed {id} (not_now)"));
    // A person's close from the command line needs no read.
    let (machine, id) = with_item();
    machine
        .db()
        .execute("UPDATE sessions SET host_pid = 1, host_start = 1", [])
        .unwrap();
    stdout(&machine.seguimi(&["close", &id, "not_now"]));
}

/// The bytes of the MCP tool definitions, as `tools/list` returns them.
const TOOLS_BUDGET: usize = 8 * 1024;

#[test]
fn items_are_read_and_closed_over_mcp() {
    let (machine, id) = with_item();
    let mut server = Server::start(&machine, false);
    let tools = server.request("tools/list", json!({}));
    // The definitions go into every host session's context: they stay
    // within a fixed budget.
    let size = tools["result"]["tools"].to_string().len();
    assert!(
        size <= TOOLS_BUDGET,
        "the tool definitions are {size} bytes"
    );
    let mut names: Vec<&str> = tools["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|tool| tool["name"].as_str().unwrap())
        .collect();
    names.sort_unstable();
    assert_eq!(
        names,
        [
            "close",
            "follow",
            "item",
            "items",
            "pause",
            "resume",
            "review_now",
            "scope",
            "status",
            "tag",
            "unfollow"
        ]
    );

    // The session's status.
    let (text, value, error) = server.call("status", json!({}));
    assert!(!error, "{text}");
    assert!(text.starts_with("session claude:"), "{text}");
    assert_eq!(value["followers"][0]["focus"], "general");
    assert_eq!(value["followers"][0]["open"]["findings"], 1);
    assert_eq!(value["followers"][0]["last_review"]["outcome"], "items");

    // Scope and tags.
    let (text, value, error) = server.call("scope", json!({"id": id, "branch_only": true}));
    assert!(!error, "{text}");
    assert_eq!(text, format!("{id} is only for its branch"));
    assert!(
        value["scopes"]
            .as_array()
            .unwrap()
            .contains(&json!("branch_only=main"))
    );
    let (text, _, error) = server.call("tag", json!({"id": id, "tag": "billing"}));
    assert!(!error);
    assert_eq!(text, format!("tagged {id} billing"));
    let (text, _, error) = server.call("tag", json!({"id": id, "tag": "two words"}));
    assert!(error, "{text}");
    let (text, _, _) = server.call("item", json!({"id": id}));
    assert!(
        text.contains("Scope: branch=main, branch_only=main, path=order.rs, tag=billing."),
        "{text}"
    );
    let (_, value, _) = server.call("scope", json!({"id": id, "branch_only": false}));
    assert!(
        !value["scopes"]
            .as_array()
            .unwrap()
            .contains(&json!("branch_only=main"))
    );

    let (text, value, error) = server.call("items", json!({}));
    assert!(!error);
    assert_eq!(
        text,
        format!("{id} open finding order.rs:2 The caller still uses the old name.")
    );
    assert_eq!(value["items"][0]["id"], id.as_str());
    let (text, value, _) = server.call("item", json!({"id": id}));
    assert!(text.contains("Quote from order.rs:2:\nparse_price();"));
    assert_eq!(value["fingerprint"], "general:broken-caller");

    let (text, value, error) = server.call("close", json!({"id": id, "reason": "wrong"}));
    assert!(error);
    assert!(text.contains("needs a note"), "{text}");
    assert_eq!(value["error"], text.as_str());
    let (text, _, error) = server.call("items", json!({"state": "some"}));
    assert!(error && text.contains("unknown state"), "{text}");
    let (text, _, error) = server.call("item", json!({"id": "s-none"}));
    assert!(error && text == "no item s-none.", "{text}");

    let (text, value, error) = server.call(
        "close",
        json!({"id": id, "reason": "fixed", "note": "Renamed the call."}),
    );
    assert!(!error, "{text}");
    // The item has a follower, which confirms the fix at its next review.
    assert_eq!(
        text,
        format!("claimed {id} fixed. Its reviewer confirms it at its next review.")
    );
    assert_eq!(value["closed_by"], "agent");
    assert_eq!(value["state"], "claimed");
    assert_eq!(
        machine.text(
            "SELECT state || ' ' || close_reason || ' ' || closed_by || ' ' || close_note FROM items"
        ),
        "claimed fixed agent Renamed the call."
    );
    let (text, _, error) = server.call("close", json!({"id": id, "reason": "fixed"}));
    assert!(error, "{text}");
    assert_eq!(
        text,
        format!("{id} is already claimed fixed. Its reviewer confirms it at its next review.")
    );
    let (text, _, _) = server.call("items", json!({"state": "claimed"}));
    assert!(
        text.starts_with(&format!("{id} claimed fixed finding ")),
        "{text}"
    );
    assert_eq!(server.call("items", json!({})).0, "No open items.");

    // The server is a child of the host, so follow finds the session.
    let (text, value, error) = server.call("follow", json!({}));
    assert!(!error, "{text}");
    assert_eq!(
        text,
        "[seguimi] following: codex reviewer, general focus. seguimi unfollow to stop.\nIt was already following."
    );
    assert_eq!(value["already_following"], true);
    assert_eq!(machine.count("SELECT count(*) FROM followers"), 1);

    // A one-off review, waited for.
    fs::write(machine.repo().join("late.rs"), "fn late() {}\n").unwrap();
    machine.plan(
        2,
        "reply",
        r#"{"items":[],"results":[],"more":false,"coverage":{"level":"full","reason":"read","commands":"none"}}"#,
    );
    let (text, value, error) = server.call(
        "review_now",
        json!({"scope": "diff", "wait": true, "timeout_s": 30}),
    );
    assert!(!error, "{text}");
    assert!(text.ends_with(" done: nothing new."), "{text}");
    assert_eq!(value["state"], "done");
    assert_eq!(value["outcome"], "empty");
    let (text, _, error) = server.call("review_now", json!({"reviewer": "alternate"}));
    assert!(
        error && text.contains("unknown reviewer alternate"),
        "{text}"
    );
}

#[test]
fn a_reviewer_gets_no_tools() {
    let (machine, _) = with_item();
    let mut server = Server::start(&machine, true);
    let tools = server.request("tools/list", json!({}));
    assert!(
        tools["result"]["tools"]
            .as_array()
            .is_none_or(Vec::is_empty),
        "{tools}"
    );
}
