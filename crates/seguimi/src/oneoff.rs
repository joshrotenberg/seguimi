//! `seguimi review-now` and the MCP tool `review_now`: one review outside any
//! follower.

use std::{
    path::Path,
    time::{Duration, Instant},
};

use rusqlite::{Connection, OptionalExtension, params};
use seguimi_core::{
    delivery, focus, git, ids,
    oneoff::{self, Oneoff, Scope},
    queue,
    session::Provider,
    workspace,
};
use serde_json::{Value, json};

use crate::{Result, follow};

/// How often a waiting caller reads the request.
const POLL: Duration = Duration::from_millis(250);
const DEFAULT_TIMEOUT_S: u64 = 300;

#[derive(clap::Args)]
pub struct Args {
    /// The session, by its native ID. Without it, the session that this
    /// command runs in.
    #[arg(long)]
    session: Option<String>,
    /// The host of the session named with --session.
    #[arg(long, value_enum, default_value = "claude", requires = "session")]
    provider: crate::Host,
    /// general, writing, design, or custom with --focus-text. Without it, one
    /// that fits what the scope covers.
    #[arg(long)]
    focus: Option<String>,
    /// What to look for, in your words.
    #[arg(long)]
    focus_text: Option<String>,
    /// since_last (the default), path:<glob>, commits:<a>..<b>, diff, or
    /// transcript.
    #[arg(long)]
    scope: Option<String>,
    /// opposite (the default), claude or codex.
    #[arg(long)]
    reviewer: Option<String>,
    /// Wait for the review and print its items.
    #[arg(long)]
    wait: bool,
    /// The most seconds to wait. The review keeps running after it.
    #[arg(long)]
    timeout_s: Option<u64>,
}

/// What a one-off asks for.
#[derive(Default)]
pub struct Want<'a> {
    pub focus: Option<&'a str>,
    pub focus_text: Option<&'a str>,
    pub scope: Option<&'a str>,
    pub reviewer: Option<&'a str>,
    pub wait: bool,
    pub timeout_s: Option<u64>,
}

/// Where a one-off stands when the call returns.
pub struct Asked {
    pub request_id: String,
    /// `queued`, `running`, `done`, `failed` or `skipped`.
    pub state: String,
    pub review_id: Option<String>,
    /// `items`, `empty`, `skipped` or `failed`, once it ran.
    pub outcome: Option<String>,
    pub failure: Option<String>,
    pub warning: Option<String>,
    /// The new items: ID and line.
    pub items: Vec<(String, String)>,
    pub waited_s: Option<u64>,
}

impl Asked {
    pub fn text(&self) -> String {
        let Some(review) = &self.review_id else {
            return match self.waited_s {
                Some(waited) => format!(
                    "review {} still running after {waited}s. Its items come with a later prompt.",
                    self.request_id
                ),
                None => format!(
                    "review {} requested. Its items come with a later prompt.",
                    self.request_id
                ),
            };
        };
        match self.outcome.as_deref() {
            Some("items") => {
                let noun = if self.items.len() == 1 {
                    "item"
                } else {
                    "items"
                };
                let mut lines = vec![
                    format!("review {review} done: {} new {noun}.", self.items.len()),
                    delivery::HEADING.to_owned(),
                ];
                lines.extend(self.items.iter().map(|(_, line)| line.clone()));
                lines.join("\n")
            }
            Some("empty") => format!("review {review} done: nothing new."),
            Some("skipped") => format!(
                "review {review} skipped: {}",
                self.warning.as_deref().unwrap_or("nothing to review.")
            ),
            _ => format!(
                "review {review} failed ({}): {}",
                self.failure.as_deref().unwrap_or("other"),
                self.warning.as_deref().unwrap_or_default()
            ),
        }
    }

    pub fn json(&self) -> Value {
        json!({
            "request_id": self.request_id,
            "state": self.state,
            "review_id": self.review_id,
            "outcome": self.outcome,
            "failure": self.failure,
            "items": self.items.iter().map(|(id, line)| json!({"id": id, "line": line})).collect::<Vec<_>>(),
        })
    }
}

pub fn run(args: &Args) -> Result<()> {
    let session = args
        .session
        .as_deref()
        .map(|id| (Provider::from(args.provider), id));
    let want = Want {
        focus: args.focus.as_deref(),
        focus_text: args.focus_text.as_deref(),
        scope: args.scope.as_deref(),
        reviewer: args.reviewer.as_deref(),
        wait: args.wait,
        timeout_s: args.timeout_s,
    };
    println!(
        "{}",
        review_now(&crate::state_dir()?, session, &want)?.text()
    );
    Ok(())
}

