//! Retention: the worker deletes rows that have served their use, so the
//! database does not grow without end. The windows are user settings.

use rusqlite::{Connection, params};
use serde_json::json;

use crate::{config::Settings, events};

const DAY_MS: i64 = 24 * 60 * 60 * 1000;

/// Closed items past the window that nothing refers to: no suppression, and
/// no other item as `regression_of` or `superseded_by`. `?1` is the cutoff.
const OLD_ITEMS: &str = "SELECT i.id FROM items i
     WHERE i.state = 'closed' AND i.closed_at < ?1
       AND NOT EXISTS (SELECT 1 FROM suppressions s WHERE s.source_item = i.id)
       AND NOT EXISTS (SELECT 1 FROM items o
                       WHERE o.regression_of = i.id OR o.superseded_by = i.id)";

/// What one pass deleted.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Deleted {
    pub items: usize,
    pub suppressions: usize,
    pub requests: usize,
    pub events: usize,
    pub shadows: usize,
}

impl Deleted {
    fn any(&self) -> bool {
        *self != Self::default()
    }
}

/// Deletes the rows past their window, and records a `retention` event when
/// it deleted any. Call it in a write transaction.
pub fn prune(conn: &Connection, settings: &Settings, now: i64) -> rusqlite::Result<Deleted> {
    let before = |days: i64| now - days * DAY_MS;
    let items = before(settings.retention_closed_items_days);
    // A suppression that was lifted is only history; it goes with its item.
    let suppressions = conn.execute(
        "DELETE FROM suppressions WHERE removed_at IS NOT NULL AND removed_at < ?1",
        params![items],
    )?;
    for table in ["deliveries", "item_scopes"] {
        conn.execute(
            &format!("DELETE FROM {table} WHERE item_id IN ({OLD_ITEMS})"),
            params![items],
        )?;
    }
    let items = conn.execute(
        &format!("DELETE FROM items WHERE id IN ({OLD_ITEMS})"),
        params![items],
    )?;
    let requests = conn.execute(
        "DELETE FROM requests
         WHERE state IN ('done', 'failed', 'skipped', 'coalesced') AND created_at < ?1",
        params![before(settings.retention_requests_days)],
    )?;
    let events = conn.execute(
        "DELETE FROM events WHERE at < ?1",
        params![before(settings.retention_events_days)],
    )?;
    // The shadows of a workspace go together, so none is left with a part.
    let shadows = conn.execute(
        "DELETE FROM shadows
         WHERE workspace_id IN (SELECT workspace_id FROM shadows
                                GROUP BY workspace_id HAVING max(seen_at) < ?1)
           AND workspace_id NOT IN (SELECT workspace_id FROM followers
                                    WHERE state IN ('active', 'paused'))",
        params![before(settings.retention_shadows_days)],
    )?;
    let deleted = Deleted {
        items,
        suppressions,
        requests,
        events,
        shadows,
    };
    if deleted.any() {
        events::record(
            conn,
            now,
            "retention",
            events::About::default(),
            json!({
                "items": items, "suppressions": suppressions, "requests": requests,
                "events": events, "shadows": shadows,
            }),
        )?;
    }
    Ok(deleted)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::{Access, Db};

    const NOW: i64 = 1_000 * DAY_MS;

    fn item(conn: &Connection, id: &str, state: &str, closed_days_ago: Option<i64>) {
        conn.execute(
            "INSERT INTO items (id, workspace_id, review_id, focus, kind, rank, title, detail,
               location_kind, location_json, quote, fingerprint, snippet_hash, state,
               close_reason, created_at, closed_at)
             VALUES (?1, 'w', 'r', 'general', 'finding', 1, 't', 'd', 'line',
               '{\"file\":\"a.rs\",\"line\":1}', 'q', ?1, ?1, ?2,
               CASE WHEN ?2 = 'closed' THEN 'fixed' END, 0, ?3)",
            params![id, state, closed_days_ago.map(|days| NOW - days * DAY_MS)],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO deliveries (item_id, provider, session_id, channel, delivered_at)
             VALUES (?1, 'claude', 's', 'prompt', 0)",
            params![id],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO item_scopes (item_id, key, value) VALUES (?1, 'tag', 'x')",
            params![id],
        )
        .unwrap();
    }

    fn ids(conn: &Connection, sql: &str) -> Vec<String> {
        let mut statement = conn.prepare(sql).unwrap();
        statement
            .query_map([], |row| row.get(0))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap()
    }

    #[test]
    fn old_rows_go_and_what_is_still_referred_to_stays() {
        let dir = tempfile::tempdir().unwrap();
        let db = Db::open(&dir.path().join("seguimi.db"), Access::Full).unwrap();
        let conn = db.conn();
        conn.execute_batch(
            "INSERT INTO workspaces (id, kind, key, created_at) VALUES
               ('w', 'git', '/r/.git', 0), ('gone', 'dir', '/d', 0), ('used', 'dir', '/u', 0);
             INSERT INTO followers (id, provider, session_id, workspace_id, focus, reviewer,
               state, created_at, updated_at) VALUES
               ('f', 'claude', 's', 'w', 'general', 'opposite', 'active', 0, 0);",
        )
        .unwrap();
        item(conn, "old", "closed", Some(91));
        item(conn, "recent", "closed", Some(89));
        item(conn, "open", "open", None);
        item(conn, "suppressing", "closed", Some(200));
        item(conn, "lifted", "closed", Some(200));
        item(conn, "fixed-before", "closed", Some(200));
        item(conn, "came-back", "open", None);
        conn.execute_batch(&format!(
            "INSERT INTO suppressions (id, workspace_id, focus, fingerprint, snippet_hash,
               source_item, note, created_at, removed_at) VALUES
               ('x1', 'w', 'general', 'a', 'a', 'suppressing', 'n', 0, NULL),
               ('x2', 'w', 'general', 'b', 'b', 'lifted', 'n', 0, {lifted});
             UPDATE items SET regression_of = 'fixed-before' WHERE id = 'came-back';
             INSERT INTO requests (id, follower_id, kind, not_before, state, created_at) VALUES
               ('done-old', 'f', 'stop', 0, 'done', {eight_days}),
               ('done-new', 'f', 'stop', 0, 'done', {six_days}),
               ('queued-old', 'f', 'stop', 0, 'queued', {eight_days});
             INSERT INTO events (at, kind) VALUES ({thirty_one}, 'old'), ({twenty_nine}, 'new');
             INSERT INTO shadows (workspace_id, path, content_hash, seen_at) VALUES
               ('gone', 'a.md', 'h', {thirty_one}), ('gone', 'b.md', 'h', {thirty_one}),
               ('w', 'a.md', 'h', {thirty_one}),
               ('used', 'a.md', 'h', {thirty_one}), ('used', 'b.md', 'h', {twenty_nine});",
            lifted = NOW - 100 * DAY_MS,
            eight_days = NOW - 8 * DAY_MS,
            six_days = NOW - 6 * DAY_MS,
            thirty_one = NOW - 31 * DAY_MS,
            twenty_nine = NOW - 29 * DAY_MS,
        ))
        .unwrap();

        let settings = Settings::default();
        let deleted = prune(conn, &settings, NOW).unwrap();
        assert_eq!(
            deleted,
            Deleted {
                items: 2,
                suppressions: 1,
                requests: 1,
                events: 1,
                shadows: 2,
            }
        );
        assert_eq!(
            ids(conn, "SELECT id FROM items ORDER BY id"),
            ["came-back", "fixed-before", "open", "recent", "suppressing"]
        );
        assert_eq!(
            ids(
                conn,
                "SELECT DISTINCT item_id FROM deliveries ORDER BY item_id"
            ),
            ["came-back", "fixed-before", "open", "recent", "suppressing"]
        );
        assert_eq!(
            ids(conn, "SELECT id FROM requests ORDER BY id"),
            ["done-new", "queued-old"]
        );
        // A workspace with a follower, or with one file seen lately, keeps
        // all of its shadows.
        assert_eq!(
            ids(
                conn,
                "SELECT workspace_id || '/' || path FROM shadows ORDER BY 1"
            ),
            ["used/a.md", "used/b.md", "w/a.md"]
        );
        assert_eq!(
            ids(conn, "SELECT kind FROM events ORDER BY at"),
            ["new", "retention"]
        );

        // A second pass has nothing to do and records nothing.
        assert_eq!(prune(conn, &settings, NOW).unwrap(), Deleted::default());
        assert_eq!(
            ids(conn, "SELECT kind FROM events ORDER BY at"),
            ["new", "retention"]
        );
    }
}
