//! The read-only commands: `log`, `status`, `stats` and `doctor`, as text
//! and as JSON. The JSON of each has a recorded shape (keys and value types)
//! in `tests/shapes/`, so a change to it is a deliberate one. Set
//! `SEGUIMI_BLESS=1` to record a new shape.

mod common;

use std::{fs, path::Path};

use common::{DONE, EDIT, Machine, USER, reply_with_item};
use serde_json::{Map, Value, json};

/// The keys and value types of a document. An array has the shape of its
/// first element.
fn shape(value: &Value) -> Value {
    match value {
        Value::Null => json!("null"),
        Value::Bool(_) => json!("bool"),
        Value::Number(_) => json!("number"),
        Value::String(_) => json!("string"),
        Value::Array(items) => json!([items.first().map(shape).unwrap_or(json!("empty"))]),
        Value::Object(map) => {
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort();
            Value::Object(
                keys.into_iter()
                    .map(|key| (key.clone(), shape(&map[key])))
                    .collect::<Map<_, _>>(),
            )
        }
    }
}

fn assert_shape(name: &str, value: &Value) {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/shapes")
        .join(format!("{name}.json"));
    let found = format!("{:#}\n", shape(value));
    if std::env::var_os("SEGUIMI_BLESS").is_some() {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, &found).unwrap();
        return;
    }
    let recorded = fs::read_to_string(&path).unwrap_or_default();
    assert_eq!(
        found, recorded,
        "the JSON of {name} changed shape. If that is meant, run with SEGUIMI_BLESS=1."
    );
}

fn stdout(output: &std::process::Output) -> String {
    assert!(output.status.success(), "{output:?}");
    String::from_utf8(output.stdout.clone()).unwrap()
}

fn json_of(machine: &Machine, args: &[&str]) -> Value {
    serde_json::from_str(&stdout(&machine.seguimi(args))).unwrap()
}

/// A followed session whose one review raised an item that a person then
/// closed as fixed.
fn reviewed() -> (Machine, String) {
    let mut machine = Machine::new();
    machine.env.push(("TZ", "UTC".to_owned()));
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
    (machine, id)
}

#[test]
fn the_log_shows_what_happened_and_one_review_in_full() {
    let (machine, id) = reviewed();
    let mut close = machine.command(&["close", &id, "fixed"]);
    close.current_dir(machine.repo());
    assert!(close.output().unwrap().status.success());

    let log = json_of(&machine, &["log", "--json"]);
    let kinds: Vec<&str> = log["events"]
        .as_array()
        .unwrap()
        .iter()
        .map(|event| event["kind"].as_str().unwrap())
        .collect();
    // The agent's fix is a claim, until the reviewer confirms it.
    assert_eq!(kinds, ["followed", "raised", "review", "claimed"]);
    assert_shape("log", &log);
    let text = stdout(&machine.seguimi(&["log"]));
    let lines: Vec<&str> = text.lines().collect();
    assert_eq!(lines.len(), 4, "{text}");
    assert!(
        lines[1].contains(&format!(" raised {id} review ")),
        "{text}"
    );
    assert!(
        lines[1].ends_with("kind=finding regression_of=null") || lines[1].ends_with("kind=finding"),
        "{text}"
    );
    assert!(lines[2].contains(" outcome=items "), "{text}");
    assert!(lines[3].ends_with(&format!("claimed {id}")), "{text}");
    // The newest one, and the events of one item.
    assert_eq!(
        stdout(&machine.seguimi(&["log", "--limit", "1"]))
            .lines()
            .count(),
        1
    );
    let of_item = json_of(&machine, &["log", "--item", &id, "--json"]);
    assert_eq!(of_item["events"].as_array().unwrap().len(), 2);

    // One review, by the start of its id.
    let review = machine.text("SELECT id FROM reviews");
    let full = stdout(&machine.seguimi(&["log", "--review", &review[..12]]));
    assert!(full.starts_with(&format!("review {review} at ")), "{full}");
    assert!(
        full.contains("\nreviewer codex, general focus, new conversation\n"),
        "{full}"
    );
    assert!(full.contains("\noutcome items, 0 suppressed\n"), "{full}");
    assert!(
        full.contains("\ncoverage full: read both files (commands ran)\n"),
        "{full}"
    );
    assert!(
        full.contains("\"title\": \"The caller still uses the old name.\""),
        "{full}"
    );
    assert!(full.contains("\nevents:\n"), "{full}");
    let review_json = json_of(&machine, &["log", "--review", &review, "--json"]);
    assert_eq!(review_json["reply"]["items"][0]["kind"], "finding");
    assert_eq!(review_json["events"].as_array().unwrap().len(), 2);
    assert_shape("log-review", &review_json);

    let unknown = machine.seguimi(&["log", "--review", "zzzzzzzz"]);
    assert!(!unknown.status.success());
    assert_eq!(
        String::from_utf8(unknown.stderr).unwrap(),
        "seguimi: no review zzzzzzzz\n"
    );
}

