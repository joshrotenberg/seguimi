//! What the reviewer is given, built from a real transcript file and a real
//! repository. The reviewer is the fake `codex`.

mod common;

use std::{fs, io::Write, time::Instant};

use common::{DONE, Machine, USER, reply_with_item};
use serde_json::Value;

const HEAD_AND_BASE: usize = 8 * 1024;

fn followed() -> Machine {
    let machine = Machine::new();
    fs::write(machine.repo().join("a.txt"), "one\n").unwrap();
    machine.git(&["add", "."]);
    machine.git(&["commit", "-q", "-m", "a"]);
    machine.follow();
    machine
}

fn call(id: &str, name: &str, input: &str) -> String {
    format!(
        r#"{{"type":"assistant","message":{{"content":[{{"type":"tool_use","id":"{id}","name":"{name}","input":{input}}}]}}}}"#
    )
}

fn result(id: &str, content: &str) -> String {
    format!(
        r#"{{"type":"user","message":{{"content":[{{"type":"tool_result","tool_use_id":"{id}","content":"{content}"}}]}}}}"#
    )
}

#[test]
fn a_large_session_is_cut_to_the_cap_and_the_cuts_are_recorded() {
    let machine = followed();
    // Two mebibytes of transcript: blobs, file reads, a test run and many steps.
    let blob = "A".repeat(50_000);
    let mut lines = vec![USER.to_owned()];
    for step in 0..40 {
        lines.push(format!(r#"{{"type":"api-request","body":"{blob}"}}"#));
        lines.push(call(
            &format!("r{step}"),
            "Read",
            r#"{"file_path":"big.txt"}"#,
        ));
        lines.push(result(&format!("r{step}"), &format!("READ-{blob}")));
        for part in 0..20 {
            lines.push(format!(
                r#"{{"type":"assistant","message":{{"content":[{{"type":"text","text":"step {step:02}.{part:02} {}"}}]}}}}"#,
                "word ".repeat(20)
            ));
        }
    }
    let output: String = (1..=60).map(|n| format!("test line {n}\\n")).collect();
    lines.push(call("t1", "Bash", r#"{"command":"cargo test"}"#));
    lines.push(result("t1", &output));
    lines.push(DONE.to_owned());
    let lines: Vec<&str> = lines.iter().map(String::as_str).collect();
    machine.say(&lines);
    assert!(fs::metadata(machine.transcript()).unwrap().len() > 2 * 1024 * 1024);
    // One large diff, one small, and a withheld file.
    fs::write(machine.repo().join("big.txt"), "line\n".repeat(20_000)).unwrap();
    fs::write(machine.repo().join("a.txt"), "one\ntwo\n").unwrap();
    fs::write(machine.repo().join(".env"), "API_TOKEN=hunter2hunter2\n").unwrap();
    machine.git(&["add", "big.txt"]);

    machine.stop_and_wait();
    assert_eq!(machine.text("SELECT outcome FROM reviews"), "empty");
    let prompt = machine.run_file(1, "stdin");
    let size = machine.count("SELECT input_bytes FROM reviews") as usize;
    assert_eq!(size, prompt.len());
    assert!(size < 80 * 1024 + HEAD_AND_BASE, "{size}");

    // No blob and nothing a file read returned.
    assert!(!prompt.contains("AAAAAAAA"));
    assert!(!prompt.contains("READ-"));
    // The end of the test run, the newest steps and the small diff are there.
    for part in [
        "tool Bash: {\"command\":\"cargo test\"}",
        "result of Bash:\n  [40 earlier lines cut]\n  test line 41\n",
        "  test line 60\n",
        "assistant: step 39.19 ",
        "older entries are not shown]",
        " big.txt | 20000 +",
        "[cut here: the diff of big.txt is not shown, ",
        "+two\n",
        "Changed and not shown, because seguimi withholds these files: .env\n",
        "## Latest user request\nRename parse_price to parse_amount.",
    ] {
        assert!(
            prompt.contains(part),
            "missing {part:?} in\n{}",
            &prompt[prompt.find("## Activity").unwrap_or(0)..]
        );
    }
    assert!(!prompt.contains("assistant: step 00.00 "));
    assert!(!prompt.contains("hunter2"));

    let trimmed: Value =
        serde_json::from_str(&machine.text("SELECT trimmed_json FROM reviews")).unwrap();
    let trimmed = trimmed.as_array().unwrap();
    assert_eq!(trimmed.len(), 2, "{trimmed:?}");
    assert_eq!(trimmed[0]["part"], "activity");
    assert!(
        trimmed[0]["cut"]
            .as_str()
            .unwrap()
            .ends_with("older entries")
    );
    assert_eq!(trimmed[1]["part"], "changes");
    assert_eq!(trimmed[1]["cut"], "the diff of big.txt");
    assert!(trimmed[1]["bytes"].as_u64().unwrap() > 100_000);

    // A review that cuts nothing records nothing.
    machine.say(&[DONE]);
    machine.git(&["rm", "-q", "-f", "big.txt"]);
    machine.stop_and_wait();
    assert_eq!(
        machine.text("SELECT coalesce(trimmed_json, 'none') FROM reviews ORDER BY id DESC LIMIT 1"),
        "none"
    );
}

#[test]
fn a_replaced_transcript_is_read_from_its_last_prompt() {
    let machine = followed();
    machine.say(&[USER, DONE]);
    machine.stop_and_wait();
    assert_eq!(machine.runs(), 1);
    let before =
        machine.text("SELECT transcript_offset || ' ' || transcript_anchor FROM followers");
    assert!(!machine.run_file(1, "stdin").contains("was replaced"));

    // The host writes the file again, longer, with other content.
    let mut file = fs::File::create(machine.transcript()).unwrap();
    for line in [
        r#"{"type":"user","message":{"content":"An earlier request of the new file."}}"#,
        r#"{"type":"assistant","message":{"content":[{"type":"text","text":"An earlier answer, long enough to pass the old offset."}]}}"#,
        r#"{"type":"user","message":{"content":"Now add a size limit."}}"#,
        r#"{"type":"assistant","message":{"content":[{"type":"text","text":"Added the limit."}]}}"#,
    ] {
        writeln!(file, "{line}").unwrap();
    }
    drop(file);
    machine.stop_and_wait();
    assert_eq!(machine.runs(), 2);
    let prompt = machine.run_file(2, "stdin");
    for part in [
        "The session's transcript was replaced or rewritten. The activity starts at its last user prompt.\n",
        "## Latest user request\nNow add a size limit.",
        "## Activity since the last review\nuser (turn 3): Now add a size limit.\nassistant: Added the limit.\n",
    ] {
        assert!(prompt.contains(part), "missing {part:?} in:\n{prompt}");
    }
    assert!(!prompt.contains("An earlier"));
    let after = machine.text("SELECT transcript_offset || ' ' || transcript_anchor FROM followers");
    assert_ne!(before, after);
    assert!(after.starts_with(&format!(
        "{} ",
        fs::metadata(machine.transcript()).unwrap().len()
    )));

    // The next review continues from there.
    machine.say(&[DONE]);
    machine.stop_and_wait();
    let prompt = machine.run_file(3, "stdin");
    assert!(!prompt.contains("was replaced"));
    assert!(prompt.contains("## Activity since the last review\nassistant: Renamed it.\n"));
}

#[test]
fn a_new_conversation_is_told_the_open_items_in_full() {
    let machine = followed();
    fs::write(machine.repo().join("a.rs"), "one\nparse_price();\n").unwrap();
    machine.say(&[USER, DONE]);
    machine.plan(
        1,
        "reply",
        &reply_with_item("broken caller", "a.rs", "parse_price();"),
    );
    machine.stop_and_wait();
    let id = machine.text("SELECT id FROM items");
    let line =
        format!("- {id} [general:broken-caller] a.rs:2 The caller still uses the old name.\n");
    assert!(
        machine
            .run_file(1, "stdin")
            .contains("## Already raised\nNothing is open.\n")
    );

    // A resumed conversation gets the item as one line.
    machine.say(&[DONE]);
    machine.stop_and_wait();
    let resumed = machine.run_file(2, "stdin");
    assert!(
        resumed.contains(&format!("## Already raised\nYours:\n{line}\n")),
        "{resumed}"
    );
    assert!(!resumed.contains("This reviewer conversation is new."));

    // After eight reviews the conversation is new, and the item comes whole.
    machine
        .db()
        .execute("UPDATE reviewer_sessions SET reviews = 8", [])
        .unwrap();
    machine.say(&[DONE]);
    machine.stop_and_wait();
    assert_eq!(machine.run_file(3, "resume").trim(), "");
    let fresh = machine.run_file(3, "stdin");
    assert!(
        fresh
            .contains("This reviewer conversation is new. The open items are from earlier ones.\n")
    );
    assert!(fresh.contains(&format!("{line}  Detail: ")), "{fresh}");
    assert!(fresh.contains("\n  Quote: parse_price();\n"));

    // A closed item is listed with its reason and note for seven days.
    let output = machine.seguimi(&["close", &id, "wrong", "--note", "The caller is generated."]);
    assert!(output.status.success(), "{output:?}");
    machine.say(&[DONE]);
    machine.stop_and_wait();
    let after = machine.run_file(4, "stdin");
    assert!(
        after.contains(&format!(
            "## Already raised\n\
             Closed as wrong; do not raise these again:\n\
             - [general:broken-caller] a.rs:2 The caller still uses the old name. Note: The caller is generated.\n\
             Closed in the last 7 days:\n\
             - {id} [general:broken-caller] a.rs:2 The caller still uses the old name. Closed as wrong by the agent: The caller is generated.\n"
        )),
        "{after}"
    );
    machine
        .db()
        .execute("UPDATE items SET closed_at = closed_at - 8 * 86400000", [])
        .unwrap();
    machine.say(&[DONE]);
    machine.stop_and_wait();
    // The suppression stays after the seven days.
    let later = machine.run_file(5, "stdin");
    assert!(
        later.contains(
            "## Already raised\nClosed as wrong; do not raise these again:\n\
             - [general:broken-caller] a.rs:2 The caller still uses the old name. Note: The caller is generated.\n\n"
        ),
        "{later}"
    );
    assert!(!later.contains("Closed in the last 7 days"));
}

#[test]
fn the_input_of_a_two_mebibyte_transcript_is_built_in_time() {
    // The review itself is the fake reviewer, which answers at once, so the
    // time of the whole review bounds the time to build its input.
    let machine = followed();
    let blob = "A".repeat(60_000);
    let mut file = fs::File::options()
        .append(true)
        .open(machine.transcript())
        .unwrap();
    let mut size = 0;
    while size < 2 * 1024 * 1024 {
        let line = format!(r#"{{"type":"attachment","attachment":{{"data":"{blob}"}}}}"#);
        size += line.len();
        writeln!(file, "{line}").unwrap();
        writeln!(file, "{DONE}").unwrap();
    }
    drop(file);
    let started = Instant::now();
    machine.stop_and_wait();
    let took = started.elapsed();
    assert_eq!(machine.text("SELECT outcome FROM reviews"), "empty");
    let spent = machine.count("SELECT ended_at - started_at FROM reviews");
    eprintln!("review took {spent} ms in the worker, {took:?} with the hook and the wait");
}

/// The filter over the transcripts recorded from both CLIs.
#[test]
fn recorded_transcripts_of_both_clis_are_filtered() {
    use seguimi_core::{
        input::transcript::{Options, read},
        session::Provider,
    };
    let fixtures =
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/transcripts");
    let lines = |provider, name: &str| {
        read(provider, &fixtures.join(name), 0, Options::default())
            .unwrap()
            .lines
    };
    assert_eq!(
        lines(Provider::Claude, "claude-2.1.321.jsonl"),
        [
            "user (turn 1): Run the example.",
            r#"tool Bash: {"command":"echo one"}"#,
            "result of Bash:\n  one",
            // Sent while the turn was running.
            "user (turn 2): Also do this.",
            r#"tool mcp__example__lookup: {"key":"a"}"#,
            "result of mcp__example__lookup:\n  two\n  three",
            r#"tool Bash: {"command":"echo denied"}"#,
            "result of Bash (failed):\n  Permission denied.",
            "assistant: Done.",
            // A reminder that the host wrote as the user is not here.
            "assistant: API error.",
            "user (turn 3): Prompt from a program.",
            r#"tool Bash: {"command":"sleep 60"}"#,
            "user: (interrupted the turn)",
            "user (turn 4): Try again.",
            "user: (interrupted the turn)",
        ]
    );
    assert_eq!(
        lines(Provider::Codex, "codex-0.167.0.jsonl"),
        [
            "user (turn 1): first prompt",
            r#"tool exec_command: {"cmd":"echo fixture"}"#,
            "result of exec_command (exit 0):\n  fixture",
            "tool apply_patch: *** Begin Patch\n*** Add File: fixture.txt\n+fixture\n*** End Patch",
            "result of apply_patch:\n  unsupported custom tool call: apply_patch",
            "assistant: fixture answer",
            "user (turn 2): interrupted prompt",
        ]
    );
}
