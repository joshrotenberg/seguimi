//! `seguimi log`: the event log, and one review in full.

use std::{io::Write, thread, time::Duration};

use rusqlite::{Connection, OptionalExtension};
use seguimi_core::events::{self, Event, Query};
use serde::Serialize;
use serde_json::{Value, json};

use crate::{Result, items::print};

#[derive(clap::Args)]
pub struct Args {
    /// How many of the newest events to show.
    #[arg(long, default_value_t = 20)]
    limit: usize,
    /// Keep showing new events until interrupted.
    #[arg(long, conflicts_with = "review")]
    follow: bool,
    /// One review: its events, what was cut from its input, and its reply.
    /// The id or its first characters, as log lines show it.
    #[arg(long)]
    review: Option<String>,
    /// Only the events of this item.
    #[arg(long, conflicts_with = "review")]
    item: Option<String>,
    /// Print JSON: one document, or with --follow one line per event.
    #[arg(long)]
    json: bool,
}

/// The local time of an event, from SQLite, which knows the time zone.
pub fn when(conn: &Connection, at: i64) -> String {
    conn.query_row(
        "SELECT strftime('%Y-%m-%d %H:%M:%S', ?1 / 1000, 'unixepoch', 'localtime')",
        [at],
        |row| row.get(0),
    )
    .unwrap_or_else(|_| at.to_string())
}

fn lines(conn: &Connection, events: &[Event]) -> String {
    events
        .iter()
        .map(|event| event.line(&when(conn, event.at)))
        .collect::<Vec<_>>()
        .join("\n")
}

pub fn run(args: &Args) -> Result<()> {
    let db = crate::items::open(&crate::state_dir()?)?;
    let conn = db.conn();
    if let Some(id) = &args.review {
        let review = review(conn, id)?;
        print(args.json, json!(review), &review.text(conn));
        return Ok(());
    }
    let mut query = Query {
        item: args.item.as_deref(),
        limit: args.limit.max(1),
        ..Query::default()
    };
    let events = events::read(conn, &query)?;
    if !args.follow {
        if events.is_empty() && !args.json {
            println!("No events.");
            return Ok(());
        }
        print(args.json, json!({"events": events}), &lines(conn, &events));
        return Ok(());
    }
    let mut out = std::io::stdout();
    let mut show = |events: &[Event]| -> std::io::Result<()> {
        for event in events {
            if args.json {
                writeln!(out, "{}", json!(event))?;
            } else {
                writeln!(out, "{}", event.line(&when(conn, event.at)))?;
            }
        }
        out.flush()
    };
    show(&events)?;
    query.after = events.last().map(|event| event.id).or(Some(last_id(conn)?));
    query.limit = 1000;
    loop {
        thread::sleep(Duration::from_millis(500));
        let new = events::read(conn, &query)?;
        if let Some(last) = new.last() {
            query.after = Some(last.id);
        }
        // A closed pipe, as with `| head`, ends it.
        if show(&new).is_err() {
            return Ok(());
        }
    }
}

fn last_id(conn: &Connection) -> rusqlite::Result<i64> {
    conn.query_row("SELECT coalesce(max(id), 0) FROM events", [], |row| {
        row.get(0)
    })
}

/// One review, as `seguimi log --review` shows it.
#[derive(Debug, Serialize)]
pub struct Review {
    pub id: String,
    pub follower_id: Option<String>,
    pub reviewer: String,
    pub model: Option<String>,
    pub focus: String,
    pub fresh: bool,
    pub outcome: String,
    pub failure: Option<String>,
    pub started_at: i64,
    pub ended_at: Option<i64>,
    pub input_bytes: Option<i64>,
    /// What was cut from the input, and why.
    pub cuts: Value,
    pub coverage: Value,
    pub more: Option<bool>,
    pub warnings: Value,
    pub suppressed: i64,
    /// The reply after its checks, as JSON.
    pub reply: Value,
    pub events: Vec<Event>,
}

fn parsed(text: Option<String>) -> Value {
    text.and_then(|text| serde_json::from_str(&text).ok())
        .unwrap_or(Value::Null)
}

