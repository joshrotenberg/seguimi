//! `seguimi hook`: one host event in, at most a few lines out.
//!
//! A hook never fails the host. It reads the payload, does one short
//! transaction and exits 0 whatever happens. Only a wrong command line exits
//! with 2, and that is clap's doing.

use std::{
    env,
    io::{self, Read},
    panic,
    path::PathBuf,
};

use seguimi_core::{
    config,
    db::{self, Access, Db},
    delivery, follower, ids, process, queue,
    session::{self, Provider, Seen},
    workspace,
};
use serde::Deserialize;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Event {
    Start,
    Stop,
    Prompt,
    Tool,
}

const MAX_PAYLOAD_BYTES: u64 = 1024 * 1024;

#[derive(Deserialize)]
struct Payload {
    session_id: String,
    transcript_path: Option<PathBuf>,
    cwd: PathBuf,
    hook_event_name: String,
    /// Only a subagent has one.
    agent_id: Option<String>,
    /// The tool of a `PostToolUse` event.
    tool_name: Option<String>,
    tool_input: Option<serde_json::Value>,
    /// True on a `Stop` that comes after a stop hook blocked the last one.
    #[serde(default)]
    stop_hook_active: bool,
}

impl Payload {
    /// Whether the tool call is seguimi's own: one of its MCP tools, or a
    /// shell command that runs the `seguimi` binary.
    fn own_call(&self) -> bool {
        if self
            .tool_name
            .as_deref()
            .is_some_and(|name| name.to_ascii_lowercase().contains("seguimi"))
        {
            return true;
        }
        let command = match self
            .tool_input
            .as_ref()
            .and_then(|input| input.get("command"))
        {
            Some(serde_json::Value::String(command)) => command.clone(),
            Some(serde_json::Value::Array(parts)) => parts
                .iter()
                .filter_map(serde_json::Value::as_str)
                .collect::<Vec<_>>()
                .join(" "),
            _ => return false,
        };
        // `bash -lc "seguimi items"` as Codex runs it, or the command itself.
        let words: Vec<&str> = command.split_whitespace().collect();
        let program = match words.as_slice() {
            [shell, flag, rest @ ..] if shell.ends_with("sh") && flag.starts_with('-') => rest
                .first()
                .map(|word| word.trim_matches(|c| c == '"' || c == '\'')),
            [first, ..] => Some(*first),
            [] => None,
        };
        program.is_some_and(|program| {
            std::path::Path::new(program)
                .file_name()
                .is_some_and(|name| name == "seguimi")
        })
    }
}

/// The delivery limits of the workspace of the session's first follower.
fn limits(conn: &rusqlite::Connection, provider: Provider, session_id: &str) -> delivery::Limits {
    let workspace: Option<String> = conn
        .query_row(
            "SELECT workspace_id FROM followers WHERE provider = ?1 AND session_id = ?2
               AND state IN ('active', 'paused')
             ORDER BY created_at, id LIMIT 1",
            rusqlite::params![provider.as_str(), session_id],
            |row| row.get(0),
        )
        .ok();
    match workspace {
        Some(workspace) => {
            let settings = workspace::settings(conn, config::dir().as_deref(), &workspace);
            delivery::Limits {
                max_lines_per_hour: settings.max_lines_per_hour,
                reminder_after_turns: settings.reminder_after_turns,
            }
        }
        None => delivery::Limits::default(),
    }
}

/// Follows a new session when the config says so.
fn follow_by_config(
    conn: &rusqlite::Connection,
    provider: Provider,
    session_id: &str,
    cwd: &std::path::Path,
    headless: bool,
    now: i64,
) -> Option<()> {
    let (key, root) = match workspace::git_key(cwd) {
        Some(found) => found,
        // A plain directory that the config names.
        None => {
            let root = cwd.canonicalize().ok()?;
            (root.to_string_lossy().into_owned(), root)
        }
    };
    let settings = config::workspace(config::dir().as_deref(), &root, &key);
    if !config::follows(&settings, &root) || (headless && settings.skip_headless) {
        return None;
    }
    let session = session::find(conn, provider, session_id).ok()??;
    let specs: Vec<crate::follow::Spec> = if settings.followers.is_empty() {
        vec![crate::follow::Spec {
            focus: settings.focus.clone(),
            reviewer: Some(settings.reviewer.clone()),
            ..crate::follow::Spec::default()
        }]
    } else {
        settings
            .followers
            .iter()
            .map(|spec| crate::follow::Spec {
                reviewer: spec.reviewer.clone().or(Some(settings.reviewer.clone())),
                ..crate::follow::Spec::from(spec)
            })
            .collect()
    };
    for spec in &specs {
        crate::follow::follow_session(conn, &session, spec, now).ok()?;
    }
    Some(())
}

pub fn run(provider: Provider) {
    // A panic must not reach the host either, not even as text.
    panic::set_hook(Box::new(|_| {}));
    let _ = panic::catch_unwind(|| {
        if let Some(output) = handle(provider, io::stdin().lock()) {
            println!("{output}");
        }
    });
}

fn set(name: &str) -> bool {
    env::var(name).is_ok_and(|value| value.parse::<u32>().is_ok_and(|depth| depth > 0))
}

