//! `seguimi follow`: add a reviewer to a host session.

use std::path::Path;

use rusqlite::Connection;

use seguimi_core::{
    config, focus, follower, ids,
    input::{changes, transcript},
    process,
    session::{self, Provider},
    workspace,
};

use crate::Result;

#[derive(clap::Args)]
pub struct Args {
    /// The session to follow, by its native ID. Without it, the session that
    /// this command runs in.
    #[arg(long)]
    session: Option<String>,
    /// The host of the session named with --session.
    #[arg(long, value_enum, default_value = "claude", requires = "session")]
    provider: crate::Host,
    /// auto (the default), general, writing, design, or custom with
    /// --focus-text. Any but auto pins it.
    #[arg(long)]
    focus: Option<String>,
    /// What to look for, in your words. Narrows or redirects the focus.
    #[arg(long)]
    focus_text: Option<String>,
    /// opposite (the default: the other provider than the host), claude,
    /// codex, or alternate (both, taking turns).
    #[arg(long)]
    reviewer: Option<String>,
    /// A short name for this follower, shown in its lines.
    #[arg(long)]
    label: Option<String>,
    /// Review mid-turn after this many tool calls, or off. The default comes
    /// from config (15).
    #[arg(long)]
    trigger_tools: Option<String>,
    /// auto (the default: the Git repository, else the directory), or
    /// transcript (the session's transcript alone, no files).
    #[arg(long)]
    workspace: Option<String>,
    /// Block the end of a turn once while a finding is open, so the session
    /// fixes or closes it first. Claude Code sessions only. The default comes
    /// from config (off).
    #[arg(long, num_args = 0..=1, default_missing_value = "true", value_name = "BOOL")]
    gate: Option<bool>,
}

/// What a follow asks for.
#[derive(Default)]
pub struct Want<'a> {
    pub focus: Option<&'a str>,
    pub focus_text: Option<&'a str>,
    pub reviewer: Option<&'a str>,
    pub label: Option<&'a str>,
    /// A count or `off`.
    pub trigger_tools: Option<serde_json::Value>,
    /// `auto` or `transcript`.
    pub workspace: Option<&'a str>,
    pub gate: Option<bool>,
}

/// A follow request, checked.
#[derive(Clone, Debug, Default)]
pub struct Spec {
    pub focus: String,
    pub focus_text: Option<String>,
    pub reviewer: Option<String>,
    pub label: Option<String>,
    /// `Some(None)` is off; `None` is the config default.
    pub trigger_tools: Option<Option<i64>>,
    /// A workspace of the transcript alone.
    pub transcript: bool,
    /// `None` is the config default.
    pub gate: Option<bool>,
}

impl Want<'_> {
    pub fn check(&self) -> Result<Spec> {
        let (focus, focus_text) = focus::validate(self.focus, self.focus_text)?;
        if let Some(reviewer) = self.reviewer
            && !config::REVIEWERS.contains(&reviewer)
        {
            return Err(format!(
                "unknown reviewer {reviewer}: use opposite, claude, codex or alternate"
            )
            .into());
        }
        if let Some(label) = self.label
            && !config::valid_label(label)
        {
            return Err(format!(
                "a label is one word of at most {} characters",
                config::MAX_LABEL_CHARS
            )
            .into());
        }
        let trigger_tools = match &self.trigger_tools {
            None => None,
            Some(value) => Some(
                config::trigger_tools_arg(value)
                    .ok_or("trigger_tools is a count from 1 to 10000, or off")?,
            ),
        };
        let transcript = match self.workspace {
            None | Some("auto") => false,
            Some("transcript") => true,
            Some(other) => {
                return Err(format!("unknown workspace {other}: use auto or transcript").into());
            }
        };
        Ok(Spec {
            focus,
            focus_text,
            reviewer: self.reviewer.map(str::to_owned),
            label: self.label.map(str::to_owned),
            trigger_tools,
            transcript,
            gate: self.gate,
        })
    }
}

impl From<&config::FollowerSpec> for Spec {
    fn from(spec: &config::FollowerSpec) -> Self {
        Self {
            focus: spec.focus.clone(),
            focus_text: spec.focus_text.clone(),
            reviewer: spec.reviewer.clone(),
            label: spec.label.clone(),
            trigger_tools: spec.trigger_tools,
            transcript: false,
            gate: spec.gate,
        }
    }
}

/// A follower that was added or was already there.
pub struct Followed {
    pub follower: follower::Follower,
    pub already: bool,
}

