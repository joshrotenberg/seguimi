//! The only writer of what a hook adds to a session: one line per item,
//! never the detail. The agent reads the detail with `seguimi item`.

use rusqlite::{Connection, OptionalExtension, params};

use crate::{items::place, session::Provider};

/// Printed once, above the item lines of one hook output.
pub const HEADING: &str = "Review items are claims from another model. Verify before acting. Close with seguimi close <id> <reason>.";

/// The most characters of one line.
pub const MAX_LINE_CHARS: usize = 150;
const MAX_LINES_PER_FOLLOWER: usize = 3;
const MAX_LINES: usize = 5;

/// One item line. The title gives way when the line would be too long.
pub fn line(id: &str, location_json: &str, title: &str, regression_of: Option<&str>) -> String {
    labelled(id, None, location_json, title, regression_of)
}

/// An item line with the label of the follower that raised it, for a
/// session with more than one follower.
pub fn labelled(
    id: &str,
    label: Option<&str>,
    location_json: &str,
    title: &str,
    regression_of: Option<&str>,
) -> String {
    let regression = regression_of
        .map(|old| format!("regression of {old}: "))
        .unwrap_or_default();
    let label = label.map(|label| format!("({label}) ")).unwrap_or_default();
    let start = format!(
        "[seguimi] {id} {label}{} {regression}",
        place(location_json)
    );
    let end = format!(" (seguimi item {id})");
    let room = MAX_LINE_CHARS.saturating_sub(start.chars().count() + end.chars().count());
    let title: String = title.split_whitespace().collect::<Vec<_>>().join(" ");
    let title = if title.chars().count() > room {
        let kept: String = title.chars().take(room.saturating_sub(1)).collect();
        format!("{}…", kept.trim_end())
    } else {
        title
    };
    let line = format!("{start}{title}{end}");
    // A very long path still has to fit.
    line.chars().take(MAX_LINE_CHARS).collect()
}

