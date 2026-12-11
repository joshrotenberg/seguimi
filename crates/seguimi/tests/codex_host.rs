//! A Codex session as the host, with the Claude reviewer. Both CLIs are fakes.

mod common;

use std::{fs, path::Path};

use common::{Machine, assert_silent, reply_with_item};

const USER: &str = r#"{"type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"Rename parse_price to parse_amount."}]}}"#;
const CONTEXT: &str = r#"{"type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"<environment_context>\n  <cwd>/work</cwd>\n</environment_context>"}]}}"#;
const PATCH: &str = r#"{"type":"response_item","payload":{"type":"custom_tool_call","name":"apply_patch","call_id":"c1","input":"*** Begin Patch\n*** Update File: src/price.rs\n@@\n-pub fn parse_price() {}\n+pub fn parse_amount() {}\n*** End Patch"}}"#;
const OUTPUT: &str = r#"{"type":"response_item","payload":{"type":"custom_tool_call_output","call_id":"c1","output":"{\"output\":\"Success.\\nline 2\\nline 3\\nline 4\\nline 5\\nline 6 is not kept\\n\",\"metadata\":{\"exit_code\":0}}"}}"#;
const DONE: &str = r#"{"type":"response_item","payload":{"type":"message","role":"assistant","content":[{"type":"output_text","text":"Renamed it."}]}}"#;

fn hook(machine: &Machine, name: &str) -> std::process::Output {
    machine.hook_of("codex", &machine.payload(name))
}

/// A followed Codex session whose turn renamed a function and left its caller.
fn renamed() -> Machine {
    let machine = Machine::new().with_claude();
    fs::create_dir_all(machine.repo().join("src")).unwrap();
    fs::write(
        machine.repo().join("src/price.rs"),
        "pub fn parse_price() {}\n",
    )
    .unwrap();
    fs::write(
        machine.repo().join("src/order.rs"),
        "fn total() {\n    parse_price();\n}\n",
    )
    .unwrap();
    machine.git(&["add", "."]);
    machine.git(&["commit", "-q", "-m", "price"]);
    assert_silent(&hook(&machine, "codex-session-start"));
    let output = machine.seguimi(&["follow"]);
    assert!(output.status.success(), "{output:?}");
    assert_eq!(
        String::from_utf8(output.stdout).unwrap(),
        "[seguimi] following: claude reviewer, general focus. seguimi unfollow to stop.\n"
    );
    fs::write(
        machine.repo().join("src/price.rs"),
        "pub fn parse_amount() {}\n",
    )
    .unwrap();
    machine.say(&[CONTEXT, USER, PATCH, OUTPUT, DONE]);
    machine
}

fn stop_and_wait(machine: &Machine) {
    assert_silent(&hook(machine, "codex-stop"));
    machine.wait_idle();
}

#[test]
fn a_codex_turn_is_reviewed_by_claude_and_the_item_is_delivered() {
    let machine = renamed();
    assert_eq!(
        machine.text("SELECT provider || ' ' || reviewer FROM followers"),
        "codex opposite"
    );
    machine.plan_of(
        "claude",
        1,
        "reply",
        &reply_with_item("broken caller", "src/order.rs", "parse_price();"),
    );
    stop_and_wait(&machine);
    assert_eq!(
        machine.text("SELECT outcome || ' ' || reviewer_provider || ' ' || fresh FROM reviews"),
        "items claude 1"
    );
    assert_eq!(machine.runs_of("codex"), 0);
    let id = machine.text("SELECT id FROM items");

    // The reviewer got the Codex session's activity: the patch as its file
    // and size, the start of its result, and nothing of Codex's own context.
    let prompt = machine.run_file_of("claude", 1, "stdin");
    for part in [
        "## Latest user request\nRename parse_price to parse_amount.",
        "user (turn 1): Rename parse_price to parse_amount.",
        "tool apply_patch: update src/price.rs (+1 -1 lines)",
        "result of apply_patch (exit 0):\n  Success.\n  line 2\n  line 3\n  line 4\n  line 5\n  [1 more lines cut]",
        "Trigger: a turn ended. The turn has ended. Focus: general.",
        "assistant: Renamed it.",
        "+pub fn parse_amount() {}",
    ] {
        assert!(prompt.contains(part), "missing {part:?} in:\n{prompt}");
    }
    assert!(!prompt.contains("line 6"));
    assert!(!prompt.contains("environment_context"));

    // The next prompt of the Codex session prints the item once.
    let output = hook(&machine, "codex-user-prompt-submit");
    assert!(
        output.status.success() && output.stderr.is_empty(),
        "{output:?}"
    );
    let said = String::from_utf8(output.stdout).unwrap();
    assert!(
        said.ends_with(&format!(
            "[seguimi] {id} src/order.rs:2 The caller still uses the old name. (seguimi item {id})\n"
        )),
        "{said}"
    );
    assert_silent(&hook(&machine, "codex-user-prompt-submit"));
    assert_eq!(
        machine.text("SELECT provider || ' ' || channel FROM deliveries"),
        "codex prompt"
    );

    // The second review continues the Claude conversation.
    machine.say(&[DONE]);
    stop_and_wait(&machine);
    assert_eq!(machine.runs_of("claude"), 2);
    assert_eq!(
        machine.run_file_of("claude", 2, "resume").trim(),
        "30000000-0000-4000-8000-000000000001"
    );
    assert_eq!(
        machine.text("SELECT outcome || ' ' || fresh FROM reviews ORDER BY id DESC LIMIT 1"),
        "empty 0"
    );
    assert_eq!(
        machine.text("SELECT provider || ' ' || reviews FROM reviewer_sessions"),
        "claude 2"
    );
}

