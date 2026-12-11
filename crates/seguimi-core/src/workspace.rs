//! Workspaces: what a follower is pinned to. Phase 1 has Git workspaces only.

use std::path::{Path, PathBuf};

use rusqlite::{Connection, params};

use crate::{config, git, ids};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Workspace {
    pub id: String,
    pub root: PathBuf,
}

/// The settings of a workspace, by its ID: the user's alone when it is gone
/// or has no root.
pub fn settings(conn: &Connection, config_dir: Option<&Path>, id: &str) -> config::Settings {
    let found: Option<(Option<String>, String)> = conn
        .query_row(
            "SELECT root, key FROM workspaces WHERE id = ?1",
            [id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .ok();
    match found {
        Some((Some(root), key)) => config::workspace(config_dir, Path::new(&root), &key),
        _ => config::user(config_dir),
    }
}

/// The key of a Git workspace for `cwd`, and its root, without touching the
/// database.
pub fn git_key(cwd: &Path) -> Option<(String, PathBuf)> {
    let repository = git::repository(cwd)?;
    Some((
        repository.common_dir.to_string_lossy().into_owned(),
        repository.root,
    ))
}

/// The workspace of the repository that contains `cwd`, created on first use.
/// All worktrees of a repository share one workspace. `None` outside Git.
pub fn resolve_git(conn: &Connection, cwd: &Path, now: i64) -> rusqlite::Result<Option<Workspace>> {
    let Some(repository) = git::repository(cwd) else {
        return Ok(None);
    };
    let key = repository.common_dir.to_string_lossy();
    conn.execute(
        "INSERT INTO workspaces (id, kind, key, root, created_at) VALUES (?1, 'git', ?2, ?3, ?4)
         ON CONFLICT (key) DO NOTHING",
        params![ids::new_id(), key, repository.root.to_string_lossy(), now],
    )?;
    let id = conn.query_row("SELECT id FROM workspaces WHERE key = ?1", [key], |row| {
        row.get(0)
    })?;
    Ok(Some(Workspace {
        id,
        root: repository.root,
    }))
}
