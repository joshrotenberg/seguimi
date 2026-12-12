//! The only writer of what a hook adds to a session: one line per item,
//! never the detail. The agent reads the detail with `seguimi item`.
//!
//! Items are findings and notes, with no severity. Regressions come first,
//! then the oldest.

use std::{collections::HashMap, path::Path};

use rusqlite::{Connection, OptionalExtension, params};

use crate::{failure, items::place, session::Provider};

/// Printed once, above the item lines of one hook output.
pub const HEADING: &str = "Review items are claims from another model. Verify before acting. Close with seguimi close <id> <reason>.";

/// The most characters of one line.
pub const MAX_LINE_CHARS: usize = 150;
/// The most bytes of one hook output.
pub const MAX_OUTPUT_BYTES: usize = 8 * 1024;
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

/// Channels on which an item counts as shown to a session.
const SHOWN: &str = "('prompt', 'post_tool', 'gate')";
/// Channels whose lines count toward the hourly cap of item lines.
const ITEM_LINES: &str = "('prompt', 'post_tool', 'gate', 'reminder', 'stale')";
const POST_TOOL_PER_HOUR: i64 = 3;
const STATUS_PER_HOUR: i64 = 4;
const HOUR_MS: i64 = 60 * 60 * 1000;

/// The limits a user may set.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Limits {
    /// Item lines per session in any 60 minutes.
    pub max_lines_per_hour: i64,
    /// User turns after which a finding that is still open is shown once
    /// more. 0 is never.
    pub reminder_after_turns: i64,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            max_lines_per_hour: 12,
            reminder_after_turns: 3,
        }
    }
}

/// The items `i` that a session sees, with the provider in `?1`, the session
/// in `?2` and its branch in `?3`. An item is in scope when the session has
/// an active follower for its workspace and focus, whoever raised it. An auto
/// follower takes every preset, since its focus moves with the work. The
/// items of a one-off review the session asked for are in scope for it too.
/// An item only for another branch is not.
fn scope() -> String {
    format!(
        "NOT {} AND (EXISTS (SELECT 1 FROM followers f
                    WHERE f.provider = ?1 AND f.session_id = ?2 AND f.state = 'active'
                      AND f.workspace_id = i.workspace_id
                      AND (f.focus = i.focus OR (f.focus_pinned = 0
                           AND i.focus IN ('general', 'writing', 'design'))))
             OR (i.follower_id IS NULL AND EXISTS (
                   SELECT 1 FROM reviews rv JOIN requests rq ON rq.id = rv.request_id
                   WHERE rv.id = i.review_id
                     AND json_extract(rq.oneoff_json, '$.provider') = ?1
                     AND json_extract(rq.oneoff_json, '$.session_id') = ?2)))",
        crate::items::other_branch("i.id", "?3")
    )
}

/// The branch the session works on. Git is asked only when an open item is
/// only for one branch.
fn branch(
    conn: &Connection,
    provider: Provider,
    session_id: &str,
) -> rusqlite::Result<Option<String>> {
    let branch_only: bool = conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM item_scopes sc JOIN items i ON i.id = sc.item_id
                        WHERE sc.key = 'branch_only' AND i.state = 'open')",
        [],
        |row| row.get(0),
    )?;
    if !branch_only {
        return Ok(None);
    }
    Ok(conn
        .query_row(
            "SELECT cwd FROM sessions WHERE provider = ?1 AND session_id = ?2",
            params![provider.as_str(), session_id],
            |row| row.get::<_, Option<String>>(0),
        )
        .optional()?
        .flatten()
        .and_then(|cwd| crate::git::branch(Path::new(&cwd))))
}

/// One item as the queries below read it.
struct Row {
    id: String,
    kind: String,
    location: String,
    title: String,
    follower: Option<String>,
    regression_of: Option<String>,
}

/// The items in scope that meet `condition`, regressions first, then the
/// oldest. `args` are `?4` on. Lines show where the quote is now.
fn rows(
    conn: &Connection,
    provider: Provider,
    session_id: &str,
    branch: Option<&str>,
    condition: &str,
    args: &[&dyn rusqlite::ToSql],
) -> rusqlite::Result<Vec<Row>> {
    let provider = provider.as_str();
    let mut all: Vec<&dyn rusqlite::ToSql> = vec![&provider, &session_id, &branch];
    all.extend_from_slice(args);
    conn.prepare(&format!(
        "SELECT i.id, i.kind, i.location_json,
                CASE WHEN i.reopened > 0 THEN 'still open after the claimed fix: ' || i.title
                     ELSE i.title END,
                i.follower_id, i.regression_of, i.quote, w.root
         FROM items i LEFT JOIN workspaces w ON w.id = i.workspace_id
         WHERE {} AND {condition}
         ORDER BY i.regression_of IS NULL, i.created_at, i.rank, i.id",
        scope()
    ))?
    .query_map(all.as_slice(), |row| {
        let location: String = row.get(2)?;
        let quote: String = row.get(6)?;
        let root: Option<String> = row.get(7)?;
        Ok(Row {
            id: row.get(0)?,
            kind: row.get(1)?,
            location: match root {
                Some(root) => crate::items::current(Path::new(&root), &location, &quote),
                None => location,
            },
            title: row.get(3)?,
            follower: row.get(4)?,
            regression_of: row.get(5)?,
        })
    })?
    .collect()
}

