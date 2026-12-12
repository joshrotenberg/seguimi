//! Items: what a review raised. This is the reply of a reviewer made into
//! rows, with both fingerprints and without what is already open.

use std::{
    collections::HashMap,
    fs::File,
    io::Read,
    path::{Component, Path},
};

use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use serde_json::json;
use sha2::{Digest, Sha256};

use crate::{input::body, prompt::MAX_ITEMS, text::head};

#[derive(Debug, Deserialize, Serialize)]
pub struct Reply {
    pub items: Vec<Raised>,
    pub results: Vec<Checked>,
    pub more: bool,
    pub coverage: Coverage,
}

/// The reviewer's answer about one of its follower's open items.
#[derive(Debug, Deserialize, Serialize)]
pub struct Checked {
    pub id: String,
    pub status: Status,
    pub evidence: Option<String>,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Status {
    StillOpen,
    Fixed,
    CantTell,
}

#[derive(Debug, Deserialize, Serialize)]
pub struct Raised {
    pub kind: Kind,
    pub title: String,
    pub detail: String,
    pub location: Location,
    pub quote: String,
    pub fingerprint: String,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    Finding,
    Note,
}

#[derive(Debug, Deserialize, Serialize)]
pub struct Location {
    pub file: Option<String>,
    pub line: Option<i64>,
    pub heading: Option<String>,
    pub turn: Option<i64>,
}

#[derive(Debug, Deserialize, Serialize)]
pub struct Coverage {
    pub level: String,
    pub reason: String,
    pub commands: String,
}

/// Parses a reviewer's reply. The error is the reason the retry gives.
pub fn parse(text: &str) -> Result<Reply, String> {
    serde_json::from_str(text.trim()).map_err(|error| error.to_string())
}

/// `focus:name`, with the name in lowercase and every other character a dash.
pub fn fingerprint(focus: &str, name: &str) -> String {
    let mut normal = String::new();
    for character in name.trim().chars() {
        if character.is_ascii_alphanumeric() {
            normal.push(character.to_ascii_lowercase());
        } else if !normal.ends_with('-') {
            normal.push('-');
        }
    }
    let name = normal.trim_matches('-');
    head(&format!("{focus}:{name}"), 60).to_owned()
}

/// A hash of the quote and where it is, so the same point matches under
/// another name.
pub fn snippet_hash(quote: &str, place: &str) -> String {
    let quote = quote
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase();
    Sha256::digest(format!("{quote}\0{place}"))[..8]
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// A short ID that agents type: `s-` and four characters that are hard to
/// mix up.
fn short_id(conn: &Connection) -> rusqlite::Result<String> {
    short_id_in(conn, "s", "items")
}

/// A short ID with `prefix` that is not in `table`, which is a fixed name.
fn short_id_in(conn: &Connection, prefix: &str, table: &str) -> rusqlite::Result<String> {
    const ALPHABET: &[u8] = b"0123456789abcdefghjkmnpqrstvwxyz";
    loop {
        let random = ulid::Ulid::new().random();
        let id: String = (0..4)
            .map(|index| ALPHABET[(random >> (index * 5)) as usize % 32] as char)
            .collect();
        let id = format!("{prefix}-{id}");
        let taken: bool = conn.query_row(
            &format!("SELECT EXISTS (SELECT 1 FROM {table} WHERE id = ?1)"),
            [&id],
            |row| row.get(0),
        )?;
        if !taken {
            return Ok(id);
        }
    }
}

/// Where the new items of one review go.
pub struct Target<'a> {
    pub workspace_id: &'a str,
    /// `None` for a one-off review.
    pub follower_id: Option<&'a str>,
    pub review_id: &'a str,
    pub focus: &'a str,
    /// `provider:session_id` of the session reviewed.
    pub session: Option<&'a str>,
    /// The branch and worktree root of a Git workspace at review time.
    pub branch: Option<&'a str>,
    pub worktree: Option<&'a str>,
    /// With `scope.branch_only_auto`: the files the branch changed. A new
    /// item on one of them is only for this branch.
    pub branch_files: Option<&'a std::collections::BTreeSet<String>>,
}

/// SQL that holds for an item only for a branch other than the one in
/// parameter `param`: it carries `branch_only` with another value. `item` is
/// the item id column.
pub(crate) fn other_branch(item: &str, param: &str) -> String {
    format!(
        "EXISTS (SELECT 1 FROM item_scopes sc WHERE sc.item_id = {item}
           AND sc.key = 'branch_only' AND sc.value IS NOT {param})"
    )
}

/// Most characters of a tag.
pub const MAX_TAG_CHARS: usize = 40;

/// What became of a reply's items.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Applied {
    /// IDs of the new open items.
    pub new: Vec<String>,
    /// New items that raise a fixed item again: the new ID and the old one.
    pub regressions: Vec<(String, String)>,
    /// Why items were dropped, one line each.
    pub warnings: Vec<String>,
    /// New items dropped because a suppression matches them.
    pub suppressed: usize,
}

/// Whether an active suppression of the workspace and focus matches either
/// value.
fn suppressed(
    conn: &Connection,
    target: &Target<'_>,
    fingerprint: &str,
    snippet: &str,
) -> rusqlite::Result<bool> {
    conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM suppressions
           WHERE workspace_id = ?1 AND focus = ?2 AND removed_at IS NULL
             AND (fingerprint = ?3 OR snippet_hash = ?4))",
        params![target.workspace_id, target.focus, fingerprint, snippet],
        |row| row.get(0),
    )
}

/// An item closed as `not_now` holds back the same point for this long.
pub const NOT_NOW_TTL_MS: i64 = 24 * 60 * 60 * 1000;

/// What a new item does, given the items of the workspace and focus that
/// match it by either fingerprint.
#[derive(Debug, PartialEq, Eq)]
enum Match {
    New,
    /// It is open already.
    Known(String),
    /// It was fixed and is back.
    Regression(String),
    /// It was deferred lately.
    Deferred(String),
}

fn matching(
    conn: &Connection,
    target: &Target<'_>,
    fingerprint: &str,
    snippet: &str,
    now: i64,
) -> rusqlite::Result<Match> {
    // The open item first, then the closed one that was closed last.
    // An item only for another branch is not the same point here.
    let found: Option<(String, String, Option<String>, Option<i64>)> = conn
        .query_row(
            &format!(
                "SELECT id, state, close_reason, closed_at FROM items
                 WHERE workspace_id = ?1 AND focus = ?2
                   AND (fingerprint = ?3 OR snippet_hash = ?4) AND NOT {}
                 ORDER BY state != 'closed' DESC, closed_at DESC, created_at DESC
                 LIMIT 1",
                other_branch("items.id", "?5")
            ),
            params![
                target.workspace_id,
                target.focus,
                fingerprint,
                snippet,
                target.branch
            ],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )
        .optional()?;
    Ok(match found {
        None => Match::New,
        // A claimed fix waits for its reviewer, which is asked about it.
        Some((id, state, _, _)) if state != "closed" => Match::Known(id),
        Some((id, _, Some(reason), _)) if reason == "fixed" => Match::Regression(id),
        Some((id, _, Some(reason), Some(at)))
            if reason == "not_now" && now - at < NOT_NOW_TTL_MS =>
        {
            Match::Deferred(id)
        }
        Some(_) => Match::New,
    })
}

