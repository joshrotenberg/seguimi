//! Workspace kinds: a Git repository, a plain directory with shadows, and a
//! transcript alone; and a session that leaves its workspace.

mod common;

use std::{fs, path::PathBuf};

use common::{DONE, Machine, USER, assert_silent};
use serde_json::json;

const EMPTY: &str = r#"{"items":[],"results":[],"more":false,"coverage":{"level":"full","reason":"read","commands":"none"}}"#;

/// A plain directory next to the repository.
fn notes(machine: &Machine) -> PathBuf {
    let notes = machine.dir.path().canonicalize().unwrap().join("notes");
    fs::create_dir_all(&notes).unwrap();
    notes
}

/// A hook payload with the session working in `cwd`.
fn payload_in(machine: &Machine, name: &str, cwd: &std::path::Path) -> String {
    machine
        .payload(name)
        .replace(machine.repo().to_str().unwrap(), cwd.to_str().unwrap())
}

/// A Claude record of a tool call that writes `path`.
fn write_call(id: &str, tool: &str, path: &std::path::Path) -> String {
    json!({"type": "assistant", "message": {"content": [{
        "type": "tool_use", "id": id, "name": tool,
        "input": {"file_path": path, "content": "x", "old_string": "a", "new_string": "b"}
    }]}})
    .to_string()
}

fn stop_in(machine: &Machine, cwd: &std::path::Path) {
    assert_silent(&machine.hook(&payload_in(machine, "claude-stop", cwd)));
    machine.wait_idle();
}

#[test]
fn a_plain_directory_is_reviewed_against_its_shadows() {
    let machine = Machine::new();
    let notes = notes(&machine);
    assert_silent(&machine.hook(&payload_in(&machine, "claude-session-start", &notes)));
    assert!(machine.seguimi(&["follow"]).status.success());
    assert_eq!(machine.text("SELECT kind FROM workspaces"), "dir");
    for run in 1..=3 {
        machine.plan(run, "reply", EMPTY);
    }

    let plan = notes.join("plan.md");
    fs::write(&plan, "# Plan\n\nShip on Friday.\n").unwrap();
    fs::write(notes.join(".env"), "KEY=secret\n").unwrap();
    machine.say(&[
        USER,
        &write_call("w1", "Write", &plan),
        &write_call("w2", "Write", &notes.join(".env")),
        DONE,
    ]);
    stop_in(&machine, &notes);
    let prompt = machine.run_file(1, "stdin");
    assert!(
        prompt.contains(&format!("Workspace: the directory {}.", notes.display()))
            && prompt.contains("New to the reviewer: plan.md\n# Plan\n\nShip on Friday.")
            && !prompt.contains("KEY=secret"),
        "{prompt}"
    );
    assert_eq!(machine.count("SELECT count(*) FROM shadows"), 1);

    // The next edit is a diff against what the last review saw.
    fs::write(&plan, "# Plan\n\nShip on Monday.\n").unwrap();
    machine.say(&[USER, &write_call("e1", "Edit", &plan), DONE]);
    stop_in(&machine, &notes);
    let prompt = machine.run_file(2, "stdin");
    assert!(
        prompt.contains("--- a/plan.md\n+++ b/plan.md\n")
            && prompt.contains("-Ship on Friday.\n+Ship on Monday.\n"),
        "{prompt}"
    );

    // A file the session did not write is not its work.
    fs::write(notes.join("other.md"), "untouched\n").unwrap();
    machine.say(&[USER, DONE]);
    stop_in(&machine, &notes);
    let prompt = machine.run_file(3, "stdin");
    assert!(
        !prompt.contains("other.md") && !prompt.contains("plan.md\n"),
        "{prompt}"
    );
}

#[test]
fn a_transcript_workspace_gets_no_files_and_a_design_focus() {
    let machine = Machine::new();
    assert_silent(&machine.hook(&machine.payload("claude-session-start")));
    let output = machine.seguimi(&["follow", "--workspace", "transcript"]);
    assert!(output.status.success(), "{output:?}");
    assert_eq!(
        machine.text("SELECT kind || ' ' || coalesce(root, 'none') || ' ' || key FROM workspaces"),
        format!("transcript none session:claude:{}", common::SESSION)
    );
    machine.plan(1, "reply", EMPTY);
    fs::write(machine.repo().join("a.rs"), "fn a() {}\n").unwrap();
    machine.say(&[USER, DONE]);
    machine.stop_and_wait();
    let prompt = machine.run_file(1, "stdin");
    assert!(
        prompt.contains("Focus: design. Workspace: the session's transcript alone, with no files.")
            && !prompt.contains("a.rs")
            && prompt.contains("Rename parse_price to parse_amount."),
        "{prompt}"
    );
    let output = machine.seguimi(&["follow", "--workspace", "elsewhere"]);
    assert!(String::from_utf8_lossy(&output.stderr).contains("unknown workspace elsewhere"));
}

#[test]
fn a_session_outside_its_workspace_is_skipped_until_it_returns() {
    let machine = Machine::new();
    machine.follow();
    let checkpoint = machine.text("SELECT checkpoint_commit FROM followers");
    machine.plan(1, "reply", EMPTY);
    fs::write(machine.repo().join("a.rs"), "fn a() {}\n").unwrap();
    machine.say(&[USER, DONE]);

    let notes = notes(&machine);
    stop_in(&machine, &notes);
    assert_eq!(machine.runs(), 0);
    assert_eq!(
        machine.text("SELECT outcome || ' ' || warnings_json FROM reviews"),
        format!(
            "skipped [\"outside_workspace: the session works in {}, outside {}.\"]",
            notes.display(),
            machine.repo().display()
        )
    );
    assert_eq!(
        machine.text(
            "SELECT checkpoint_commit || ' ' || failures_in_row || ' ' || transcript_offset FROM followers"
        ),
        format!("{checkpoint} 0 0")
    );

    // Back in the repository, the work that waited is reviewed.
    machine.stop_and_wait();
    assert_eq!(machine.runs(), 1);
    let prompt = machine.run_file(1, "stdin");
    assert!(prompt.contains("New file a.rs"), "{prompt}");
}

#[test]
fn config_follows_a_plain_directory_that_it_names() {
    let machine = Machine::new();
    let notes = notes(&machine);
    let config = machine.dir.path().join(".config/seguimi");
    fs::create_dir_all(&config).unwrap();
    fs::write(
        config.join("config.toml"),
        format!("[follow]\nauto = [\"{}\"]\n", notes.display()),
    )
    .unwrap();
    let output = machine.hook(&payload_in(&machine, "claude-session-start", &notes));
    assert!(
        String::from_utf8_lossy(&output.stdout).contains("[seguimi] following"),
        "{output:?}"
    );
    assert_eq!(machine.text("SELECT kind FROM workspaces"), "dir");
}
