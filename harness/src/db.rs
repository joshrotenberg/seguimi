//! Read-only questions to the run's seguimi database.

use std::{path::Path, time::Duration};

use rusqlite::{Connection, OpenFlags, OptionalExtension};
use serde_json::{Value, json};

use crate::Result;

pub struct Db(Connection);

impl Db {
    pub fn open(path: &Path) -> Result<Self> {
        let conn = Connection::open_with_flags(
            path,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )?;
        conn.busy_timeout(Duration::from_secs(2))?;
        Ok(Db(conn))
    }

    /// Requests made at or after `since` (ms) that are not finished yet, and
    /// how many there are in all.
    pub fn requests_since(&self, since: i64) -> Result<(i64, i64)> {
        Ok(self.0.query_row(
            "SELECT COALESCE(SUM(state IN ('queued','running')), 0), COUNT(*)
             FROM requests WHERE created_at >= ?1",
            [since],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?)
    }

    /// Unfinished requests of any time.
    pub fn pending(&self) -> Result<i64> {
        Ok(self.0.query_row(
            "SELECT COUNT(*) FROM requests WHERE state IN ('queued','running')",
            [],
            |row| row.get(0),
        )?)
    }

    pub fn reviews(&self) -> Result<Vec<Value>> {
        let mut statement = self.0.prepare(
            "SELECT outcome, reviewer_provider, model, failure_kind, coverage,
                    ended_at - started_at
             FROM reviews ORDER BY started_at",
        )?;
        let rows = statement.query_map([], |row| {
            Ok(json!({
                "outcome": row.get::<_, String>(0)?,
                "provider": row.get::<_, String>(1)?,
                "model": row.get::<_, Option<String>>(2)?,
                "failure_kind": row.get::<_, Option<String>>(3)?,
                "coverage": row.get::<_, Option<String>>(4)?,
                "ms": row.get::<_, Option<i64>>(5)?,
            }))
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    pub fn items(&self) -> Result<Vec<Value>> {
        let mut statement = self.0.prepare(
            "SELECT id, state, kind, location_json, title, close_reason, closed_by,
                    (SELECT group_concat(channel) FROM deliveries d WHERE d.item_id = items.id)
             FROM items ORDER BY created_at, rank",
        )?;
        let rows = statement.query_map([], |row| {
            let location: String = row.get(3)?;
            Ok(json!({
                "id": row.get::<_, String>(0)?,
                "state": row.get::<_, String>(1)?,
                "kind": row.get::<_, String>(2)?,
                "location": serde_json::from_str::<Value>(&location).unwrap_or(Value::Null),
                "title": row.get::<_, String>(4)?,
                "close_reason": row.get::<_, Option<String>>(5)?,
                "closed_by": row.get::<_, Option<String>>(6)?,
                "delivered": row.get::<_, Option<String>>(7)?,
            }))
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    pub fn follower_state(&self) -> Result<Option<String>> {
        Ok(self
            .0
            .query_row("SELECT state FROM followers LIMIT 1", [], |row| row.get(0))
            .optional()?)
    }
}