/// Writes the items of a reply. An item without a file and a line or heading,
/// or without a quote, is dropped with a warning. One that matches an item of
/// the workspace and focus by either fingerprint is dropped when that item is
/// open, or was closed as `not_now` less than a day ago. One that matches a
/// fixed item is a regression of it.
pub fn apply(
    conn: &Connection,
    target: &Target<'_>,
    raised: &[Raised],
    now: i64,
) -> rusqlite::Result<Applied> {
    let mut applied = Applied::default();
    if raised.len() > MAX_ITEMS {
        applied.warnings.push(format!(
            "The reviewer returned {} items. Only the first {MAX_ITEMS} are kept.",
            raised.len()
        ));
    }
    for (index, item) in raised.iter().take(MAX_ITEMS).enumerate() {
        let title = head(item.title.trim(), 120);
        let quote = head(item.quote.trim(), 300);
        let file = item
            .location
            .file
            .as_deref()
            .map(str::trim)
            .unwrap_or_default();
        let heading = item
            .location
            .heading
            .as_deref()
            .map(str::trim)
            .unwrap_or_default();
        let turn = item.location.turn.filter(|turn| *turn > 0);
        let location = match (file, item.location.line, heading) {
            (file, Some(line), _) if line > 0 && !file.is_empty() => {
                Some(("line", json!({"file": file, "line": line})))
            }
            (file, _, heading) if !heading.is_empty() && !file.is_empty() => {
                Some(("heading", json!({"file": file, "heading": heading})))
            }
            // A point about the conversation itself.
            _ => turn.map(|turn| ("turn", json!({"turn": turn}))),
        };
        let Some((location_kind, location)) = location else {
            applied.warnings.push(format!(
                "Dropped an item without a file and line or heading, or a turn: {title}"
            ));
            continue;
        };
        if quote.is_empty() || title.is_empty() {
            applied
                .warnings
                .push(format!("Dropped an item without a quote or title: {title}"));
            continue;
        }
        let fingerprint = fingerprint(target.focus, &item.fingerprint);
        let snippet = snippet_hash(quote, file);
        // A point closed as wrong is not raised again, on any branch.
        if suppressed(conn, target, &fingerprint, &snippet)? {
            applied.suppressed += 1;
            continue;
        }
        let regression_of = match matching(conn, target, &fingerprint, &snippet, now)? {
            Match::New => None,
            Match::Known(_) => continue,
            Match::Deferred(old) => {
                applied.warnings.push(format!(
                    "Dropped an item that {old} deferred as not_now less than a day ago: {title}"
                ));
                continue;
            }
            Match::Regression(old) => Some(old),
        };
        let id = short_id(conn)?;
        conn.execute(
            "INSERT INTO items
               (id, workspace_id, follower_id, review_id, focus, kind, rank, title, detail,
                location_kind, location_json, quote, fingerprint, snippet_hash, state, created_at,
                regression_of)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, 'open', ?15,
                     ?16)",
            params![
                id,
                target.workspace_id,
                target.follower_id,
                target.review_id,
                target.focus,
                match item.kind {
                    Kind::Finding => "finding",
                    Kind::Note => "note",
                },
                index as i64 + 1,
                title,
                head(item.detail.trim(), 1200),
                location_kind,
                location.to_string(),
                quote,
                fingerprint,
                snippet,
                now,
                regression_of,
            ],
        )?;
        crate::events::record(
            conn,
            now,
            "raised",
            crate::events::About {
                follower: target.follower_id,
                item: Some(&id),
                review: Some(target.review_id),
            },
            serde_json::json!({
                "kind": match item.kind {
                    Kind::Finding => "finding",
                    Kind::Note => "note",
                },
                "regression_of": regression_of,
            }),
        )?;
        let mut scopes = vec![
            ("workspace", target.workspace_id.to_owned()),
            ("focus", target.focus.to_owned()),
        ];
        scopes.extend(
            target
                .session
                .map(|session| ("session", session.to_owned())),
        );
        scopes.extend(target.branch.map(|branch| ("branch", branch.to_owned())));
        scopes.extend(target.worktree.map(|root| ("worktree", root.to_owned())));
        if !file.is_empty() {
            scopes.push(("path", file.to_owned()));
            if let (Some(branch), Some(files)) = (target.branch, target.branch_files)
                && files.contains(file)
            {
                scopes.push(("branch_only", branch.to_owned()));
            }
        }
        for (key, value) in scopes {
            conn.execute(
                "INSERT OR IGNORE INTO item_scopes (item_id, key, value) VALUES (?1, ?2, ?3)",
                params![id, key, value],
            )?;
        }
        if let Some(old) = regression_of {
            applied.regressions.push((id.clone(), old));
        }
        applied.new.push(id);
    }
    Ok(applied)
}

/// What a review's results and the files did to the follower's open items.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Settled {
    /// Closed as fixed by the reviewer, with evidence.
    pub fixed: Vec<String>,
    /// Closed as stale: the file is gone, or the quote is gone and two
    /// reviews in a row could not tell.
    pub stale: Vec<String>,
    /// Claimed fixed by the agent, and found still open: open again.
    pub reopened: Vec<String>,
    pub warnings: Vec<String>,
}

/// A claimed fix that the reviewer found still open: the item is open again
/// with the reviewer's note, and is delivered once more as new.
fn reopen(
    conn: &Connection,
    id: &str,
    evidence: Option<&str>,
    target: &Target<'_>,
    now: i64,
) -> rusqlite::Result<()> {
    let note = evidence
        .map(str::trim)
        .filter(|evidence| !evidence.is_empty())
        .map_or("The reviewer found it still open.", |evidence| {
            head(evidence, 400)
        });
    conn.execute(
        "UPDATE items SET state = 'open', close_reason = NULL, close_note = NULL,
           closed_by = NULL, claimed_at = NULL, reopened = reopened + 1, reopen_note = ?2,
           quote_missing = 0
         WHERE id = ?1 AND state = 'claimed'",
        params![id, note],
    )?;
    conn.execute(
        "DELETE FROM deliveries WHERE item_id = ?1
           AND channel IN ('prompt', 'post_tool', 'gate', 'reminder')",
        [id],
    )?;
    crate::events::record(
        conn,
        now,
        "reopened",
        crate::events::About {
            follower: target.follower_id,
            item: Some(id),
            review: Some(target.review_id),
        },
        json!({"note": note}),
    )
}

/// Reviews in a row that may not tell about an item whose quote is gone.
const QUOTE_MISSING_REVIEWS: i64 = 2;
/// Files larger than this are not searched for a quote.
const MAX_SEARCHED_BYTES: u64 = 4 * 1024 * 1024;

fn normal_space(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Where an item's file is, if its path stays inside the workspace.
fn file_in(root: &Path, location_json: &str) -> Option<std::path::PathBuf> {
    let location: serde_json::Value = serde_json::from_str(location_json).ok()?;
    let file = Path::new(location["file"].as_str()?);
    let inside = file
        .components()
        .all(|part| matches!(part, Component::Normal(_) | Component::CurDir));
    inside.then(|| root.join(file))
}

/// Whether the file has the quote, with whitespace collapsed. `None` when
/// the file cannot be searched.
fn has_quote(path: &Path, quote: &str) -> Option<bool> {
    let file = File::open(path).ok()?;
    if file.metadata().ok()?.len() > MAX_SEARCHED_BYTES {
        return None;
    }
    let mut text = String::new();
    file.take(MAX_SEARCHED_BYTES)
        .read_to_string(&mut text)
        .ok()?;
    Some(normal_space(&text).contains(&normal_space(quote)))
}

/// Applies a review's results to its follower's open items and checks that
/// each still points at something. A result for another item is ignored.
pub fn settle(
    conn: &Connection,
    target: &Target<'_>,
    root: &Path,
    results: &[Checked],
    now: i64,
) -> rusqlite::Result<Settled> {
    let mut settled = Settled::default();
    let open: Vec<(String, String, String, bool)> = conn
        .prepare(&format!(
            "SELECT id, location_json, quote, state = 'claimed' FROM items
                 WHERE follower_id = ?1 AND state IN ('open', 'claimed') AND NOT {}
                 ORDER BY created_at, rank",
            // An item of another branch is not checked against this one.
            other_branch("items.id", "?2")
        ))?
        .query_map(params![target.follower_id, target.branch], |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
        })?
        .collect::<rusqlite::Result<_>>()?;
    let mut answers: HashMap<&str, &Checked> = HashMap::new();
    for result in results {
        if open.iter().any(|(id, _, _, _)| *id == result.id) {
            answers.insert(&result.id, result);
        } else {
            settled.warnings.push(format!(
                "Ignored a result for {}, which is not an open item of this follower.",
                head(&result.id, 40)
            ));
        }
    }
    let close = |id: &str, reason: &str, note: Option<&str>, evidence: Option<&str>| {
        // A confirmed claim keeps the agent's note.
        let closed = conn.execute(
            "UPDATE items SET state = 'closed', close_reason = ?2, closed_by = 'reviewer',
               close_note = coalesce(?3, close_note), close_evidence = ?4, closed_at = ?5
             WHERE id = ?1 AND state IN ('open', 'claimed')",
            params![id, reason, note, evidence, now],
        )?;
        if closed == 1 {
            crate::events::record(
                conn,
                now,
                "closed",
                crate::events::About {
                    item: Some(id),
                    review: Some(target.review_id),
                    ..Default::default()
                },
                serde_json::json!({"reason": reason, "by": "reviewer", "note": note}),
            )?;
        }
        Ok::<_, rusqlite::Error>(closed)
    };
    for (id, location, quote, claimed) in &open {
        let answer = answers.get(id.as_str());
        if *claimed && answer.is_some_and(|answer| answer.status == Status::StillOpen) {
            reopen(
                conn,
                id,
                answer.and_then(|answer| answer.evidence.as_deref()),
                target,
                now,
            )?;
            settled.reopened.push(id.clone());
            continue;
        }
        let evidence = answer
            .filter(|answer| answer.status == Status::Fixed)
            .and_then(|answer| answer.evidence.as_deref())
            .map(str::trim)
            .filter(|evidence| !evidence.is_empty());
        if let Some(evidence) = evidence {
            close(id, "fixed", None, Some(head(evidence, 400)))?;
            settled.fixed.push(id.clone());
            // A confirmed fix ends a run of wrong closes.
            end_wrong_run(conn, target.follower_id, now)?;
            continue;
        }
        // A claimed fix waits for the reviewer's answer. A gone quote is what
        // a fix looks like, so it is not stale.
        if *claimed {
            continue;
        }
        let Some(path) = file_in(root, location) else {
            continue;
        };
        if !path.exists() {
            close(id, "stale", Some("The file is gone."), None)?;
            settled.stale.push(id.clone());
            continue;
        }
        let still_open = answer.is_some_and(|answer| answer.status == Status::StillOpen);
        if still_open || has_quote(&path, quote) != Some(false) {
            conn.execute("UPDATE items SET quote_missing = 0 WHERE id = ?1", [id])?;
            continue;
        }
        let missing: i64 = conn.query_row(
            "UPDATE items SET quote_missing = quote_missing + 1 WHERE id = ?1
             RETURNING quote_missing",
            [id],
            |row| row.get(0),
        )?;
        if missing >= QUOTE_MISSING_REVIEWS {
            close(
                id,
                "stale",
                Some("The quote is gone from the file, and two reviews in a row could not tell."),
                None,
            )?;
            settled.stale.push(id.clone());
        }
    }
    Ok(settled)
}