/// The labels of the session's followers, when it has more than one.
fn labels(
    conn: &Connection,
    provider: Provider,
    session_id: &str,
) -> rusqlite::Result<HashMap<String, String>> {
    let followers: Vec<(String, Option<String>)> = conn
        .prepare(
            "SELECT id, label FROM followers WHERE provider = ?1 AND session_id = ?2
               AND state IN ('active', 'paused')",
        )?
        .query_map(params![provider.as_str(), session_id], |row| {
            Ok((row.get(0)?, row.get(1)?))
        })?
        .collect::<rusqlite::Result<_>>()?;
    if followers.len() < 2 {
        return Ok(HashMap::new());
    }
    Ok(followers
        .into_iter()
        .filter_map(|(id, label)| label.map(|label| (id, label)))
        .collect())
}

fn turn(conn: &Connection, provider: Provider, session_id: &str) -> rusqlite::Result<i64> {
    Ok(conn
        .query_row(
            "SELECT prompts FROM sessions WHERE provider = ?1 AND session_id = ?2",
            params![provider.as_str(), session_id],
            |row| row.get(0),
        )
        .optional()?
        .unwrap_or(0))
}

/// Item lines the session may still get in this hour.
fn room(
    conn: &Connection,
    provider: Provider,
    session_id: &str,
    limits: Limits,
    now: i64,
) -> rusqlite::Result<usize> {
    let used: i64 = conn.query_row(
        &format!(
            "SELECT count(*) FROM deliveries d JOIN items i ON i.id = d.item_id
             WHERE d.provider = ?1 AND d.session_id = ?2 AND d.delivered_at > ?3
               AND i.kind = 'finding' AND d.channel IN {ITEM_LINES}"
        ),
        params![provider.as_str(), session_id, now - HOUR_MS],
        |row| row.get(0),
    )?;
    Ok((limits.max_lines_per_hour - used).max(0) as usize)
}

/// Records lines as delivered. Call it in the write transaction of the hook,
/// and print only after the commit, so that two hooks at once cannot print
/// the same item twice on one channel.
struct Recorder<'a> {
    statement: rusqlite::Statement<'a>,
    provider: &'static str,
    session_id: &'a str,
    now: i64,
    turn: i64,
}

impl<'a> Recorder<'a> {
    fn new(
        conn: &'a Connection,
        provider: Provider,
        session_id: &'a str,
        now: i64,
        turn: i64,
    ) -> rusqlite::Result<Self> {
        Ok(Self {
            statement: conn.prepare(
                "INSERT OR IGNORE INTO deliveries
                   (item_id, provider, session_id, channel, delivered_at, turn)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            )?,
            provider: provider.as_str(),
            session_id,
            now,
            turn,
        })
    }

    fn record(&mut self, id: &str, channel: &str) -> rusqlite::Result<()> {
        self.statement.execute(params![
            id,
            self.provider,
            self.session_id,
            channel,
            self.now,
            self.turn
        ])?;
        Ok(())
    }
}

/// What a `UserPromptSubmit` hook prints: the session's new findings, then
/// reminders of findings still open, then items the reviewer found stale,
/// then counts of what waits and of new notes, then status lines. Lines are
/// recorded as delivered here, so call it in a write transaction and print
/// only after the commit.
pub fn prompt(
    conn: &Connection,
    provider: Provider,
    session_id: &str,
    now: i64,
    limits: Limits,
) -> rusqlite::Result<Option<String>> {
    let branch = branch(conn, provider, session_id)?;
    let branch = branch.as_deref();
    let turn = turn(conn, provider, session_id)?;
    let mut room = room(conn, provider, session_id, limits, now)?;
    let labels = labels(conn, provider, session_id)?;
    let mut recorder = Recorder::new(conn, provider, session_id, now, turn)?;
    let mut lines = Vec::new();
    let mut notes = 0;
    let mut waiting = 0;
    let mut per_follower = HashMap::<Option<String>, usize>::new();
    let new = rows(
        conn,
        provider,
        session_id,
        branch,
        &format!(
            "i.state = 'open' AND NOT EXISTS (SELECT 1 FROM deliveries d
               WHERE d.item_id = i.id AND d.provider = ?1 AND d.session_id = ?2
                 AND d.channel IN {SHOWN})"
        ),
        &[],
    )?;
    for row in new {
        if row.kind == "note" {
            notes += 1;
            recorder.record(&row.id, "prompt")?;
            continue;
        }
        let of_follower = per_follower.entry(row.follower.clone()).or_default();
        if lines.len() >= MAX_LINES || *of_follower >= MAX_LINES_PER_FOLLOWER || room == 0 {
            // It stays undelivered and comes with a later prompt.
            waiting += 1;
            continue;
        }
        *of_follower += 1;
        room -= 1;
        let label = row.follower.as_ref().and_then(|id| labels.get(id));
        lines.push(labelled(
            &row.id,
            label.map(String::as_str),
            &row.location,
            &row.title,
            row.regression_of.as_deref(),
        ));
        recorder.record(&row.id, "prompt")?;
    }

    // A finding still open some turns after the session first saw it.
    if limits.reminder_after_turns > 0 {
        let due = rows(
            conn,
            provider,
            session_id,
            branch,
            &format!(
                "i.state = 'open' AND i.kind = 'finding'
                 AND NOT EXISTS (SELECT 1 FROM deliveries d
                   WHERE d.item_id = i.id AND d.provider = ?1 AND d.session_id = ?2
                     AND d.channel = 'reminder')
                 AND (SELECT min(d.turn) FROM deliveries d
                   WHERE d.item_id = i.id AND d.provider = ?1 AND d.session_id = ?2
                     AND d.channel IN {SHOWN}) <= ?4"
            ),
            &[&(turn - limits.reminder_after_turns)],
        )?;
        for row in due {
            if lines.len() >= MAX_LINES || room == 0 {
                break;
            }
            let first: i64 = conn.query_row(
                &format!(
                    "SELECT min(turn) FROM deliveries
                     WHERE item_id = ?1 AND provider = ?2 AND session_id = ?3
                       AND channel IN {SHOWN}"
                ),
                params![row.id, provider.as_str(), session_id],
                |row| row.get(0),
            )?;
            room -= 1;
            lines.push(reminder(&row.id, turn - first));
            recorder.record(&row.id, "reminder")?;
        }
    }

    // An item the session saw, which the reviewer closed because what it
    // pointed at is gone.
    let stale = rows(
        conn,
        provider,
        session_id,
        branch,
        &format!(
            "i.state = 'closed' AND i.close_reason = 'stale' AND i.closed_by = 'reviewer'
             AND i.close_note IS NOT ?4 AND i.kind = 'finding'
             AND EXISTS (SELECT 1 FROM deliveries d
               WHERE d.item_id = i.id AND d.provider = ?1 AND d.session_id = ?2
                 AND d.channel IN {SHOWN})
             AND NOT EXISTS (SELECT 1 FROM deliveries d
               WHERE d.item_id = i.id AND d.provider = ?1 AND d.session_id = ?2
                 AND d.channel = 'stale')"
        ),
        &[&crate::items::AGED_OUT],
    )?;
    for row in stale {
        if lines.len() >= MAX_LINES || room == 0 {
            break;
        }
        room -= 1;
        lines.push(format!(
            "[seguimi] {} stale: the code it pointed at is gone.",
            row.id
        ));
        recorder.record(&row.id, "stale")?;
    }

    if !lines.is_empty() {
        lines.insert(0, HEADING.to_owned());
    }
    if waiting > 0 {
        lines.push(format!("[seguimi] {waiting} more open (seguimi items)"));
    }
    if notes > 0 {
        let noun = if notes == 1 { "note" } else { "notes" };
        lines.push(format!(
            "[seguimi] {notes} {noun} open (seguimi items --kind note)"
        ));
    }
    lines.extend(status(conn, provider, session_id, now)?);
    Ok(output(lines))
}