/// The review with this id, or the one review whose id starts with it.
fn review(conn: &Connection, id: &str) -> Result<Review> {
    if id.len() < 4 {
        return Err("give at least the first four characters of the review id".into());
    }
    let ids: Vec<String> = conn
        .prepare("SELECT id FROM reviews WHERE id = ?1 OR substr(id, 1, length(?1)) = ?1")?
        .query_map([id], |row| row.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    let id = match ids.as_slice() {
        [one] => one.clone(),
        [] => return Err(format!("no review {id}").into()),
        _ => return Err(format!("{id} is the start of more than one review id").into()),
    };
    let review = conn
        .query_row(
            "SELECT id, follower_id, reviewer_provider, model, focus, fresh, outcome,
                    failure_kind, started_at, ended_at, input_bytes, trimmed_json, coverage,
                    more, warnings_json, suppressed, reply_json
             FROM reviews WHERE id = ?1",
            [&id],
            |row| {
                Ok(Review {
                    id: row.get(0)?,
                    follower_id: row.get(1)?,
                    reviewer: row.get(2)?,
                    model: row.get(3)?,
                    focus: row.get(4)?,
                    fresh: row.get(5)?,
                    outcome: row.get(6)?,
                    failure: row.get(7)?,
                    started_at: row.get(8)?,
                    ended_at: row.get(9)?,
                    input_bytes: row.get(10)?,
                    cuts: parsed(row.get(11)?),
                    coverage: parsed(row.get(12)?),
                    more: row.get(13)?,
                    warnings: parsed(row.get(14)?),
                    suppressed: row.get(15)?,
                    reply: parsed(row.get(16)?),
                    events: Vec::new(),
                })
            },
        )
        .optional()?
        .ok_or_else(|| format!("no review {id}"))?;
    Ok(Review {
        events: events::read(
            conn,
            &Query {
                review: Some(&id),
                limit: 100,
                ..Query::default()
            },
        )?,
        ..review
    })
}

impl Review {
    fn text(&self, conn: &Connection) -> String {
        let mut lines = Vec::new();
        let seconds = self
            .ended_at
            .map(|end| format!(", {} s", (end - self.started_at) / 1000))
            .unwrap_or_default();
        lines.push(format!(
            "review {} at {}{seconds}",
            self.id,
            when(conn, self.started_at)
        ));
        let model = self
            .model
            .as_deref()
            .map(|model| format!(" ({model})"))
            .unwrap_or_default();
        let conversation = if self.fresh { "new" } else { "resumed" };
        lines.push(format!(
            "reviewer {}{model}, {} focus, {conversation} conversation",
            self.reviewer, self.focus
        ));
        let failure = self
            .failure
            .as_deref()
            .map(|kind| format!(" ({kind})"))
            .unwrap_or_default();
        lines.push(format!(
            "outcome {}{failure}, {} suppressed",
            self.outcome, self.suppressed
        ));
        if let Some(bytes) = self.input_bytes {
            lines.push(format!("input {bytes} bytes"));
        }
        if let Value::Array(cuts) = &self.cuts {
            for cut in cuts {
                lines.push(format!(
                    "cut {}: {} ({} bytes)",
                    cut["part"].as_str().unwrap_or("?"),
                    cut["cut"].as_str().unwrap_or("?"),
                    cut["bytes"]
                ));
            }
        }
        if let Value::Object(coverage) = &self.coverage {
            lines.push(format!(
                "coverage {}: {} (commands {})",
                coverage.get("level").and_then(Value::as_str).unwrap_or("?"),
                coverage.get("reason").and_then(Value::as_str).unwrap_or(""),
                coverage
                    .get("commands")
                    .and_then(Value::as_str)
                    .unwrap_or("?"),
            ));
        }
        if let Value::Array(warnings) = &self.warnings {
            for warning in warnings {
                lines.push(format!("warning {}", warning.as_str().unwrap_or("?")));
            }
        }
        if !self.reply.is_null() {
            lines.push("reply:".to_owned());
            lines.push(serde_json::to_string_pretty(&self.reply).unwrap_or_default());
        }
        if !self.events.is_empty() {
            lines.push("events:".to_owned());
            lines.push(self::lines(conn, &self.events));
        }
        lines.join("\n")
    }
}