/// The note of an item closed because its follower had too many open.
pub const AGED_OUT: &str = "Aged out: its follower has too many open items.";

/// Closes a follower's oldest open items beyond `max` as stale, and returns
/// them. Claimed items wait for their reviewer and do not count.
pub fn age_out(
    conn: &Connection,
    follower_id: &str,
    max: i64,
    now: i64,
) -> rusqlite::Result<Vec<String>> {
    let old: Vec<String> = conn
        .prepare(
            "SELECT id FROM items WHERE follower_id = ?1 AND state = 'open'
             ORDER BY created_at DESC, rank DESC, id DESC LIMIT -1 OFFSET ?2",
        )?
        .query_map(params![follower_id, max.max(0)], |row| row.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    for id in &old {
        conn.execute(
            "UPDATE items SET state = 'closed', close_reason = 'stale', closed_by = 'reviewer',
               close_note = ?2, closed_at = ?3
             WHERE id = ?1",
            params![id, AGED_OUT, now],
        )?;
        crate::events::record(
            conn,
            now,
            "closed",
            crate::events::About {
                follower: Some(follower_id),
                item: Some(id),
                review: None,
            },
            json!({"reason": "stale", "by": "reviewer", "note": AGED_OUT}),
        )?;
    }
    Ok(old)
}

/// Closed items stay in the reviewer's input for this long.
const CLOSED_SHOWN_MS: i64 = 7 * 24 * 60 * 60 * 1000;

/// What a review is told about the workspace's items: the open ones, of all
/// followers, and the ones closed in the last 7 days, newest first.
pub fn for_review(
    conn: &Connection,
    workspace_id: &str,
    follower_id: &str,
    branch: Option<&str>,
    now: i64,
) -> rusqlite::Result<(Vec<body::Open>, Vec<body::Closed>)> {
    let open = conn
        .prepare(&format!(
            "SELECT id, fingerprint, location_json, title, detail, quote, follower_id IS ?2,
                    state = 'claimed'
             FROM items WHERE workspace_id = ?1 AND state IN ('open', 'claimed') AND NOT {}
             ORDER BY created_at, rank",
            other_branch("items.id", "?3")
        ))?
        .query_map(params![workspace_id, follower_id, branch], |row| {
            let location: String = row.get(2)?;
            Ok(body::Open {
                id: row.get(0)?,
                fingerprint: row.get(1)?,
                place: place(&location),
                title: row.get(3)?,
                detail: row.get(4)?,
                quote: row.get(5)?,
                own: row.get(6)?,
                claimed: row.get(7)?,
            })
        })?
        .collect::<rusqlite::Result<_>>()?;
    let closed = conn
        .prepare(
            "SELECT id, fingerprint, location_json, title, close_reason, closed_by, close_note
             FROM items WHERE workspace_id = ?1 AND state = 'closed' AND closed_at > ?2
             ORDER BY closed_at DESC, id",
        )?
        .query_map(params![workspace_id, now - CLOSED_SHOWN_MS], |row| {
            let location: String = row.get(2)?;
            Ok(body::Closed {
                id: row.get(0)?,
                fingerprint: row.get(1)?,
                place: place(&location),
                title: row.get(3)?,
                reason: row.get::<_, Option<String>>(4)?.unwrap_or_default(),
                closed_by: row.get::<_, Option<String>>(5)?.unwrap_or_default(),
                note: row.get(6)?,
            })
        })?
        .collect::<rusqlite::Result<_>>()?;
    Ok((open, closed))
}

/// The active suppressions of a workspace and focus, oldest first, for the
/// review body.
pub fn suppressed_for_review(
    conn: &Connection,
    workspace_id: &str,
    focus: &str,
) -> rusqlite::Result<Vec<body::Suppressed>> {
    conn.prepare(
        "SELECT s.fingerprint, i.location_json, i.title, s.note
         FROM suppressions s JOIN items i ON i.id = s.source_item
         WHERE s.workspace_id = ?1 AND s.focus = ?2 AND s.removed_at IS NULL
         ORDER BY s.created_at, s.id",
    )?
    .query_map(params![workspace_id, focus], |row| {
        let location: String = row.get(1)?;
        Ok(body::Suppressed {
            fingerprint: row.get(0)?,
            place: place(&location),
            title: row.get(2)?,
            note: row.get(3)?,
        })
    })?
    .collect()
}

/// A suppression, as `seguimi suppressions` lists it.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
pub struct Suppression {
    pub id: String,
    /// The workspace's root, or its key when it has none.
    pub workspace: String,
    pub focus: String,
    pub fingerprint: String,
    pub source_item: String,
    pub title: String,
    pub location: String,
    pub note: String,
    pub created_at: i64,
}

impl Suppression {
    pub fn line(&self) -> String {
        format!(
            "{} {} {} {} (from {}): {}",
            self.id,
            self.focus,
            self.location,
            self.title,
            self.source_item,
            self.note.replace('\n', " ")
        )
    }
}

/// The active suppressions, newest first.
pub fn suppressions(conn: &Connection) -> rusqlite::Result<Vec<Suppression>> {
    conn.prepare(
        "SELECT s.id, coalesce(w.root, w.key), s.focus, s.fingerprint, s.source_item, i.title,
                i.location_json, s.note, s.created_at
         FROM suppressions s JOIN items i ON i.id = s.source_item
           JOIN workspaces w ON w.id = s.workspace_id
         WHERE s.removed_at IS NULL
         ORDER BY s.created_at DESC, s.id",
    )?
    .query_map([], |row| {
        let location: String = row.get(6)?;
        Ok(Suppression {
            id: row.get(0)?,
            workspace: row.get(1)?,
            focus: row.get(2)?,
            fingerprint: row.get(3)?,
            source_item: row.get(4)?,
            title: row.get(5)?,
            location: place(&location),
            note: row.get(7)?,
            created_at: row.get(8)?,
        })
    })?
    .collect()
}

/// Removes a suppression: its point may be raised again. The item it came
/// from stays closed.
pub fn unsuppress(conn: &Connection, id: &str, now: i64) -> rusqlite::Result<Result<(), String>> {
    let removed = conn.execute(
        "UPDATE suppressions SET removed_at = ?2 WHERE id = ?1 AND removed_at IS NULL",
        params![id, now],
    )?;
    if removed == 1 {
        crate::events::record(
            conn,
            now,
            "unsuppressed",
            crate::events::About::default(),
            serde_json::json!({"suppression": id}),
        )?;
        return Ok(Ok(()));
    }
    let exists: bool = conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM suppressions WHERE id = ?1)",
        [id],
        |row| row.get(0),
    )?;
    Ok(Err(if exists {
        format!("{id} was already removed.")
    } else {
        format!("no suppression {id}.")
    }))
}

