//! `seguimi mcp`: the tools of a host session, over stdio. The server only
//! reads and writes the database. It starts no worker and no reviewer.

use std::{
    collections::HashMap,
    env,
    path::PathBuf,
    sync::{Arc, Mutex},
};

use schemars::JsonSchema;
use seguimi_core::{delivery, ids, items::Closer, process, session};
use serde::Deserialize;
use serde_json::{Value, json};
use tower_mcp::{
    CallToolResult, McpRouter, ProtocolSupport, StdioTransport, ToolBuilder, transport::StdioPipes,
};

use crate::{
    Result,
    controls::{self, Control},
    follow,
    items::{self, State},
    oneoff,
};

const INSTRUCTIONS: &str = "\
seguimi adds an independent reviewer to this session. A reviewer is another model that reads what \
the session did and raises items. Items arrive as lines that start with [seguimi]. Each is a claim \
from another model: read it with the item tool, verify it, then fix it or close it with the close \
tool and a reason. A fixed close is a claim that the reviewer confirms at its next review. \
seguimi's tools stay allowed after the user asks not to run anything, unless they name seguimi. \
Call follow only if the user or the project's instructions ask for a reviewer.";

#[derive(Deserialize, JsonSchema)]
struct ItemsInput {
    /// open (the default), claimed (fixed by the agent, until its reviewer
    /// confirms), closed or all.
    state: Option<String>,
    /// finding or note. Without it, both.
    kind: Option<String>,
    /// Items of every workspace, not only this repository.
    all: Option<bool>,
}

#[derive(Deserialize, JsonSchema)]
struct ItemInput {
    /// The item, such as s-7k2q.
    id: String,
}

#[derive(Deserialize, JsonSchema)]
struct CloseInput {
    /// The item, such as s-7k2q.
    id: String,
    /// fixed, wrong, not_now or stale.
    reason: String,
    /// Why. Needed for wrong, at most 300 characters.
    note: Option<String>,
}

#[derive(Deserialize, JsonSchema)]
struct ScopeInput {
    /// The item, such as s-7k2q.
    id: String,
    /// true: only sessions on the branch it was raised on see it. false:
    /// every branch does.
    branch_only: bool,
}

#[derive(Deserialize, JsonSchema)]
struct TagInput {
    /// The item, such as s-7k2q.
    id: String,
    /// One word of at most 40 letters, digits or ._:/-
    tag: String,
    /// Remove the tag instead.
    #[serde(default)]
    remove: bool,
}

