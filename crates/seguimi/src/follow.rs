//! `seguimi follow`: add a reviewer to a host session.

use std::{fs, path::Path};

use seguimi_core::{
    db::{self, Access, Db},
    follower, ids,
    input::changes,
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
    println!("{}", follow(&crate::state_dir()?, session)?.text());
    Ok(())
}

/// Follows the named session, or the one that this process runs in.
pub fn follow(state_dir: &Path, session: Option<(Provider, &str)>) -> Result<Followed> {
    let db = Db::open(&state_dir.join(db::FILE_NAME), Access::Cli)?;
    let conn = db.conn();
    let session = match session {
        Some((provider, id)) => session::find(conn, provider, id)?
            .ok_or_else(|| format!("no session {id}. Its SessionStart hook has not run."))?,
        None => session::find_by_host(conn, process::ancestor_identities())?.ok_or(
            "no session found for this process. Run it inside a host session, or pass --session.",
        )?,
    };
    if session.provider != Provider::Claude {
        return Err("only Claude Code sessions can be followed for now.".into());
    }
    let now = ids::now_ms();
    let workspace = workspace::resolve_git(conn, &session.cwd, now)?.ok_or_else(|| {
        format!(
            "{} is not in a Git repository. Only Git workspaces can be followed for now.",
            session.cwd.display()
        )
    })?;
    let state = changes::state(&workspace.root);
    let (follower, already) = follower::follow(
        conn,
        &follower::New {
            provider: session.provider,
            session_id: &session.session_id,
            workspace_id: &workspace.id,
            checkpoint_commit: state.head.as_deref(),
            checkpoint_dirty_hash: &state.dirty_hash,
            transcript_offset: fs::metadata(&session.transcript_path).map_or(0, |file| file.len()),
        },
        now,
    )?;
    Ok(Followed { follower, already })
}