/// `file:line`, `file (heading)` or `turn N` from a stored location.
pub fn place(location_json: &str) -> String {
    let location: serde_json::Value = serde_json::from_str(location_json).unwrap_or_default();
    if let (None, Some(turn)) = (location["file"].as_str(), location["turn"].as_i64()) {
        return format!("turn {turn}");
    }
    let file = location["file"].as_str().unwrap_or("?");
    match (location["line"].as_i64(), location["heading"].as_str()) {
        (Some(line), _) => format!("{file}:{line}"),
        (None, Some(heading)) => format!("{file} ({heading})"),
        _ => file.to_owned(),
    }
}

/// Lines around the stored one searched first for an item's quote.
const NEAR_LINES: usize = 50;

/// A `file:line` location with the line where the quote is now: near the
/// stored line, else anywhere in the file, else the stored line. Line
/// numbers are hints; the quote is the evidence.
pub fn current(root: &Path, location_json: &str, quote: &str) -> String {
    let Ok(mut location) = serde_json::from_str::<serde_json::Value>(location_json) else {
        return location_json.to_owned();
    };
    let Some(stored) = location["line"].as_i64().filter(|line| *line > 0) else {
        return location_json.to_owned();
    };
    let Some(first) = quote
        .lines()
        .map(normal_space)
        .find(|line| !line.is_empty())
    else {
        return location_json.to_owned();
    };
    let Some(path) = file_in(root, location_json) else {
        return location_json.to_owned();
    };
    let text = File::open(&path).ok().and_then(|file| {
        if file.metadata().ok()?.len() > MAX_SEARCHED_BYTES {
            return None;
        }
        let mut text = String::new();
        file.take(MAX_SEARCHED_BYTES)
            .read_to_string(&mut text)
            .ok()?;
        Some(text)
    });
    let Some(text) = text else {
        return location_json.to_owned();
    };
    let stored = stored as usize;
    let found: Vec<usize> = text
        .lines()
        .enumerate()
        .filter(|(_, line)| normal_space(line).contains(&first))
        .map(|(index, _)| index + 1)
        .collect();
    let distance = |line: &usize| line.abs_diff(stored);
    let near = found
        .iter()
        .copied()
        .filter(|line| distance(line) <= NEAR_LINES)
        .min_by_key(distance);
    if let Some(line) = near.or_else(|| found.iter().copied().min_by_key(distance)) {
        location["line"] = json!(line);
    }
    location.to_string()
}

/// An item as lists show it.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
pub struct Summary {
    pub id: String,
    pub state: String,
    pub close_reason: Option<String>,
    pub kind: String,
    pub focus: String,
    /// `file:line` or `file (heading)`.
    pub location: String,
    pub title: String,
}

impl Summary {
    /// One compact line.
    pub fn line(&self) -> String {
        let state = match (self.state.as_str(), &self.close_reason) {
            ("claimed", _) => "claimed fixed".to_owned(),
            (_, Some(reason)) => format!("closed ({reason})"),
            (state, None) => state.to_owned(),
        };
        format!(
            "{} {state} {} {} {}",
            self.id, self.kind, self.location, self.title
        )
    }
}

/// Which items a list shows.
pub struct Filter<'a> {
    /// `None` is every workspace.
    pub workspaces: Option<&'a [String]>,
    /// `open`, `claimed`, `closed` or `all`.
    pub state: &'a str,
    /// `finding` or `note`; `None` is both.
    pub kind: Option<&'a str>,
}

/// Items: open first, regressions first, then newest first.
pub fn list(conn: &Connection, filter: &Filter<'_>) -> rusqlite::Result<Vec<Summary>> {
    let rows: Vec<(String, Summary)> = conn
        .prepare(
            "SELECT workspace_id, id, state, close_reason, kind, focus, location_json, title
             FROM items WHERE (?1 = 'all' OR state = ?1) AND (?2 IS NULL OR kind = ?2)
             ORDER BY CASE state WHEN 'open' THEN 0 WHEN 'claimed' THEN 1 ELSE 2 END,
                      regression_of IS NULL, created_at DESC, rank, id LIMIT 200",
        )?
        .query_map(params![filter.state, filter.kind], |row| {
            let location: String = row.get(6)?;
            Ok((
                row.get(0)?,
                Summary {
                    id: row.get(1)?,
                    state: row.get(2)?,
                    close_reason: row.get(3)?,
                    kind: row.get(4)?,
                    focus: row.get(5)?,
                    location: place(&location),
                    title: row.get(7)?,
                },
            ))
        })?
        .collect::<rusqlite::Result<_>>()?;
    Ok(rows
        .into_iter()
        .filter(|(workspace, _)| filter.workspaces.is_none_or(|ids| ids.contains(workspace)))
        .map(|(_, summary)| summary)
        .collect())
}

/// Everything about one item.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
pub struct Detail {
    #[serde(flatten)]
    pub summary: Summary,
    pub detail: String,
    pub quote: String,
    pub fingerprint: String,
    pub closed_by: Option<String>,
    pub close_note: Option<String>,
    pub close_evidence: Option<String>,
    pub regression_of: Option<String>,
    pub created_at: i64,
    pub closed_at: Option<i64>,
    /// When the agent claimed it fixed, while its reviewer has not confirmed.
    pub claimed_at: Option<i64>,
    /// Times a reviewer found a claimed fix still open, and what it said.
    pub reopened: i64,
    pub reopen_note: Option<String>,
    /// The sessions that were shown the item, as `provider:session channel`.
    pub deliveries: Vec<String>,
    /// Its branch, path, `branch_only` and tags, as `key=value`.
    pub scopes: Vec<String>,
}

impl Detail {
    /// The item as text for an agent.
    pub fn text(&self) -> String {
        self.text_within(usize::MAX)
    }

    /// The item as text, with the detail cut at `max` bytes.
    pub fn text_within(&self, max: usize) -> String {
        let kept = head(&self.detail, max);
        let detail = if kept.len() < self.detail.len() {
            format!(
                "{kept}\n[cut here: {} more bytes; seguimi item {} --json has all of it]",
                self.detail.len() - kept.len(),
                self.summary.id
            )
        } else {
            self.detail.clone()
        };
        let mut text = format!(
            "{}\n\n{detail}\n\nQuote from {}:\n{}\n",
            self.summary.line(),
            self.summary.location,
            self.quote
        );
        if let Some(old) = &self.regression_of {
            text.push_str(&format!(
                "\nA regression of {old}, which was closed as fixed.\n"
            ));
        }
        if !self.scopes.is_empty() {
            text.push_str(&format!("\nScope: {}.\n", self.scopes.join(", ")));
        }
        if let Some(note) = &self.reopen_note {
            text.push_str(&format!(
                "\nReopened: a reviewer found the claimed fix still open. {note}\n"
            ));
        }
        if self.summary.state == "claimed" {
            text.push_str(
                "\nClaimed fixed by the agent. Its reviewer confirms it at its next review.",
            );
            if let Some(note) = &self.close_note {
                text.push_str(&format!(" Note: {note}"));
            }
            text.push('\n');
        } else if let Some(by) = &self.closed_by {
            text.push_str(&format!("\nClosed by the {by}."));
            if let Some(note) = &self.close_note {
                text.push_str(&format!(" Note: {note}"));
            }
            if let Some(evidence) = &self.close_evidence {
                text.push_str(&format!(" Evidence: {evidence}"));
            }
            text.push('\n');
        } else {
            text.push_str(&format!(
                "\nThis is a claim from another model. Verify it, then fix it or close it: \
                 seguimi close {} fixed|wrong|not_now|stale [--note TEXT]. wrong needs a note. \
                 A fixed close waits for the reviewer to confirm it.\n",
                self.summary.id
            ));
        }
        text
    }
}

