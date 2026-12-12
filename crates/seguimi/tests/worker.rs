//! The worker and the Codex reviewer, with a fake `codex` on `PATH`.

mod common;

use std::{fs, path::Path, process::Command};

use common::{DONE, EDIT, Machine, USER, reply_with_item, wait_for};

/// A followed session whose turn renamed a function and left its caller.
fn renamed() -> Machine {
    let machine = Machine::new();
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
    machine.follow();
    fs::write(
        machine.repo().join("src/price.rs"),
        "pub fn parse_amount() {}\n",
    )
    .unwrap();
    fs::write(machine.repo().join("notes.txt"), "a new file\n").unwrap();
    fs::write(machine.repo().join(".env"), "API_TOKEN=hunter2hunter2\n").unwrap();
    machine.say(&[USER, EDIT, DONE]);
    machine
}

fn review(machine: &Machine) -> (String, Option<String>, Option<String>) {
    machine
        .db()
        .query_row(
            "SELECT outcome, failure_kind, warnings_json FROM reviews ORDER BY id DESC LIMIT 1",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .unwrap()
}

fn alive(pid: &str) -> bool {
    Command::new("/bin/kill")
        .args(["-0", pid.trim()])
        .output()
        .unwrap()
        .status
        .success()
}

#[test]
fn a_turn_end_becomes_a_review_and_an_item() {
    let mut machine = renamed();
    machine.env.push(("MY_SECRET_TOKEN", "do-not-pass".into()));
    machine.plan(
        1,
        "reply",
        &reply_with_item("Broken caller", "src/order.rs", "parse_price();"),
    );
    machine.stop_and_wait();

    assert_eq!(review(&machine), ("items".into(), None, None));
    let (title, kind, place, quote, fingerprint, state): (
        String,
        String,
        String,
        String,
        String,
        String,
    ) = machine
        .db()
        .query_row(
            "SELECT title, kind, location_json, quote, fingerprint, state FROM items",
            [],
            |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                    row.get(5)?,
                ))
            },
        )
        .unwrap();
    assert_eq!(title, "The caller still uses the old name.");
    assert_eq!((kind.as_str(), state.as_str()), ("finding", "open"));
    assert_eq!(place, r#"{"file":"src/order.rs","line":2}"#);
    assert_eq!(quote, "parse_price();");
    assert_eq!(fingerprint, "general:broken-caller");
    assert_eq!(
        machine.text("SELECT state FROM requests"),
        "done".to_owned()
    );
    assert_eq!(
        machine.text("SELECT conversation_id FROM reviews"),
        "10000000-0000-4000-8000-000000000001"
    );

    // The reviewer saw the request, the activity and the changes, and no secret.
    let prompt = machine.run_file(1, "stdin");
    assert!(prompt.starts_with("seguimi reviewer."));
    for part in [
        "## Latest user request\nRename parse_price to parse_amount.",
        "user (turn 1): Rename parse_price to parse_amount.",
        "tool Edit: src/price.rs (-0 +0 lines)",
        "Changed and not shown, because seguimi withholds these files: .env\n",
        "assistant: Renamed it.",
        "-pub fn parse_price() {}",
        "+pub fn parse_amount() {}",
        "New file notes.txt:\na new file",
    ] {
        assert!(prompt.contains(part), "missing {part:?} in:\n{prompt}");
    }
    assert!(!prompt.contains("hunter2"));
    assert!(!prompt.contains("New file .env"));

    // It ran in the repository, as a reviewer, without the caller's variables.
    assert_eq!(Path::new(machine.run_file(1, "cwd").trim()), machine.repo());
    let env = machine.run_file(1, "env");
    assert!(env.contains("SEGUIMI_REVIEWER_DEPTH=1"));
    assert!(!env.contains("MY_SECRET_TOKEN"));
    assert!(!env.contains("SEGUIMI_STATE_DIR"));
    // Codex runs in its own home, which links only the user's login.
    let home = machine.state().join("codex-home");
    assert!(
        env.contains(&format!("CODEX_HOME={}\n", home.display())),
        "{env}"
    );
    assert_eq!(
        fs::read_link(home.join("auth.json")).unwrap(),
        machine.dir.path().join(".codex/auth.json")
    );
    assert!(machine.run_file(1, "schema").contains(r#""fingerprint""#));

    // The checkpoint moved, so the same turn end again is not reviewed twice.
    machine.stop_and_wait();
    assert_eq!(machine.runs(), 1);
    assert_eq!(review(&machine).0, "skipped");
    assert_eq!(
        machine.text("SELECT state FROM requests ORDER BY id DESC LIMIT 1"),
        "skipped"
    );

    // New activity is reviewed, and the open item is not raised again.
    machine.say(&[DONE]);
    machine.plan(
        2,
        "reply",
        &reply_with_item("another name", "src/order.rs", "parse_price();"),
    );
    machine.stop_and_wait();
    assert_eq!(machine.runs(), 2);
    assert_eq!(review(&machine).0, "empty");
    assert_eq!(machine.count("SELECT count(*) FROM items"), 1);
    // It continued the conversation of the first review.
    assert_eq!(
        machine.run_file(2, "resume").trim(),
        "10000000-0000-4000-8000-000000000001"
    );
    let second = machine.run_file(2, "stdin");
    assert!(second.contains("[general:broken-caller] src/order.rs:2"));
    assert!(!second.contains("user: Rename"));

    // The worker leaves when nothing has been due for the idle timeout.
    wait_for("the worker to exit", || {
        !machine.state().join("worker.pid").exists()
    });
    assert!(
        fs::read_dir(machine.state().join("reviewers"))
            .unwrap()
            .next()
            .is_none()
    );
}

#[test]
fn the_codex_launch_is_the_fixed_policy() {
    let machine = renamed();
    machine.stop_and_wait();
    assert_eq!(review(&machine).0, "empty");
    let argv = machine.run_file(1, "argv");
    let home = machine.dir.path().to_str().unwrap();
    let mut profile = String::new();
    let normal: Vec<String> = argv
        .lines()
        .map(|line| {
            if let Some(rest) = line.strip_prefix("permissions.seguimi_") {
                profile = format!("seguimi_{}", &rest[..32]);
                // The private paths are checked below.
                return "permissions.PROFILE=...".to_owned();
            }
            if matches!(line.rsplit('/').next(), Some("schema.json" | "reply.json")) {
                return format!("TEMP/{}", line.rsplit('/').next().unwrap());
            }
            if profile.is_empty() {
                line.to_owned()
            } else {
                line.replace(&profile, "PROFILE")
            }
        })
        .collect();
    assert_eq!(
        normal,
        [
            "--disable",
            "plugins",
            "--disable",
            "apps",
            "--disable",
            "hooks",
            "--disable",
            "multi_agent",
            "--disable",
            "image_generation",
            "--disable",
            "browser_use",
            "--disable",
            "browser_use_external",
            "--disable",
            "computer_use",
            "--disable",
            "in_app_browser",
            "--disable",
            "goals",
            "-c",
            r#"web_search="disabled""#,
            "-c",
            "agents.enabled=false",
            "-c",
            "project_doc_max_bytes=0",
            "-c",
            "skills.include_instructions=false",
            "-c",
            r#"shell_environment_policy.exclude=["OPENAI_API_KEY","CODEX_API_KEY","CODEX_ACCESS_TOKEN","OPENAI_BASE_URL"]"#,
            "-c",
            r#"approval_policy="never""#,
            "-c",
            "permissions.PROFILE=...",
            "-c",
            r#"default_permissions="PROFILE""#,
            "exec",
            "--skip-git-repo-check",
            "--ignore-user-config",
            "--ignore-rules",
            "--output-schema",
            "TEMP/schema.json",
            "--json",
            "--output-last-message",
            "TEMP/reply.json",
            "-",
        ],
        "{argv}"
    );
    let permissions = argv
        .lines()
        .find(|line| line.starts_with("permissions.seguimi_"))
        .unwrap();
    assert!(permissions.contains(r#"={network={enabled=false},filesystem={":root"="read","#));
    assert!(!permissions.contains("write"));
    for denied in [
        format!(r#""{home}/.ssh"="deny""#),
        format!(r#""{home}/.codex/auth.json"="deny""#),
        format!(r#""{home}/.claude/projects"="deny""#),
        format!(r#""{}"="deny""#, machine.state().to_str().unwrap()),
        r#""/**/.env"="deny""#.to_owned(),
        r#""/**/id_ed25519*"="deny""#.to_owned(),
    ] {
        assert!(
            permissions.contains(&denied),
            "missing {denied} in {permissions}"
        );
    }
}

#[test]
fn a_reply_that_is_not_json_gets_one_retry_in_the_same_conversation() {
    let machine = renamed();
    machine.plan(1, "reply", "I found one problem, see below.");
    machine.plan(
        2,
        "reply",
        &reply_with_item("broken caller", "src/order.rs", "parse_price();"),
    );
    machine.stop_and_wait();
    assert_eq!(review(&machine).0, "items");
    assert_eq!(machine.runs(), 2);
    assert_eq!(
        machine.run_file(2, "resume").trim(),
        "10000000-0000-4000-8000-000000000001"
    );
    assert!(
        machine
            .run_file(2, "stdin")
            .contains("The previous reply was not valid JSON")
    );
    assert!(machine.run_file(2, "argv").contains("exec\nresume\n"));

    // A second bad reply fails the review and leaves the work for the next one.
    let machine = renamed();
    let before = machine.text("SELECT checkpoint_dirty_hash FROM followers");
    machine.plan(1, "reply", "nope");
    machine.plan(2, "reply", "{\"items\": 3}");
    machine.stop_and_wait();
    let (outcome, kind, warnings) = review(&machine);
    assert_eq!(
        (outcome.as_str(), kind.as_deref()),
        ("failed", Some("other"))
    );
    assert!(warnings.unwrap().contains("not valid JSON"));
    assert_eq!(machine.runs(), 2);
    assert_eq!(machine.text("SELECT state FROM requests"), "failed");
    assert_eq!(
        machine.text("SELECT checkpoint_dirty_hash FROM followers"),
        before
    );
    assert_eq!(machine.count("SELECT failures_in_row FROM followers"), 1);
    assert_eq!(machine.count("SELECT transcript_offset FROM followers"), 0);
}

#[test]
fn a_reviewer_that_hangs_is_stopped_at_the_timeout() {
    let mut machine = renamed();
    machine
        .env
        .push(("SEGUIMI_REVIEW_TIMEOUT_MS", "600".into()));
    machine.plan(1, "hang", "");
    machine.stop_and_wait();
    let (outcome, kind, _) = review(&machine);
    assert_eq!(
        (outcome.as_str(), kind.as_deref()),
        ("failed", Some("timeout"))
    );
    let pid = machine.run_file(1, "pid");
    wait_for("the reviewer to be gone", || !alive(&pid));
    assert_eq!(machine.count("SELECT count(*) FROM items"), 0);
}

#[test]
fn a_reviewer_that_fails_or_is_missing_is_recorded() {
    let machine = renamed();
    machine.plan(1, "fail", "error: model unavailable");
    machine.stop_and_wait();
    let (outcome, kind, warnings) = review(&machine);
    assert_eq!(
        (outcome.as_str(), kind.as_deref()),
        ("failed", Some("other"))
    );
    assert!(warnings.unwrap().contains("model unavailable"));

    let machine = renamed();
    fs::remove_file(machine.bin().join("codex")).unwrap();
    machine.stop_and_wait();
    let (outcome, kind, warnings) = review(&machine);
    assert_eq!(
        (outcome.as_str(), kind.as_deref()),
        ("failed", Some("missing_cli"))
    );
    assert!(warnings.unwrap().contains("codex is not on PATH"));
}

#[test]
fn a_new_worker_takes_over_what_a_dead_one_left() {
    let machine = renamed();
    let follower = machine.text("SELECT id FROM followers");
    // A request that a worker claimed before it was killed, and the reviewer
    // it left behind: a process that leads its own group.
    machine
        .db()
        .execute(
            "INSERT INTO requests (id, follower_id, kind, not_before, state, claimed_by, claimed_at, created_at)
             VALUES ('left-behind', ?1, 'stop', 1, 'running', 999999999, 1, 1)",
            [&follower],
        )
        .unwrap();
    let mut orphan = {
        use std::os::unix::process::CommandExt;
        Command::new("/bin/sleep")
            .arg("60")
            .process_group(0)
            .spawn()
            .unwrap()
    };
    let pid = orphan.id().to_string();
    fs::create_dir_all(machine.state().join("reviewers")).unwrap();
    // The start time is read from the process, so let seguimi record it.
    let start = seguimi_core::process::start_of(orphan.id()).unwrap();
    fs::write(
        machine.state().join("reviewers/left-behind"),
        format!("{pid} {start}\n"),
    )
    .unwrap();

    let output = machine.seguimi(&["worker", "--once"]);
    assert!(output.status.success(), "{output:?}");
    orphan.wait().unwrap();
    assert!(!machine.state().join("reviewers/left-behind").exists());
    assert_eq!(machine.text("SELECT state FROM requests"), "done");
    assert_eq!(review(&machine).0, "empty");
    assert_eq!(machine.runs(), 1);
    // `--once` does not wait for the idle timeout.
    assert!(!machine.state().join("worker.pid").exists());
}

#[test]
fn a_second_worker_exits_while_one_holds_the_lock() {
    let machine = renamed();
    let _held = seguimi_core::queue::try_worker_lock(&machine.state())
        .unwrap()
        .unwrap();
    machine
        .db()
        .execute(
            "INSERT INTO requests (id, follower_id, kind, not_before, state, created_at)
             SELECT 'q', id, 'stop', 1, 'queued', 1 FROM followers",
            [],
        )
        .unwrap();
    assert!(machine.seguimi(&["worker", "--once"]).status.success());
    assert_eq!(machine.text("SELECT state FROM requests"), "queued");
    assert_eq!(machine.runs(), 0);
}

const FIRST: &str = "10000000-0000-4000-8000-000000000001";

/// Ends a turn with new activity and returns the review's `fresh` and outcome.
fn turn(machine: &Machine) -> (i64, String) {
    machine.say(&[DONE]);
    machine.stop_and_wait();
    machine
        .db()
        .query_row(
            "SELECT fresh, outcome FROM reviews ORDER BY id DESC LIMIT 1",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap()
}

fn conversations(machine: &Machine) -> Vec<(String, i64, bool)> {
    machine
        .db()
        .prepare(
            "SELECT conversation_id, reviews, retired_at IS NOT NULL FROM reviewer_sessions
             ORDER BY created_at, conversation_id",
        )
        .unwrap()
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap()
}

#[test]
fn a_follower_keeps_one_reviewer_conversation() {
    let machine = renamed();
    assert_eq!(turn(&machine), (1, "empty".into()));
    assert_eq!(machine.run_file(1, "resume").trim(), "");
    assert_eq!(turn(&machine), (0, "empty".into()));
    assert_eq!(turn(&machine), (0, "empty".into()));
    assert_eq!(machine.run_file(3, "resume").trim(), FIRST);
    assert!(machine.run_file(3, "argv").contains("exec\nresume\n"));
    assert_eq!(conversations(&machine), [(FIRST.to_owned(), 3, false)]);
    assert_eq!(
        machine.count("SELECT reviews_since_fresh FROM followers"),
        3
    );

    // After eight reviews the next one starts a new conversation.
    machine
        .db()
        .execute("UPDATE reviewer_sessions SET reviews = 8", [])
        .unwrap();
    assert_eq!(turn(&machine), (1, "empty".into()));
    assert_eq!(machine.run_file(4, "resume").trim(), "");
    assert_eq!(
        conversations(&machine),
        [
            (FIRST.to_owned(), 8, true),
            ("10000000-0000-4000-8000-000000000004".to_owned(), 1, false)
        ]
    );
    assert_eq!(
        machine.count("SELECT reviews_since_fresh FROM followers"),
        1
    );
}

fn config(machine: &Machine, text: &str) {
    let dir = machine.dir.path().join(".config/seguimi");
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join("config.toml"), text).unwrap();
}

#[test]
fn a_conversation_is_replaced_before_its_input_passes_fresh_after_kib() {
    let machine = renamed();
    // Room for one more full review of 80 KiB: 20 KiB.
    config(&machine, "[defaults]\nfresh_after_kib = 100\n");
    assert_eq!(turn(&machine), (1, "empty".into()));
    assert_eq!(
        machine.count("SELECT input_bytes FROM reviewer_sessions"),
        machine.count("SELECT input_bytes FROM reviews")
    );
    machine
        .db()
        .execute("UPDATE reviewer_sessions SET input_bytes = 20 * 1024", [])
        .unwrap();
    assert_eq!(turn(&machine), (0, "empty".into()));
    machine
        .db()
        .execute(
            "UPDATE reviewer_sessions SET input_bytes = 20 * 1024 + 1",
            [],
        )
        .unwrap();
    assert_eq!(turn(&machine), (1, "empty".into()));
    assert_eq!(machine.run_file(3, "resume").trim(), "");
}

#[test]
fn the_input_stays_under_max_input_kib_with_a_full_backlog() {
    let machine = renamed();
    config(&machine, "[budget]\nmax_input_kib = 8\n");
    let (workspace, follower) = machine
        .db()
        .query_row("SELECT workspace_id, id FROM followers", [], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })
        .unwrap();
    // Thirty open items of this follower and thirty of another one, each
    // with a long detail.
    let db = machine.db();
    for n in 0..60 {
        let owner = if n < 30 {
            Some(follower.as_str())
        } else {
            None
        };
        db.execute(
            "INSERT INTO items (id, workspace_id, follower_id, review_id, focus, kind, rank, title,
               detail, location_kind, location_json, quote, fingerprint, snippet_hash, state,
               created_at)
             VALUES (?1, ?2, ?3, 'r', 'general', 'finding', 1, 'A point that is open.', ?4,
               'line', '{\"file\":\"src/order.rs\",\"line\":2}', 'parse_price();', ?1, ?1,
               'open', ?5)",
            rusqlite::params![format!("s-b{n:03}"), workspace, owner, "d".repeat(1200), n],
        )
        .unwrap();
    }
    assert_eq!(turn(&machine), (1, "empty".into()));
    let input = machine.run_file(1, "stdin");
    assert!(input.len() <= 8 * 1024, "{}", input.len());
    assert!(
        input.contains("older open items of other reviewers are not shown]"),
        "{input}"
    );
    assert!(input.contains("- s-b029 "), "{input}");
}

#[test]
fn a_conversation_that_cannot_be_continued_is_replaced() {
    let machine = renamed();
    assert_eq!(turn(&machine), (1, "empty".into()));
    // The resume fails, and the same review runs again in a new conversation.
    machine.plan(2, "fail", "error: no rollout found for thread");
    assert_eq!(turn(&machine), (1, "empty".into()));
    assert_eq!(machine.runs(), 3);
    assert_eq!(machine.run_file(2, "resume").trim(), FIRST);
    assert_eq!(machine.run_file(3, "resume").trim(), "");
    assert!(
        review(&machine)
            .2
            .unwrap()
            .contains("could not be continued")
    );
    let third = "10000000-0000-4000-8000-000000000003";
    assert_eq!(
        conversations(&machine),
        [(FIRST.to_owned(), 1, true), (third.to_owned(), 1, false)]
    );

    // A reply from another conversation than the one continued is an error,
    // and is handled the same way.
    machine.plan(4, "stray", "{}");
    assert_eq!(turn(&machine), (1, "empty".into()));
    assert_eq!(machine.runs(), 5);
    assert_eq!(machine.run_file(4, "resume").trim(), third);
    assert_eq!(machine.run_file(5, "resume").trim(), "");
    let warnings = review(&machine).2.unwrap();
    assert!(
        warnings.contains("unexpected native reviewer session ID"),
        "{warnings}"
    );
    assert_eq!(
        conversations(&machine).last().unwrap(),
        &("10000000-0000-4000-8000-000000000005".to_owned(), 1, false)
    );
    assert_eq!(
        machine.count("SELECT count(*) FROM reviewer_sessions WHERE retired_at IS NULL"),
        1
    );
}

#[test]
fn the_worker_deletes_old_rows_when_it_starts() {
    let machine = renamed();
    // An event and a finished request from long ago.
    let long_ago = 1_000;
    machine
        .db()
        .execute_batch(&format!(
            "INSERT INTO events (at, kind) VALUES ({long_ago}, 'old');
             INSERT INTO requests (id, kind, not_before, state, created_at)
             VALUES ('old-request', 'now', 0, 'done', {long_ago});"
        ))
        .unwrap();
    machine.plan(
        1,
        "reply",
        r#"{"items":[],"results":[],"more":false,"coverage":{"level":"full","reason":"read the diff","commands":"none"}}"#,
    );
    machine.stop_and_wait();
    assert_eq!(
        machine.count("SELECT count(*) FROM events WHERE kind = 'old'"),
        0
    );
    assert_eq!(
        machine.count("SELECT count(*) FROM requests WHERE id = 'old-request'"),
        0
    );
    assert_eq!(
        machine.text("SELECT data_json FROM events WHERE kind = 'retention'"),
        r#"{"items":0,"suppressions":0,"requests":1,"events":1,"shadows":0}"#
    );
    // The review of the turn ran after it.
    assert_eq!(review(&machine).0, "empty");
}
