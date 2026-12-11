//! `seguimi worker`: the one process that runs reviews.
//!
//! It takes the worker lock, puts back what a dead worker left, then claims
//! requests one at a time until none has been due for the idle timeout.

use std::{
    env, fs,
    path::{Path, PathBuf},
    sync::atomic::{AtomicBool, Ordering},
    time::Duration,
};

use rusqlite::{Connection, OptionalExtension, params};
use seguimi_core::{
    db::{self, Access, Db},
    ids,
    input::{changes, transcript},
    items, process, prompt,
    queue::{self, Claimed},
    reviewer::{Launcher, Plan, Reply, Turn, registry},
    session::Provider,
    text,
};
use serde_json::json;
use tokio::{
    signal::unix::{SignalKind, signal},
    time::Instant,
};

use crate::Result;

#[derive(clap::Args)]
pub struct Args {
    /// Exit as soon as no request is due, without the idle wait.
    #[arg(long)]
    once: bool,
}

/// A duration in milliseconds from the environment. Tests shorten the waits.
fn millis(name: &str, default: u64) -> Duration {
    Duration::from_millis(
        env::var(name)
            .ok()
            .and_then(|value| value.parse().ok())
            .unwrap_or(default),
    )
}

pub fn run(args: &Args) -> Result<()> {
    let state_dir = crate::state_dir()?;
    let Some(_lock) = queue::try_worker_lock(&state_dir)? else {
        return Ok(());
    };
    let pid_file = state_dir.join("worker.pid");
    if let Some(me) = process::identity() {
        fs::write(&pid_file, format!("{} {}\n", me.pid, me.start))?;
    }
    let result = (|| {
        let mut db = Db::open(&state_dir.join(db::FILE_NAME), Access::Full)?;
        queue::recover(db.conn(), std::process::id())?;
        registry::stop_all(&state_dir);
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        let result = runtime.block_on(work(&mut db, &state_dir, args.once));
        runtime.shutdown_background();
        result
    })();
    let _ = fs::remove_file(pid_file);
    result
}

async fn work(db: &mut Db, state_dir: &Path, once: bool) -> Result<()> {
    let launcher = Launcher::new(state_dir.to_owned());
    let idle_timeout = millis("SEGUIMI_WORKER_IDLE_MS", 120_000);
    let review_timeout = millis("SEGUIMI_REVIEW_TIMEOUT_MS", 300_000);
    let mut terminate = signal(SignalKind::terminate())?;
    let mut idle_since = Instant::now();
    loop {
        let claimed = {
            let tx = db.write()?;
            let claimed = queue::claim(&tx, std::process::id(), ids::now_ms())?;
            tx.commit()?;
            claimed
        };
        if let Some(request) = claimed {
            let stopped = AtomicBool::new(false);
            let stop = async {
                terminate.recv().await;
                stopped.store(true, Ordering::Relaxed);
            };
            let outcome = review(db.conn(), &launcher, &request, review_timeout, stop).await;
            if stopped.load(Ordering::Relaxed) {
                queue::release(db.conn(), &request.id)?;
                return Ok(());
            }
            let outcome =
                outcome.unwrap_or_else(|error| Outcome::failed("other", &error.to_string()));
            record(db, &request, outcome)?;
            idle_since = Instant::now();
            continue;
        }
        let idle_left = idle_timeout.saturating_sub(idle_since.elapsed());
        if once || idle_left.is_zero() {
            return Ok(());
        }
        let until_due = queue::next_due(db.conn())?.map_or(Duration::MAX, |due| {
            Duration::from_millis(due.saturating_sub(ids::now_ms()).max(1) as u64)
        });
        let nap = idle_left.min(until_due).min(Duration::from_secs(2));
        tokio::select! {
            _ = terminate.recv() => return Ok(()),
            () = tokio::time::sleep(nap) => {}
        }
    }
}

/// What the worker reads before a review.
struct Subject {
    follower_id: String,
    workspace_id: String,
    root: PathBuf,
    focus: String,
    reviewer: Provider,
    checkpoint_commit: Option<String>,
    checkpoint_dirty_hash: Option<String>,
    transcript_path: PathBuf,
    transcript_offset: u64,
    provider: String,
    session_id: String,
}

