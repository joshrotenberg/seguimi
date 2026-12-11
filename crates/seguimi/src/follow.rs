//! `seguimi follow`: add a reviewer to a host session.

use std::fs;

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

pub fn run(args: &Args) -> Result<()> {
    let db = Db::open(&crate::state_dir()?.join(db::FILE_NAME), Access::Cli)?;
    let conn = db.conn();
    let session = match &args.session {
        Some(id) => session::find(conn, Provider::from(args.provider), id)?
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
    println!("{}", follower.line());
    if already {
        println!("It was already following.");
    }
    Ok(())
}