/// A reminder line.
fn reminder(id: &str, turns: i64) -> String {
    let noun = if turns == 1 { "turn" } else { "turns" };
    format!("[seguimi] {id} reminder: still open after {turns} {noun}. (seguimi item {id})")
}

/// The lines as one output of at most [`MAX_OUTPUT_BYTES`]. The limits on
/// lines keep it well under that; a line that would pass it is left out.
fn output(lines: Vec<String>) -> Option<String> {
    let mut text = String::new();
    for line in lines {
        if text.len() + line.len() + 1 > MAX_OUTPUT_BYTES {
            break;
        }
        if !text.is_empty() {
            text.push('\n');
        }
        text.push_str(&line);
    }
    (!text.is_empty()).then_some(text)
}

/// What a `PostToolUse` hook prints: the session's oldest new finding,
/// regressions first, at most one per hook and three per hour. The caller
/// puts it in the host's `additionalContext`. Recorded as for [`prompt`].
pub fn post_tool(
    conn: &Connection,
    provider: Provider,
    session_id: &str,
    now: i64,
    limits: &dyn Fn() -> Limits,
) -> rusqlite::Result<Option<String>> {
    let branch = branch(conn, provider, session_id)?;
    let new = rows(
        conn,
        provider,
        session_id,
        branch.as_deref(),
        &format!(
            "i.state = 'open' AND i.kind = 'finding' AND NOT EXISTS (SELECT 1 FROM deliveries d
               WHERE d.item_id = i.id AND d.provider = ?1 AND d.session_id = ?2
                 AND d.channel IN {SHOWN})"
        ),
        &[],
    )?;
    let Some(row) = new.into_iter().next() else {
        return Ok(None);
    };
    let this_hour: i64 = conn.query_row(
        "SELECT count(*) FROM deliveries
         WHERE provider = ?1 AND session_id = ?2 AND channel = 'post_tool' AND delivered_at > ?3",
        params![provider.as_str(), session_id, now - HOUR_MS],
        |row| row.get(0),
    )?;
    if this_hour >= POST_TOOL_PER_HOUR || room(conn, provider, session_id, limits(), now)? == 0 {
        return Ok(None);
    }
    let labels = labels(conn, provider, session_id)?;
    let label = row.follower.as_ref().and_then(|id| labels.get(id));
    let line = labelled(
        &row.id,
        label.map(String::as_str),
        &row.location,
        &row.title,
        row.regression_of.as_deref(),
    );
    let turn = turn(conn, provider, session_id)?;
    Recorder::new(conn, provider, session_id, now, turn)?.record(&row.id, "post_tool")?;
    Ok(output(vec![HEADING.to_owned(), line]))
}

/// The last line of a blocked stop.
/// When an item was last shown to a session, or to any session when the
/// session is not known.
pub fn last_shown(
    conn: &Connection,
    item_id: &str,
    session: Option<(Provider, &str)>,
) -> rusqlite::Result<Option<i64>> {
    conn.query_row(
        "SELECT max(delivered_at) FROM deliveries
         WHERE item_id = ?1 AND (?2 IS NULL OR (provider = ?2 AND session_id = ?3))",
        params![
            item_id,
            session.map(|(provider, _)| provider.as_str()),
            session.map(|(_, id)| id)
        ],
        |row| row.get(0),
    )
}

