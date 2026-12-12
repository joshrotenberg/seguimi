//! The event log: one row per thing that happened, append-only. `seguimi log`
//! reads it, and `seguimi stats` counts reviews and items from it and from
//! their own tables.

use rusqlite::{Connection, params};
use serde::Serialize;
use serde_json::Value;

/// What an event is about.
#[derive(Clone, Copy, Debug, Default)]
pub struct About<'a> {
    pub follower: Option<&'a str>,
    pub item: Option<&'a str>,
    pub review: Option<&'a str>,
}

impl<'a> About<'a> {
    pub fn follower(id: &'a str) -> Self {
        Self {
            follower: Some(id),
            ..Self::default()
        }
    }

    pub fn item(id: &'a str) -> Self {
        Self {
            item: Some(id),
            ..Self::default()
        }
    }
}

/// Appends one event. Call it in the transaction of the change it records.
pub fn record(
    conn: &Connection,
    now: i64,
    kind: &str,
    about: About<'_>,
    data: Value,
) -> rusqlite::Result<()> {
    conn.execute(
        "INSERT INTO events (at, kind, follower_id, item_id, review_id, data_json)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
        params![
            now,
            kind,
            about.follower,
            about.item,
            about.review,
            (!data.is_null()).then(|| data.to_string())
        ],
    )?;
    Ok(())
}

/// One event as `seguimi log` shows it.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Event {
    pub id: i64,
    /// Milliseconds since the epoch.
    pub at: i64,
    pub kind: String,
    pub follower_id: Option<String>,
    pub item_id: Option<String>,
    pub review_id: Option<String>,
    pub data: Value,
}

/// Which events to read.
#[derive(Clone, Copy, Debug, Default)]
pub struct Query<'a> {
    /// Only events after this id.
    pub after: Option<i64>,
    pub review: Option<&'a str>,
    pub item: Option<&'a str>,
    pub follower: Option<&'a str>,
    /// The newest this many, oldest first.
    pub limit: usize,
}

/// The newest events that match, oldest first.
pub fn read(conn: &Connection, query: &Query<'_>) -> rusqlite::Result<Vec<Event>> {
    let mut events: Vec<Event> = conn
        .prepare(
            "SELECT id, at, kind, follower_id, item_id, review_id, data_json FROM events
             WHERE (?1 IS NULL OR id > ?1) AND (?2 IS NULL OR review_id = ?2)
               AND (?3 IS NULL OR item_id = ?3) AND (?4 IS NULL OR follower_id = ?4)
             ORDER BY id DESC LIMIT ?5",
        )?
        .query_map(
            params![
                query.after,
                query.review,
                query.item,
                query.follower,
                query.limit as i64
            ],
            |row| {
                let data: Option<String> = row.get(6)?;
                Ok(Event {
                    id: row.get(0)?,
                    at: row.get(1)?,
                    kind: row.get(2)?,
                    follower_id: row.get(3)?,
                    item_id: row.get(4)?,
                    review_id: row.get(5)?,
                    data: data
                        .and_then(|data| serde_json::from_str(&data).ok())
                        .unwrap_or(Value::Null),
                })
            },
        )?
        .collect::<rusqlite::Result<_>>()?;
    events.reverse();
    Ok(events)
}

impl Event {
    /// One line: what happened, then the ids, then the details.
    pub fn line(&self, when: &str) -> String {
        let mut parts = vec![when.to_owned(), self.kind.clone()];
        parts.extend(self.item_id.clone());
        // In full: `seguimi log --review` takes it.
        parts.extend(self.review_id.clone().map(|id| format!("review {id}")));
        parts.extend(
            self.follower_id
                .clone()
                .map(|id| format!("follower {}", short(&id))),
        );
        if let Value::Object(map) = &self.data {
            for (key, value) in map {
                let value = match value {
                    Value::String(text) => crate::text::head(text, 80).to_owned(),
                    Value::Null => continue,
                    other => other.to_string(),
                };
                parts.push(format!("{key}={value}"));
            }
        }
        parts.join(" ")
    }
}

/// The last eight characters of a long id. The first ones of a ULID are its
/// time, the same for ids made together.
pub fn short(id: &str) -> &str {
    let start = id.char_indices().rev().nth(7).map_or(0, |(index, _)| index);
    &id[start..]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::{Access, Db};
    use serde_json::json;

    #[test]
    fn events_are_read_newest_last_and_filtered() {
        let dir = tempfile::tempdir().unwrap();
        let db = Db::open(&dir.path().join("seguimi.db"), Access::Full).unwrap();
        let conn = db.conn();
        record(
            conn,
            1,
            "followed",
            About::follower("01HZZZZZZZZZZZZZZZZZ7K2Q9X"),
            json!({"focus": "general"}),
        )
        .unwrap();
        record(
            conn,
            2,
            "closed",
            About::item("s-7k2q"),
            json!({"reason": "fixed", "by": "agent", "note": null}),
        )
        .unwrap();
        record(conn, 3, "review", About::default(), Value::Null).unwrap();
        let all = read(
            conn,
            &Query {
                limit: 10,
                ..Query::default()
            },
        )
        .unwrap();
        assert_eq!(
            all.iter().map(|event| event.at).collect::<Vec<_>>(),
            [1, 2, 3]
        );
        assert_eq!(
            all[0].line("t"),
            "t followed follower ZZ7K2Q9X focus=general"
        );
        assert_eq!(all[1].line("t"), "t closed s-7k2q reason=fixed by=agent");
        assert_eq!(all[2].data, Value::Null);
        let last = read(
            conn,
            &Query {
                limit: 1,
                ..Query::default()
            },
        )
        .unwrap();
        assert_eq!(last[0].at, 3);
        let item = read(
            conn,
            &Query {
                item: Some("s-7k2q"),
                after: Some(1),
                limit: 10,
                ..Query::default()
            },
        )
        .unwrap();
        assert_eq!(item.len(), 1);
    }
}