/// Queues a one-off review of the named session, or of the one this
/// process runs in, and with `wait` waits for it.
pub fn review_now(
    state_dir: &Path,
    session: Option<(Provider, &str)>,
    want: &Want<'_>,
) -> Result<Asked> {
    let reviewer = want.reviewer.unwrap_or("opposite");
    if !oneoff::REVIEWERS.contains(&reviewer) {
        return Err(format!("unknown reviewer {reviewer}: use opposite, claude or codex").into());
    }
    let mut scope = Scope::parse(want.scope.unwrap_or_default())?;
    let (focus, focus_text) = focus::validate(want.focus, want.focus_text)?;
    let timeout_s = want.timeout_s.unwrap_or(DEFAULT_TIMEOUT_S);
    if timeout_s == 0 || timeout_s > oneoff::MAX_WAIT_S {
        return Err(format!("timeout_s is 1 to {}", oneoff::MAX_WAIT_S).into());
    }
    let db = crate::open_db(state_dir)?;
    let conn = db.conn();
    let session = follow::find(conn, session)?;
    let now = ids::now_ms();
    // The workspace of the session's follower, or the one a follow would pin.
    let pinned: Option<String> = conn
        .query_row(
            "SELECT workspace_id FROM followers WHERE provider = ?1 AND session_id = ?2
             ORDER BY updated_at DESC, id LIMIT 1",
            params![session.provider.as_str(), session.session_id],
            |row| row.get(0),
        )
        .optional()?;
    let workspace = match pinned {
        Some(id) => workspace::get(conn, &id, &session.cwd)?,
        None => None,
    };
    let workspace = match workspace {
        Some(workspace) => workspace,
        None => workspace::resolve(
            conn,
            session.provider.as_str(),
            &session.session_id,
            &session.cwd,
            false,
            now,
        )?,
    };
    if workspace.kind != workspace::Kind::Git
        && !matches!(scope, Scope::SinceLast | Scope::Transcript)
    {
        return Err(format!(
            "scope {} needs a Git workspace; this session's is a {} workspace",
            scope.as_string(),
            workspace.kind.as_str()
        )
        .into());
    }
    // Revisions are fixed now, so the review covers what was asked even if
    // a branch moves.
    if let Scope::Commits(from, to) = &scope {
        scope = Scope::Commits(
            resolve(&workspace.root, from)?,
            resolve(&workspace.root, to)?,
        );
    }
    let request_id = oneoff::enqueue(
        conn,
        &Oneoff {
            provider: session.provider.as_str().to_owned(),
            session_id: session.session_id.clone(),
            workspace_id: workspace.id.clone(),
            focus: (focus != focus::AUTO).then_some(focus),
            focus_text,
            scope: scope.as_string(),
            reviewer: reviewer.to_owned(),
        },
        now,
    )?;
    if let Ok(program) = std::env::current_exe() {
        queue::spawn_worker_if_idle(state_dir, &program)?;
    }
    let mut asked = Asked {
        request_id,
        state: "queued".to_owned(),
        review_id: None,
        outcome: None,
        failure: None,
        warning: None,
        items: Vec::new(),
        waited_s: None,
    };
    if !want.wait {
        return Ok(asked);
    }
    let started = Instant::now();
    let limit = Duration::from_secs(timeout_s);
    loop {
        if let Some((state, review)) = oneoff::status(conn, &asked.request_id)? {
            asked.state = state;
            if let Some(review) =
                review.filter(|_| matches!(asked.state.as_str(), "done" | "failed" | "skipped"))
            {
                finished(conn, &session, &review, &mut asked)?;
                return Ok(asked);
            }
        }
        if started.elapsed() >= limit {
            asked.waited_s = Some(timeout_s);
            return Ok(asked);
        }
        std::thread::sleep(POLL);
    }
}

/// A revision of the workspace as its full commit ID.
fn resolve(root: &Path, revision: &str) -> Result<String> {
    git::run(
        root,
        &[
            "rev-parse",
            "--verify",
            "--quiet",
            &format!("{revision}^{{commit}}"),
        ],
    )
    .and_then(|out| String::from_utf8(out).ok())
    .map(|out| out.trim().to_owned())
    .filter(|out| !out.is_empty())
    .ok_or_else(|| format!("no commit {revision} in {}", root.display()).into())
}

/// Reads the review's result and its new items. The items count as
/// delivered to the session, so a later prompt does not show them again.
fn finished(
    conn: &Connection,
    session: &seguimi_core::session::Session,
    review: &str,
    asked: &mut Asked,
) -> Result<()> {
    let (outcome, failure, warnings): (String, Option<String>, Option<String>) = conn.query_row(
        "SELECT outcome, failure_kind, warnings_json FROM reviews WHERE id = ?1",
        [review],
        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
    )?;
    asked.review_id = Some(review.to_owned());
    asked.outcome = Some(outcome);
    asked.failure = failure;
    asked.warning = warnings
        .and_then(|warnings| serde_json::from_str::<Vec<String>>(&warnings).ok())
        .and_then(|warnings| warnings.into_iter().next())
        .map(|warning| seguimi_core::text::head(&warning, 300).to_owned());
    let items: Vec<(String, String, String, Option<String>)> = conn
        .prepare(
            "SELECT id, location_json, title, regression_of FROM items
             WHERE review_id = ?1 ORDER BY rank, id",
        )?
        .query_map([review], |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
        })?
        .collect::<rusqlite::Result<_>>()?;
    let now = ids::now_ms();
    for (id, location, title, regression_of) in items {
        conn.execute(
            "INSERT OR IGNORE INTO deliveries (item_id, provider, session_id, channel, delivered_at)
             VALUES (?1, ?2, ?3, 'prompt', ?4)",
            params![id, session.provider.as_str(), session.session_id, now],
        )?;
        let line = delivery::line(&id, &location, &title, regression_of.as_deref());
        asked.items.push((id, line));
    }
    Ok(())
}
