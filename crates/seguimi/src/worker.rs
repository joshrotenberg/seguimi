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
    config,
    db::{self, Access, Db},
    events, failure, focus, follower, ids,
    input::{body, changes, shadow, transcript},
    items, oneoff, process, prompt,
    queue::{self, Claimed},
    retention,
    reviewer::{self, Launcher, Plan, Reply, Turn, registry},
    session::Provider,
    text, workspace,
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
/// A time from the environment, which tests set, or else from config.
fn millis(name: &str, seconds: i64) -> Duration {
    env::var(name)
        .ok()
        .and_then(|value| value.parse().ok())
        .map_or_else(
            || Duration::from_secs(seconds.max(0) as u64),
            Duration::from_millis,
        )
}

pub fn run(args: &Args) -> Result<()> {
    let state_dir = crate::state_dir()?;
    let Some(lock) = queue::try_worker_lock(&state_dir)? else {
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
    drop(lock);
    // A hook that queued work while this worker was leaving found the lock
    // held and started no worker. The queue shows it now.
    if result.is_ok() && !args.once && due_work(&state_dir) {
        let _ = env::current_exe().map(|program| queue::spawn_worker_if_idle(&state_dir, &program));
    }
    result
}

fn due_work(state_dir: &Path) -> bool {
    Db::open(&state_dir.join(db::FILE_NAME), Access::Cli)
        .ok()
        .and_then(|db| queue::next_due(db.conn()).ok().flatten())
        .is_some_and(|due| due <= ids::now_ms())
}

async fn work(db: &mut Db, state_dir: &Path, once: bool) -> Result<()> {
    let launcher = Launcher::new(state_dir.to_owned());
    let config_dir = config::dir();
    let user = config::user(config_dir.as_deref());
    let idle_timeout = millis("SEGUIMI_WORKER_IDLE_MS", user.worker_idle_timeout_s);
    // Old rows go before the first review. A failure here does not stop
    // reviews; the next worker tries again.
    if let Ok(tx) = db.write()
        && retention::prune(&tx, &user, ids::now_ms()).is_ok()
    {
        let _ = tx.commit();
    }
    let mut terminate = signal(SignalKind::terminate())?;
    let mut idle_since = Instant::now();
    loop {
        let claimed = {
            let tx = db.write()?;
            let caps = |workspace_id: &str| {
                queue::Caps::from(&workspace::settings(
                    &tx,
                    config_dir.as_deref(),
                    workspace_id,
                ))
            };
            let claimed = queue::claim_with(&tx, std::process::id(), ids::now_ms(), &caps)?;
            tx.commit()?;
            claimed
        };
        if let Some(request) = claimed {
            let stopped = AtomicBool::new(false);
            let stop = async {
                terminate.recv().await;
                stopped.store(true, Ordering::Relaxed);
            };
            let outcome = review(db.conn(), &launcher, &request, config_dir.as_deref(), stop).await;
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
    /// Set by the caller; an auto follower picks its preset every review.
    focus_pinned: bool,
    focus_text: Option<String>,
    /// The provider of this review.
    reviewer: Provider,
    /// `opposite`, `claude`, `codex` or `alternate`.
    reviewer_setting: String,
    /// The model and effort of this review, so that a change starts a new
    /// conversation.
    plan: String,
    checkpoint_commit: Option<String>,
    checkpoint_dirty_hash: Option<String>,
    transcript_path: PathBuf,
    transcript_offset: u64,
    transcript_anchor: Option<String>,
    provider: String,
    session_id: String,
    /// The reviewer conversation to continue, if this review is not fresh.
    conversation: Option<String>,
    /// What a one-off review covers. A follower's covers its workspace.
    scope: Option<String>,
    kind: workspace::Kind,
    /// Where the session works now, from its latest hook.
    cwd: PathBuf,
    /// The branch and worktree root the session is on at review time, in a
    /// Git workspace.
    branch: Option<String>,
    worktree: Option<String>,
    /// With `scope.branch_only_auto`: the files the branch changed.
    branch_files: Option<std::collections::BTreeSet<String>>,
    /// User prompts before the transcript offset.
    transcript_turns: u32,
    /// Open items the follower keeps; the oldest beyond age out.
    max_open_items: i64,
}

/// The workspace as the review header names it.
fn describe(kind: workspace::Kind, root: &Path) -> String {
    match kind {
        workspace::Kind::Git => format!("the Git repository at {}", root.display()),
        workspace::Kind::Dir => format!("the directory {}", root.display()),
        workspace::Kind::Transcript => "the session's transcript alone, with no files".to_owned(),
    }
}

/// The input budgets. A transcript workspace has no diff, so its activity
/// gets more room.
/// The branch, worktree and, with `scope.branch_only_auto`, the files the
/// branch changed, where the session works now. Nothing outside Git.
fn on_branch(subject: &mut Subject, settings: &config::Settings) {
    if subject.kind != workspace::Kind::Git {
        return;
    }
    let dir = if workspace::contains(&subject.root, &subject.cwd) {
        subject.cwd.clone()
    } else {
        subject.root.clone()
    };
    subject.branch = seguimi_core::git::branch(&dir);
    subject.worktree =
        seguimi_core::git::repository(&dir).map(|repo| repo.root.display().to_string());
    if settings.branch_only_auto {
        subject.branch_files = seguimi_core::git::branch_files(&dir);
    }
}

fn focus_of<'a>(focus: &str, text: Option<&'a str>) -> prompt::Focus<'a> {
    prompt::Focus {
        preset: focus::Preset::parse(focus),
        text,
    }
}

/// The budgets of a body. The cap is for the whole input, so the fixed
/// prompt comes off it.
fn limits(
    settings: &config::Settings,
    kind: workspace::Kind,
    focus: &prompt::Focus<'_>,
) -> body::Limits {
    let fixed = prompt::review(focus, "").len();
    let mut limits = body::Limits {
        total: (settings.max_input_kib as usize * 1024).saturating_sub(fixed),
        ..body::Limits::default()
    };
    if kind == workspace::Kind::Transcript {
        limits.activity = 56 * 1024;
    }
    limits
}

/// Only an ID in this form is passed to a provider's resume.
fn hyphenated_uuid(id: &str) -> bool {
    id.len() == 36 && uuid::Uuid::try_parse(id).is_ok()
}

/// The follower's open conversation with this reviewer. A review is fresh
/// when there is none, when it has had its share of reviews or of input
/// bytes, and after a review that failed.
fn conversation(
    conn: &Connection,
    follower_id: &str,
    reviewer: Provider,
    plan: &str,
    fresh_after: i64,
    max_input_bytes: i64,
) -> rusqlite::Result<Option<String>> {
    let found: Option<String> = conn
        .query_row(
            "SELECT r.conversation_id FROM reviewer_sessions r
             JOIN followers f ON f.id = r.follower_id
             WHERE r.follower_id = ?1 AND r.provider = ?2 AND r.retired_at IS NULL
               AND r.reviews < ?3 AND f.failures_in_row = 0 AND r.plan = ?4
               AND r.input_bytes <= ?5
             ORDER BY r.created_at DESC LIMIT 1",
            params![
                follower_id,
                reviewer.as_str(),
                fresh_after,
                plan,
                max_input_bytes
            ],
            |row| row.get(0),
        )
        .optional()?;
    Ok(found.filter(|id| hyphenated_uuid(id)))
}

/// The model and effort of a reviewer, from config.
fn plan_for(settings: &config::Settings, provider: Provider) -> Plan {
    let (model, effort) = match provider {
        Provider::Claude => (settings.claude_model.clone(), None),
        Provider::Codex => (
            settings.codex_model.clone(),
            settings.codex_effort.as_deref(),
        ),
    };
    Plan {
        provider,
        model,
        effort: effort.and_then(reviewer::Effort::parse),
    }
}

fn plan_key(plan: &Plan) -> String {
    format!(
        "{}|{}",
        plan.model.as_deref().unwrap_or_default(),
        plan.effort.map(reviewer::Effort::name).unwrap_or_default()
    )
}

/// The provider of the follower's last review that ran.
fn last_reviewer(conn: &Connection, subject: &Subject) -> rusqlite::Result<Option<Provider>> {
    let last: Option<String> = conn
        .query_row(
            "SELECT reviewer_provider FROM reviews
             WHERE follower_id = ?1 AND outcome IN ('items', 'empty')
             ORDER BY started_at DESC, id DESC LIMIT 1",
            [&subject.follower_id],
            |row| row.get(0),
        )
        .optional()?;
    Ok(last.as_deref().and_then(Provider::parse))
}

/// Moves an auto follower to the preset that fits what changed, and retires
/// its conversations. A turn with no file changes keeps the focus of a
/// follower that has reviewed file changes before: `design` is for sessions
/// that edit nothing. Keeps its focus when another follower of the session
/// has the new one. Returns the new preset when it moved.
fn switch_focus(
    conn: &Connection,
    subject: &Subject,
    changed: Option<&changes::Changes>,
    now: i64,
) -> rusqlite::Result<Option<focus::Preset>> {
    let names = changed.into_iter().flat_map(|changes| {
        changes
            .files
            .iter()
            .map(|file| file.name.as_str())
            .chain(changes.withheld.iter().map(String::as_str))
    });
    let preset = focus::detect(names);
    if preset.as_str() == subject.focus {
        return Ok(None);
    }
    if preset == focus::Preset::Design {
        let reviewed_files: bool = conn.query_row(
            "SELECT EXISTS (SELECT 1 FROM reviews WHERE follower_id = ?1
               AND focus IN ('general', 'writing') AND outcome != 'skipped')",
            [&subject.follower_id],
            |row| row.get(0),
        )?;
        if reviewed_files {
            return Ok(None);
        }
    }
    let moved = conn.execute(
        "UPDATE followers SET focus = ?2, wrong_streak = 0, updated_at = ?3
         WHERE id = ?1 AND NOT EXISTS (
           SELECT 1 FROM followers other
           WHERE other.provider = followers.provider AND other.session_id = followers.session_id
             AND other.focus = ?2)",
        params![subject.follower_id, preset.as_str(), now],
    )?;
    if moved == 0 {
        return Ok(None);
    }
    conn.execute(
        "UPDATE reviewer_sessions SET retired_at = ?2 WHERE follower_id = ?1 AND retired_at IS NULL",
        params![subject.follower_id, now],
    )?;
    Ok(Some(preset))
}