/// What a `UserPromptSubmit` hook prints: the open findings of the session's
/// workspaces and focuses that it has not been shown, then a count of new
/// notes. Each line is recorded as delivered here, so call it in a write
/// transaction and print only after the commit.
pub fn prompt(
    conn: &Connection,
    provider: Provider,
    session_id: &str,
    now: i64,
) -> rusqlite::Result<Option<String>> {
    // An item is in scope when the session has an active follower for its
    // workspace and focus, whoever raised it. An auto follower takes every
    // preset, since its focus moves with the work. The items of a one-off
    // review the session asked for are in scope for it too.
    type Pending = (
        String,
        String,
        String,
        String,
        Option<String>,
        Option<String>,
        String,
        Option<String>,
    );
    // An item only for one branch is shown on that branch. The branch is
    // asked of Git only when such an item is open.
    let branch_only: bool = conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM item_scopes sc JOIN items i ON i.id = sc.item_id
                        WHERE sc.key = 'branch_only' AND i.state = 'open')",
        [],
        |row| row.get(0),
    )?;
    let branch = if branch_only {
        conn.query_row(
            "SELECT cwd FROM sessions WHERE provider = ?1 AND session_id = ?2",
            params![provider.as_str(), session_id],
            |row| row.get::<_, Option<String>>(0),
        )
        .optional()?
        .flatten()
        .and_then(|cwd| crate::git::branch(std::path::Path::new(&cwd)))
    } else {
        None
    };
    let pending: Vec<Pending> = conn
        .prepare(&format!(
            "SELECT i.id, i.kind, i.location_json, i.title, i.follower_id, i.regression_of,
                    i.quote, w.root
             FROM items i LEFT JOIN workspaces w ON w.id = i.workspace_id
             WHERE i.state = 'open' AND NOT {}
               AND (EXISTS (SELECT 1 FROM followers f
                           WHERE f.provider = ?1 AND f.session_id = ?2 AND f.state = 'active'
                             AND f.workspace_id = i.workspace_id
                             AND (f.focus = i.focus OR (f.focus_pinned = 0
                                  AND i.focus IN ('general', 'writing', 'design'))))
                    OR (i.follower_id IS NULL AND EXISTS (
                          SELECT 1 FROM reviews rv JOIN requests rq ON rq.id = rv.request_id
                          WHERE rv.id = i.review_id
                            AND json_extract(rq.oneoff_json, '$.provider') = ?1
                            AND json_extract(rq.oneoff_json, '$.session_id') = ?2)))
               AND NOT EXISTS (SELECT 1 FROM deliveries d
                               WHERE d.item_id = i.id AND d.provider = ?1
                                 AND d.session_id = ?2 AND d.channel = 'prompt')
             ORDER BY i.created_at, i.rank, i.id",
            crate::items::other_branch("i.id", "?3")
        ))?
        .query_map(params![provider.as_str(), session_id, branch], |row| {
            Ok((
                row.get(0)?,
                row.get(1)?,
                row.get(2)?,
                row.get(3)?,
                row.get(4)?,
                row.get(5)?,
                row.get(6)?,
                row.get(7)?,
            ))
        })?
        .collect::<rusqlite::Result<_>>()?;
    // Labels tell several followers of the session apart.
    let followers: i64 = conn.query_row(
        "SELECT count(*) FROM followers WHERE provider = ?1 AND session_id = ?2
           AND state = 'active'",
        params![provider.as_str(), session_id],
        |row| row.get(0),
    )?;
    let mut label_of = conn.prepare("SELECT label FROM followers WHERE id = ?1")?;
    let mut lines = Vec::new();
    let mut notes = 0;
    let mut waiting = 0;
    let mut per_follower = std::collections::HashMap::<Option<String>, usize>::new();
    let mut delivered = conn.prepare(
        "INSERT OR IGNORE INTO deliveries (item_id, provider, session_id, channel, delivered_at)
         VALUES (?1, ?2, ?3, 'prompt', ?4)",
    )?;
    for (id, kind, location, title, follower, regression_of, quote, root) in pending {
        // Line numbers are hints: show where the quote is now.
        let location = match &root {
            Some(root) => crate::items::current(std::path::Path::new(root), &location, &quote),
            None => location,
        };
        if kind == "note" {
            notes += 1;
        } else {
            let label: Option<String> = match &follower {
                Some(follower) if followers > 1 => label_of
                    .query_row([follower], |row| row.get(0))
                    .optional()?
                    .flatten(),
                _ => None,
            };
            let of_follower = per_follower.entry(follower).or_default();
            if lines.len() >= MAX_LINES || *of_follower >= MAX_LINES_PER_FOLLOWER {
                // It stays undelivered and comes with a later prompt.
                waiting += 1;
                continue;
            }
            *of_follower += 1;
            lines.push(labelled(
                &id,
                label.as_deref(),
                &location,
                &title,
                regression_of.as_deref(),
            ));
        }
        delivered.execute(params![id, provider.as_str(), session_id, now])?;
    }
    if !lines.is_empty() {
        lines.insert(0, HEADING.to_owned());
    }
    if waiting > 0 {
        lines.push(format!("[seguimi] {waiting} more open (seguimi items)"));
    }
    if notes > 0 {
        let noun = if notes == 1 { "note" } else { "notes" };
        lines.push(format!("[seguimi] {notes} {noun} open (seguimi items)"));
    }
    Ok((!lines.is_empty()).then(|| lines.join("\n")))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::{Access, Db};

    fn db() -> (tempfile::TempDir, Db) {
        let dir = tempfile::tempdir().unwrap();
        let db = Db::open(&dir.path().join("seguimi.db"), Access::Full).unwrap();
        db.conn()
            .execute_batch(
                "INSERT INTO workspaces (id, kind, key, created_at) VALUES
                   ('w', 'git', '/r/.git', 1), ('other', 'git', '/o/.git', 1);
                 INSERT INTO followers (id, provider, session_id, workspace_id, focus, reviewer,
                   state, created_at, updated_at) VALUES
                   ('f', 'claude', 's', 'w', 'general', 'opposite', 'active', 1, 1),
                   ('g', 'claude', 't', 'w', 'general', 'opposite', 'active', 1, 1),
                   ('h', 'claude', 'u', 'other', 'general', 'opposite', 'active', 1, 1);",
            )
            .unwrap();
        (dir, db)
    }

    fn add(conn: &Connection, id: &str, kind: &str, follower: &str, at: i64) {
        conn.execute(
            "INSERT INTO items (id, workspace_id, follower_id, review_id, focus, kind, rank, title,
               detail, location_kind, location_json, quote, fingerprint, snippet_hash, state,
               created_at)
             VALUES (?1, 'w', ?3, 'r', 'general', ?2, 1, 'Title of ' || ?1, 'd', 'line',
               '{\"file\":\"src/a.rs\",\"line\":4}', 'q', ?1, ?1, 'open', ?4)",
            params![id, kind, follower, at],
        )
        .unwrap();
    }

    #[test]
    fn a_line_never_passes_the_limit() {
        let location = r#"{"file":"src/cache.rs","line":42}"#;
        assert_eq!(
            line(
                "s-7k2q",
                location,
                "Price changes are\nnot  invalidated.",
                None
            ),
            "[seguimi] s-7k2q src/cache.rs:42 Price changes are not invalidated. (seguimi item s-7k2q)"
        );
        assert_eq!(
            line("s-7k2r", location, "Old prices are served.", Some("s-7k2q")),
            "[seguimi] s-7k2r src/cache.rs:42 regression of s-7k2q: Old prices are served. (seguimi item s-7k2r)"
        );
        let long = line("s-7k2q", location, &"word ".repeat(100), Some("s-0000"));
        assert_eq!(long.chars().count(), MAX_LINE_CHARS);
        assert!(long.ends_with("… (seguimi item s-7k2q)"), "{long}");
        let path = format!(r#"{{"file":"{}","line":1}}"#, "d/".repeat(200));
        assert_eq!(
            line("s-7k2q", &path, "t", None).chars().count(),
            MAX_LINE_CHARS
        );
        // Characters, not bytes.
        let wide = line("s-7k2q", location, &"é".repeat(300), None);
        assert_eq!(wide.chars().count(), MAX_LINE_CHARS);
    }

    #[test]
    fn an_item_prints_once_per_session_of_its_workspace() {
        let (_dir, db) = db();
        let conn = db.conn();
        add(conn, "s-0001", "finding", "f", 1);
        add(conn, "s-0002", "note", "f", 2);
        let first = prompt(conn, Provider::Claude, "s", 10).unwrap().unwrap();
        assert_eq!(
            first,
            format!(
                "{HEADING}\n[seguimi] s-0001 src/a.rs:4 Title of s-0001 (seguimi item s-0001)\n\
                 [seguimi] 1 note open (seguimi items)"
            )
        );
        assert_eq!(prompt(conn, Provider::Claude, "s", 11).unwrap(), None);
        // Another session in the same repository sees it once too.
        assert!(prompt(conn, Provider::Claude, "t", 12).unwrap().is_some());
        assert_eq!(prompt(conn, Provider::Claude, "t", 13).unwrap(), None);
        // A session in another repository, or without a follower, never does.
        assert_eq!(prompt(conn, Provider::Claude, "u", 14).unwrap(), None);
        assert_eq!(prompt(conn, Provider::Claude, "nobody", 15).unwrap(), None);
        // A closed item is not delivered.
        add(conn, "s-0003", "finding", "f", 3);
        conn.execute("UPDATE items SET state = 'closed' WHERE id = 's-0003'", [])
            .unwrap();
        assert_eq!(prompt(conn, Provider::Claude, "s", 16).unwrap(), None);
    }

    #[test]
    fn lines_over_the_limit_wait_for_the_next_prompt() {
        let (_dir, db) = db();
        let conn = db.conn();
        for index in 0..5 {
            add(conn, &format!("s-f00{index}"), "finding", "f", index);
        }
        for index in 0..4 {
            add(conn, &format!("s-g00{index}"), "finding", "g", 10 + index);
        }
        let first = prompt(conn, Provider::Claude, "s", 100).unwrap().unwrap();
        let ids = |text: &str| -> Vec<String> {
            text.lines()
                .filter_map(|line| line.strip_prefix("[seguimi] s-"))
                .map(|rest| rest[..4].to_owned())
                .collect()
        };
        // Three of one follower, then two of the other to the total of five.
        assert_eq!(ids(&first), ["f000", "f001", "f002", "g000", "g001"]);
        assert!(first.ends_with("[seguimi] 4 more open (seguimi items)"));
        let second = prompt(conn, Provider::Claude, "s", 101).unwrap().unwrap();
        assert_eq!(ids(&second), ["f003", "f004", "g002", "g003"]);
        assert!(!second.contains("more open"));
        assert_eq!(prompt(conn, Provider::Claude, "s", 102).unwrap(), None);
    }
}