#[test]
fn status_shows_the_followers_queue_and_budget() {
    let (machine, _) = reviewed();
    let status = json_of(&machine, &["status", "--json"]);
    assert_eq!(status["session"], format!("claude:{}", common::SESSION));
    let follower = &status["followers"][0];
    assert_eq!(follower["focus"], "general");
    assert_eq!(follower["auto"], true);
    assert_eq!(follower["state"], "active");
    assert_eq!(follower["reviewer"], "opposite");
    assert_eq!(follower["last_review"]["outcome"], "items");
    assert_eq!(follower["next"]["held"], "now");
    assert_eq!(
        follower["open"],
        json!({"findings": 1, "notes": 0, "claimed": 0})
    );
    assert_eq!(
        status["queue"],
        json!({"queued": 0, "due": 0, "running": 0})
    );
    assert_eq!(status["worker"]["reviewing"], false);
    assert_eq!(status["budget"]["global"], json!({"cap": 30, "left": 29}));
    assert_eq!(status["budget"]["workspaces"][0]["left"], 11);
    assert_shape("status", &status);

    let text = stdout(&machine.seguimi(&["status"]));
    let lines: Vec<&str> = text.lines().collect();
    assert_eq!(lines[0], format!("session claude:{}", common::SESSION));
    assert!(
        lines[1].ends_with(": auto, now general focus, opposite reviewer, active"),
        "{text}"
    );
    assert!(lines[3].starts_with("  last review "), "{text}");
    assert!(lines[3].ends_with(" items; next now"), "{text}");
    assert_eq!(lines[4], "  open 1 finding, 0 notes; 0 suppressions here");
    assert_eq!(lines[5], "worker not reviewing");
    assert_eq!(lines[6], "queue 0 queued (0 due), 0 running");
    assert!(
        lines[7].starts_with("budget 29 of 30 reviews left this hour; 11 of 12 in "),
        "{text}"
    );

    // A paused follower waits to be resumed.
    assert!(
        machine
            .seguimi(&["pause", "--minutes", "30"])
            .status
            .success()
    );
    let paused = json_of(&machine, &["status", "--json"]);
    assert_eq!(paused["followers"][0]["state"], "paused");
    assert_eq!(paused["followers"][0]["next"]["held"], "paused");
    assert!(paused["followers"][0]["next"]["at"].is_number());
}

#[test]
fn stats_count_reviews_and_what_became_of_their_items() {
    let (machine, id) = reviewed();
    let empty = json_of(&machine, &["stats", "--json", "--since", "1d"]);
    let row = &empty["rows"][0];
    assert_eq!(
        (
            row["focus"].as_str(),
            row["reviewer"].as_str(),
            row["reviews"].as_i64(),
            row["items"].as_i64(),
            row["open"].as_i64(),
            row["fixed"].as_i64()
        ),
        (
            Some("general"),
            Some("codex"),
            Some(1),
            Some(1),
            Some(1),
            Some(0)
        )
    );
    assert!(row["median_fix_minutes"].is_null());
    let mut close = machine.command(&["close", &id, "fixed"]);
    close.current_dir(machine.repo());
    assert!(close.output().unwrap().status.success());
    // The agent's claim is not a fix yet.
    let claimed = json_of(&machine, &["stats", "--json"]);
    assert_eq!(
        (&claimed["rows"][0]["claimed"], &claimed["rows"][0]["fixed"]),
        (&json!(1), &json!(0))
    );
    // A person's close is final.
    machine
        .db()
        .execute("UPDATE sessions SET host_pid = 1, host_start = 1", [])
        .unwrap();
    assert!(machine.seguimi(&["close", &id, "fixed"]).status.success());
    let stats = json_of(&machine, &["stats", "--json"]);
    assert_eq!(stats["rows"][0]["fixed"], 1);
    assert_eq!(stats["rows"][0]["claimed"], 0);
    assert_eq!(stats["rows"][0]["median_fix_minutes"], 0);
    assert_shape("stats", &stats);
    let text = stdout(&machine.seguimi(&["stats"]));
    let lines: Vec<&str> = text.lines().collect();
    assert!(lines[0].starts_with("since "), "{text}");
    assert!(lines[1].starts_with("focus    reviewer  reviews"), "{text}");
    assert!(
        lines[2].starts_with("general  codex     1        0      0       1      100%"),
        "{text}"
    );

    let bad = machine.seguimi(&["stats", "--since", "7w"]);
    assert!(!bad.status.success());
    // Long ago, nothing.
    let mut later = machine.command(&["stats", "--since", "1m"]);
    later.env("SEGUIMI_CLOCK_OFFSET_MS", "3600000");
    let none = String::from_utf8(later.output().unwrap().stdout).unwrap();
    assert!(none.starts_with("No reviews since "), "{none}");
}