fn subject(conn: &Connection, follower_id: &str) -> rusqlite::Result<Option<Subject>> {
    conn.query_row(
        "SELECT f.workspace_id, w.root, f.focus, f.provider, f.session_id, f.checkpoint_commit,
                f.checkpoint_dirty_hash, f.transcript_offset, s.transcript_path,
                f.transcript_anchor, f.focus_pinned, f.focus_text, f.reviewer, w.kind, s.cwd,
                f.transcript_turns
         FROM followers f
         JOIN workspaces w ON w.id = f.workspace_id
         JOIN sessions s ON s.provider = f.provider AND s.session_id = f.session_id
         WHERE f.id = ?1",
        [follower_id],
        |row| {
            let provider: String = row.get(3)?;
            Ok(Subject {
                follower_id: follower_id.to_owned(),
                workspace_id: row.get(0)?,
                // A transcript workspace has no root: the reviewer runs in
                // the session's cwd.
                root: PathBuf::from(
                    row.get::<_, Option<String>>(1)?
                        .unwrap_or(row.get::<_, String>(14)?),
                ),
                focus: row.get(2)?,
                focus_pinned: row.get(10)?,
                focus_text: row.get(11)?,
                // Every follower has the opposite reviewer for now.
                // Set from the setting once the last review is known.
                reviewer: Provider::parse(&provider).map_or(Provider::Codex, Provider::opposite),
                reviewer_setting: row.get(12)?,
                plan: String::new(),
                session_id: row.get(4)?,
                provider,
                checkpoint_commit: row.get(5)?,
                checkpoint_dirty_hash: row.get(6)?,
                transcript_offset: row.get::<_, i64>(7)?.max(0) as u64,
                transcript_anchor: row.get(9)?,
                transcript_path: PathBuf::from(row.get::<_, String>(8)?),
                conversation: None,
                scope: None,
                kind: workspace::Kind::parse(&row.get::<_, String>(13)?)
                    .unwrap_or(workspace::Kind::Git),
                cwd: PathBuf::from(row.get::<_, String>(14)?),
                transcript_turns: row.get::<_, i64>(15)?.max(0) as u32,
                branch: None,
                worktree: None,
                branch_files: None,
                max_open_items: config::Settings::default().max_open_items,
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
    trimmed_json: Option<String>,
    reply: Option<items::Reply>,
    conversation_id: Option<String>,
    model: Option<String>,
    /// Whether the conversation of this review is a new one.
    fresh: bool,
    warnings: Vec<String>,
    /// Where the follower stands after a review that ran or was skipped:
    /// the workspace state, and the transcript offset, anchor and turns.
    reached: Option<(changes::State, u64, String, u32)>,
    /// What a review of a plain-dir workspace saw, to save when it ran.
    shadows: Vec<shadow::Update>,
}

impl Outcome {
    fn failed(kind: &'static str, error: &str) -> Self {
        Self {
            outcome: "failed",
            failure_kind: Some(kind),
            subject: None,
            started_at: ids::now_ms(),
            input_bytes: None,
            trimmed_json: None,
            reply: None,
            conversation_id: None,
            model: None,
            fresh: true,
            warnings: vec![text::bounded_redaction(error, 2000)],
            reached: None,
            shadows: Vec::new(),
        }
    }
}

async fn review(
    conn: &Connection,
    launcher: &Launcher,
    request: &Claimed,
    config_dir: Option<&Path>,
    stop: impl Future<Output = ()> + Send,
) -> Result<Outcome> {
    if let Some(oneoff) = &request.oneoff {
        return review_oneoff(conn, launcher, request, oneoff, config_dir, stop).await;
    }
    let started_at = ids::now_ms();
    let follower_id = request.follower_id.as_deref().unwrap_or_default();
    let Some(mut subject) = subject(conn, follower_id)? else {
        return Ok(Outcome::failed(
            "other",
            "The follower or its session is gone.",
        ));
    };
    let settings = workspace::settings(conn, config_dir, &subject.workspace_id);
    on_branch(&mut subject, &settings);
    let timeout = millis("SEGUIMI_REVIEW_TIMEOUT_MS", settings.review_timeout_s);
    let host = Provider::parse(&subject.provider).unwrap_or(Provider::Claude);
    subject.reviewer = follower::reviewer_for(
        &subject.reviewer_setting,
        host,
        last_reviewer(conn, &subject)?,
    );
    let plan = plan_for(&settings, subject.reviewer);
    subject.plan = plan_key(&plan);
    subject.max_open_items = settings.max_open_items;
    subject.conversation = conversation(
        conn,
        &subject.follower_id,
        subject.reviewer,
        &subject.plan,
        settings.fresh_after,
        // Room for one more full review under the cap.
        (settings.fresh_after_kib - settings.max_input_kib) * 1024,
    )?;
    let git = subject.kind == workspace::Kind::Git;
    let state = if git {
        changes::state(&subject.root)
    } else {
        changes::State {
            head: None,
            dirty_hash: String::new(),
        }
    };
    let activity = transcript::read(
        host,
        &subject.transcript_path,
        subject.transcript_offset,
        transcript::Options {
            anchor: subject.transcript_anchor.as_deref(),
            // The diff shows what an edit wrote.
            reduce_edits: subject.kind != workspace::Kind::Transcript,
            first_turn: subject.transcript_turns,
        },
    )
    .unwrap_or_else(|_| transcript::Activity {
        offset: subject.transcript_offset,
        anchor: subject.transcript_anchor.clone().unwrap_or_default(),
        turns: subject.transcript_turns,
        ..transcript::Activity::default()
    });
    let mut outcome = Outcome {
        outcome: "skipped",
        failure_kind: None,
        started_at,
        input_bytes: None,
        trimmed_json: None,
        reply: None,
        conversation_id: None,
        model: None,
        fresh: subject.conversation.is_none(),
        warnings: Vec::new(),
        reached: Some((
            state.clone(),
            activity.offset,
            activity.anchor.clone(),
            activity.turns,
        )),
        subject: None,
        shadows: Vec::new(),
    };
    // A session that left its workspace is not reviewed until it returns,
    // and its work waits for then.
    if subject.kind != workspace::Kind::Transcript
        && !workspace::contains(&subject.root, &subject.cwd)
    {
        outcome.reached = None;
        outcome.warnings.push(format!(
            "outside_workspace: the session works in {}, outside {}.",
            subject.cwd.display(),
            subject.root.display()
        ));
        outcome.subject = Some(subject);
        return Ok(outcome);
    }
    let unchanged = !git
        || (state.head == subject.checkpoint_commit
            && Some(&state.dirty_hash) == subject.checkpoint_dirty_hash.as_ref());
    if unchanged && activity.lines.is_empty() {
        outcome.subject = Some(subject);
        return Ok(outcome);
    }
    // The prompt that started this work can be before the offset.
    let latest_request = activity.latest_request.clone().or_else(|| {
        transcript::read(
            host,
            &subject.transcript_path,
            0,
            transcript::Options::default(),
        )
        .ok()
        .and_then(|whole| whole.latest_request)
    });
    let private = reviewer::private_under(&subject.root, launcher.state_dir());
    let changed = match subject.kind {
        workspace::Kind::Git => changes::since(
            &subject.root,
            subject.checkpoint_commit.as_deref(),
            &private,
        ),
        workspace::Kind::Dir => {
            let (changed, updates) = shadow::changes(
                conn,
                &subject.workspace_id,
                &subject.root,
                &subject.cwd,
                &activity.written,
                &private,
            )?;
            outcome.shadows = updates;
            changed
        }
        workspace::Kind::Transcript => None,
    };
    if !subject.focus_pinned
        && let Some(preset) = switch_focus(conn, &subject, changed.as_ref(), started_at)?
    {
        // A new focus is a new conversation.
        subject.focus = preset.as_str().to_owned();
        subject.conversation = None;
        outcome.fresh = true;
    }
    let (open, closed) = items::for_review(
        conn,
        &subject.workspace_id,
        &subject.follower_id,
        subject.branch.as_deref(),
        started_at,
    )?;
    let suppressed = items::suppressed_for_review(conn, &subject.workspace_id, &subject.focus)?;
    let mut notes = Vec::new();
    if activity.reset {
        notes.push(
            "The session's transcript was replaced or rewritten. The activity starts at its last user prompt."
                .to_owned(),
        );
    }
    let kind = subject.kind;
    let workspace_text = describe(kind, &subject.root);
    let focus = subject.focus.clone();
    let focus_text = subject.focus_text.clone();
    let (trigger, turn_running) = match request.kind {
        queue::Kind::Tools => (
            "the session made many tool calls since the last review",
            true,
        ),
        queue::Kind::Now => ("someone asked for a review", false),
        queue::Kind::Stop => ("a turn ended", false),
    };
    // A new conversation knows nothing of the open items, so it gets them in full.
    let build = |carry: bool| {
        let mut notes = notes.clone();
        if carry && !open.is_empty() {
            notes.push(
                "This reviewer conversation is new. The open items are from earlier ones."
                    .to_owned(),
            );
        }
        let built = body::build(
            &body::Parts {
                trigger,
                turn_running,
                focus: &focus,
                workspace: &workspace_text,
                scope: "the whole workspace",
                notes: &notes,
                carry,
                open: &open,
                closed: &closed,
                suppressed: &suppressed,
                latest_request: latest_request.as_deref(),
                activity: &activity.lines,
                changes: changed.as_ref(),
            },
            &limits(&settings, kind, &focus_of(&focus, focus_text.as_deref())),
        );
        let focus = focus_of(&focus, focus_text.as_deref());
        (prompt::review(&focus, &built.text), built.trimmed_json())
    };
    launch(
        launcher,
        &request.id,
        plan,
        &settings,
        host,
        subject,
        build,
        outcome,
        timeout,
        stop,
    )
    .await
}

/// The most file names a `path:` one-off lists for the reviewer.
const MAX_SCOPE_FILES: usize = 50;

/// A one-off review: always a fresh conversation, items without a follower,
/// and no checkpoint moves.
async fn review_oneoff(
    conn: &Connection,
    launcher: &Launcher,
    request: &Claimed,
    oneoff: &str,
    config_dir: Option<&Path>,
    stop: impl Future<Output = ()> + Send,
) -> Result<Outcome> {
    let started_at = ids::now_ms();
    let Ok(oneoff) = serde_json::from_str::<oneoff::Oneoff>(oneoff) else {
        return Ok(Outcome::failed(
            "other",
            "The one-off request cannot be read.",
        ));
    };
    let scope = match oneoff::Scope::parse(&oneoff.scope) {
        Ok(scope) => scope,
        Err(error) => return Ok(Outcome::failed("other", &error)),
    };
    type Found = (String, String, i64, String, String);
    let found: Option<Found> = conn
        .query_row(
            "SELECT s.transcript_path, coalesce(w.root, s.cwd), s.started_at, w.kind, s.cwd
             FROM sessions s, workspaces w
             WHERE s.provider = ?1 AND s.session_id = ?2 AND w.id = ?3",
            params![oneoff.provider, oneoff.session_id, oneoff.workspace_id],
            |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                ))
            },
        )
        .optional()?;
    let Some((transcript_path, root, session_started, kind, cwd)) = found else {
        return Ok(Outcome::failed(
            "other",
            "The session or its workspace is gone.",
        ));
    };
    let transcript_path = PathBuf::from(transcript_path);
    let root = PathBuf::from(root);
    let cwd = PathBuf::from(cwd);
    let kind = workspace::Kind::parse(&kind).unwrap_or(workspace::Kind::Git);
    if kind != workspace::Kind::Git
        && !matches!(scope, oneoff::Scope::SinceLast | oneoff::Scope::Transcript)
    {
        return Ok(Outcome::failed(
            "other",
            "This scope needs a Git workspace.",
        ));
    }
    let settings = workspace::settings(conn, config_dir, &oneoff.workspace_id);
    let timeout = millis("SEGUIMI_REVIEW_TIMEOUT_MS", settings.review_timeout_s);
    let host = Provider::parse(&oneoff.provider).unwrap_or(Provider::Claude);
    let reviewer = follower::reviewer_for(&oneoff.reviewer, host, None);
    let plan = plan_for(&settings, reviewer);
    let private = reviewer::private_under(&root, launcher.state_dir());
    let head = seguimi_core::git::head(&root);
    let mut notes = Vec::new();
    // Git changes, and where the transcript is read from.
    // Where the transcript is read from: offset, anchor and turns before it.
    type From = Option<(u64, Option<String>, u32)>;
    let (changed, from): (Option<changes::Changes>, From) = match &scope {
        oneoff::Scope::SinceLast => {
            let latest: Option<(Option<String>, i64, Option<String>, u32)> = conn
                .query_row(
                    "SELECT checkpoint_commit, transcript_offset, transcript_anchor,
                       transcript_turns FROM followers
                     WHERE provider = ?1 AND session_id = ?2 AND workspace_id = ?3
                     ORDER BY updated_at DESC, id LIMIT 1",
                    params![oneoff.provider, oneoff.session_id, oneoff.workspace_id],
                    |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
                )
                .optional()?;
            match latest {
                // A plain dir's changes come from the files the activity wrote.
                Some((_, offset, anchor, turns)) if kind != workspace::Kind::Git => {
                    (None, Some((offset.max(0) as u64, anchor, turns)))
                }
                None if kind != workspace::Kind::Git => (None, Some((0, None, 0))),
                Some((checkpoint, offset, anchor, turns)) => (
                    changes::since(&root, checkpoint.as_deref(), &private),
                    Some((offset.max(0) as u64, anchor, turns)),
                ),
                None => {
                    // The commit the session started at: the last one before it.
                    let before = seguimi_core::git::run(
                        &root,
                        &[
                            "rev-list",
                            "-1",
                            &format!("--before=@{}", session_started / 1000),
                            "HEAD",
                        ],
                    )
                    .and_then(|out| String::from_utf8(out).ok())
                    .map(|out| out.trim().to_owned())
                    .filter(|out| !out.is_empty());
                    (
                        changes::since(&root, before.or(head.clone()).as_deref(), &private),
                        Some((0, None, 0)),
                    )
                }
            }
        }
        oneoff::Scope::Path(glob) => {
            let (files, total) = changes::matching(&root, glob, &private, MAX_SCOPE_FILES);
            if total > 0 {
                let more = if total > files.len() {
                    format!(", and {} more", total - files.len())
                } else {
                    String::new()
                };
                notes.push(format!(
                    "Files in scope ({total}), to read in full: {}{more}.",
                    files.join(", ")
                ));
            }
            let changed = head
                .as_deref()
                .and_then(|head| changes::scoped(&root, head, None, Some(glob), &private));
            (changed, None)
        }
        oneoff::Scope::Commits(from, to) => {
            (changes::scoped(&root, from, Some(to), None, &private), None)
        }
        oneoff::Scope::Diff => (changes::since(&root, head.as_deref(), &private), None),
        oneoff::Scope::Transcript => (None, Some((0, None, 0))),
    };
    let activity = match &from {
        Some((offset, anchor, turns)) => transcript::read(
            host,
            &transcript_path,
            *offset,
            transcript::Options {
                anchor: anchor.as_deref(),
                reduce_edits: changed.is_some(),
                first_turn: *turns,
            },
        )
        .unwrap_or_default(),
        None => transcript::Activity::default(),
    };
    let changed = if kind == workspace::Kind::Dir && scope == oneoff::Scope::SinceLast {
        // Seen, not saved: a follower's next review still shows it.
        shadow::changes(
            conn,
            &oneoff.workspace_id,
            &root,
            &cwd,
            &activity.written,
            &reviewer::private_under(&root, launcher.state_dir()),
        )?
        .0
    } else {
        changed
    };
    let latest_request = activity.latest_request.clone().or_else(|| {
        transcript::read(host, &transcript_path, 0, transcript::Options::default())
            .ok()
            .and_then(|whole| whole.latest_request)
    });
    let (focus, focus_text) = match oneoff.focus.as_deref() {
        Some(focus) => (focus.to_owned(), oneoff.focus_text.clone()),
        None => {
            let names = changed.iter().flat_map(|changes| {
                changes
                    .files
                    .iter()
                    .map(|file| file.name.as_str())
                    .chain(changes.withheld.iter().map(String::as_str))
            });
            (
                focus::detect(names).as_str().to_owned(),
                oneoff.focus_text.clone(),
            )
        }
    };
    let subject = Subject {
        follower_id: String::new(),
        workspace_id: oneoff.workspace_id.clone(),
        root: root.clone(),
        focus: focus.clone(),
        focus_pinned: true,
        focus_text: focus_text.clone(),
        reviewer,
        reviewer_setting: oneoff.reviewer.clone(),
        plan: plan_key(&plan),
        checkpoint_commit: None,
        checkpoint_dirty_hash: None,
        transcript_path,
        transcript_offset: 0,
        transcript_anchor: None,
        provider: oneoff.provider.clone(),
        session_id: oneoff.session_id.clone(),
        conversation: None,
        scope: Some(scope.as_string()),
        kind,
        cwd,
        transcript_turns: 0,
        branch: None,
        worktree: None,
        branch_files: None,
        max_open_items: settings.max_open_items,
    };
    let mut subject = subject;
    on_branch(&mut subject, &settings);
    let mut outcome = Outcome {
        outcome: "skipped",
        failure_kind: None,
        started_at,
        input_bytes: None,
        trimmed_json: None,
        reply: None,
        conversation_id: None,
        model: None,
        fresh: true,
        warnings: Vec::new(),
        reached: None,
        subject: None,
        shadows: Vec::new(),
    };
    if changed.is_none() && activity.lines.is_empty() && notes.is_empty() {
        outcome
            .warnings
            .push("Nothing in the scope to review.".to_owned());
        outcome.subject = Some(subject);
        return Ok(outcome);
    }
    let (open, closed) = items::for_review(
        conn,
        &oneoff.workspace_id,
        "",
        subject.branch.as_deref(),
        started_at,
    )?;
    let suppressed = items::suppressed_for_review(conn, &oneoff.workspace_id, &focus)?;
    let workspace_text = describe(kind, &root);
    let described = scope.describe();
    let build = |_carry: bool| {
        let built = body::build(
            &body::Parts {
                trigger: "someone asked for a review",
                turn_running: false,
                focus: &focus,
                workspace: &workspace_text,
                scope: &described,
                notes: &notes,
                carry: true,
                open: &open,
                closed: &closed,
                suppressed: &suppressed,
                latest_request: latest_request.as_deref(),
                activity: &activity.lines,
                changes: changed.as_ref(),
            },
            &limits(&settings, kind, &focus_of(&focus, focus_text.as_deref())),
        );
        let focus = focus_of(&focus, focus_text.as_deref());
        (prompt::review(&focus, &built.text), built.trimmed_json())
    };
    launch(
        launcher,
        &request.id,
        plan,
        &settings,
        host,
        subject,
        build,
        outcome,
        timeout,
        stop,
    )
    .await
}

/// Runs the reviewer on the prompt that `build` makes, with the fallbacks
/// and the one retry, and records the reply in `outcome`. `build` gets
/// whether the reviewer conversation is new.
#[allow(clippy::too_many_arguments)]
async fn launch(
    launcher: &Launcher,
    key: &str,
    mut plan: Plan,
    settings: &config::Settings,
    host: Provider,
    subject: Subject,
    build: impl Fn(bool) -> (String, Option<String>),
    mut outcome: Outcome,
    timeout: Duration,
    stop: impl Future<Output = ()> + Send,
) -> Result<Outcome> {
    let (mut prompt, trimmed) = build(subject.conversation.is_none());
    outcome.input_bytes = Some(prompt.len());
    outcome.trimmed_json = trimmed;
    let schema = prompt::schema().to_string();
    let root = subject.root.clone();
    let resume = subject.conversation.clone();
    outcome.subject = Some(subject);
    let deadline = Instant::now() + timeout;
    let mut stop = std::pin::pin!(stop);
    let turn = Turn {
        key,
        prompt: &prompt,
        resume: resume.as_deref(),
        schema: &schema,
        deadline,
    };
    let mut reply = match launcher.review(&plan, &root, turn, stop.as_mut()).await {
        Ok(reply) => reply,
        // Also a reply from another conversation than the one continued.
        Err(error) if resume.is_some() => Reply {
            error: Some(error.to_string()),
            ..Reply::default()
        },
        Err(error) => return Err(error),
    };
    // A reviewer that is missing or signed out, when config lets the host's
    // own provider stand in.
    if settings.fallback_same && plan.provider != host && reply.error.is_some() {
        let kind = failure::classify(
            reply.error.as_deref().unwrap_or_default(),
            reply.missing_cli,
            reply.timed_out,
        );
        if matches!(kind, failure::Kind::MissingCli | failure::Kind::Signin) {
            outcome.warnings.push(format!(
                "The {} reviewer is {}, so {} reviewed instead, as fallback = \"same\" allows.",
                plan.provider.as_str(),
                kind.label(),
                host.as_str()
            ));
            plan = plan_for(settings, host);
            if let Some(subject) = outcome.subject.as_mut() {
                subject.reviewer = host;
                subject.plan = plan_key(&plan);
            }
            outcome.fresh = true;
            let (again, trimmed) = build(true);
            prompt = again;
            outcome.input_bytes = Some(prompt.len());
            outcome.trimmed_json = trimmed;
            let turn = Turn {
                key,
                prompt: &prompt,
                resume: None,
                schema: &schema,
                deadline,
            };
            reply = launcher.review(&plan, &root, turn, stop.as_mut()).await?;
        }
    }
    // A conversation that cannot be continued is replaced in the same review.
    if resume.is_some() && reply.error.is_some() && !reply.timed_out && !reply.missing_cli {
        outcome.warnings.push(format!(
            "The reviewer conversation could not be continued, so a new one was started: {}",
            text::bounded_redaction(reply.error.as_deref().unwrap_or_default(), 500)
        ));
        outcome.fresh = true;
        let (again, trimmed) = build(true);
        prompt = again;
        outcome.input_bytes = Some(prompt.len());
        outcome.trimmed_json = trimmed;
        let turn = Turn {
            key,
            prompt: &prompt,
            resume: None,
            schema: &schema,
            deadline,
        };
        reply = launcher.review(&plan, &root, turn, stop.as_mut()).await?;
    }
    let mut parsed = parse(&mut outcome, &reply);
    // One retry, in the same conversation, for a reply that is not the schema.
    if let (Some(Err(reason)), Some(conversation)) = (&parsed, reply.session_id.clone()) {
        let again = prompt::retry(reason);
        let turn = Turn {
            key,
            prompt: &again,
            resume: Some(&conversation),
            schema: &schema,
            deadline,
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
    outcome.failure_kind =
        Some(failure::classify(error, reply.missing_cli, reply.timed_out).as_str());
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
    let mut suppressed = 0;
    if let (Some(reply), Some(subject)) = (&outcome.reply, subject) {
        let session = format!("{}:{}", subject.provider, subject.session_id);
        let target = items::Target {
            workspace_id: &subject.workspace_id,
            follower_id: request.follower_id.as_deref(),
            review_id: &review_id,
            focus,
            session: Some(&session),
            branch: subject.branch.as_deref(),
            worktree: subject.worktree.as_deref(),
            branch_files: subject.branch_files.as_ref(),
        };
        // Results first, so that a point raised again after its fix is a
        // regression.
        let settled = items::settle(&tx, &target, &subject.root, &reply.results, now)?;
        outcome.warnings.extend(settled.warnings);
        let applied = items::apply(&tx, &target, &reply.items, now)?;
        state = if applied.new.is_empty() {
            "empty"
        } else {
            "items"
        };
        outcome.warnings.extend(applied.warnings);
        suppressed = applied.suppressed;
        if let Some(follower_id) = request.follower_id.as_deref() {
            items::age_out(&tx, follower_id, subject.max_open_items, now)?;
        }
    }
    tx.execute(
        "INSERT INTO reviews
           (id, request_id, follower_id, reviewer_provider, model, conversation_id, fresh, focus,
            scope_json, input_bytes, outcome, failure_kind, coverage, more, warnings_json,
            started_at, ended_at, trimmed_json, suppressed, reply_json)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17,
                 ?18, ?19, ?20)",
        params![
            review_id,
            request.id,
            request.follower_id,
            subject.map_or("codex", |subject| subject.reviewer.as_str()),
            outcome.model,
            outcome.conversation_id,
            outcome.fresh,
            focus,
            match subject.and_then(|subject| subject.scope.as_ref()) {
                Some(scope) => json!({"workspace": subject.map(|subject| &subject.workspace_id), "scope": scope}),
                None => json!({"workspace": subject.map(|subject| &subject.workspace_id)}),
            }
            .to_string(),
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
            outcome.trimmed_json,
            suppressed as i64,
            outcome
                .reply
                .as_ref()
                .and_then(|reply| serde_json::to_string(reply).ok()),
        ],
    )?;
    let raised: i64 = tx.query_row(
        "SELECT count(*) FROM items WHERE review_id = ?1",
        [&review_id],
        |row| row.get(0),
    )?;
    events::record(
        &tx,
        now,
        "review",
        events::About {
            follower: request.follower_id.as_deref(),
            review: Some(&review_id),
            item: None,
        },
        json!({
            "outcome": state,
            "reviewer": subject.map(|subject| subject.reviewer.as_str()),
            "focus": focus,
            "fresh": outcome.fresh,
            "items": raised,
            "suppressed": suppressed,
            "failure": outcome.failure_kind,
            "seconds": (now - outcome.started_at) / 1000,
        }),
    )?;
    match (&outcome.reached, subject) {
        (Some((reached, offset, anchor, turns)), Some(subject)) => {
            tx.execute(
                "UPDATE followers SET checkpoint_commit = ?2, checkpoint_dirty_hash = ?3,
                   transcript_offset = ?4, transcript_anchor = ?8, transcript_turns = ?9,
                   failures_in_row = 0,
                   backoff_until = NULL, updated_at = ?5,
                   reviews_since_fresh = CASE WHEN ?7 THEN ?6 ELSE reviews_since_fresh + ?6 END
                 WHERE id = ?1",
                params![
                    subject.follower_id,
                    reached.head,
                    reached.dirty_hash,
                    *offset as i64,
                    now,
                    state != "skipped",
                    outcome.fresh && state != "skipped",
                    anchor,
                    turns,
                ],
            )?;
            tx.execute(
                "UPDATE sessions SET tool_calls_since_review = 0
                 WHERE provider = ?1 AND session_id = ?2",
                params![subject.provider, subject.session_id],
            )?;
            shadow::save(&tx, &subject.workspace_id, &outcome.shadows, now)?;
        }
        // A review skipped with no place to reach, such as outside the
        // workspace, leaves the follower as it was.
        _ if state != "failed" => {}
        _ => {
            let kind = failure::Kind::parse(outcome.failure_kind.unwrap_or("other"));
            let failures: Option<i64> = tx
                .query_row(
                    "UPDATE followers SET failures_in_row = failures_in_row + 1, updated_at = ?2
                     WHERE id = ?1 RETURNING failures_in_row",
                    params![request.follower_id, now],
                    |row| row.get(0),
                )
                .optional()?;
            if let Some(failures) = failures {
                if kind.permanent() {
                    // The same review would fail again. It waits for the
                    // user, and its work stays for then.
                    tx.execute(
                        "UPDATE followers SET state = 'paused', paused_until = NULL,
                           backoff_until = NULL
                         WHERE id = ?1 AND state = 'active'",
                        [&request.follower_id],
                    )?;
                    tx.execute(
                        "INSERT INTO events (at, kind, follower_id, review_id, data_json)
                         VALUES (?1, 'paused', ?2, ?3, ?4)",
                        params![
                            now,
                            request.follower_id,
                            review_id,
                            json!({"failure": kind.as_str(), "reason": kind.label()}).to_string()
                        ],
                    )?;
                } else {
                    tx.execute(
                        "UPDATE followers SET backoff_until = ?2 WHERE id = ?1",
                        params![request.follower_id, now + failure::backoff_ms(failures)],
                    )?;
                }
            }
        }
    }
    // A one-off review keeps no conversation.
    if let Some(subject) = subject
        && state != "skipped"
        && request.follower_id.is_some()
    {
        let reviewer = subject.reviewer.as_str();
        let kept = outcome
            .conversation_id
            .as_deref()
            .filter(|id| state != "failed" && hyphenated_uuid(id));
        // A failed review ends its conversation, and a new one replaces the old.
        tx.execute(
            "UPDATE reviewer_sessions SET retired_at = ?4
             WHERE follower_id = ?1 AND provider = ?2 AND retired_at IS NULL
               AND conversation_id IS NOT ?3",
            params![subject.follower_id, reviewer, kept, now],
        )?;
        if let Some(conversation) = kept {
            tx.execute(
                "INSERT INTO reviewer_sessions
                   (follower_id, provider, conversation_id, reviews, created_at, plan, input_bytes)
                 VALUES (?1, ?2, ?3, 1, ?4, ?5, ?6)
                 ON CONFLICT DO UPDATE SET reviews = reviews + 1,
                   input_bytes = input_bytes + excluded.input_bytes",
                params![
                    subject.follower_id,
                    reviewer,
                    conversation,
                    now,
                    subject.plan,
                    outcome.input_bytes.unwrap_or(0) as i64
                ],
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