fn subject(conn: &Connection, follower_id: &str) -> rusqlite::Result<Option<Subject>> {
    conn.query_row(
        "SELECT f.workspace_id, w.root, f.focus, f.provider, f.session_id, f.checkpoint_commit,
                f.checkpoint_dirty_hash, f.transcript_offset, s.transcript_path
         FROM followers f
         JOIN workspaces w ON w.id = f.workspace_id
         JOIN sessions s ON s.provider = f.provider AND s.session_id = f.session_id
         WHERE f.id = ?1 AND w.root IS NOT NULL",
        [follower_id],
        |row| {
            let provider: String = row.get(3)?;
            Ok(Subject {
                follower_id: follower_id.to_owned(),
                workspace_id: row.get(0)?,
                root: PathBuf::from(row.get::<_, String>(1)?),
                focus: row.get(2)?,
                // Every follower has the opposite reviewer for now.
                reviewer: Provider::parse(&provider).map_or(Provider::Codex, Provider::opposite),
                session_id: row.get(4)?,
                provider,
                checkpoint_commit: row.get(5)?,
                checkpoint_dirty_hash: row.get(6)?,
                transcript_offset: row.get::<_, i64>(7)?.max(0) as u64,
                transcript_path: PathBuf::from(row.get::<_, String>(8)?),
            })
        },
    )
    .optional()
}

/// How one request ended, with what the review row needs.
struct Outcome {
    outcome: &'static str,
    failure_kind: Option<&'static str>,
    subject: Option<Subject>,
    started_at: i64,
    input_bytes: Option<usize>,
    reply: Option<items::Reply>,
    conversation_id: Option<String>,
    model: Option<String>,
    warnings: Vec<String>,
    /// Where the follower stands after a review that ran or was skipped.
    reached: Option<(changes::State, u64)>,
}

impl Outcome {
    fn failed(kind: &'static str, error: &str) -> Self {
        Self {
            outcome: "failed",
            failure_kind: Some(kind),
            subject: None,
            started_at: ids::now_ms(),
            input_bytes: None,
            reply: None,
            conversation_id: None,
            model: None,
            warnings: vec![text::bounded_redaction(error, 2000)],
            reached: None,
        }
    }
}

async fn review(
    conn: &Connection,
    launcher: &Launcher,
    request: &Claimed,
    timeout: Duration,
    stop: impl Future<Output = ()> + Send,
) -> Result<Outcome> {
    let started_at = ids::now_ms();
    let Some(subject) = subject(conn, &request.follower_id)? else {
        return Ok(Outcome::failed(
            "other",
            "The follower or its session is gone.",
        ));
    };
    let state = changes::state(&subject.root);
    let activity = transcript::read_claude(&subject.transcript_path, subject.transcript_offset)
        .unwrap_or_else(|_| transcript::Activity {
            offset: subject.transcript_offset,
            ..transcript::Activity::default()
        });
    let mut outcome = Outcome {
        outcome: "skipped",
        failure_kind: None,
        started_at,
        input_bytes: None,
        reply: None,
        conversation_id: None,
        model: None,
        warnings: Vec::new(),
        reached: Some((state.clone(), activity.offset)),
        subject: None,
    };
    let unchanged = state.head == subject.checkpoint_commit
        && Some(&state.dirty_hash) == subject.checkpoint_dirty_hash.as_ref();
    if unchanged && activity.lines.is_empty() {
        outcome.subject = Some(subject);
        return Ok(outcome);
    }
    // The prompt that started this work can be before the offset.
    let latest_request = activity.latest_request.clone().or_else(|| {
        transcript::read_claude(&subject.transcript_path, 0)
            .ok()
            .and_then(|whole| whole.latest_request)
    });
    let changed = changes::since(&subject.root, subject.checkpoint_commit.as_deref());
    let raised = items::open_of_follower(conn, &subject.follower_id)?;
    let prompt = prompt::review(&prompt::Body {
        workspace_root: &subject.root.to_string_lossy(),
        raised: &raised,
        latest_request: latest_request.as_deref(),
        activity: &activity.lines,
        changes: changed.as_deref(),
    });
    outcome.input_bytes = Some(prompt.len());
    let plan = Plan {
        provider: subject.reviewer,
        model: None,
        effort: None,
    };
    let schema = prompt::schema().to_string();
    let root = subject.root.clone();
    outcome.subject = Some(subject);
    let deadline = Instant::now() + timeout;
    let mut stop = std::pin::pin!(stop);
    let turn = Turn {
        key: &request.id,
        prompt: &prompt,
        resume: None,
        schema: &schema,
        deadline,
    };
    let mut reply = launcher.review(&plan, &root, turn, stop.as_mut()).await?;
    let mut parsed = parse(&mut outcome, &reply);
    // One retry, in the same conversation, for a reply that is not the schema.
    if let (Some(Err(reason)), Some(conversation)) = (&parsed, reply.session_id.clone()) {
        let again = prompt::retry(reason);
        let turn = Turn {
            prompt: &again,
            resume: Some(&conversation),
            ..turn
        };
        reply = launcher.review(&plan, &root, turn, stop.as_mut()).await?;
        parsed = parse(&mut outcome, &reply);
    }
    outcome.conversation_id = reply.session_id;
    outcome.model = reply.model;
    match parsed {
        Some(Ok(reply)) => {
            outcome.outcome = "reviewed";
            outcome.reply = Some(reply);
        }
        Some(Err(reason)) => {
            outcome.outcome = "failed";
            outcome.failure_kind = Some("other");
            outcome.warnings.push(format!(
                "The reply was not valid JSON for a review: {reason}"
            ));
        }
        None => outcome.outcome = "failed",
    }
    if outcome.outcome == "failed" {
        outcome.reached = None;
    }
    Ok(outcome)
}