fn handle(provider: Provider, input: impl Read) -> Option<String> {
    // Reviewer sessions are never followed.
    if set("SEGUIMI_REVIEWER_DEPTH") || set("SEGUIMI_DISABLE") {
        return None;
    }
    let mut body = Vec::new();
    input
        .take(MAX_PAYLOAD_BYTES + 1)
        .read_to_end(&mut body)
        .ok()?;
    if body.len() as u64 > MAX_PAYLOAD_BYTES {
        return None;
    }
    let payload: Payload = serde_json::from_slice(&body).ok()?;
    let event = match payload.hook_event_name.as_str() {
        "SessionStart" => Event::Start,
        "Stop" => Event::Stop,
        "UserPromptSubmit" => Event::Prompt,
        "PostToolUse" => Event::Tool,
        _ => return None,
    };
    let start = event == Event::Start;
    let own = payload.own_call();
    if !session::valid_id(&payload.session_id) {
        return None;
    }
    // A subagent's hooks only count its tool calls toward the session's.
    if payload.agent_id.as_deref().is_some_and(|id| !id.is_empty()) {
        if event == Event::Tool {
            let state_dir = db::state_dir()?;
            let mut db = Db::open(&state_dir.join(db::FILE_NAME), Access::Hook).ok()?;
            let tx = db.write().ok()?;
            session::count_tool_call(&tx, provider, &payload.session_id, own).ok()?;
            tx.commit().ok()?;
        }
        return None;
    }
    let transcript_path = payload
        .transcript_path
        .clone()
        .filter(|path| path.is_absolute())?;
    if !session::valid_id(&payload.session_id) || !payload.cwd.is_absolute() {
        return None;
    }

    let state_dir = db::state_dir()?;
    let mut db = Db::open(&state_dir.join(db::FILE_NAME), Access::Hook).ok()?;
    let now = ids::now_ms();
    let tx = db.write().ok()?;
    let host = process::host();
    session::upsert(
        &tx,
        &Seen {
            provider,
            session_id: &payload.session_id,
            transcript_path: &transcript_path,
            cwd: &payload.cwd,
            host,
            start,
        },
        now,
    )
    .ok()?;
    let mut output = None;
    let mut queued = 0;
    if event == Event::Tool {
        // seguimi's own calls are not the session's work, and never start a
        // review.
        let calls = session::count_tool_call(&tx, provider, &payload.session_id, own).ok()?;
        if !own {
            let config_dir = config::dir();
            let slowdown_after = |workspace_id: &str| {
                workspace::settings(&tx, config_dir.as_deref(), workspace_id).slowdown_after_wrong
            };
            queued = queue::enqueue_tools(
                &tx,
                provider,
                &payload.session_id,
                calls,
                now,
                &slowdown_after,
            )
            .ok()?;
        }
        // A finding from a review that ran during the turn, as context of
        // this tool call.
        let limits = || limits(&tx, provider, &payload.session_id);
        output = delivery::post_tool(&tx, provider, &payload.session_id, now, &limits)
            .ok()?
            .map(|text| {
                serde_json::json!({"hookSpecificOutput": {
                    "hookEventName": "PostToolUse",
                    "additionalContext": text,
                }})
                .to_string()
            });
    } else if event == Event::Prompt {
        session::start_turn(&tx, provider, &payload.session_id).ok()?;
        // The lines are recorded as delivered in this transaction, and
        // printed only once it has committed.
        let limits = limits(&tx, provider, &payload.session_id);
        output = delivery::prompt(&tx, provider, &payload.session_id, now, limits).ok()?;
    } else if start {
        let headless = host
            .and_then(|host| process::args(host.pid))
            .is_some_and(|args| process::headless(provider == Provider::Codex, &args));
        if headless {
            session::mark_headless(&tx, provider, &payload.session_id).ok()?;
        }
        // A session that had followers, even stopped ones, keeps what it chose.
        if !follower::any(&tx, provider, &payload.session_id).ok()? {
            follow_by_config(
                &tx,
                provider,
                &payload.session_id,
                &payload.cwd,
                headless,
                now,
            );
        }
        let mut lines: Vec<String> = follower::active(&tx, provider, &payload.session_id)
            .ok()?
            .iter()
            .map(follower::Follower::line)
            .collect();
        if !lines.is_empty() {
            lines.extend(delivery::session_start(&tx, provider, &payload.session_id).ok()?);
            lines.extend(crate::feedback::line());
        }
        output = (!lines.is_empty()).then(|| lines.join("\n"));
    } else {
        // The gate blocks a stop once; the turn goes on, and the stop after
        // it ends the turn. Codex has no gate until its output is tested.
        let gate = if provider == Provider::Claude && !payload.stop_hook_active {
            delivery::gate(&tx, provider, &payload.session_id, now).ok()?
        } else {
            None
        };
        if let Some(reason) = gate {
            output = Some(serde_json::json!({"decision": "block", "reason": reason}).to_string());
        } else if session::end_turn(&tx, provider, &payload.session_id).ok()? {
            queued = queue::enqueue_stop(&tx, provider, &payload.session_id, now).ok()?;
        }
    }
    tx.commit().ok()?;
    if queued > 0
        && let Ok(program) = env::current_exe()
    {
        let _ = queue::spawn_worker_if_idle(&state_dir, &program);
    }
    output
}
