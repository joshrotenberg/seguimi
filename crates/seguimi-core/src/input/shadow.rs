//! Changes in a plain-dir workspace: the files that the session's tool calls
//! wrote, each against the copy a review last saw (its shadow). The first
//! sight of a file shows it in full.

use std::{
    collections::BTreeSet,
    fs,
    path::{Component, Path, PathBuf},
};

use rusqlite::{Connection, OptionalExtension, params};
use sha2::{Digest, Sha256};

use super::changes::{Changes, FileChange, withheld_name};

/// The most bytes of a file that a shadow keeps. A larger file is compared
/// by hash only.
pub const MAX_BLOB_BYTES: usize = 256 * 1024;
/// The most bytes of a file shown on first sight.
const MAX_SHOWN_BYTES: usize = 64 * 1024;
/// The most files one review compares.
const MAX_FILES: usize = 50;

/// What a review saw of one file, for the next one.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Update {
    Seen {
        path: String,
        hash: String,
        blob: Option<Vec<u8>>,
    },
    Gone {
        path: String,
    },
}

/// `path` without `.` and `..`, joined to `cwd` when relative.
fn absolute(cwd: &Path, path: &str) -> PathBuf {
    let joined = cwd.join(path);
    let mut clean = PathBuf::new();
    for part in joined.components() {
        match part {
            Component::ParentDir => {
                clean.pop();
            }
            Component::CurDir => {}
            other => clean.push(other),
        }
    }
    clean
}

