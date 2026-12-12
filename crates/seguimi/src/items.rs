//! `seguimi items`, `item` and `close`, and the same operations for the MCP
//! tools. Every one is a short read or write of the database.

use std::{env, path::Path};

use rusqlite::{Connection, OptionalExtension};
use seguimi_core::{
    db::Db,
    git, ids,
    items::{self, Closer, Detail, Filter, Summary},
    process, session,
};
use serde_json::{Value, json};

use crate::Result;

#[derive(Clone, Copy, clap::ValueEnum)]
pub enum State {
    Open,
    /// Claimed fixed by an agent, until its reviewer confirms.
    Claimed,
    Closed,
    All,
}

#[derive(Clone, Copy, clap::ValueEnum)]
pub enum Kind {
    Finding,
    Note,
}

impl Kind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Finding => "finding",
            Self::Note => "note",
        }
    }
}

impl State {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Open => "open",
            Self::Claimed => "claimed",
            Self::Closed => "closed",
            Self::All => "all",
        }
    }
}

#[derive(clap::Args)]
pub struct ListArgs {
    /// Which items to list.
    #[arg(long, value_enum, default_value = "open")]
    state: State,
    /// Only findings, or only notes.
    #[arg(long, value_enum)]
    kind: Option<Kind>,
    /// Items of every workspace, not only the repository of this directory.
    #[arg(long)]
    all: bool,
    /// Print JSON.
    #[arg(long)]
    json: bool,
}

#[derive(clap::Args)]
pub struct ItemArgs {
    /// The item, such as s-7k2q.
    id: String,
    /// Print JSON.
    #[arg(long)]
    json: bool,
}

#[derive(clap::Args)]
pub struct CloseArgs {
    /// The item, such as s-7k2q.
    id: String,
    /// fixed, wrong, not_now or stale.
    reason: String,
    /// Why. Needed for wrong, at most 300 characters.
    #[arg(long)]
    note: Option<String>,
    /// Print JSON.
    #[arg(long)]
    json: bool,
}

#[derive(clap::Args)]
pub struct SuppressionsArgs {
    /// Print JSON.
    #[arg(long)]
    json: bool,
}

#[derive(clap::Args)]
pub struct UnsuppressArgs {
    /// The suppression, such as x-7k2q.
    id: String,
    /// Print JSON.
    #[arg(long)]
    json: bool,
}

#[derive(clap::Args)]
pub struct ScopeArgs {
    /// The item, such as s-7k2q.
    id: String,
    /// true: only sessions on the branch it was raised on see it. false:
    /// every branch does.
    #[arg(long, action = clap::ArgAction::Set)]
    branch_only: bool,
    /// Print JSON.
    #[arg(long)]
    json: bool,
}

#[derive(clap::Args)]
pub struct TagArgs {
    /// The item, such as s-7k2q.
    id: String,
    /// One word of at most 40 letters, digits or ._:/-
    tag: String,
    /// Remove the tag.
    #[arg(long)]
    remove: bool,
    /// Print JSON.
    #[arg(long)]
    json: bool,
}

pub fn open(state_dir: &Path) -> Result<Db> {
    crate::open_db(state_dir)
}

/// The workspace of the repository that `dir` is in, if seguimi knows it.
fn workspace_of(conn: &Connection, dir: &Path) -> rusqlite::Result<Option<String>> {
    let Some(repository) = git::repository(dir) else {
        return Ok(None);
    };
    conn.query_row(
        "SELECT id FROM workspaces WHERE key = ?1",
        [repository.common_dir.to_string_lossy()],
        |row| row.get(0),
    )
    .optional()
}

/// Items of the repository of this directory, or of every workspace.
pub fn list(
    conn: &Connection,
    state: State,
    kind: Option<Kind>,
    all: bool,
) -> Result<Vec<Summary>> {
    let here = match env::current_dir() {
        Ok(dir) if !all => workspace_of(conn, &dir)?,
        _ => None,
    };
    let workspaces: Vec<String> = here.into_iter().collect();
    Ok(items::list(
        conn,
        &Filter {
            // Outside a known repository there is nothing to narrow to.
            workspaces: (!all && !workspaces.is_empty()).then_some(&workspaces),
            state: state.as_str(),
            kind: kind.map(Kind::as_str),
        },
    )?)
}

pub fn list_text(items: &[Summary], state: State) -> String {
    if items.is_empty() {
        return match state {
            State::Open => "No open items.".to_owned(),
            State::Claimed => "No items claimed fixed.".to_owned(),
            State::Closed => "No closed items.".to_owned(),
            State::All => "No items.".to_owned(),
        };
    }
    items
        .iter()
        .map(Summary::line)
        .collect::<Vec<_>>()
        .join("\n")
}

pub fn get(conn: &Connection, id: &str) -> Result<Detail> {
    items::get(conn, id)?.ok_or_else(|| format!("no item {id}.").into())
}