pub const GATE_ASK: &str = "Fix or close these before ending the turn.";

/// Why a Claude `Stop` hook blocks the stop, if it does: the open findings
/// that a gate follower of the session covers and that have not gone out on
/// the gate channel, regressions first, then the oldest. It blocks at most
/// once per user turn and once per item, so it cannot loop. Recorded as for
/// [`prompt`].
pub fn gate(
    conn: &Connection,
    provider: Provider,
    session_id: &str,
    now: i64,
) -> rusqlite::Result<Option<String>> {
    let turn = turn(conn, provider, session_id)?;
    let blocked: bool = conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM deliveries
                        WHERE provider = ?1 AND session_id = ?2 AND channel = 'gate'
                          AND turn = ?3)",
        params![provider.as_str(), session_id, turn],
        |row| row.get(0),
    )?;
    if blocked {
        return Ok(None);
    }
    let branch = branch(conn, provider, session_id)?;
    let due = rows(
        conn,
        provider,
        session_id,
        branch.as_deref(),
        "i.state = 'open' AND i.kind = 'finding'
         AND EXISTS (SELECT 1 FROM followers g
           WHERE g.provider = ?1 AND g.session_id = ?2 AND g.state = 'active' AND g.gate = 1
             AND g.workspace_id = i.workspace_id
             AND (g.focus = i.focus OR (g.focus_pinned = 0
                  AND i.focus IN ('general', 'writing', 'design'))))
         AND NOT EXISTS (SELECT 1 FROM deliveries d
           WHERE d.item_id = i.id AND d.provider = ?1 AND d.session_id = ?2
             AND d.channel = 'gate')",
        &[],
    )?;
    if due.is_empty() {
        return Ok(None);
    }
    let labels = labels(conn, provider, session_id)?;
    let mut recorder = Recorder::new(conn, provider, session_id, now, turn)?;
    let mut lines = vec![HEADING.to_owned()];
    let mut shown = Vec::new();
    let waiting = due.len().saturating_sub(MAX_LINES);
    for row in due.into_iter().take(MAX_LINES) {
        let label = row.follower.as_ref().and_then(|id| labels.get(id));
        lines.push(labelled(
            &row.id,
            label.map(String::as_str),
            &row.location,
            &row.title,
            row.regression_of.as_deref(),
        ));
        recorder.record(&row.id, "gate")?;
        shown.push(row.id);
    }
    crate::events::record(
        conn,
        now,
        "gate",
        crate::events::About::default(),
        serde_json::json!({
            "session": format!("{}:{session_id}", provider.as_str()),
            "items": shown,
        }),
    )?;
    if waiting > 0 {
        // They block a later turn.
        lines.push(format!("[seguimi] {waiting} more open (seguimi items)"));
    }
    lines.push(GATE_ASK.to_owned());
    Ok(output(lines))
}

/// What a `SessionStart` hook adds after the following lines: how many
/// findings are open for the session.
pub fn session_start(
    conn: &Connection,
    provider: Provider,
    session_id: &str,
) -> rusqlite::Result<Option<String>> {
    let branch = branch(conn, provider, session_id)?;
    let open = rows(
        conn,
        provider,
        session_id,
        branch.as_deref(),
        "i.state = 'open' AND i.kind = 'finding'",
        &[],
    )?
    .len();
    Ok((open > 0).then(|| {
        let noun = if open == 1 { "finding" } else { "findings" };
        format!("[seguimi] {open} open {noun} here (seguimi items)")
    }))
}

/// One line for each follower of the session whose trouble is new: paused
/// after a failure, backing off, outside its workspace, held by the budget or
/// slowed down. A trouble is told once, until it clears; at most four lines
/// an hour, apart from item lines.
fn status(
    conn: &Connection,
    provider: Provider,
    session_id: &str,
    now: i64,
) -> rusqlite::Result<Vec<String>> {
    type Follower = (String, Option<String>, String, Option<i64>, Option<i64>);
    let followers: Vec<Follower> = conn
        .prepare(
            "SELECT id, label, state, paused_until, backoff_until FROM followers
             WHERE provider = ?1 AND session_id = ?2 AND state IN ('active', 'paused')
             ORDER BY created_at, id",
        )?
        .query_map(params![provider.as_str(), session_id], |row| {
            Ok((
                row.get(0)?,
                row.get(1)?,
                row.get(2)?,
                row.get(3)?,
                row.get(4)?,
            ))
        })?
        .collect::<rusqlite::Result<_>>()?;
    let mut told: i64 = conn.query_row(
        "SELECT count(*) FROM status_lines
         WHERE provider = ?1 AND session_id = ?2 AND status != '' AND delivered_at > ?3",
        params![provider.as_str(), session_id, now - HOUR_MS],
        |row| row.get(0),
    )?;
    let several = followers.len() > 1;
    let mut lines = Vec::new();
    for (id, label, state, paused_until, backoff_until) in followers {
        let trouble = trouble(conn, &id, &state, paused_until, backoff_until, now)?;
        let last: Option<String> = conn
            .query_row(
                "SELECT status FROM status_lines
                 WHERE provider = ?1 AND session_id = ?2 AND follower_id = ?3
                 ORDER BY delivered_at DESC, rowid DESC LIMIT 1",
                params![provider.as_str(), session_id, id],
                |row| row.get(0),
            )
            .optional()?;
        let key = trouble.as_ref().map_or("", |(key, _)| key.as_str());
        if last.as_deref().unwrap_or("") == key {
            continue;
        }
        if let Some((_, text)) = &trouble {
            if told >= STATUS_PER_HOUR {
                // It is told with a later prompt.
                continue;
            }
            told += 1;
            let label = label
                .filter(|_| several)
                .map(|label| format!("({label}) "))
                .unwrap_or_default();
            lines.push(format!("[seguimi] status: {label}{text}"));
        }
        conn.execute(
            "INSERT INTO status_lines (provider, session_id, follower_id, status, delivered_at)
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![provider.as_str(), session_id, id, key, now],
        )?;
    }
    Ok(lines)
}