#[test]
fn doctor_checks_the_clis_sign_in_and_setup() {
    let machine = Machine::new().with_claude();
    let checks = |machine: &Machine| -> (Value, bool) {
        let output = machine.seguimi(&["doctor", "--json"]);
        (
            serde_json::from_slice(&output.stdout).unwrap(),
            output.status.success(),
        )
    };
    let find = |value: &Value, name: &str| -> (String, String) {
        let check = value["checks"]
            .as_array()
            .unwrap()
            .iter()
            .find(|check| check["name"] == name)
            .unwrap_or_else(|| panic!("no check {name} in {value}"))
            .clone();
        (
            check["level"].as_str().unwrap().to_owned(),
            check["detail"].as_str().unwrap().to_owned(),
        )
    };
    let (value, _) = checks(&machine);
    assert_shape("doctor", &value);
    let (level, detail) = find(&value, "claude");
    assert_eq!(level, "ok");
    assert!(detail.starts_with("2.1.339 (Claude Code) at "), "{detail}");
    assert_eq!(find(&value, "claude flags").0, "ok");
    // The account is not shown.
    assert_eq!(
        find(&value, "claude sign-in"),
        ("ok".to_owned(), "signed in (claude.ai)".to_owned())
    );
    assert!(!value.to_string().contains("example.com"));
    assert!(find(&value, "codex").1.starts_with("codex-cli 0.173.0 at "));
    assert_eq!(find(&value, "codex flags").0, "ok");
    assert_eq!(
        find(&value, "codex sign-in"),
        ("ok".to_owned(), "Logged in using ChatGPT".to_owned())
    );
    assert_eq!(find(&value, "database").0, "ok");
    assert_eq!(find(&value, "claude plugin").0, "warn");
    assert_eq!(find(&value, "codex plugin").0, "warn");
    assert_eq!(
        find(&value, "config"),
        ("ok".to_owned(), "no warnings".to_owned())
    );

    // Signed out, a stray key, state of the old build, and a Codex plugin
    // whose hooks are not trusted.
    fs::write(machine.dir.path().join("claude-signed-out"), "").unwrap();
    fs::write(machine.dir.path().join("codex-signed-out"), "").unwrap();
    let config = machine.dir.path().join(".config/seguimi");
    fs::create_dir_all(&config).unwrap();
    fs::write(config.join("config.toml"), "[defaults]\nnope = 1\n").unwrap();
    fs::write(machine.state().join("journal.db"), "").unwrap();
    let codex = machine.dir.path().join(".codex");
    fs::create_dir_all(&codex).unwrap();
    fs::write(
        codex.join("config.toml"),
        "[plugins.\"seguimi@seguimi-local\"]\nenabled = true\n\n\
         [hooks.state.\"seguimi@seguimi-local:hooks/hooks.json:stop:0:0\"]\n\
         trusted_hash = \"sha256:00\"\n\n\
         [mcp_servers.seguimi]\ncommand = \"seguimi\"\n",
    )
    .unwrap();
    let (value, ok) = checks(&machine);
    assert!(!ok);
    assert_eq!(
        find(&value, "claude sign-in"),
        (
            "fail".to_owned(),
            "not signed in: run claude, then /login".to_owned()
        )
    );
    assert_eq!(
        find(&value, "codex sign-in"),
        (
            "fail".to_owned(),
            "not signed in: run codex login".to_owned()
        )
    );
    assert_eq!(
        find(&value, "config"),
        (
            "warn".to_owned(),
            "config.toml: unknown key defaults.nope".to_owned()
        )
    );
    assert!(find(&value, "old state").1.contains("journal.db"));
    assert_eq!(find(&value, "codex plugin").0, "ok");
    let (level, detail) = find(&value, "codex hooks");
    assert_eq!(level, "warn");
    assert!(
        detail.starts_with("not trusted: session_start, user_prompt_submit, post_tool_use."),
        "{detail}"
    );
    assert_eq!(find(&value, "codex tools").0, "warn");
    let text = machine.seguimi(&["doctor"]);
    assert!(!text.status.success());
    assert_eq!(
        String::from_utf8(text.stderr).unwrap(),
        "seguimi: some checks failed\n"
    );
    assert!(
        String::from_utf8(text.stdout)
            .unwrap()
            .contains("\nFAIL codex sign-in: not signed in: run codex login\n")
    );
}