fn hash(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

/// The written files under `root`, against their shadows. Returns the
/// changes to show and what to save once the review ran.
pub fn changes(
    conn: &Connection,
    workspace_id: &str,
    root: &Path,
    cwd: &Path,
    written: &[String],
    private: &[String],
) -> rusqlite::Result<(Option<Changes>, Vec<Update>)> {
    let root = root.canonicalize().unwrap_or_else(|_| root.to_owned());
    let mut seen = BTreeSet::new();
    let mut changes = Changes::default();
    let mut updates = Vec::new();
    for path in written {
        let path = absolute(cwd, path);
        // A file outside the workspace is not its work.
        let Some(relative) = path
            .parent()
            .and_then(|parent| parent.canonicalize().ok())
            .and_then(|parent| Some(parent.join(path.file_name()?)))
            .and_then(|path| path.strip_prefix(&root).ok().map(Path::to_owned))
            .and_then(|relative| relative.to_str().map(str::to_owned))
        else {
            continue;
        };
        if !seen.insert(relative.clone()) || seen.len() > MAX_FILES {
            continue;
        }
        if withheld_name(&relative)
            || private
                .iter()
                .any(|private| relative == *private || relative.starts_with(&format!("{private}/")))
        {
            changes.withheld.push(relative);
            continue;
        }
        let current = fs::read(root.join(&relative)).ok();
        let shadow: Option<(String, Option<Vec<u8>>)> = conn
            .query_row(
                "SELECT content_hash, blob FROM shadows WHERE workspace_id = ?1 AND path = ?2",
                params![workspace_id, relative],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?;
        match (current, shadow) {
            (None, None) => {}
            (None, Some(_)) => {
                changes.files.push(FileChange {
                    name: relative.clone(),
                    text: format!("Deleted file {relative}\n"),
                });
                updates.push(Update::Gone { path: relative });
            }
            (Some(bytes), shadow) => {
                let new_hash = hash(&bytes);
                if shadow.as_ref().is_some_and(|(old, _)| *old == new_hash) {
                    continue;
                }
                let text = std::str::from_utf8(&bytes)
                    .ok()
                    .filter(|text| !text.contains('\0'));
                let shown = match (&shadow, text) {
                    (None, Some(text)) if text.len() <= MAX_SHOWN_BYTES => {
                        format!("New to the reviewer: {relative}\n{text}\n")
                    }
                    (None, _) => format!("New to the reviewer: {relative} (content not shown)\n"),
                    (Some((_, Some(old))), Some(text)) => match std::str::from_utf8(old) {
                        Ok(old) => similar::TextDiff::from_lines(old, text)
                            .unified_diff()
                            .context_radius(3)
                            .header(&format!("a/{relative}"), &format!("b/{relative}"))
                            .to_string(),
                        Err(_) => format!("Changed {relative} (content not shown)\n"),
                    },
                    (Some(_), _) => format!("Changed {relative} (content not shown)\n"),
                };
                changes.files.push(FileChange {
                    name: relative.clone(),
                    text: shown,
                });
                let blob = (bytes.len() <= MAX_BLOB_BYTES && text.is_some()).then_some(bytes);
                updates.push(Update::Seen {
                    path: relative,
                    hash: new_hash,
                    blob,
                });
            }
        }
    }
    let empty = changes.files.is_empty() && changes.withheld.is_empty();
    Ok(((!empty).then_some(changes), updates))
}

/// Saves what a review saw.
pub fn save(
    conn: &Connection,
    workspace_id: &str,
    updates: &[Update],
    now: i64,
) -> rusqlite::Result<()> {
    for update in updates {
        match update {
            Update::Seen { path, hash, blob } => conn.execute(
                "INSERT INTO shadows (workspace_id, path, content_hash, blob, seen_at)
                 VALUES (?1, ?2, ?3, ?4, ?5)
                 ON CONFLICT (workspace_id, path) DO UPDATE SET
                   content_hash = excluded.content_hash, blob = excluded.blob,
                   seen_at = excluded.seen_at",
                params![workspace_id, path, hash, blob, now],
            )?,
            Update::Gone { path } => conn.execute(
                "DELETE FROM shadows WHERE workspace_id = ?1 AND path = ?2",
                params![workspace_id, path],
            )?,
        };
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::{Access, Db};

    #[test]
    fn first_sight_then_a_diff_then_nothing_then_gone() {
        let dir = tempfile::tempdir().unwrap();
        let db = Db::open(&dir.path().join("seguimi.db"), Access::Full).unwrap();
        let conn = db.conn();
        let root = dir.path().join("notes");
        fs::create_dir_all(root.join("sub")).unwrap();
        fs::write(root.join("plan.md"), "# Plan\n\nOne.\n").unwrap();
        fs::write(root.join(".env"), "KEY=1\n").unwrap();
        let written = vec![
            "plan.md".to_owned(),
            root.join("plan.md").to_string_lossy().into_owned(),
            ".env".to_owned(),
            "../outside.md".to_owned(),
        ];
        let (changed, updates) = changes(conn, "w", &root, &root, &written, &[]).unwrap();
        let changed = changed.unwrap();
        assert_eq!(changed.files.len(), 1);
        assert_eq!(
            changed.files[0].text,
            "New to the reviewer: plan.md\n# Plan\n\nOne.\n\n"
        );
        assert_eq!(changed.withheld, [".env"]);
        save(conn, "w", &updates, 1).unwrap();

        fs::write(root.join("plan.md"), "# Plan\n\nTwo.\n").unwrap();
        let (changed, updates) = changes(
            conn,
            "w",
            &root,
            &root.join("sub"),
            &["../plan.md".to_owned()],
            &[],
        )
        .unwrap();
        let text = &changed.unwrap().files[0].text;
        assert!(text.starts_with("--- a/plan.md\n+++ b/plan.md\n"), "{text}");
        assert!(text.contains("-One.\n+Two.\n"), "{text}");
        save(conn, "w", &updates, 2).unwrap();

        let (changed, updates) =
            changes(conn, "w", &root, &root, &["plan.md".to_owned()], &[]).unwrap();
        assert_eq!(changed, None);
        assert!(updates.is_empty());

        fs::remove_file(root.join("plan.md")).unwrap();
        let (changed, updates) =
            changes(conn, "w", &root, &root, &["plan.md".to_owned()], &[]).unwrap();
        assert_eq!(changed.unwrap().files[0].text, "Deleted file plan.md\n");
        save(conn, "w", &updates, 3).unwrap();
        assert_eq!(
            conn.query_row("SELECT count(*) FROM shadows", [], |row| row
                .get::<_, i64>(0))
                .unwrap(),
            0
        );
    }
}