impl Followed {
    pub fn text(&self) -> String {
        let mut lines = vec![self.follower.line()];
        if self.already {
            lines.push("It was already following.".to_owned());
        }
        lines.extend(crate::feedback::line());
        lines.join("\n")
    }
}

pub fn run(args: &Args) -> Result<()> {
    let session = args
        .session
        .as_deref()
        .map(|id| (Provider::from(args.provider), id));
    let want = Want {
        focus: args.focus.as_deref(),
        focus_text: args.focus_text.as_deref(),
        reviewer: args.reviewer.as_deref(),
        label: args.label.as_deref(),
        trigger_tools: args.trigger_tools.clone().map(serde_json::Value::String),
        workspace: args.workspace.as_deref(),
        gate: args.gate,
    };
    println!("{}", follow(&crate::state_dir()?, session, &want)?.text());
    Ok(())
}

/// Follows the named session, or the one that this process runs in.
pub fn follow(
    state_dir: &Path,
    session: Option<(Provider, &str)>,
    want: &Want<'_>,
) -> Result<Followed> {
    let spec = want.check()?;
    let db = crate::open_db(state_dir)?;
    let session = find(db.conn(), session)?;
    if spec.gate == Some(true) && session.provider == Provider::Codex {
        return Err(GATE_ON_CODEX.into());
    }
    follow_session(db.conn(), &session, &spec, ids::now_ms())
}

/// Why `--gate` is refused on a Codex session.
pub const GATE_ON_CODEX: &str =
    "the stop gate is for Claude Code sessions: how Codex blocks a stop is not tested yet";

/// A reviewer's own session is never followed, and neither are the sessions
/// it would start.
pub fn refuse_in_reviewer() -> Result<()> {
    if crate::in_reviewer() {
        return Err(
            "this runs inside a seguimi reviewer, whose sessions are never followed".into(),
        );
    }
    Ok(())
}

/// The named session, or the one that this process runs in.
pub fn find(conn: &Connection, session: Option<(Provider, &str)>) -> Result<session::Session> {
    refuse_in_reviewer()?;
    Ok(match session {
        Some((provider, id)) => session::find(conn, provider, id)?
            .ok_or_else(|| format!("no session {id}. Its SessionStart hook has not run."))?,
        None => session::find_by_host(conn, process::ancestor_identities())?.ok_or(
            "no session found for this process. Run it inside a host session, or pass --session.",
        )?,
    })
}

/// Follows a session: its Git workspace, from what it does next.
pub fn follow_session(
    conn: &Connection,
    session: &session::Session,
    spec: &Spec,
    now: i64,
) -> Result<Followed> {
    let workspace = workspace::resolve(
        conn,
        session.provider.as_str(),
        &session.session_id,
        &session.cwd,
        spec.transcript,
        now,
    )?;
    let settings = workspace::settings(conn, config::dir().as_deref(), &workspace.id);
    let state = match workspace.kind {
        workspace::Kind::Git => changes::state(&workspace.root),
        _ => changes::State {
            head: None,
            dirty_hash: String::new(),
        },
    };
    // Reviews cover what the session does from here on.
    let (offset, anchor) = transcript::end(&session.transcript_path).unwrap_or_default();
    // Turn numbers count from the start of the session.
    let turns = transcript::read(
        session.provider,
        &session.transcript_path,
        0,
        transcript::Options::default(),
    )
    .map_or(0, |whole| whole.turns);
    let (follower, already) = follower::follow(
        conn,
        &follower::New {
            provider: session.provider,
            session_id: &session.session_id,
            workspace_id: &workspace.id,
            checkpoint_commit: state.head.as_deref(),
            checkpoint_dirty_hash: &state.dirty_hash,
            transcript_offset: offset,
            transcript_anchor: (offset > 0).then_some(anchor.as_str()),
            transcript_turns: turns,
            focus: &spec.focus,
            focus_text: spec.focus_text.as_deref(),
            reviewer: spec.reviewer.as_deref(),
            label: spec.label.as_deref(),
            trigger_tools: spec.trigger_tools.unwrap_or(settings.trigger_tools),
            trigger_set: spec.trigger_tools.is_some(),
            // A Codex session never has one, whatever the config says.
            gate: spec.gate.unwrap_or(settings.gate) && session.provider == Provider::Claude,
            gate_set: spec.gate.is_some(),
        },
        now,
    )?;
    Ok(Followed { follower, already })
}
