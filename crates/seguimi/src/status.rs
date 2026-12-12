//! `seguimi status` and the MCP `status` tool: followers, the worker, the
//! queue and the budget.

use std::path::Path;

use rusqlite::{Connection, OptionalExtension, params};
use seguimi_core::{
    config, events, ids, process, queue,
    session::{self, Provider},
    workspace,
};
use serde::Serialize;
use serde_json::json;

use crate::{Result, items::print, log::when};

#[derive(clap::Args)]
pub struct Args {
    /// A session by its native ID. Without it, the session this command runs
    /// in, or every session with a follower when it runs in none.
    #[arg(long)]
    session: Option<String>,
    /// The host of the session named with --session.
    #[arg(long, value_enum, default_value = "claude", requires = "session")]
    provider: crate::Host,
    /// Print JSON.
    #[arg(long)]
    json: bool,
}

#[derive(Debug, Serialize)]
pub struct Status {
    /// `provider:session_id`, or none for every session.
    pub session: Option<String>,
    pub followers: Vec<Follower>,
    pub worker: Worker,
    pub queue: Queue,
    pub budget: Budget,
}

#[derive(Debug, Serialize)]
pub struct Follower {
    pub id: String,
    pub label: Option<String>,
    pub session: String,
    pub focus: String,
    /// Whether the focus is chosen again for every review.
    pub auto: bool,
    pub reviewer: String,
    /// `active` or `paused`.
    pub state: String,
    pub gate: bool,
    pub trigger_tools: Option<i64>,
    pub workspace: Workspace,
    pub last_review: Option<LastReview>,
    /// When its next review after a turn may start.
    pub next: Next,
    pub open: Open,
    /// Active suppressions of its workspace.
    pub suppressions: i64,
}