/// What a close says: closed, or claimed fixed until the reviewer confirms.
pub fn closed_text(item: &Detail, reason: &str) -> String {
    if item.summary.state == "claimed" {
        format!(
            "claimed {} fixed. Its reviewer confirms it at its next review.",
            item.summary.id
        )
    } else {
        format!("closed {} ({reason})", item.summary.id)
    }
}

/// Closes an item and returns it as it is now.
pub fn close(
    conn: &Connection,
    id: &str,
    reason: &str,
    note: Option<&str>,
    closer: Closer,
) -> Result<Detail> {
    items::close(conn, id, reason, note, closer, ids::now_ms())?;
    get(conn, id)
}

/// Marks an item as only for its branch, or for every branch, and returns it.
pub fn set_branch_only(conn: &Connection, id: &str, on: bool) -> Result<Detail> {
    items::set_branch_only(conn, id, on)??;
    get(conn, id)
}

/// Adds or removes a tag and returns the item.
pub fn tag(conn: &Connection, id: &str, tag: &str, remove: bool) -> Result<Detail> {
    items::tag(conn, id, tag, remove)??;
    get(conn, id)
}

pub fn print(json: bool, value: Value, text: &str) {
    if json {
        println!("{value}");
    } else {
        println!("{}", text.trim_end());
    }
}

pub fn run_list(args: &ListArgs) -> Result<()> {
    let db = open(&crate::state_dir()?)?;
    let items = list(db.conn(), args.state, args.kind, args.all)?;
    print(
        args.json,
        json!({"items": items}),
        &list_text(&items, args.state),
    );
    Ok(())
}

/// The item as text, with its detail cut at its workspace's
/// `delivery.detail_max_bytes`.
pub fn text_of(conn: &Connection, item: &Detail) -> Result<String> {
    let workspace: String = conn.query_row(
        "SELECT workspace_id FROM items WHERE id = ?1",
        [&item.summary.id],
        |row| row.get(0),
    )?;
    let settings =
        seguimi_core::workspace::settings(conn, seguimi_core::config::dir().as_deref(), &workspace);
    Ok(item.text_within(settings.detail_max_bytes.max(0) as usize))
}

pub fn run_item(args: &ItemArgs) -> Result<()> {
    let db = open(&crate::state_dir()?)?;
    let item = get(db.conn(), &args.id)?;
    print(args.json, json!(item), &text_of(db.conn(), &item)?);
    Ok(())
}

pub fn run_close(args: &CloseArgs) -> Result<()> {
    let db = open(&crate::state_dir()?)?;
    let conn = db.conn();
    // Inside a host session the agent closes. Anywhere else, a human does.
    let closer = match session::find_by_host(conn, process::ancestor_identities())? {
        Some(_) => Closer::Agent,
        None => Closer::Human,
    };
    let item = close(conn, &args.id, &args.reason, args.note.as_deref(), closer)?;
    print(args.json, json!(item), &closed_text(&item, &args.reason));
    Ok(())
}

pub fn run_scope(args: &ScopeArgs) -> Result<()> {
    let db = open(&crate::state_dir()?)?;
    let item = set_branch_only(db.conn(), &args.id, args.branch_only)?;
    let text = if args.branch_only {
        format!("{} is only for its branch", item.summary.id)
    } else {
        format!("{} is for every branch", item.summary.id)
    };
    print(args.json, json!(item), &text);
    Ok(())
}

pub fn run_tag(args: &TagArgs) -> Result<()> {
    let db = open(&crate::state_dir()?)?;
    let item = tag(db.conn(), &args.id, &args.tag, args.remove)?;
    let verb = if args.remove { "untagged" } else { "tagged" };
    print(
        args.json,
        json!(item),
        &format!("{verb} {} {}", item.summary.id, args.tag.trim()),
    );
    Ok(())
}

pub fn run_suppressions(args: &SuppressionsArgs) -> Result<()> {
    let db = open(&crate::state_dir()?)?;
    let list = items::suppressions(db.conn())?;
    let text = if list.is_empty() {
        "No suppressions.".to_owned()
    } else {
        list.iter()
            .map(items::Suppression::line)
            .collect::<Vec<_>>()
            .join("\n")
    };
    print(args.json, json!({"suppressions": list}), &text);
    Ok(())
}

/// Only a person removes a suppression: not from inside a host session.
pub fn run_unsuppress(args: &UnsuppressArgs) -> Result<()> {
    let db = open(&crate::state_dir()?)?;
    let conn = db.conn();
    if session::find_by_host(conn, process::ancestor_identities())?.is_some() {
        return Err(
            "unsuppress is for a person. Run it in a terminal outside Claude Code \
                    and Codex."
                .into(),
        );
    }
    items::unsuppress(conn, &args.id, ids::now_ms())??;
    print(
        args.json,
        json!({"id": args.id, "removed": true}),
        &format!("removed {}; its point may be raised again", args.id),
    );
    Ok(())
}
