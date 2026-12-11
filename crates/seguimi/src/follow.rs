//! `seguimi follow`: add a reviewer to a host session.

use std::path::Path;

use rusqlite::Connection;

use seguimi_core::{
    focus, follower, ids,
    input::{changes, transcript},
    process,
    session::{self, Provider},
    workspace,
};

use crate::Result;

#[derive(clap::Args)]
pub struct Args {
    /// The session to follow, by its native ID. Without it, the session that
    /// this command runs in.
    #[arg(long)]
    session: Option<String>,
    /// The host of the session named with --session.
    #[arg(long, value_enum, default_value = "claude", requires = "session")]
    provider: crate::Host,
    /// auto (the default), general, writing, design, or custom with
    /// --focus-text. Any but auto pins it.
    #[arg(long)]
    focus: Option<String>,
    /// What to look for, in your words. Narrows or redirects the focus.
    #[arg(long)]
    focus_text: Option<String>,
}

/// The focus a follow asks for.
#[derive(Default)]
pub struct Want<'a> {
    pub focus: Option<&'a str>,
    pub focus_text: Option<&'a str>,
}

/// A follower that was added or was already there.
pub struct Followed {
    pub follower: follower::Follower,
    pub already: bool,
}

impl Followed {
    pub fn text(&self) -> String {
        let line = self.follower.line();
        if self.already {
            format!("{line}\nIt was already following.")
        } else {
            line
        }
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
    };
    println!("{}", follow(&crate::state_dir()?, session, &want)?.text());
    Ok(())
}

/// Follows the named session, or the one that this process runs in.
pub fn follow(
    state_dir: &Path,
    session: Option<(Provider, &str)>,
    want: &Want<'_>,
) -> Result<Followed> {
    let (focus, text) = focus::validate(want.focus, want.focus_text)?;
    let db = crate::open_db(state_dir)?;
    let session = find(db.conn(), session)?;
    follow_session(db.conn(), &session, &focus, text.as_deref(), ids::now_ms())
}

/// A reviewer's own session is never followed, and neither are the sessions
/// it would start.
pub fn refuse_in_reviewer() -> Result<()> {
    if crate::in_reviewer() {
        return Err(
            "this runs inside a seguimi reviewer, whose sessions are never followed".into(),
        );
    }
    Ok(())
}

/// The named session, or the one that this process runs in.
pub fn find(conn: &Connection, session: Option<(Provider, &str)>) -> Result<session::Session> {
    refuse_in_reviewer()?;
    Ok(match session {
        Some((provider, id)) => session::find(conn, provider, id)?
            .ok_or_else(|| format!("no session {id}. Its SessionStart hook has not run."))?,
        None => session::find_by_host(conn, process::ancestor_identities())?.ok_or(
            "no session found for this process. Run it inside a host session, or pass --session.",
        )?,
    })
}

/// Follows a session: its Git workspace, from what it does next.
pub fn follow_session(
    conn: &Connection,
    session: &session::Session,
    focus: &str,
    focus_text: Option<&str>,
    now: i64,
) -> Result<Followed> {
    let workspace = workspace::resolve_git(conn, &session.cwd, now)?.ok_or_else(|| {
        format!(
            "{} is not in a Git repository. Only Git workspaces can be followed for now.",
            session.cwd.display()
        )
    })?;
    let state = changes::state(&workspace.root);
    // Reviews cover what the session does from here on.
    let (offset, anchor) = transcript::end(&session.transcript_path).unwrap_or_default();
    let (follower, already) = follower::follow(
        conn,
        &follower::New {
            provider: session.provider,
            session_id: &session.session_id,
            workspace_id: &workspace.id,
            checkpoint_commit: state.head.as_deref(),
            checkpoint_dirty_hash: &state.dirty_hash,
            transcript_offset: offset,
            transcript_anchor: (offset > 0).then_some(anchor.as_str()),
            focus,
            focus_text,
        },
        now,
    )?;
    Ok(Followed { follower, already })
}