/// The parsed reply, or `None` when the reviewer itself failed, with the
/// failure recorded.
fn parse(
    outcome: &mut Outcome,
    reply: &Reply,
) -> Option<std::result::Result<items::Reply, String>> {
    outcome.warnings.extend(
        reply
            .warnings
            .iter()
            .map(|warning| text::bounded_redaction(warning, 500)),
    );
    let Some(error) = &reply.error else {
        return Some(items::parse(&reply.text));
    };
    outcome.failure_kind = Some(if reply.missing_cli {
        "missing_cli"
    } else if reply.timed_out {
        "timeout"
    } else {
        "other"
    });
    outcome.warnings.push(text::bounded_redaction(error, 2000));
    None
}

/// Writes the review, its items and the follower's new checkpoint in one
/// transaction. A failed review leaves the checkpoint, so its work stays for
/// the next one.
fn record(db: &mut Db, request: &Claimed, mut outcome: Outcome) -> Result<()> {
    let tx = db.write()?;
    let now = ids::now_ms();
    let review_id = ids::new_id();
    let subject = outcome.subject.as_ref();
    let focus = subject.map_or("general", |subject| subject.focus.as_str());
    let mut state = outcome.outcome;
    if let (Some(reply), Some(subject)) = (&outcome.reply, subject) {
        let applied = items::apply(
            &tx,
            &items::Target {
                workspace_id: &subject.workspace_id,
                follower_id: &subject.follower_id,
                review_id: &review_id,
                focus,
            },
            &reply.items,
            now,
        )?;
        state = if applied.new.is_empty() {
            "empty"
        } else {
            "items"
        };
        outcome.warnings.extend(applied.warnings);
    }
    tx.execute(
        "INSERT INTO reviews
           (id, request_id, follower_id, reviewer_provider, model, conversation_id, fresh, focus,
            scope_json, input_bytes, outcome, failure_kind, coverage, more, warnings_json,
            started_at, ended_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, 1, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16)",
        params![
            review_id,
            request.id,
            request.follower_id,
            subject.map_or("codex", |subject| subject.reviewer.as_str()),
            outcome.model,
            outcome.conversation_id,
            focus,
            json!({"workspace": subject.map(|subject| &subject.workspace_id)}).to_string(),
            outcome.input_bytes.map(|bytes| bytes as i64),
            state,
            outcome.failure_kind,
            outcome.reply.as_ref().map(|reply| json!({
                "level": reply.coverage.level,
                "reason": text::bounded_redaction(&reply.coverage.reason, 200),
                "commands": reply.coverage.commands,
            })
            .to_string()),
            outcome.reply.as_ref().map(|reply| reply.more),
            (!outcome.warnings.is_empty()).then(|| json!(outcome.warnings).to_string()),
            outcome.started_at,
            now,
        ],
    )?;
    match (&outcome.reached, subject) {
        (Some((reached, offset)), Some(subject)) => {
            tx.execute(
                "UPDATE followers SET checkpoint_commit = ?2, checkpoint_dirty_hash = ?3,
                   transcript_offset = ?4, failures_in_row = 0, updated_at = ?5,
                   reviews_since_fresh = reviews_since_fresh + ?6
                 WHERE id = ?1",
                params![
                    subject.follower_id,
                    reached.head,
                    reached.dirty_hash,
                    *offset as i64,
                    now,
                    state != "skipped",
                ],
            )?;
            tx.execute(
                "UPDATE sessions SET tool_calls_since_review = 0
                 WHERE provider = ?1 AND session_id = ?2",
                params![subject.provider, subject.session_id],
            )?;
        }
        _ => {
            tx.execute(
                "UPDATE followers SET failures_in_row = failures_in_row + 1, updated_at = ?2
                 WHERE id = ?1",
                params![request.follower_id, now],
            )?;
        }
    }
    let request_state = match state {
        "failed" | "skipped" => state,
        _ => "done",
    };
    queue::finish(&tx, &request.id, request_state, &review_id)?;
    tx.commit()?;
    Ok(())
}
