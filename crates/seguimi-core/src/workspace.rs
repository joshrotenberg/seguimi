//! Workspaces: what a follower is pinned to. Phase 1 has Git workspaces only.

use std::path::{Path, PathBuf};

use rusqlite::{Connection, params};

use crate::{git, ids};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Workspace {
    pub id: String,
    pub root: PathBuf,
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