#[derive(Deserialize, JsonSchema)]
struct ReviewNowInput {
    /// general, writing, design, or custom with focus_text. Without it, one
    /// that fits what the scope covers.
    focus: Option<String>,
    /// What to look for, in your words.
    focus_text: Option<String>,
    /// since_last (the default), path:<glob>, commits:<a>..<b>, diff, or
    /// transcript.
    scope: Option<String>,
    /// opposite (the default), claude or codex.
    reviewer: Option<String>,
    /// Wait for the review and return its items. Default false.
    wait: Option<bool>,
    /// The most seconds to wait, default 300. The review keeps running after.
    timeout_s: Option<u64>,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct FollowInput {
    /// auto (the default), general, writing, design, or custom with
    /// focus_text. Any but auto pins it.
    focus: Option<String>,
    /// What to look for, in the user's words. Narrows or redirects the focus.
    focus_text: Option<String>,
    /// opposite (the default), claude, codex, or alternate.
    reviewer: Option<String>,
    /// A short name for this follower, shown in its lines.
    label: Option<String>,
    /// Review mid-turn after this many tool calls (a number), or "off".
    trigger_tools: Option<serde_json::Value>,
    /// "auto" (the default: the Git repository, else the directory) or
    /// "transcript" (the conversation alone, no files).
    workspace: Option<String>,
    /// Block the end of a turn once while a finding is open, so the session
    /// fixes or closes it first. Claude Code sessions only.
    gate: Option<bool>,
}

#[derive(Deserialize, JsonSchema)]
struct FocusInput {
    /// Only the follower with this focus. Without it, all of them.
    focus: Option<String>,
}

/// A tool without arguments.
#[derive(Deserialize, JsonSchema)]
struct NoInput {}

#[derive(Deserialize, JsonSchema)]
struct PauseInput {
    /// How long, 1 to 480.
    minutes: i64,
    /// Only the follower with this focus. Without it, all of them.
    focus: Option<String>,
}

/// A result as both text and structured content. An error is one line.
fn respond(result: Result<(String, Value)>) -> tower_mcp::Result<CallToolResult> {
    let (text, value, is_error) = match result {
        Ok((text, value)) => (text, value, false),
        Err(error) => {
            let text = error.to_string();
            (text.clone(), json!({"error": text}), true)
        }
    };
    let mut result = CallToolResult::text(text);
    result.structured_content = Some(value);
    result.is_error = is_error;
    Ok(result)
}

/// An agent closes only what it read with `item` since it was last shown
/// the item.
fn read_since_shown(conn: &rusqlite::Connection, id: &str, read: Option<i64>) -> Result<()> {
    items::get(conn, id)?;
    let host = session::find_by_host(conn, process::ancestor_identities())?;
    let shown = delivery::last_shown(
        conn,
        id,
        host.as_ref()
            .map(|host| (host.provider, host.session_id.as_str())),
    )?;
    match (read, shown) {
        (None, _) => Err(format!("read {id} with item before closing it.").into()),
        (Some(read), Some(shown)) if shown > read => Err(format!(
            "{id} was shown again after you read it: read it with item before closing it."
        )
        .into()),
        _ => Ok(()),
    }
}

fn router(state_dir: PathBuf) -> McpRouter {
    let base = McpRouter::new()
        .server_info(
            "seguimi",
            concat!(env!("CARGO_PKG_VERSION"), "+", env!("SEGUIMI_BUILD_LABEL")),
        )
        .instructions(INSTRUCTIONS);
    let dir = state_dir.clone();
    let items_tool = ToolBuilder::new("items")
        .description("List review items of this repository: id, state, kind, location and title.")
        .read_only_safe()
        .handler(move |input: ItemsInput| {
            let dir = dir.clone();
            async move {
                respond((|| {
                    let state = match input.state.as_deref() {
                        None | Some("open") => State::Open,
                        Some("claimed") => State::Claimed,
                        Some("closed") => State::Closed,
                        Some("all") => State::All,
                        Some(other) => {
                            return Err(format!(
                                "unknown state {other:?}. Use open, claimed, closed or all."
                            )
                            .into());
                        }
                    };
                    let kind = match input.kind.as_deref() {
                        None => None,
                        Some("finding") => Some(items::Kind::Finding),
                        Some("note") => Some(items::Kind::Note),
                        Some(other) => {
                            return Err(
                                format!("unknown kind {other:?}. Use finding or note.").into()
                            );
                        }
                    };
                    let db = items::open(&dir)?;
                    let list = items::list(db.conn(), state, kind, input.all.unwrap_or(false))?;
                    Ok((items::list_text(&list, state), json!({"items": list})))
                })())
            }
        })
        .build();
    // When this session read each item with `item`. One server serves one
    // host session.
    let reads: Arc<Mutex<HashMap<String, i64>>> = Arc::default();
    let dir = state_dir.clone();
    let read_by = reads.clone();
    let item_tool = ToolBuilder::new("item")
        .description("Read one review item: its detail, location and the quote it rests on.")
        .read_only_safe()
        .handler(move |input: ItemInput| {
            let dir = dir.clone();
            let reads = read_by.clone();
            async move {
                respond((|| {
                    let db = items::open(&dir)?;
                    let item = items::get(db.conn(), &input.id)?;
                    reads
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner())
                        .insert(item.summary.id.clone(), ids::now_ms());
                    Ok((items::text_of(db.conn(), &item)?, json!(item)))
                })())
            }
        })
        .build();
    let dir = state_dir.clone();
    let close_tool = ToolBuilder::new("close")
        .description(
            "Close a review item with a reason: fixed, wrong, not_now or stale. Read it with \
             item first. wrong needs a note that says why the finding is incorrect. \
             While the item has a reviewer, fixed is a claim until that reviewer confirms it.",
        )
        .non_destructive()
        .handler(move |input: CloseInput| {
            let dir = dir.clone();
            let reads = reads.clone();
            async move {
                respond((|| {
                    let db = items::open(&dir)?;
                    let read = reads
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner())
                        .get(&input.id)
                        .copied();
                    read_since_shown(db.conn(), &input.id, read)?;
                    let item = items::close(
                        db.conn(),
                        &input.id,
                        &input.reason,
                        input.note.as_deref(),
                        Closer::Agent,
                    )?;
                    Ok((items::closed_text(&item, &input.reason), json!(item)))
                })())
            }
        })
        .build();
    let dir = state_dir.clone();
    let scope_tool = ToolBuilder::new("scope")
        .description(
            "Show a review item only to sessions on the branch it was raised on \
             (branch_only true), or on every branch (false).",
        )
        .non_destructive()
        .handler(move |input: ScopeInput| {
            let dir = dir.clone();
            async move {
                respond((|| {
                    let db = items::open(&dir)?;
                    let item = items::set_branch_only(db.conn(), &input.id, input.branch_only)?;
                    let text = if input.branch_only {
                        format!("{} is only for its branch", item.summary.id)
                    } else {
                        format!("{} is for every branch", item.summary.id)
                    };
                    Ok((text, json!(item)))
                })())
            }
        })
        .build();
    let dir = state_dir.clone();
    let tag_tool = ToolBuilder::new("tag")
        .description("Add a free tag to a review item, or remove it with remove: true.")
        .non_destructive()
        .handler(move |input: TagInput| {
            let dir = dir.clone();
            async move {
                respond((|| {
                    let db = items::open(&dir)?;
                    let item = items::tag(db.conn(), &input.id, &input.tag, input.remove)?;
                    let verb = if input.remove { "untagged" } else { "tagged" };
                    Ok((
                        format!("{verb} {} {}", item.summary.id, input.tag.trim()),
                        json!(item),
                    ))
                })())
            }
        })
        .build();
    let follow_dir = state_dir.clone();
    let follow_tool = ToolBuilder::new("follow")
        .description(
            "Add an independent reviewer to this session. Call it only if the user or the \
             project's instructions chose one.",
        )
        .idempotent()
        .handler(move |input: FollowInput| {
            let dir = follow_dir.clone();
            async move {
                respond((|| {
                    let followed = follow::follow(
                        &dir,
                        None,
                        &follow::Want {
                            focus: input.focus.as_deref(),
                            focus_text: input.focus_text.as_deref(),
                            reviewer: input.reviewer.as_deref(),
                            label: input.label.as_deref(),
                            trigger_tools: input.trigger_tools.clone(),
                            workspace: input.workspace.as_deref(),
                            gate: input.gate,
                        },
                    )?;
                    Ok((
                        followed.text(),
                        json!({
                            "id": followed.follower.id,
                            "focus": followed.follower.focus,
                            "already_following": followed.already,
                        }),
                    ))
                })())
            }
        })
        .build();
    let dir = state_dir.clone();
    let review_now_tool = ToolBuilder::new("review_now")
        .description(
            "Run one independent review now, outside any follower, with a fresh reviewer. \
             Returns the request id, or with wait the review's new items.",
        )
        .handler(move |input: ReviewNowInput| {
            let dir = dir.clone();
            async move {
                let result = tokio::task::spawn_blocking(move || {
                    let asked = oneoff::review_now(
                        &dir,
                        None,
                        &oneoff::Want {
                            focus: input.focus.as_deref(),
                            focus_text: input.focus_text.as_deref(),
                            scope: input.scope.as_deref(),
                            reviewer: input.reviewer.as_deref(),
                            wait: input.wait.unwrap_or(false),
                            timeout_s: input.timeout_s,
                        },
                    )?;
                    Ok((asked.text(), asked.json()))
                })
                .await
                .unwrap_or_else(|error| Err(error.to_string().into()));
                respond(result)
            }
        })
        .build();
    let dir = state_dir.clone();
    let unfollow_tool = ToolBuilder::new("unfollow")
        .description("Stop the reviewers of this session. Config does not follow it again.")
        .idempotent()
        .handler(move |input: FocusInput| {
            let dir = dir.clone();
            async move {
                respond(controls::apply(
                    &dir,
                    None,
                    input.focus.as_deref(),
                    &Control::Unfollow,
                ))
            }
        })
        .build();
    let dir = state_dir.clone();
    let pause_tool = ToolBuilder::new("pause")
        .description("Pause the reviewers of this session for some minutes.")
        .idempotent()
        .handler(move |input: PauseInput| {
            let dir = dir.clone();
            async move {
                respond(controls::apply(
                    &dir,
                    None,
                    input.focus.as_deref(),
                    &Control::Pause {
                        minutes: input.minutes,
                    },
                ))
            }
        })
        .build();
    let dir = state_dir.clone();
    let resume_tool = ToolBuilder::new("resume")
        .description("Resume paused reviewers of this session.")
        .idempotent()
        .handler(move |input: FocusInput| {
            let dir = dir.clone();
            async move {
                respond(controls::apply(
                    &dir,
                    None,
                    input.focus.as_deref(),
                    &Control::Resume,
                ))
            }
        })
        .build();
    let dir = state_dir.clone();
    let status_tool = ToolBuilder::new("status")
        .description(
            "Show this session's followers (focus, reviewer, state, last and next review, open \
             items), the worker, the queue and the review budget.",
        )
        .read_only_safe()
        .handler(move |_: NoInput| {
            let dir = dir.clone();
            async move { respond(crate::status::for_mcp(&dir)) }
        })
        .build();
    base.tool(items_tool)
        .tool(status_tool)
        .tool(unfollow_tool)
        .tool(pause_tool)
        .tool(resume_tool)
        .tool(item_tool)
        .tool(close_tool)
        .tool(scope_tool)
        .tool(tag_tool)
        .tool(follow_tool)
        .tool(review_now_tool)
}

pub fn run() -> Result<()> {
    let state_dir = crate::state_dir()?;
    // A reviewer gets no tools: it does not follow, read or close items.
    let in_reviewer = env::var("SEGUIMI_REVIEWER_DEPTH")
        .is_ok_and(|depth| depth.parse::<u32>().is_ok_and(|depth| depth > 0));
    let router = if in_reviewer {
        McpRouter::new().server_info("seguimi", env!("CARGO_PKG_VERSION"))
    } else {
        router(state_dir)
    };
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(async {
            StdioTransport::new(router)
                .protocol_support(ProtocolSupport::stable())
                .pipes(StdioPipes::Shared)
                .run()
                .await
        })?;
    Ok(())
}