#[test]
fn the_claude_launch_is_the_fixed_policy() {
    let mut machine = renamed();
    machine.env.push(("MY_SECRET_TOKEN", "do-not-pass".into()));
    stop_and_wait(&machine);
    assert_eq!(machine.text("SELECT outcome FROM reviews"), "empty");
    let argv = machine.run_file_of("claude", 1, "argv");
    let mut settings = String::new();
    let mut schema = String::new();
    let mut previous = "";
    let normal: Vec<&str> = argv
        .lines()
        .map(|line| {
            let line = match previous {
                "--settings" => {
                    settings = line.to_owned();
                    "SETTINGS"
                }
                "--json-schema" => {
                    schema = line.to_owned();
                    "SCHEMA"
                }
                _ => line,
            };
            previous = if line == "SETTINGS" || line == "SCHEMA" {
                ""
            } else {
                line
            };
            line
        })
        .collect();
    assert_eq!(
        normal,
        [
            "--print",
            "--output-format",
            "json",
            "--json-schema",
            "SCHEMA",
            "--strict-mcp-config",
            "--mcp-config",
            r#"{"mcpServers":{}}"#,
            "--setting-sources",
            "",
            "--settings",
            "SETTINGS",
            "--permission-mode",
            "dontAsk",
            "--disable-slash-commands",
            "--no-chrome",
            "--tools",
            "Read,Glob,Grep,Bash",
            "--allowedTools",
            "Bash",
            "Read",
        ],
        "{argv}"
    );
    assert!(schema.contains(r#""fingerprint""#));

    let settings: serde_json::Value = serde_json::from_str(&settings).unwrap();
    let sandbox = &settings["sandbox"];
    assert_eq!(sandbox["enabled"], true);
    assert_eq!(sandbox["failIfUnavailable"], true);
    assert_eq!(sandbox["allowUnsandboxedCommands"], false);
    assert_eq!(sandbox["network"]["allowedDomains"], serde_json::json!([]));
    assert_eq!(sandbox["filesystem"]["denyWrite"][0], "//**");
    assert_eq!(settings["disableAllHooks"], true);
    let home = machine.dir.path().to_str().unwrap();
    let state = machine.state();
    let deny = settings["permissions"]["deny"].to_string();
    let read = sandbox["filesystem"]["denyRead"].to_string();
    for denied in [
        format!("/{home}/.ssh"),
        format!("/{home}/.claude/projects"),
        format!("/{home}/.codex/auth.json"),
        format!("/{}", state.to_str().unwrap()),
        "**/.env".to_owned(),
    ] {
        assert!(deny.contains(&denied), "missing {denied} in {deny}");
        assert!(read.contains(&denied), "missing {denied} in {read}");
    }
    assert!(deny.contains("Bash(security:*)"));

    // It ran in the repository, as a reviewer, without the caller's variables.
    assert_eq!(
        Path::new(machine.run_file_of("claude", 1, "cwd").trim()),
        machine.repo()
    );
    let env = machine.run_file_of("claude", 1, "env");
    for set in [
        "SEGUIMI_REVIEWER_DEPTH=1",
        "CLAUDE_CODE_DISABLE_BACKGROUND_TASKS=1",
        "CLAUDE_CODE_DISABLE_AUTO_MEMORY=1",
        "CLAUDE_CODE_DISABLE_CLAUDE_MDS=1",
    ] {
        assert!(env.contains(set), "missing {set}");
    }
    assert!(!env.contains("MY_SECRET_TOKEN"));
    assert!(!env.contains("SEGUIMI_STATE_DIR"));
    assert!(
        machine
            .run_file_of("claude", 1, "stdin")
            .starts_with("seguimi reviewer.")
    );
}

#[test]
fn a_claude_reviewer_that_fails_hangs_or_is_missing_is_recorded() {
    let review = |machine: &Machine| {
        machine.text(
            "SELECT outcome || ' ' || coalesce(failure_kind, '') || ' ' || coalesce(warnings_json, '')
             FROM reviews ORDER BY id DESC LIMIT 1",
        )
    };
    let machine = renamed();
    machine.plan_of("claude", 1, "fail", "API Error: model unavailable");
    stop_and_wait(&machine);
    let failed = review(&machine);
    assert!(failed.starts_with("failed other "), "{failed}");
    assert!(failed.contains("model unavailable"), "{failed}");

    let mut machine = renamed();
    machine
        .env
        .push(("SEGUIMI_REVIEW_TIMEOUT_MS", "600".into()));
    machine.plan_of("claude", 1, "hang", "");
    stop_and_wait(&machine);
    assert!(
        review(&machine).starts_with("failed timeout "),
        "{}",
        review(&machine)
    );

    let machine = renamed();
    fs::remove_file(machine.bin().join("claude")).unwrap();
    stop_and_wait(&machine);
    let missing = review(&machine);
    assert!(missing.starts_with("failed missing_cli "), "{missing}");
    assert!(missing.contains("claude is not on PATH"), "{missing}");

    // A reply that is not the schema gets its one retry in the conversation.
    let machine = renamed();
    machine.plan_of("claude", 1, "reply", "I found nothing.");
    stop_and_wait(&machine);
    assert!(
        review(&machine).starts_with("empty "),
        "{}",
        review(&machine)
    );
    assert_eq!(machine.runs_of("claude"), 2);
    assert_eq!(
        machine.run_file_of("claude", 2, "resume").trim(),
        "30000000-0000-4000-8000-000000000001"
    );
}

#[test]
fn tool_calls_are_counted_except_seguimis_own() {
    let machine = renamed();
    let tool = |name: &str| {
        let payload = machine.payload("codex-post-tool-use").replace("TOOL", name);
        assert_silent(&machine.hook_of("codex", &payload));
    };
    tool("exec_command");
    tool("apply_patch");
    tool("mcp__seguimi__close");
    assert_eq!(
        machine.count("SELECT tool_calls_since_review FROM sessions"),
        2
    );
    assert_eq!(machine.count("SELECT count(*) FROM requests"), 0);
    // A review starts the count again.
    stop_and_wait(&machine);
    assert_eq!(
        machine.count("SELECT tool_calls_since_review FROM sessions"),
        0
    );
}

#[test]
fn the_cli_in_codexs_shell_sandbox_points_to_the_mcp_tools() {
    use std::os::unix::fs::PermissionsExt;

    let machine = renamed();
    let db = machine.state().join("seguimi.db");
    let readable = fs::metadata(&db).unwrap().permissions();
    fs::set_permissions(&db, fs::Permissions::from_mode(0o000)).unwrap();
    for args in [
        vec!["items"],
        vec!["item", "s-0000"],
        vec!["close", "s-0000", "fixed"],
        vec!["follow"],
    ] {
        let mut command = machine.command(&args);
        command.env("CODEX_SANDBOX", "seatbelt");
        let output = command.output().unwrap();
        assert_eq!(output.status.code(), Some(1), "{args:?}");
        assert!(output.stdout.is_empty());
        assert_eq!(
            String::from_utf8(output.stderr).unwrap(),
            "seguimi: the database cannot be opened from Codex's shell sandbox. Use the seguimi MCP tools instead: items, item, close, follow.\n",
            "{args:?}"
        );
    }
    // Outside the sandbox the error is SQLite's own.
    let output = machine.seguimi(&["items"]);
    assert_eq!(output.status.code(), Some(1));
    assert!(!String::from_utf8(output.stderr).unwrap().contains("MCP"));
    fs::set_permissions(&db, readable).unwrap();
}