pub fn get(conn: &Connection, id: &str) -> rusqlite::Result<Option<Detail>> {
    let detail = conn
        .query_row(
            "SELECT i.id, i.state, i.close_reason, i.kind, i.focus, i.location_json, i.title,
                    i.detail, i.quote, i.fingerprint, i.closed_by, i.close_note, i.created_at,
                    i.closed_at, i.close_evidence, i.regression_of, w.root, i.claimed_at,
                    i.reopened, i.reopen_note
             FROM items i LEFT JOIN workspaces w ON w.id = i.workspace_id WHERE i.id = ?1",
            [id],
            |row| {
                let location: String = row.get(5)?;
                let root: Option<String> = row.get(16)?;
                let quote: String = row.get(8)?;
                // An open item shows where its quote is now.
                let location = match root {
                    Some(root) if row.get::<_, String>(1)? == "open" => {
                        current(Path::new(&root), &location, &quote)
                    }
                    _ => location,
                };
                Ok(Detail {
                    summary: Summary {
                        id: row.get(0)?,
                        state: row.get(1)?,
                        close_reason: row.get(2)?,
                        kind: row.get(3)?,
                        focus: row.get(4)?,
                        location: place(&location),
                        title: row.get(6)?,
                    },
                    detail: row.get(7)?,
                    quote,
                    fingerprint: row.get(9)?,
                    closed_by: row.get(10)?,
                    close_note: row.get(11)?,
                    created_at: row.get(12)?,
                    closed_at: row.get(13)?,
                    close_evidence: row.get(14)?,
                    regression_of: row.get(15)?,
                    claimed_at: row.get(17)?,
                    reopened: row.get(18)?,
                    reopen_note: row.get(19)?,
                    deliveries: Vec::new(),
                    scopes: Vec::new(),
                })
            },
        )
        .optional()?;
    let Some(mut detail) = detail else {
        return Ok(None);
    };
    detail.deliveries = conn
        .prepare(
            "SELECT provider || ':' || session_id || ' ' || channel FROM deliveries
             WHERE item_id = ?1 ORDER BY delivered_at",
        )?
        .query_map([id], |row| row.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    detail.scopes = conn
        .prepare(
            "SELECT key || '=' || value FROM item_scopes
             WHERE item_id = ?1 AND key IN ('branch', 'branch_only', 'path', 'tag')
             ORDER BY CASE key WHEN 'branch' THEN 0 WHEN 'branch_only' THEN 1
                               WHEN 'path' THEN 2 ELSE 3 END, value",
        )?
        .query_map([id], |row| row.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    Ok(Some(detail))
}

/// Marks an item as only for its branch, or for every branch again.
/// `Err` says why it cannot.
pub fn set_branch_only(
    conn: &Connection,
    id: &str,
    on: bool,
) -> rusqlite::Result<Result<(), String>> {
    if !exists(conn, id)? {
        return Ok(Err(format!("no item {id}.")));
    }
    if !on {
        conn.execute(
            "DELETE FROM item_scopes WHERE item_id = ?1 AND key = 'branch_only'",
            [id],
        )?;
        return Ok(Ok(()));
    }
    let branch: Option<String> = conn
        .query_row(
            "SELECT value FROM item_scopes WHERE item_id = ?1 AND key = 'branch' LIMIT 1",
            [id],
            |row| row.get(0),
        )
        .optional()?;
    let Some(branch) = branch else {
        return Ok(Err(format!(
            "{id} has no branch: it was raised outside a Git branch."
        )));
    };
    conn.execute(
        "INSERT OR IGNORE INTO item_scopes (item_id, key, value) VALUES (?1, 'branch_only', ?2)",
        params![id, branch],
    )?;
    Ok(Ok(()))
}

/// Adds a free tag to an item, or removes it.
pub fn tag(
    conn: &Connection,
    id: &str,
    tag: &str,
    remove: bool,
) -> rusqlite::Result<Result<(), String>> {
    let tag = tag.trim();
    let valid = !tag.is_empty()
        && tag.chars().count() <= MAX_TAG_CHARS
        && tag
            .chars()
            .all(|c| c.is_alphanumeric() || "._:/-".contains(c));
    if !valid {
        return Ok(Err(format!(
            "a tag is one word of at most {MAX_TAG_CHARS} letters, digits or ._:/-"
        )));
    }
    if !exists(conn, id)? {
        return Ok(Err(format!("no item {id}.")));
    }
    if remove {
        conn.execute(
            "DELETE FROM item_scopes WHERE item_id = ?1 AND key = 'tag' AND value = ?2",
            params![id, tag],
        )?;
    } else {
        conn.execute(
            "INSERT OR IGNORE INTO item_scopes (item_id, key, value) VALUES (?1, 'tag', ?2)",
            params![id, tag],
        )?;
    }
    Ok(Ok(()))
}

fn exists(conn: &Connection, id: &str) -> rusqlite::Result<bool> {
    conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM items WHERE id = ?1)",
        [id],
        |row| row.get(0),
    )
}

/// Who closes an item.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Closer {
    Agent,
    Human,
}

/// The reasons an agent or a human may close with.
pub const CLOSE_REASONS: [&str; 4] = ["fixed", "wrong", "not_now", "stale"];
const MAX_NOTE_CHARS: usize = 300;

/// Closes an open item. The error is one line that names the rule.
pub fn close(
    conn: &Connection,
    id: &str,
    reason: &str,
    note: Option<&str>,
    closer: Closer,
    now: i64,
) -> Result<(), String> {
    // One unit, in a transaction of the caller's or its own.
    conn.execute_batch("SAVEPOINT close_item")
        .map_err(|error| error.to_string())?;
    let result = close_in(conn, id, reason, note, closer, now);
    let end = if result.is_ok() {
        "RELEASE close_item"
    } else {
        "ROLLBACK TO close_item; RELEASE close_item"
    };
    conn.execute_batch(end).map_err(|error| error.to_string())?;
    result
}