#[derive(Debug, Serialize)]
pub struct Workspace {
    pub id: String,
    pub kind: String,
    pub root: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct LastReview {
    pub id: String,
    pub at: i64,
    pub outcome: String,
    pub failure: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct Next {
    /// Milliseconds since the epoch; none while it waits to be resumed.
    pub at: Option<i64>,
    /// `now`, or what holds it: `budget`, `paused`, `backoff`, `slowdown`.
    pub held: &'static str,
}

#[derive(Debug, Serialize)]
pub struct Open {
    pub findings: i64,
    pub notes: i64,
    /// Claimed fixed by the agent, until the reviewer confirms.
    pub claimed: i64,
}

#[derive(Debug, Serialize)]
pub struct Worker {
    /// A review is running in a live worker.
    pub reviewing: bool,
    pub pid: Option<u32>,
}

#[derive(Debug, Serialize)]
pub struct Queue {
    pub queued: i64,
    /// Queued and due now.
    pub due: i64,
    pub running: i64,
}

#[derive(Debug, Serialize)]
pub struct Budget {
    pub global: Left,
    pub workspaces: Vec<WorkspaceLeft>,
}

#[derive(Debug, Serialize)]
pub struct Left {
    pub cap: i64,
    pub left: i64,
}

#[derive(Debug, Serialize)]
pub struct WorkspaceLeft {
    pub id: String,
    pub root: Option<String>,
    pub cap: i64,
    pub left: i64,
}

pub fn run(args: &Args) -> Result<()> {
    let db = crate::items::open(&crate::state_dir()?)?;
    let session = args
        .session
        .as_deref()
        .map(|id| (Provider::from(args.provider), id));
    let status = status(db.conn(), session, ids::now_ms())?;
    print(args.json, json!(status), &status.text(db.conn()));
    Ok(())
}

/// The status of the named session, the one this process runs in, or every
/// session with a follower.
pub fn status(conn: &Connection, session: Option<(Provider, &str)>, now: i64) -> Result<Status> {
    let session = match session {
        Some((provider, id)) => Some(
            session::find(conn, provider, id)?
                .ok_or_else(|| format!("no session {id}. Its SessionStart hook has not run."))?,
        ),
        None => session::find_by_host(conn, process::ancestor_identities())?,
    };
    let session = session.map(|session| (session.provider, session.session_id));
    let config_dir = config::dir();
    let caps = |workspace_id: &str| {
        queue::Caps::from(&workspace::settings(
            conn,
            config_dir.as_deref(),
            workspace_id,
        ))
    };
    let ids: Vec<String> = conn
        .prepare(
            "SELECT id FROM followers
             WHERE state IN ('active', 'paused')
               AND (?1 IS NULL OR (provider = ?1 AND session_id = ?2))
             ORDER BY provider, session_id, created_at, id",
        )?
        .query_map(
            params![
                session.as_ref().map(|(provider, _)| provider.as_str()),
                session.as_ref().map(|(_, id)| id.as_str())
            ],
            |row| row.get(0),
        )?
        .collect::<rusqlite::Result<_>>()?;
    let mut followers = Vec::new();
    for id in ids {
        followers.push(follower(conn, &id, now, &caps)?);
    }
    let (reviewing, pid) = worker(conn)?;
    let queue = conn.query_row(
        "SELECT count(*) FILTER (WHERE state = 'queued'),
                count(*) FILTER (WHERE state = 'queued' AND not_before <= ?1),
                count(*) FILTER (WHERE state = 'running')
         FROM requests",
        [now],
        |row| {
            Ok(Queue {
                queued: row.get(0)?,
                due: row.get(1)?,
                running: row.get(2)?,
            })
        },
    )?;
    let user = config::user(config_dir.as_deref());
    let global = user.global_reviews_per_hour;
    let mut workspaces: Vec<WorkspaceLeft> = Vec::new();
    for follower in &followers {
        if workspaces
            .iter()
            .any(|known| known.id == follower.workspace.id)
        {
            continue;
        }
        let cap = caps(&follower.workspace.id).workspace;
        workspaces.push(WorkspaceLeft {
            id: follower.workspace.id.clone(),
            root: follower.workspace.root.clone(),
            cap,
            left: queue::budget_left(conn, Some(&follower.workspace.id), cap, now)?,
        });
    }
    Ok(Status {
        session: session.map(|(provider, id)| format!("{}:{id}", provider.as_str())),
        followers,
        worker: Worker { reviewing, pid },
        queue,
        budget: Budget {
            global: Left {
                cap: global,
                left: queue::budget_left(conn, None, global, now)?,
            },
            workspaces,
        },
    })
}

/// Whether a live worker runs a review. The worker lock is not probed: a
/// probe at the wrong moment makes a starting worker give up.
fn worker(conn: &Connection) -> rusqlite::Result<(bool, Option<u32>)> {
    let pids: Vec<u32> = conn
        .prepare("SELECT DISTINCT claimed_by FROM requests WHERE state = 'running'")?
        .query_map([], |row| row.get::<_, Option<u32>>(0))?
        .filter_map(|pid| pid.transpose())
        .collect::<rusqlite::Result<_>>()?;
    let live = pids
        .into_iter()
        .find(|pid| process::start_of(*pid).is_some());
    Ok((live.is_some(), live))
}

fn follower(
    conn: &Connection,
    id: &str,
    now: i64,
    caps: &dyn Fn(&str) -> queue::Caps,
) -> Result<Follower> {
    let mut follower = conn.query_row(
        "SELECT f.id, f.label, f.provider || ':' || f.session_id, f.focus, f.focus_pinned,
                f.reviewer, f.state, f.gate, f.trigger_tools, w.id, w.kind, w.root
         FROM followers f JOIN workspaces w ON w.id = f.workspace_id
         WHERE f.id = ?1",
        [id],
        |row| {
            Ok(Follower {
                id: row.get(0)?,
                label: row.get(1)?,
                session: row.get(2)?,
                focus: row.get(3)?,
                auto: !row.get::<_, bool>(4)?,
                reviewer: row.get(5)?,
                state: row.get(6)?,
                gate: row.get(7)?,
                trigger_tools: row.get(8)?,
                workspace: Workspace {
                    id: row.get(9)?,
                    kind: row.get(10)?,
                    root: row.get(11)?,
                },
                last_review: None,
                next: Next {
                    at: None,
                    held: "now",
                },
                open: Open {
                    findings: 0,
                    notes: 0,
                    claimed: 0,
                },
                suppressions: 0,
            })
        },
    )?;
    follower.last_review = conn
        .query_row(
            "SELECT id, started_at, outcome, failure_kind FROM reviews
             WHERE follower_id = ?1 AND outcome != 'skipped'
             ORDER BY started_at DESC, id DESC LIMIT 1",
            [id],
            |row| {
                Ok(LastReview {
                    id: row.get(0)?,
                    at: row.get(1)?,
                    outcome: row.get(2)?,
                    failure: row.get(3)?,
                })
            },
        )
        .optional()?;
    let (at, held) = queue::next_eligible(conn, id, now, caps)?;
    follower.next = if at == queue::UNTIL_RESUMED {
        Next {
            at: None,
            held: "paused",
        }
    } else if at <= now {
        Next {
            at: Some(now),
            held: "now",
        }
    } else {
        Next { at: Some(at), held }
    };
    follower.open = conn.query_row(
        "SELECT count(*) FILTER (WHERE i.state = 'open' AND kind = 'finding'),
                count(*) FILTER (WHERE i.state = 'open' AND kind = 'note'),
                count(*) FILTER (WHERE i.state = 'claimed')
         FROM items i JOIN followers f ON f.id = ?1
         WHERE i.state IN ('open', 'claimed') AND i.workspace_id = f.workspace_id
           AND (i.focus = f.focus OR (f.focus_pinned = 0
                AND i.focus IN ('general', 'writing', 'design')))",
        [id],
        |row| {
            Ok(Open {
                findings: row.get(0)?,
                notes: row.get(1)?,
                claimed: row.get(2)?,
            })
        },
    )?;
    follower.suppressions = conn.query_row(
        "SELECT count(*) FROM suppressions WHERE workspace_id = ?1 AND removed_at IS NULL",
        [&follower.workspace.id],
        |row| row.get(0),
    )?;
    Ok(follower)
}

fn plural(count: i64, one: &str, many: &str) -> String {
    format!("{count} {}", if count == 1 { one } else { many })
}

impl Status {
    pub fn text(&self, conn: &Connection) -> String {
        let mut lines = Vec::new();
        if let Some(session) = &self.session {
            lines.push(format!("session {session}"));
        }
        if self.followers.is_empty() {
            lines.push("No followers.".to_owned());
        }
        for follower in &self.followers {
            let label = follower
                .label
                .as_deref()
                .map(|label| format!(" ({label})"))
                .unwrap_or_default();
            let auto = if follower.auto { "auto, now " } else { "" };
            let gate = if follower.gate { ", stop gate on" } else { "" };
            let session = if self.session.is_none() {
                format!(" of {}", follower.session)
            } else {
                String::new()
            };
            lines.push(format!(
                "follower {}{label}{session}: {auto}{} focus, {} reviewer, {}{gate}",
                events::short(&follower.id),
                follower.focus,
                follower.reviewer,
                follower.state
            ));
            let workspace = follower
                .workspace
                .root
                .as_deref()
                .map(|root| format!("{} {root}", follower.workspace.kind))
                .unwrap_or_else(|| "the transcript alone".to_owned());
            lines.push(format!("  workspace {workspace}"));
            let last = follower
                .last_review
                .as_ref()
                .map(|review| {
                    let failure = review
                        .failure
                        .as_deref()
                        .map(|kind| format!(" ({kind})"))
                        .unwrap_or_default();
                    format!("{} {}{failure}", when(conn, review.at), review.outcome)
                })
                .unwrap_or_else(|| "none yet".to_owned());
            let next = match (follower.next.at, follower.next.held) {
                (None, _) => "when resumed".to_owned(),
                (_, "now") => "now".to_owned(),
                (Some(at), held) => format!("{} ({held})", when(conn, at)),
            };
            lines.push(format!("  last review {last}; next {next}"));
            let claimed = if follower.open.claimed > 0 {
                format!(", {} claimed fixed", follower.open.claimed)
            } else {
                String::new()
            };
            lines.push(format!(
                "  open {}, {}{claimed}; {} here",
                plural(follower.open.findings, "finding", "findings"),
                plural(follower.open.notes, "note", "notes"),
                plural(follower.suppressions, "suppression", "suppressions")
            ));
        }
        lines.push(match self.worker.pid {
            Some(pid) if self.worker.reviewing => format!("worker reviewing (pid {pid})"),
            _ => "worker not reviewing".to_owned(),
        });
        lines.push(format!(
            "queue {} queued ({} due), {} running",
            self.queue.queued, self.queue.due, self.queue.running
        ));
        let mut budget = format!(
            "budget {} of {} reviews left this hour",
            self.budget.global.left, self.budget.global.cap
        );
        for workspace in &self.budget.workspaces {
            budget.push_str(&format!(
                "; {} of {} in {}",
                workspace.left,
                workspace.cap,
                workspace.root.as_deref().unwrap_or("its transcript")
            ));
        }
        lines.push(budget);
        lines.join("\n")
    }
}

/// For the MCP tool: the session the server runs in.
pub fn for_mcp(state_dir: &Path) -> Result<(String, serde_json::Value)> {
    let db = crate::items::open(state_dir)?;
    let status = status(db.conn(), None, ids::now_ms())?;
    Ok((status.text(db.conn()), json!(status)))
}