/// A follower's trouble: a key that changes when the trouble does, and the
/// text for the session.
fn trouble(
    conn: &Connection,
    follower_id: &str,
    state: &str,
    paused_until: Option<i64>,
    backoff_until: Option<i64>,
    now: i64,
) -> rusqlite::Result<Option<(String, String)>> {
    let minutes = |at: i64| (at - now + 59_999) / 60_000;
    let last: Option<(String, Option<String>, Option<String>)> = conn
        .query_row(
            "SELECT outcome, failure_kind, warnings_json FROM reviews WHERE follower_id = ?1
             ORDER BY started_at DESC, rowid DESC LIMIT 1",
            [follower_id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .optional()?;
    let failed = last
        .as_ref()
        .filter(|(outcome, _, _)| outcome == "failed")
        .map(|(_, kind, _)| failure::Kind::parse(kind.as_deref().unwrap_or("other")));
    if state == "paused" && paused_until.is_none() {
        let kind = failed.unwrap_or(failure::Kind::Other);
        return Ok(Some((
            format!("paused:{}", kind.as_str()),
            format!(
                "reviews are paused: {}. Fix it, then run seguimi resume.",
                kind.label()
            ),
        )));
    }
    if let (Some(until), Some(kind)) = (backoff_until.filter(|until| *until > now), failed) {
        return Ok(Some((
            format!("backoff:{}", kind.as_str()),
            format!(
                "the last review failed: {}. The next try is in {} min.",
                kind.label(),
                minutes(until)
            ),
        )));
    }
    if let Some((outcome, _, Some(warnings))) = &last
        && outcome == "skipped"
        && warnings.contains("outside_workspace")
    {
        return Ok(Some((
            "outside".to_owned(),
            "the session works outside its workspace. Reviews wait until it returns.".to_owned(),
        )));
    }
    let held: Option<(String, i64)> = conn
        .query_row(
            "SELECT held, not_before FROM requests
             WHERE follower_id = ?1 AND state = 'queued' AND not_before > ?2 AND not_before < ?3
               AND held IN ('budget', 'slowdown')
             ORDER BY not_before LIMIT 1",
            params![follower_id, now, crate::queue::UNTIL_RESUMED],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?;
    Ok(held.map(|(held, at)| {
        let text = if held == "slowdown" {
            format!(
                "reviews are slowed after wrong closes in a row. The next one is in {} min; \
                 a fixed close ends this.",
                minutes(at)
            )
        } else {
            format!(
                "the review budget is used. The next review is in {} min.",
                minutes(at)
            )
        };
        (held, text)
    }))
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
        let first = prompt(conn, Provider::Claude, "s", 10, Limits::default())
            .unwrap()
            .unwrap();
        assert_eq!(
            first,
            format!(
                "{HEADING}\n[seguimi] s-0001 src/a.rs:4 Title of s-0001 (seguimi item s-0001)\n\
                 [seguimi] 1 note open (seguimi items --kind note)"
            )
        );
        assert_eq!(
            prompt(conn, Provider::Claude, "s", 11, Limits::default()).unwrap(),
            None
        );
        // Another session in the same repository sees it once too.
        assert!(
            prompt(conn, Provider::Claude, "t", 12, Limits::default())
                .unwrap()
                .is_some()
        );
        assert_eq!(
            prompt(conn, Provider::Claude, "t", 13, Limits::default()).unwrap(),
            None
        );
        // A session in another repository, or without a follower, never does.
        assert_eq!(
            prompt(conn, Provider::Claude, "u", 14, Limits::default()).unwrap(),
            None
        );
        assert_eq!(
            prompt(conn, Provider::Claude, "nobody", 15, Limits::default()).unwrap(),
            None
        );
        // A closed item is not delivered.
        add(conn, "s-0003", "finding", "f", 3);
        conn.execute("UPDATE items SET state = 'closed' WHERE id = 's-0003'", [])
            .unwrap();
        assert_eq!(
            prompt(conn, Provider::Claude, "s", 16, Limits::default()).unwrap(),
            None
        );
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
        let first = prompt(conn, Provider::Claude, "s", 100, Limits::default())
            .unwrap()
            .unwrap();
        let ids = |text: &str| -> Vec<String> {
            text.lines()
                .filter_map(|line| line.strip_prefix("[seguimi] s-"))
                .map(|rest| rest[..4].to_owned())
                .collect()
        };
        // Three of one follower, then two of the other to the total of five.
        assert_eq!(ids(&first), ["f000", "f001", "f002", "g000", "g001"]);
        assert!(first.ends_with("[seguimi] 4 more open (seguimi items)"));
        let second = prompt(conn, Provider::Claude, "s", 101, Limits::default())
            .unwrap()
            .unwrap();
        assert_eq!(ids(&second), ["f003", "f004", "g002", "g003"]);
        assert!(!second.contains("more open"));
        assert_eq!(
            prompt(conn, Provider::Claude, "s", 102, Limits::default()).unwrap(),
            None
        );
    }

    fn session(conn: &Connection, prompts: i64) {
        conn.execute(
            "INSERT INTO sessions (provider, session_id, transcript_path, cwd, started_at,
               last_seen_at, prompts)
             VALUES ('claude', 's', '/t', '/r', 1, 1, ?1)
             ON CONFLICT DO UPDATE SET prompts = ?1",
            [prompts],
        )
        .unwrap();
    }

    fn ids(text: &str) -> Vec<String> {
        text.lines()
            .filter_map(|line| line.strip_prefix("[seguimi] s-"))
            .map(|rest| rest[..4].to_owned())
            .collect()
    }

    #[test]
    fn regressions_come_first_then_the_oldest() {
        let (_dir, db) = db();
        let conn = db.conn();
        add(conn, "s-0001", "finding", "f", 1);
        add(conn, "s-0002", "finding", "f", 2);
        add(conn, "s-0003", "finding", "f", 3);
        conn.execute(
            "UPDATE items SET regression_of = 's-0001' WHERE id = 's-0003'",
            [],
        )
        .unwrap();
        let text = prompt(conn, Provider::Claude, "s", 10, Limits::default())
            .unwrap()
            .unwrap();
        assert_eq!(ids(&text), ["0003", "0001", "0002"]);
        assert!(text.contains("s-0003 src/a.rs:4 regression of s-0001: Title"));
    }

    #[test]
    fn a_tool_call_shows_one_new_finding_and_three_an_hour() {
        let (_dir, db) = db();
        let conn = db.conn();
        session(conn, 1);
        let limits = || Limits::default();
        assert_eq!(
            post_tool(conn, Provider::Claude, "s", 10, &limits).unwrap(),
            None
        );
        add(conn, "s-0000", "note", "f", 0);
        assert_eq!(
            post_tool(conn, Provider::Claude, "s", 10, &limits).unwrap(),
            None
        );
        for index in 1..=5 {
            add(conn, &format!("s-000{index}"), "finding", "f", index);
        }
        let first = post_tool(conn, Provider::Claude, "s", 10, &limits)
            .unwrap()
            .unwrap();
        assert_eq!(
            first,
            format!("{HEADING}\n[seguimi] s-0001 src/a.rs:4 Title of s-0001 (seguimi item s-0001)")
        );
        assert_eq!(
            ids(&post_tool(conn, Provider::Claude, "s", 11, &limits)
                .unwrap()
                .unwrap()),
            ["0002"]
        );
        assert_eq!(
            ids(&post_tool(conn, Provider::Claude, "s", 12, &limits)
                .unwrap()
                .unwrap()),
            ["0003"]
        );
        assert_eq!(
            post_tool(conn, Provider::Claude, "s", 13, &limits).unwrap(),
            None
        );
        // The prompt does not show again what a tool call showed.
        let text = prompt(conn, Provider::Claude, "s", 14, Limits::default())
            .unwrap()
            .unwrap();
        assert_eq!(ids(&text), ["0004", "0005"]);
        // An hour later there is room again.
        add(conn, "s-0006", "finding", "f", 6);
        let hour = 60 * 60 * 1000;
        assert_eq!(
            ids(&post_tool(conn, Provider::Claude, "s", 13 + hour, &limits)
                .unwrap()
                .unwrap()),
            ["0006"]
        );
    }

    #[test]
    fn item_lines_have_an_hourly_cap() {
        let (_dir, db) = db();
        let conn = db.conn();
        for index in 1..=3 {
            add(conn, &format!("s-000{index}"), "finding", "f", index);
        }
        let limits = Limits {
            max_lines_per_hour: 2,
            reminder_after_turns: 0,
        };
        let text = prompt(conn, Provider::Claude, "s", 10, limits)
            .unwrap()
            .unwrap();
        assert_eq!(ids(&text), ["0001", "0002"]);
        assert!(text.ends_with("[seguimi] 1 more open (seguimi items)"));
        let text = prompt(conn, Provider::Claude, "s", 11, limits)
            .unwrap()
            .unwrap();
        assert_eq!(text, "[seguimi] 1 more open (seguimi items)");
        assert_eq!(
            post_tool(conn, Provider::Claude, "s", 12, &|| limits).unwrap(),
            None
        );
        let hour = 60 * 60 * 1000;
        let text = prompt(conn, Provider::Claude, "s", 11 + hour, limits)
            .unwrap()
            .unwrap();
        assert_eq!(ids(&text), ["0003"]);
    }

    #[test]
    fn the_hourly_cap_is_per_session_across_its_followers() {
        let (_dir, db) = db();
        let conn = db.conn();
        conn.execute_batch(
            "INSERT INTO followers (id, provider, session_id, workspace_id, focus, reviewer,
               state, created_at, updated_at) VALUES
               ('f2', 'claude', 's', 'w', 'writing', 'opposite', 'active', 1, 1),
               ('f3', 'claude', 's', 'w', 'design', 'opposite', 'active', 1, 1);",
        )
        .unwrap();
        for (n, follower) in ["f", "f2", "f3"].iter().cycle().take(9).enumerate() {
            add(conn, &format!("s-000{n}"), "finding", follower, n as i64);
        }
        let limits = Limits {
            max_lines_per_hour: 4,
            reminder_after_turns: 0,
        };
        let mut shown = 0;
        for at in 10..20 {
            if let Some(text) = prompt(conn, Provider::Claude, "s", at, limits).unwrap() {
                shown += ids(&text).len();
            }
            if let Some(text) = post_tool(conn, Provider::Claude, "s", at, &|| limits).unwrap() {
                shown += ids(&text).len();
            }
        }
        assert_eq!(shown, 4);
        let delivered: i64 = conn
            .query_row(
                "SELECT count(*) FROM deliveries WHERE provider = 'claude' AND session_id = 's'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(delivered, 4);
    }

    #[test]
    fn a_finding_still_open_is_shown_once_more_after_some_turns() {
        let (_dir, db) = db();
        let conn = db.conn();
        session(conn, 1);
        add(conn, "s-0001", "finding", "f", 1);
        add(conn, "s-0002", "finding", "f", 2);
        add(conn, "s-0003", "note", "f", 3);
        let limits = Limits::default();
        prompt(conn, Provider::Claude, "s", 10, limits).unwrap();
        conn.execute("UPDATE items SET state = 'closed' WHERE id = 's-0002'", [])
            .unwrap();
        for turn in 2..=3 {
            session(conn, turn);
            assert_eq!(
                prompt(conn, Provider::Claude, "s", 10 + turn, limits).unwrap(),
                None
            );
        }
        session(conn, 4);
        assert_eq!(
            prompt(conn, Provider::Claude, "s", 20, limits)
                .unwrap()
                .unwrap(),
            format!(
                "{HEADING}\n[seguimi] s-0001 reminder: still open after 3 turns. (seguimi item s-0001)"
            )
        );
        session(conn, 9);
        assert_eq!(
            prompt(conn, Provider::Claude, "s", 21, limits).unwrap(),
            None
        );
        // 0 is never.
        add(conn, "s-0004", "finding", "f", 4);
        let never = Limits {
            reminder_after_turns: 0,
            ..limits
        };
        prompt(conn, Provider::Claude, "s", 22, never).unwrap();
        session(conn, 20);
        assert_eq!(
            prompt(conn, Provider::Claude, "s", 23, never).unwrap(),
            None
        );
    }

    #[test]
    fn an_item_the_reviewer_found_stale_is_told_once_if_it_was_shown() {
        let (_dir, db) = db();
        let conn = db.conn();
        add(conn, "s-0001", "finding", "f", 1);
        prompt(conn, Provider::Claude, "s", 10, Limits::default()).unwrap();
        add(conn, "s-0002", "finding", "f", 2);
        conn.execute(
            "UPDATE items SET state = 'closed', close_reason = 'stale', closed_by = 'reviewer'",
            [],
        )
        .unwrap();
        assert_eq!(
            prompt(conn, Provider::Claude, "s", 11, Limits::default())
                .unwrap()
                .unwrap(),
            format!("{HEADING}\n[seguimi] s-0001 stale: the code it pointed at is gone.")
        );
        assert_eq!(
            prompt(conn, Provider::Claude, "s", 12, Limits::default()).unwrap(),
            None
        );
    }

    #[test]
    fn a_session_starts_with_the_count_of_open_findings() {
        let (_dir, db) = db();
        let conn = db.conn();
        assert_eq!(session_start(conn, Provider::Claude, "s").unwrap(), None);
        add(conn, "s-0001", "finding", "f", 1);
        add(conn, "s-0002", "finding", "g", 2);
        add(conn, "s-0003", "note", "f", 3);
        assert_eq!(
            session_start(conn, Provider::Claude, "s").unwrap().unwrap(),
            "[seguimi] 2 open findings here (seguimi items)"
        );
    }

    #[test]
    fn follower_trouble_is_told_once_until_it_clears() {
        let (_dir, db) = db();
        let conn = db.conn();
        let review = |outcome: &str, kind: Option<&str>, warnings: Option<&str>, at: i64| {
            conn.execute(
                "INSERT INTO reviews (id, request_id, follower_id, reviewer_provider, fresh, focus,
                   scope_json, outcome, failure_kind, warnings_json, started_at)
                 VALUES (?1, 'q', 'f', 'codex', 1, 'general', '{}', ?2, ?3, ?4, ?5)",
                params![crate::ids::new_id(), outcome, kind, warnings, at],
            )
            .unwrap();
        };
        let status_at = |now: i64| {
            prompt(conn, Provider::Claude, "s", now, Limits::default())
                .unwrap()
                .unwrap_or_default()
        };
        assert_eq!(status_at(10), "");

        review("failed", Some("signin"), None, 20);
        conn.execute("UPDATE followers SET state = 'paused' WHERE id = 'f'", [])
            .unwrap();
        assert_eq!(
            status_at(30),
            "[seguimi] status: reviews are paused: the reviewer CLI is not signed in. \
             Fix it, then run seguimi resume."
        );
        assert_eq!(status_at(31), "");

        // Cleared, then a back-off after a usage limit.
        conn.execute("UPDATE followers SET state = 'active' WHERE id = 'f'", [])
            .unwrap();
        assert_eq!(status_at(40), "");
        review("failed", Some("usage_limit"), None, 50);
        conn.execute(
            "UPDATE followers SET backoff_until = 50 + 5 * 60000 WHERE id = 'f'",
            [],
        )
        .unwrap();
        assert_eq!(
            status_at(60),
            "[seguimi] status: the last review failed: a rate or usage limit. \
             The next try is in 5 min."
        );

        // Outside the workspace.
        conn.execute("UPDATE followers SET backoff_until = NULL", [])
            .unwrap();
        review(
            "skipped",
            None,
            Some(r#"["outside_workspace: the session works in /x"]"#),
            70,
        );
        assert!(status_at(80).contains("works outside its workspace"));

        // Held by the budget, then by the slow-down: the fourth line this
        // hour waits for the next hour.
        review("empty", None, None, 90);
        conn.execute(
            "INSERT INTO requests (id, follower_id, kind, not_before, held, state, created_at)
             VALUES ('r', 'f', 'stop', 100 + 30 * 60000, 'budget', 'queued', 100)",
            [],
        )
        .unwrap();
        assert_eq!(
            status_at(100),
            "[seguimi] status: the review budget is used. The next review is in 30 min."
        );
        conn.execute("UPDATE requests SET held = 'slowdown'", [])
            .unwrap();
        assert_eq!(status_at(110), "");
        let hour = 60 * 60 * 1000;
        conn.execute("UPDATE requests SET not_before = ?1", [hour + 200 + 60000])
            .unwrap();
        assert!(status_at(hour + 200).starts_with(
            "[seguimi] status: reviews are slowed after wrong closes in a row. The next one is in 1 min"
        ));
    }

    #[test]
    fn one_output_stays_under_eight_kib() {
        let (_dir, db) = db();
        let conn = db.conn();
        for index in 0..9 {
            add(
                conn,
                &format!("s-w00{index}"),
                "finding",
                if index < 5 { "f" } else { "g" },
                index,
            );
        }
        conn.execute("UPDATE items SET title = ?1", [&"漢".repeat(500)])
            .unwrap();
        let text = prompt(conn, Provider::Claude, "s", 10, Limits::default())
            .unwrap()
            .unwrap();
        assert!(text.len() <= MAX_OUTPUT_BYTES, "{}", text.len());
        assert!(
            text.lines()
                .all(|line| line.chars().count() <= MAX_LINE_CHARS)
        );
        let lines = vec!["x".repeat(3000); 4];
        assert_eq!(output(lines).unwrap().len(), 3000 * 2 + 1);
    }

    #[test]
    fn the_gate_blocks_once_per_turn_and_once_per_item() {
        let (_dir, db) = db();
        let conn = db.conn();
        session(conn, 1);
        add(conn, "s-0001", "finding", "f", 1);
        add(conn, "s-0002", "note", "f", 2);
        // Off by default.
        assert_eq!(gate(conn, Provider::Claude, "s", 10).unwrap(), None);
        conn.execute("UPDATE followers SET gate = 1 WHERE id = 'f'", [])
            .unwrap();
        // A finding the prompt already showed still blocks; a note never does.
        assert!(
            prompt(conn, Provider::Claude, "s", 11, Limits::default())
                .unwrap()
                .is_some()
        );
        assert_eq!(
            gate(conn, Provider::Claude, "s", 12).unwrap().unwrap(),
            format!(
                "{HEADING}\n[seguimi] s-0001 src/a.rs:4 Title of s-0001 (seguimi item s-0001)\n{GATE_ASK}"
            )
        );
        // Not again in this turn, even for a new finding.
        add(conn, "s-0003", "finding", "f", 3);
        assert_eq!(gate(conn, Provider::Claude, "s", 13).unwrap(), None);
        // The next turn blocks for the new one only, regressions first.
        session(conn, 2);
        add(conn, "s-0004", "finding", "f", 4);
        conn.execute(
            "UPDATE items SET regression_of = 's-0001' WHERE id = 's-0004'",
            [],
        )
        .unwrap();
        let next = gate(conn, Provider::Claude, "s", 14).unwrap().unwrap();
        assert_eq!(ids(&next), ["0004", "0003"]);
        session(conn, 3);
        assert_eq!(gate(conn, Provider::Claude, "s", 15).unwrap(), None);
        // Another session's follower without the gate is not blocked.
        assert_eq!(gate(conn, Provider::Claude, "t", 16).unwrap(), None);
        assert_eq!(
            conn.query_row(
                "SELECT count(*) FROM deliveries WHERE channel = 'gate'",
                [],
                |row| row.get::<_, i64>(0)
            )
            .unwrap(),
            3
        );
    }

    #[test]
    fn the_gate_shows_five_and_keeps_the_rest_for_a_later_turn() {
        let (_dir, db) = db();
        let conn = db.conn();
        session(conn, 1);
        conn.execute("UPDATE followers SET gate = 1 WHERE id = 'f'", [])
            .unwrap();
        for n in 0..7 {
            add(conn, &format!("s-000{n}"), "finding", "f", n);
        }
        let first = gate(conn, Provider::Claude, "s", 10).unwrap().unwrap();
        assert_eq!(ids(&first), ["0000", "0001", "0002", "0003", "0004"]);
        assert!(
            first.contains("[seguimi] 2 more open (seguimi items)\n"),
            "{first}"
        );
        session(conn, 2);
        let second = gate(conn, Provider::Claude, "s", 11).unwrap().unwrap();
        assert_eq!(ids(&second), ["0005", "0006"]);
    }
}
