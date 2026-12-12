//! `seguimi stats`: what reviews found and what became of it, per focus and
//! reviewer.

use rusqlite::{Connection, params};
use seguimi_core::ids;
use serde::Serialize;
use serde_json::json;

use crate::{Result, items::print, log::when};

#[derive(clap::Args)]
pub struct Args {
    /// How far back: a number and m, h or d, such as 90m, 12h or 7d.
    #[arg(long, default_value = "7d")]
    since: String,
    /// Print JSON.
    #[arg(long)]
    json: bool,
}

#[derive(Debug, Serialize)]
pub struct Stats {
    /// Milliseconds since the epoch.
    pub since: i64,
    pub rows: Vec<Row>,
}

/// The reviews of one focus by one reviewer, and the items they raised.
#[derive(Debug, Default, Serialize)]
pub struct Row {
    pub focus: String,
    pub reviewer: String,
    /// Reviews that ran: with items or empty.
    pub reviews: i64,
    pub empty: i64,
    pub failed: i64,
    pub items: i64,
    pub regressions: i64,
    pub fixed: i64,
    pub wrong: i64,
    pub not_now: i64,
    pub stale: i64,
    pub superseded: i64,
    /// Claimed fixed by the agent, not yet confirmed.
    pub claimed: i64,
    /// Claims a reviewer found still open.
    pub reopened: i64,
    pub open: i64,
    /// Minutes from raised to fixed, the median.
    pub median_fix_minutes: Option<i64>,
    /// Seconds, the mean of reviews that ran.
    pub mean_review_seconds: Option<i64>,
}

/// Milliseconds in a span such as `7d`.
pub fn span(text: &str) -> Result<i64> {
    let text = text.trim();
    let (number, unit) = text.split_at(text.len().saturating_sub(1));
    let number: i64 = number
        .parse()
        .ok()
        .filter(|number| *number > 0)
        .ok_or("--since is a number and m, h or d, such as 7d")?;
    let unit = match unit {
        "m" => 60_000,
        "h" => 3_600_000,
        "d" => 86_400_000,
        _ => return Err("--since is a number and m, h or d, such as 7d".into()),
    };
    Ok(number.saturating_mul(unit))
}

pub fn run(args: &Args) -> Result<()> {
    let since = ids::now_ms() - span(&args.since)?;
    let db = crate::items::open(&crate::state_dir()?)?;
    let stats = stats(db.conn(), since)?;
    print(args.json, json!(stats), &stats.text(db.conn()));
    Ok(())
}

pub fn stats(conn: &Connection, since: i64) -> rusqlite::Result<Stats> {
    let mut rows: Vec<Row> = conn
        .prepare(
            "SELECT focus, reviewer_provider,
                    count(*) FILTER (WHERE outcome IN ('items', 'empty')),
                    count(*) FILTER (WHERE outcome = 'empty'),
                    count(*) FILTER (WHERE outcome = 'failed'),
                    avg(ended_at - started_at) FILTER (WHERE outcome IN ('items', 'empty'))
             FROM reviews WHERE started_at > ?1 AND outcome != 'skipped'
             GROUP BY focus, reviewer_provider
             ORDER BY focus, reviewer_provider",
        )?
        .query_map([since], |row| {
            Ok(Row {
                focus: row.get(0)?,
                reviewer: row.get(1)?,
                reviews: row.get(2)?,
                empty: row.get(3)?,
                failed: row.get(4)?,
                mean_review_seconds: row
                    .get::<_, Option<f64>>(5)?
                    .map(|ms| (ms / 1000.0).round() as i64),
                ..Row::default()
            })
        })?
        .collect::<rusqlite::Result<_>>()?;
    for row in &mut rows {
        let (items, regressions, fixed, wrong, not_now, stale, superseded, open) = conn.query_row(
            "SELECT count(*), count(i.regression_of),
                        count(*) FILTER (WHERE i.state = 'closed' AND i.close_reason = 'fixed'),
                        count(*) FILTER (WHERE i.close_reason = 'wrong'),
                        count(*) FILTER (WHERE i.close_reason = 'not_now'),
                        count(*) FILTER (WHERE i.close_reason = 'stale'),
                        count(*) FILTER (WHERE i.close_reason = 'superseded'),
                        count(*) FILTER (WHERE i.state = 'open')
                 FROM items i JOIN reviews r ON r.id = i.review_id
                 WHERE r.started_at > ?1 AND r.focus = ?2 AND r.reviewer_provider = ?3",
            params![since, row.focus, row.reviewer],
            |found| {
                Ok((
                    found.get(0)?,
                    found.get(1)?,
                    found.get(2)?,
                    found.get(3)?,
                    found.get(4)?,
                    found.get(5)?,
                    found.get(6)?,
                    found.get(7)?,
                ))
            },
        )?;
        let mut fixes: Vec<i64> = conn
            .prepare(
                "SELECT i.closed_at - i.created_at FROM items i JOIN reviews r ON r.id = i.review_id
                 WHERE r.started_at > ?1 AND r.focus = ?2 AND r.reviewer_provider = ?3
                   AND i.state = 'closed' AND i.close_reason = 'fixed'
                   AND i.closed_at IS NOT NULL",
            )?
            .query_map(params![since, row.focus, row.reviewer], |found| {
                found.get(0)
            })?
            .collect::<rusqlite::Result<_>>()?;
        fixes.sort_unstable();
        let (claimed, reopened): (i64, i64) = conn.query_row(
            "SELECT count(*) FILTER (WHERE i.state = 'claimed'), coalesce(sum(i.reopened), 0)
             FROM items i JOIN reviews r ON r.id = i.review_id
             WHERE r.started_at > ?1 AND r.focus = ?2 AND r.reviewer_provider = ?3",
            params![since, row.focus, row.reviewer],
            |found| Ok((found.get(0)?, found.get(1)?)),
        )?;
        *row = Row {
            claimed,
            reopened,
            items,
            regressions,
            fixed,
            wrong,
            not_now,
            stale,
            superseded,
            open,
            median_fix_minutes: median(&fixes).map(|ms| ms / 60_000),
            ..std::mem::take(row)
        };
    }
    Ok(Stats { since, rows })
}