/// A `wrong` close makes a suppression and adds to the follower's run of
/// wrong closes. A `fixed` close ends the run.
fn after_close(
    conn: &Connection,
    id: &str,
    reason: &str,
    note: Option<&str>,
    now: i64,
) -> rusqlite::Result<()> {
    let (workspace_id, focus, fingerprint, snippet, follower): (
        String,
        String,
        String,
        String,
        Option<String>,
    ) = conn.query_row(
        "SELECT workspace_id, focus, fingerprint, snippet_hash, follower_id FROM items
         WHERE id = ?1",
        [id],
        |row| {
            Ok((
                row.get(0)?,
                row.get(1)?,
                row.get(2)?,
                row.get(3)?,
                row.get(4)?,
            ))
        },
    )?;
    match reason {
        "wrong" => {
            let suppression = short_id_in(conn, "x", "suppressions")?;
            conn.execute(
                "INSERT INTO suppressions
                   (id, workspace_id, focus, fingerprint, snippet_hash, source_item, note,
                    created_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
                params![
                    suppression,
                    workspace_id,
                    focus,
                    fingerprint,
                    snippet,
                    id,
                    note.unwrap_or_default(),
                    now
                ],
            )?;
            conn.execute(
                "UPDATE followers SET wrong_streak = wrong_streak + 1 WHERE id = ?1",
                [follower],
            )?;
            crate::events::record(
                conn,
                now,
                "suppressed",
                crate::events::About::item(id),
                serde_json::json!({"suppression": suppression}),
            )?;
        }
        "fixed" => end_wrong_run(conn, follower.as_deref(), now)?,
        _ => {}
    }
    Ok(())
}

/// Ends a follower's run of wrong closes. A request that the slow-down held
/// back is due again; the worker checks its other gates when it claims it.
fn end_wrong_run(conn: &Connection, follower: Option<&str>, now: i64) -> rusqlite::Result<()> {
    let Some(follower) = follower else {
        return Ok(());
    };
    let ended = conn.execute(
        "UPDATE followers SET wrong_streak = 0 WHERE id = ?1 AND wrong_streak > 0",
        [follower],
    )?;
    if ended == 1 {
        conn.execute(
            "UPDATE requests SET not_before = ?2
             WHERE follower_id = ?1 AND state = 'queued' AND not_before > ?2
               AND not_before < ?3",
            params![follower, now, crate::queue::UNTIL_RESUMED],
        )?;
    }
    Ok(())
}

fn close_in(
    conn: &Connection,
    id: &str,
    reason: &str,
    note: Option<&str>,
    closer: Closer,
    now: i64,
) -> Result<(), String> {
    let note = note.map(str::trim).filter(|note| !note.is_empty());
    if !CLOSE_REASONS.contains(&reason) {
        return Err(format!(
            "unknown reason {reason:?}. Use one of: {}.",
            CLOSE_REASONS.join(", ")
        ));
    }
    if reason == "wrong" && note.is_none() {
        return Err("closing as wrong needs a note that says why the finding is incorrect.".into());
    }
    if note.is_some_and(|note| note.chars().count() > MAX_NOTE_CHARS) {
        return Err(format!(
            "the note can have at most {MAX_NOTE_CHARS} characters."
        ));
    }
    let state: Option<String> = conn
        .query_row("SELECT state FROM items WHERE id = ?1", [id], |row| {
            row.get(0)
        })
        .optional()
        .map_err(|error| error.to_string())?;
    if closer == Closer::Agent && reason == "fixed" && state.as_deref() == Some("claimed") {
        return Err(format!(
            "{id} is already claimed fixed. Its reviewer confirms it at its next review."
        ));
    }
    // An agent's fix waits for the item's reviewer, while it has one.
    let reviewed: bool = conn
        .query_row(
            "SELECT EXISTS (SELECT 1 FROM items i JOIN followers f ON f.id = i.follower_id
                            WHERE i.id = ?1 AND i.state = 'open'
                              AND f.state IN ('active', 'paused'))",
            [id],
            |row| row.get(0),
        )
        .map_err(|error| error.to_string())?;
    if closer == Closer::Agent && reason == "fixed" && reviewed {
        conn.execute(
            "UPDATE items SET state = 'claimed', close_reason = 'fixed', close_note = ?2,
               closed_by = 'agent', claimed_at = ?3
             WHERE id = ?1 AND state = 'open'",
            params![id, note, now],
        )
        .map_err(|error| error.to_string())?;
        // The agent acted on the finding: a run of wrong closes ends here,
        // or the slow-down would hold back the review that confirms it.
        let follower: Option<String> = conn
            .query_row("SELECT follower_id FROM items WHERE id = ?1", [id], |row| {
                row.get(0)
            })
            .map_err(|error| error.to_string())?;
        end_wrong_run(conn, follower.as_deref(), now).map_err(|error| error.to_string())?;
        return crate::events::record(
            conn,
            now,
            "claimed",
            crate::events::About::item(id),
            serde_json::json!({"note": note}),
        )
        .map_err(|error| error.to_string());
    }
    let closed = conn
        .execute(
            "UPDATE items SET state = 'closed', close_reason = ?2, close_note = ?3, closed_by = ?4,
               closed_at = ?5
             WHERE id = ?1 AND state IN ('open', 'claimed')",
            params![
                id,
                reason,
                note,
                match closer {
                    Closer::Agent => "agent",
                    Closer::Human => "human",
                },
                now
            ],
        )
        .map_err(|error| error.to_string())?;
    if closed == 1 {
        let by = match closer {
            Closer::Agent => "agent",
            Closer::Human => "human",
        };
        crate::events::record(
            conn,
            now,
            "closed",
            crate::events::About::item(id),
            serde_json::json!({"reason": reason, "by": by, "note": note}),
        )
        .map_err(|error| error.to_string())?;
        return after_close(conn, id, reason, note, now).map_err(|error| error.to_string());
    }
    match get(conn, id).map_err(|error| error.to_string())? {
        Some(item) if item.summary.state == "claimed" => Err(format!(
            "{id} is already claimed fixed. Its reviewer confirms it at its next review."
        )),
        Some(item) => Err(format!(
            "{id} is already closed ({}).",
            item.summary.close_reason.unwrap_or_default()
        )),
        None => Err(format!("no item {id}.")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::{Access, Db};

    fn db() -> (tempfile::TempDir, Db) {
        let dir = tempfile::tempdir().unwrap();
        let db = Db::open(&dir.path().join("seguimi.db"), Access::Full).unwrap();
        db.conn()
            .execute(
                "INSERT INTO workspaces (id, kind, key, created_at) VALUES ('w', 'git', '/r/.git', 1)",
                [],
            )
            .unwrap();
        (dir, db)
    }

    const TARGET: Target<'static> = Target {
        workspace_id: "w",
        follower_id: Some("f"),
        review_id: "r",
        focus: "general",
        session: None,
        branch: None,
        worktree: None,
        branch_files: None,
    };

    fn reply(items: &str) -> Reply {
        parse(&format!(
            r#"{{"items":{items},"results":[],"more":false,
                "coverage":{{"level":"full","reason":"read the files","commands":"ran"}}}}"#
        ))
        .unwrap()
    }

    fn item(name: &str, file: &str, line: &str, quote: &str) -> String {
        format!(
            r#"{{"kind":"finding","title":"Title of {name}","detail":"Detail.",
                "location":{{"file":{file},"line":{line},"heading":null,"turn":null}},
                "quote":"{quote}","fingerprint":"{name}"}}"#
        )
    }

    #[test]
    fn fingerprints_are_normalized() {
        assert_eq!(
            fingerprint("general", " Stale Price_Cache! "),
            "general:stale-price-cache"
        );
        assert_eq!(fingerprint("general", &"x".repeat(100)).len(), 60);
        assert_eq!(
            snippet_hash("let  A =\n1;", "a.rs"),
            snippet_hash("let a = 1;", "a.rs")
        );
        assert_ne!(
            snippet_hash("let a = 1;", "a.rs"),
            snippet_hash("let a = 1;", "b.rs")
        );
        assert_eq!(snippet_hash("q", "f").len(), 16);
    }

    #[test]
    fn a_reply_becomes_ranked_open_items() {
        let (_dir, db) = db();
        let reply = reply(&format!(
            "[{},{}]",
            item(
                "broken caller",
                r#""src/order.rs""#,
                "12",
                "parse_price(raw)"
            ),
            item("stale readme", r#""README.md""#, "3", "run install.sh")
        ));
        let applied = apply(db.conn(), &TARGET, &reply.items, 5).unwrap();
        assert_eq!(applied.new.len(), 2);
        assert!(applied.warnings.is_empty());
        assert!(
            applied
                .new
                .iter()
                .all(|id| id.len() == 6 && id.starts_with("s-"))
        );
        let rows: Vec<(i64, String, String, String)> = db
            .conn()
            .prepare("SELECT rank, fingerprint, location_json, state FROM items ORDER BY rank")
            .unwrap()
            .query_map([], |row| {
                Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
            })
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        assert_eq!(rows[0].0, 1);
        assert_eq!(rows[0].1, "general:broken-caller");
        assert_eq!(place(&rows[0].2), "src/order.rs:12");
        assert_eq!(rows[1].3, "open");
        let (open, closed) = for_review(db.conn(), "w", "f", None, 10).unwrap();
        assert_eq!(open.len(), 2);
        assert_eq!(open[1].place, "README.md:3");
        assert!(open[0].own && closed.is_empty());
        // Another follower of the workspace sees them as someone else's.
        let (open, _) = for_review(db.conn(), "w", "other", None, 10).unwrap();
        assert!(!open[0].own);
    }

    fn scopes_of(db: &Db, id: &str) -> Vec<String> {
        db.conn()
            .prepare("SELECT key || '=' || value FROM item_scopes WHERE item_id = ?1 ORDER BY key")
            .unwrap()
            .query_map([id], |row| row.get(0))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap()
    }

    #[test]
    fn new_items_carry_scopes_and_branch_only_items_stay_on_their_branch() {
        let (_dir, db) = db();
        let changed: std::collections::BTreeSet<String> = ["src/a.rs".to_owned()].into();
        let feature = Target {
            session: Some("claude:s1"),
            branch: Some("feature"),
            worktree: Some("/r"),
            branch_files: Some(&changed),
            ..TARGET
        };
        let raised = reply(&format!(
            "[{},{}]",
            item("on the branch", r#""src/a.rs""#, "3", "let a = 1;"),
            item("elsewhere", r#""src/b.rs""#, "4", "let b = 2;")
        ));
        let applied = apply(db.conn(), &feature, &raised.items, 1).unwrap();
        let (a, b) = (&applied.new[0], &applied.new[1]);
        assert_eq!(
            scopes_of(&db, a),
            [
                "branch=feature",
                "branch_only=feature",
                "focus=general",
                "path=src/a.rs",
                "session=claude:s1",
                "workspace=w",
                "worktree=/r"
            ]
        );
        assert!(
            !scopes_of(&db, b)
                .iter()
                .any(|scope| scope.starts_with("branch_only"))
        );

        // On main, a review sees only the item for every branch.
        let ids = |branch| {
            for_review(db.conn(), "w", "f", branch, 10)
                .unwrap()
                .0
                .into_iter()
                .map(|open| open.id)
                .collect::<Vec<_>>()
        };
        assert_eq!(ids(Some("main")), std::slice::from_ref(b));
        assert_eq!(ids(None), std::slice::from_ref(b));
        assert_eq!(ids(Some("feature")), [a.clone(), b.clone()]);

        // The same point raised on main is new there, not a duplicate of the
        // item that main does not see.
        let main = Target {
            branch: Some("main"),
            branch_files: None,
            ..feature
        };
        let again = reply(&format!(
            "[{}]",
            item("on the branch", r#""src/a.rs""#, "3", "let a = 1;")
        ));
        let applied = apply(db.conn(), &main, &again.items, 2).unwrap();
        assert_eq!(applied.new.len(), 1, "{:?}", applied.warnings);
        // On feature it is still a duplicate.
        assert!(
            apply(db.conn(), &feature, &again.items, 3)
                .unwrap()
                .new
                .is_empty()
        );

        // By hand: for every branch again, then only for its branch.
        set_branch_only(db.conn(), a, false).unwrap().unwrap();
        assert_eq!(ids(Some("main")).len(), 3);
        set_branch_only(db.conn(), a, true).unwrap().unwrap();
        assert_eq!(ids(Some("main")).len(), 2);
        assert!(set_branch_only(db.conn(), "s-none", true).unwrap().is_err());
    }

    #[test]
    fn tags_are_one_word() {
        let (_dir, db) = db();
        let raised = reply(&format!("[{}]", item("x", r#""a.rs""#, "1", "q")));
        let id = apply(db.conn(), &TARGET, &raised.items, 1).unwrap().new[0].clone();
        tag(db.conn(), &id, " perf ", false).unwrap().unwrap();
        tag(db.conn(), &id, "perf", false).unwrap().unwrap();
        assert!(scopes_of(&db, &id).contains(&"tag=perf".to_owned()));
        assert!(tag(db.conn(), &id, "two words", false).unwrap().is_err());
        assert!(
            tag(db.conn(), &id, &"x".repeat(41), false)
                .unwrap()
                .is_err()
        );
        tag(db.conn(), &id, "perf", true).unwrap().unwrap();
        assert!(!scopes_of(&db, &id).contains(&"tag=perf".to_owned()));
        // An item outside Git has no branch to be only for.
        assert!(set_branch_only(db.conn(), &id, true).unwrap().is_err());
    }

    #[test]
    fn a_wrong_close_suppresses_the_point_until_it_is_removed() {
        let (_dir, db) = db();
        let conn = db.conn();
        conn.execute(
            "INSERT INTO followers (id, provider, session_id, workspace_id, focus, reviewer,
               state, created_at, updated_at)
             VALUES ('f', 'claude', 's', 'w', 'general', 'opposite', 'active', 1, 1)",
            [],
        )
        .unwrap();
        let streak = || -> i64 {
            conn.query_row("SELECT wrong_streak FROM followers", [], |row| row.get(0))
                .unwrap()
        };
        let raise = |name: &str, quote: &str, at: i64| {
            let raised = reply(&format!("[{}]", item(name, r#""a.rs""#, "2", quote)));
            apply(conn, &TARGET, &raised.items, at).unwrap()
        };
        let first = raise("odd loop", "for i in 0..n", 1).new[0].clone();
        assert!(close(conn, &first, "wrong", None, Closer::Agent, 2).is_err());
        assert_eq!(streak(), 0);
        close(
            conn,
            &first,
            "wrong",
            Some("n is exclusive on purpose."),
            Closer::Agent,
            2,
        )
        .unwrap();
        assert_eq!(streak(), 1);
        let listed = suppressions(conn).unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].source_item, first);
        assert_eq!(listed[0].note, "n is exclusive on purpose.");
        assert!(listed[0].id.starts_with("x-"));
        assert_eq!(
            suppressed_for_review(conn, "w", "general").unwrap()[0].fingerprint,
            "general:odd-loop"
        );
        assert!(
            suppressed_for_review(conn, "w", "writing")
                .unwrap()
                .is_empty()
        );

        // By name, and by quote under another name.
        let again = raise("odd loop", "something else", 3);
        assert_eq!((again.new.len(), again.suppressed), (0, 1));
        let renamed = raise("loop bound", "for i in 0..n", 4);
        assert_eq!((renamed.new.len(), renamed.suppressed), (0, 1));

        // Removed, the point is new again; the old item stays closed.
        let id = listed[0].id.clone();
        unsuppress(conn, &id, 5).unwrap().unwrap();
        assert_eq!(
            unsuppress(conn, &id, 6).unwrap(),
            Err(format!("{id} was already removed."))
        );
        assert!(unsuppress(conn, "x-none", 6).unwrap().is_err());
        assert!(suppressions(conn).unwrap().is_empty());
        let raised = raise("odd loop", "for i in 0..n", 7);
        assert_eq!((raised.new.len(), raised.suppressed), (1, 0));
        assert_eq!(get(conn, &first).unwrap().unwrap().summary.state, "closed");

        // A fixed close ends the run; not_now and stale leave it.
        let second = raised.new[0].clone();
        close(conn, &second, "not_now", None, Closer::Agent, 8).unwrap();
        assert_eq!(streak(), 1);
        let third = raise("third", "let x = 3;", 9).new[0].clone();
        close(conn, &third, "fixed", None, Closer::Agent, 10).unwrap();
        assert_eq!(streak(), 0);
    }

    #[test]
    fn an_agents_fix_is_a_claim_until_its_reviewer_answers() {
        let (dir, db) = db();
        let conn = db.conn();
        conn.execute(
            "INSERT INTO followers (id, provider, session_id, workspace_id, focus, reviewer,
               state, created_at, updated_at)
             VALUES ('f', 'claude', 's', 'w', 'general', 'opposite', 'active', 1, 1)",
            [],
        )
        .unwrap();
        std::fs::write(dir.path().join("a.rs"), "fn a() {\n    call();\n}\n").unwrap();
        let raise = |name: &str, at: i64| {
            let raised = reply(&format!("[{}]", item(name, r#""a.rs""#, "2", "call();")));
            apply(conn, &TARGET, &raised.items, at).unwrap()
        };
        let state = |id: &str| get(conn, id).unwrap().unwrap().summary.state;
        let answer = |id: &str, status: &str, evidence: &str| {
            parse(&format!(
                r#"{{"items":[],"results":[{{"id":"{id}","status":"{status}","evidence":{evidence}}}],
                    "more":false,"coverage":{{"level":"full","reason":"read","commands":"ran"}}}}"#
            ))
            .unwrap()
            .results
        };

        let id = raise("bad call", 1).new[0].clone();
        close(conn, &id, "fixed", Some("Changed it."), Closer::Agent, 2).unwrap();
        assert_eq!(state(&id), "claimed");
        assert_eq!(
            close(conn, &id, "fixed", None, Closer::Agent, 3).unwrap_err(),
            format!("{id} is already claimed fixed. Its reviewer confirms it at its next review.")
        );
        // Raised again while claimed, it is the same point.
        assert!(raise("bad call", 4).new.is_empty());
        // The fix took the quote away, and the reviewer cannot tell: the
        // claim waits, and does not go stale.
        std::fs::write(dir.path().join("a.rs"), "fn a() {}\n").unwrap();
        for at in [4, 5] {
            let settled = settle(
                conn,
                &TARGET,
                dir.path(),
                &answer(&id, "cant_tell", "null"),
                at,
            )
            .unwrap();
            assert!(settled.stale.is_empty());
        }
        assert_eq!(state(&id), "claimed");

        // Still open: open again, with the reviewer's note.
        let settled = settle(
            conn,
            &TARGET,
            dir.path(),
            &answer(&id, "still_open", r#""a.rs:2 still calls it""#),
            5,
        )
        .unwrap();
        assert_eq!(settled.reopened, std::slice::from_ref(&id));
        let item = get(conn, &id).unwrap().unwrap();
        assert_eq!(
            (item.summary.state.as_str(), item.reopened, item.closed_by),
            ("open", 1, None)
        );
        assert_eq!(item.reopen_note.as_deref(), Some("a.rs:2 still calls it"));

        // Claimed again, then confirmed with evidence.
        close(conn, &id, "fixed", None, Closer::Agent, 6).unwrap();
        let settled = settle(
            conn,
            &TARGET,
            dir.path(),
            &answer(&id, "fixed", r#""a.rs:2 is gone""#),
            7,
        )
        .unwrap();
        assert_eq!(settled.fixed, std::slice::from_ref(&id));
        let item = get(conn, &id).unwrap().unwrap();
        assert_eq!(
            (item.summary.state.as_str(), item.closed_by.as_deref()),
            ("closed", Some("reviewer"))
        );

        // Without a follower to confirm it, an agent's fix is final.
        let other = raise("other call", 8).new[0].clone();
        conn.execute("UPDATE followers SET state = 'stopped'", [])
            .unwrap();
        close(conn, &other, "fixed", None, Closer::Agent, 9).unwrap();
        assert_eq!(state(&other), "closed");
    }

    #[test]
    fn a_followers_oldest_open_items_age_out_past_the_cap() {
        let (_dir, db) = db();
        let conn = db.conn();
        let names: Vec<String> = (0..7).map(|n| format!("point {n}")).collect();
        let mut ids = Vec::new();
        for (n, name) in names.iter().enumerate() {
            let raised = reply(&format!(
                "[{}]",
                item(name, r#""a.rs""#, "2", &format!("call_{n}();"))
            ));
            ids.extend(apply(conn, &TARGET, &raised.items, n as i64).unwrap().new);
        }
        // A claim does not count, and is not aged out.
        conn.execute(
            "UPDATE items SET state = 'claimed' WHERE id = ?1",
            [&ids[0]],
        )
        .unwrap();
        let aged = age_out(conn, "f", 4, 100).unwrap();
        assert_eq!(aged, [ids[2].clone(), ids[1].clone()]);
        let state = |id: &str| {
            let item = get(conn, id).unwrap().unwrap();
            format!(
                "{} {}",
                item.summary.state,
                item.close_note.unwrap_or_default()
            )
        };
        assert_eq!(state(&ids[1]), format!("closed {AGED_OUT}"));
        assert_eq!(state(&ids[0]), "claimed ");
        assert_eq!(state(&ids[6]), "open ");
        assert!(age_out(conn, "f", 4, 101).unwrap().is_empty());
    }

    #[test]
    fn the_item_text_cuts_a_long_detail() {
        let (_dir, db) = db();
        let conn = db.conn();
        let raised = reply(&format!("[{}]", item("long", r#""a.rs""#, "2", "call();")));
        let id = apply(conn, &TARGET, &raised.items, 1).unwrap().new[0].clone();
        // A reply holds at most 1200 bytes of detail; the cut is by bytes.
        conn.execute(
            "UPDATE items SET detail = ?2 WHERE id = ?1",
            params![id, "d".repeat(3000)],
        )
        .unwrap();
        let item = get(conn, &id).unwrap().unwrap();
        let text = item.text_within(2048);
        assert!(text.contains(&format!(
            "{}\n[cut here: 952 more bytes; seguimi item {id} --json has all of it]\n",
            "d".repeat(2048)
        )));
        assert!(!item.text().contains("[cut here"));
    }

    #[test]
    fn items_without_evidence_and_known_items_are_dropped() {
        let (_dir, db) = db();
        let first = reply(&format!(
            "[{}]",
            item(
                "broken caller",
                r#""src/order.rs""#,
                "12",
                "parse_price(raw)"
            )
        ));
        apply(db.conn(), &TARGET, &first.items, 1).unwrap();
        let second = reply(&format!(
            "[{},{},{},{},{}]",
            // The same name, then the same quote under another name.
            item("Broken Caller", r#""src/other.rs""#, "1", "something else"),
            item(
                "renamed point",
                r#""src/order.rs""#,
                "14",
                "parse_price(raw)"
            ),
            item("no file", "null", "3", "quote"),
            item("no quote", r#""a.rs""#, "3", " "),
            item("fifth", r#""a.rs""#, "9", "kept out by the limit")
        ));
        let applied = apply(db.conn(), &TARGET, &second.items, 2).unwrap();
        assert!(applied.new.is_empty());
        assert_eq!(applied.warnings.len(), 2, "{:?}", applied.warnings);
        assert!(applied.warnings[0].contains("Only the first 3"));
        assert!(applied.warnings[1].contains("without a file"));
        let count: i64 = db
            .conn()
            .query_row("SELECT count(*) FROM items", [], |row| row.get(0))
            .unwrap();
        assert_eq!(count, 1);
    }

    #[test]
    fn a_reply_that_is_not_the_schema_is_an_error() {
        assert!(parse("Here is my review: none.").is_err());
        assert!(parse(r#"{"items":[]}"#).is_err());
        assert!(parse(&format!(" {} ", r#"{"items":[],"results":[],"more":false,"coverage":{"level":"full","reason":"","commands":"ran"}}"#)).is_ok());
    }

    #[test]
    fn close_needs_a_known_reason_and_a_note_for_wrong() {
        let (_dir, db) = db();
        let conn = db.conn();
        let reply = reply(&format!(
            "[{},{}]",
            item("one", r#""a.rs""#, "1", "first quote"),
            item("two", r#""b.rs""#, "2", "second quote")
        ));
        let ids = apply(conn, &TARGET, &reply.items, 5).unwrap().new;
        let (one, two) = (ids[0].as_str(), ids[1].as_str());

        let error = close(conn, one, "wrong", Some("  "), Closer::Agent, 9).unwrap_err();
        assert!(error.contains("needs a note"), "{error}");
        assert!(
            close(conn, one, "done", None, Closer::Agent, 9)
                .unwrap_err()
                .contains("fixed, wrong, not_now, stale")
        );
        assert!(close(conn, one, "superseded", None, Closer::Agent, 9).is_err());
        assert!(close(conn, one, "fixed", Some(&"n".repeat(301)), Closer::Agent, 9).is_err());
        assert_eq!(
            close(conn, "s-none", "fixed", None, Closer::Agent, 9).unwrap_err(),
            "no item s-none."
        );
        assert_eq!(
            list(
                conn,
                &Filter {
                    workspaces: None,
                    state: "open",
                    kind: None,
                }
            )
            .unwrap()
            .len(),
            2
        );

        close(
            conn,
            one,
            "wrong",
            Some("The test in a_test.rs proves it."),
            Closer::Agent,
            9,
        )
        .unwrap();
        close(conn, two, "fixed", None, Closer::Human, 10).unwrap();
        assert_eq!(
            close(conn, one, "fixed", None, Closer::Agent, 11).unwrap_err(),
            format!("{one} is already closed (wrong).")
        );
        let detail = get(conn, one).unwrap().unwrap();
        assert_eq!(detail.summary.close_reason.as_deref(), Some("wrong"));
        assert_eq!(detail.closed_by.as_deref(), Some("agent"));
        assert_eq!(
            detail.close_note.as_deref(),
            Some("The test in a_test.rs proves it.")
        );
        assert_eq!(detail.closed_at, Some(9));
        assert!(
            detail
                .text()
                .contains("Closed by the agent. Note: The test")
        );
        assert_eq!(
            get(conn, two).unwrap().unwrap().closed_by.as_deref(),
            Some("human")
        );

        let none: [String; 0] = [];
        let all = Filter {
            workspaces: None,
            state: "all",
            kind: None,
        };
        assert_eq!(list(conn, &all).unwrap().len(), 2);
        assert!(
            list(
                conn,
                &Filter {
                    workspaces: None,
                    state: "open",
                    kind: None,
                }
            )
            .unwrap()
            .is_empty()
        );
        assert!(
            list(
                conn,
                &Filter {
                    workspaces: Some(&none),
                    state: "all",
                    kind: None,
                }
            )
            .unwrap()
            .is_empty()
        );
        let here = ["w".to_owned()];
        let closed = list(
            conn,
            &Filter {
                workspaces: Some(&here),
                state: "closed",
                kind: None,
            },
        )
        .unwrap();
        assert_eq!(closed.len(), 2);
        assert!(
            closed[1].line().contains("closed (fixed) finding b.rs:2"),
            "{}",
            closed[1].line()
        );
    }
}
