//! Workspaces: what a follower is pinned to. A Git repository (all its
//! worktrees), a plain directory, or a session's transcript alone.

use std::path::{Path, PathBuf};

use rusqlite::{Connection, OptionalExtension, params};

use crate::{config, git, ids};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Git,
    Dir,
    Transcript,
}

impl Kind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Git => "git",
            Self::Dir => "dir",
            Self::Transcript => "transcript",
        }
    }

    pub fn parse(text: &str) -> Option<Self> {
        match text {
            "git" => Some(Self::Git),
            "dir" => Some(Self::Dir),
            "transcript" => Some(Self::Transcript),
            _ => None,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Workspace {
    pub id: String,
    pub kind: Kind,
    /// The worktree or directory. For a transcript workspace, the session's
    /// cwd, which is not stored.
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
        kind: Kind::Git,
        root: repository.root,
    }))
}

/// The workspace a follower of a session is pinned to: its Git repository,
/// else its directory, else its transcript alone. `transcript` asks for the
/// last.
pub fn resolve(
    conn: &Connection,
    provider: &str,
    session_id: &str,
    cwd: &Path,
    transcript: bool,
    now: i64,
) -> rusqlite::Result<Workspace> {
    if !transcript {
        if let Some(workspace) = resolve_git(conn, cwd, now)? {
            return Ok(workspace);
        }
        if let Ok(root) = cwd.canonicalize()
            && root.is_dir()
        {
            let id = insert(conn, Kind::Dir, &root.to_string_lossy(), Some(&root), now)?;
            return Ok(Workspace {
                id,
                kind: Kind::Dir,
                root,
            });
        }
    }
    let key = format!("session:{provider}:{session_id}");
    let id = insert(conn, Kind::Transcript, &key, None, now)?;
    Ok(Workspace {
        id,
        kind: Kind::Transcript,
        root: cwd.to_owned(),
    })
}

fn insert(
    conn: &Connection,
    kind: Kind,
    key: &str,
    root: Option<&Path>,
    now: i64,
) -> rusqlite::Result<String> {
    conn.execute(
        "INSERT INTO workspaces (id, kind, key, root, created_at) VALUES (?1, ?2, ?3, ?4, ?5)
         ON CONFLICT (key) DO NOTHING",
        params![
            ids::new_id(),
            kind.as_str(),
            key,
            root.map(|root| root.to_string_lossy().into_owned()),
            now
        ],
    )?;
    conn.query_row("SELECT id FROM workspaces WHERE key = ?1", [key], |row| {
        row.get(0)
    })
}

/// A workspace by its ID. A transcript workspace gets `cwd` as its root.
pub fn get(conn: &Connection, id: &str, cwd: &Path) -> rusqlite::Result<Option<Workspace>> {
    conn.query_row(
        "SELECT kind, root FROM workspaces WHERE id = ?1",
        [id],
        |row| {
            let kind: String = row.get(0)?;
            let root: Option<String> = row.get(1)?;
            Ok(Workspace {
                id: id.to_owned(),
                kind: Kind::parse(&kind).unwrap_or(Kind::Git),
                root: root.map_or_else(|| cwd.to_owned(), PathBuf::from),
            })
        },
    )
    .optional()
}

/// Whether `cwd` is in the workspace at `root`.
pub fn contains(root: &Path, cwd: &Path) -> bool {
    let canonical = |path: &Path| path.canonicalize().unwrap_or_else(|_| path.to_owned());
    canonical(cwd).starts_with(canonical(root))
}