/// The median of sorted values: the lower middle one for an even count.
fn median(sorted: &[i64]) -> Option<i64> {
    (!sorted.is_empty()).then(|| sorted[(sorted.len() - 1) / 2])
}

fn percent(part: i64, whole: i64) -> String {
    if whole == 0 {
        "-".to_owned()
    } else {
        format!("{}%", (part * 100 + whole / 2) / whole)
    }
}

impl Stats {
    pub fn text(&self, conn: &Connection) -> String {
        if self.rows.is_empty() {
            return format!("No reviews since {}.", when(conn, self.since));
        }
        let header = [
            "focus", "reviewer", "reviews", "empty", "failed", "items", "fixed", "wrong",
            "not_now", "stale", "claimed", "open", "regr", "fix min", "review s",
        ];
        let mut table: Vec<Vec<String>> = vec![header.iter().map(|&h| h.to_owned()).collect()];
        for row in &self.rows {
            let optional = |value: Option<i64>| value.map_or("-".to_owned(), |v| v.to_string());
            table.push(vec![
                row.focus.clone(),
                row.reviewer.clone(),
                row.reviews.to_string(),
                row.empty.to_string(),
                row.failed.to_string(),
                row.items.to_string(),
                percent(row.fixed, row.items),
                percent(row.wrong, row.items),
                percent(row.not_now, row.items),
                percent(row.stale, row.items),
                row.claimed.to_string(),
                row.open.to_string(),
                row.regressions.to_string(),
                optional(row.median_fix_minutes),
                optional(row.mean_review_seconds),
            ]);
        }
        let widths: Vec<usize> = (0..header.len())
            .map(|column| {
                table
                    .iter()
                    .map(|row| row[column].chars().count())
                    .max()
                    .unwrap_or(0)
            })
            .collect();
        let mut lines = vec![format!("since {}", when(conn, self.since))];
        for row in table {
            let cells: Vec<String> = row
                .iter()
                .zip(&widths)
                .map(|(cell, width)| format!("{cell:<width$}"))
                .collect();
            lines.push(cells.join("  ").trim_end().to_owned());
        }
        lines.join("\n")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn spans_and_medians() {
        assert_eq!(span("7d").unwrap(), 7 * 86_400_000);
        assert_eq!(span("90m").unwrap(), 90 * 60_000);
        assert_eq!(span(" 12h ").unwrap(), 12 * 3_600_000);
        for bad in ["", "d", "7", "7w", "-1d", "0h", "1.5h"] {
            assert!(span(bad).is_err(), "{bad}");
        }
        assert_eq!(median(&[]), None);
        assert_eq!(median(&[5]), Some(5));
        assert_eq!(median(&[1, 2, 9, 10]), Some(2));
        assert_eq!(percent(1, 3), "33%");
        assert_eq!(percent(2, 3), "67%");
        assert_eq!(percent(0, 0), "-");
    }
}
