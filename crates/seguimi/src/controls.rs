//! `seguimi unfollow`, `pause` and `resume`: the session's own controls over
//! its followers.

use std::path::Path;

use seguimi_core::{follower, ids, session::Provider};
use serde_json::{Value, json};

use crate::{Result, follow};

#[derive(clap::Args)]
pub struct Target {
    /// Only the follower with this focus. Without it, all of them.
    #[arg(long)]
    focus: Option<String>,
    /// The session, by its native ID. Without it, the session that this
    /// command runs in.
    #[arg(long)]
    session: Option<String>,
    /// The host of the session named with --session.
    #[arg(long, value_enum, default_value = "claude", requires = "session")]
    provider: crate::Host,
}

impl Target {
    fn session(&self) -> Option<(Provider, &str)> {
        self.session
            .as_deref()
            .map(|id| (Provider::from(self.provider), id))
    }
}

#[derive(clap::Args)]
pub struct PauseArgs {
    /// How long, 1 to 480.
    #[arg(long)]
    minutes: i64,
    #[command(flatten)]
    target: Target,
}

pub enum Control {
    Unfollow,
    Pause { minutes: i64 },
    Resume,
}

fn plural(count: usize) -> &'static str {
    if count == 1 { "" } else { "s" }
}

/// Applies a control to the named session, or the one this process runs in.
pub fn apply(
    state_dir: &Path,
    session: Option<(Provider, &str)>,
    focus: Option<&str>,
    control: &Control,
) -> Result<(String, Value)> {
    if let Control::Pause { minutes } = control
        && !(1..=follower::MAX_PAUSE_MINUTES).contains(minutes)
    {
        return Err(format!("minutes must be from 1 to {}", follower::MAX_PAUSE_MINUTES).into());
    }
    let mut db = crate::open_db(state_dir)?;
    let session = follow::find(db.conn(), session)?;
    let (provider, id) = (session.provider, session.session_id.as_str());
    let now = ids::now_ms();
    let tx = db.write()?;
    let result = match control {
        Control::Unfollow => {
            let count = follower::unfollow(&tx, provider, id, focus, now)?;
            let text = if count == 0 {
                "[seguimi] no follower to stop.".to_owned()
            } else {
                format!("[seguimi] stopped {count} follower{}.", plural(count))
            };
            (text, json!({"stopped": count}))
        }
        Control::Pause { minutes } => {
            let until = now + minutes * 60_000;
            let count = follower::pause(&tx, provider, id, focus, until, now)?;
            let text = if count == 0 {
                "[seguimi] no follower to pause.".to_owned()
            } else {
                format!(
                    "[seguimi] paused {count} follower{} for {minutes} minutes. seguimi resume to resume.",
                    plural(count)
                )
            };
            (text, json!({"paused": count, "resume_at": until}))
        }
        Control::Resume => {
            let count = follower::resume(&tx, provider, id, focus, now)?;
            let text = if count == 0 {
                "[seguimi] no paused follower.".to_owned()
            } else {
                format!("[seguimi] resumed {count} follower{}.", plural(count))
            };
            (text, json!({"resumed": count}))
        }
    };
    tx.commit()?;
    Ok(result)
}

pub fn run_unfollow(target: &Target) -> Result<()> {
    run(target, &Control::Unfollow)
}

pub fn run_pause(args: &PauseArgs) -> Result<()> {
    run(
        &args.target,
        &Control::Pause {
            minutes: args.minutes,
        },
    )
}

pub fn run_resume(target: &Target) -> Result<()> {
    run(target, &Control::Resume)
}

fn run(target: &Target, control: &Control) -> Result<()> {
    let (text, _) = apply(
        &crate::state_dir()?,
        target.session(),
        target.focus.as_deref(),
        control,
    )?;
    println!("{text}");
    Ok(())
}
