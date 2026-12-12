//! One-shot reviewer launches, with policy owned by seguimi.

mod claude;
mod codex;
// `DeniedFiles` is for the reviewer input, which does not use it yet.
#[allow(dead_code)]
mod deny;
mod policy;
pub mod registry;

use std::{
    future::Future,
    path::{Path, PathBuf},
    time::Duration,
};

use tokio::time::Instant;

use crate::{
    Result,
    session::{self, Provider},
    text,
};

const OUTPUT_LIMIT: usize = 4 * 1024 * 1024;
const STOP_GRACE: Duration = Duration::from_secs(1);
const REVIEW_EXEC: &str = "--seguimi-review-exec";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Effort {
    Low,
    Medium,
    High,
}

impl Effort {
    pub fn parse(name: &str) -> Option<Self> {
        match name {
            "low" => Some(Self::Low),
            "medium" => Some(Self::Medium),
            "high" => Some(Self::High),
            _ => None,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::Low => "low",
            Self::Medium => "medium",
            Self::High => "high",
        }
    }
}

/// Paths inside `root` that no reviewer may read, relative to it.
pub fn private_under(root: &Path, state_dir: &Path) -> Vec<String> {
    policy::private_paths("A", root, state_dir, None, None)
        .map(|private| {
            private
                .paths
                .iter()
                .flat_map(|(path, _)| policy::literal_and_canonical(path))
                .filter_map(|path| Some(path.strip_prefix(root).ok()?.to_str()?.to_owned()))
                .filter(|path| !path.is_empty())
                .collect()
        })
        .unwrap_or_default()
}

/// Which reviewer runs, and with which model.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Plan {
    pub provider: Provider,
    /// `None` is the default of the CLI.
    pub model: Option<String>,
    pub effort: Option<Effort>,
}

fn validate_model(model: Option<&str>) -> Result<()> {
    if model.is_some_and(|name| name.is_empty() || name.starts_with('-') || name.contains('\0')) {
        return Err("model must be a nonempty name and cannot start with '-'".into());
    }
    Ok(())
}

#[derive(serde::Deserialize, serde::Serialize)]
struct ReviewLaunch {
    state_dir: Vec<u8>,
    binary: Vec<u8>,
    key: String,
}

struct ReviewCommand {
    binary: PathBuf,
    registration: Option<String>,
}

/// Handles `seguimi --seguimi-review-exec <json> <arguments>`: records this
/// process as the reviewer of a request, then becomes the provider CLI.
/// `None` when the command line is something else.
#[cfg(unix)]
pub fn exec_registered_review() -> Option<Result<()>> {
    use std::os::unix::{ffi::OsStringExt, process::CommandExt};

    let mut args = std::env::args_os().skip(1);
    (args.next()? == REVIEW_EXEC).then(|| {
        let registration = args.next().ok_or("Missing reviewer launch registration.")?;
        let launch: ReviewLaunch = serde_json::from_slice(registration.as_encoded_bytes())?;
        let state_dir = std::ffi::OsString::from_vec(launch.state_dir);
        registry::register(Path::new(&state_dir), &launch.key)?;
        let binary = std::ffi::OsString::from_vec(launch.binary);
        // Exec preserves the registered PID, start time and process group.
        Err(std::process::Command::new(binary).args(args).exec().into())
    })
}

pub struct Launcher {
    state_dir: PathBuf,
}

#[derive(Clone, Copy)]
pub struct Turn<'a> {
    /// Names the process record of this launch. The request ID.
    pub key: &'a str,
    pub prompt: &'a str,
    /// The reviewer conversation to continue.
    pub resume: Option<&'a str>,
    /// The JSON Schema of the reply.
    pub schema: &'a str,
    pub deadline: Instant,
}

#[derive(Debug, Default)]
pub struct Reply {
    /// The reviewer conversation, for a later resume.
    pub session_id: Option<String>,
    pub text: String,
    pub model: Option<String>,
    pub warnings: Vec<String>,
    pub timed_out: bool,
    /// The provider CLI is not on `PATH`.
    pub missing_cli: bool,
    pub error: Option<String>,
}

impl Launcher {
    /// seguimi's state directory, which no reviewer may read.
    pub fn state_dir(&self) -> &Path {
        &self.state_dir
    }

    pub fn new(state_dir: PathBuf) -> Self {
        Self { state_dir }
    }

    /// Runs one review in `cwd` and returns what the reviewer said. A failure
    /// of the reviewer is in [`Reply::error`]. An `Err` is a launch that
    /// could not be made as the policy requires.
    pub async fn review(
        &self,
        plan: &Plan,
        cwd: &Path,
        turn: Turn<'_>,
        stop: impl Future<Output = ()> + Send,
    ) -> Result<Reply> {
        validate_model(plan.model.as_deref())?;
        if turn
            .resume
            .is_some_and(|id| uuid::Uuid::parse_str(id).is_err() || id.len() != 36)
        {
            return Err("Invalid native reviewer session ID. Expected a hyphenated UUID.".into());
        }
        let Ok(binary) = which::which(plan.provider.as_str()) else {
            return Ok(Reply {
                missing_cli: true,
                error: Some(format!("{} is not on PATH.", plan.provider.as_str())),
                ..Reply::default()
            });
        };
        let env = policy::child_env(plan.provider, 1);
        // On Linux, the path no longer exists after the running binary is
        // replaced. The review then runs without a process record.
        let shim = std::env::current_exe()
            .ok()
            .filter(|path| cfg!(any(target_os = "linux", target_os = "macos")) && path.exists());
        let command = if let Some(shim) = shim {
            // Clear what a failed cleanup left.
            registry::finish(&self.state_dir, turn.key)?;
            ReviewCommand {
                binary: shim,
                registration: Some(serde_json::to_string(&ReviewLaunch {
                    state_dir: self.state_dir.as_os_str().as_encoded_bytes().into(),
                    binary: binary.as_os_str().as_encoded_bytes().into(),
                    key: turn.key.to_owned(),
                })?),
            }
        } else {
            ReviewCommand {
                binary,
                registration: None,
            }
        };
        let result = match plan.provider {
            Provider::Claude => {
                claude::review(&self.state_dir, plan, cwd, &command, &env, turn, stop).await
            }
            Provider::Codex => {
                codex::review(&self.state_dir, plan, cwd, &command, &env, turn, stop).await
            }
        };
        if command.registration.is_some()
            && let Err(error) = registry::finish(&self.state_dir, turn.key)
        {
            eprintln!(
                "seguimi: could not clear reviewer process record for {}: {}",
                turn.key,
                text::bounded_redaction(&error.to_string(), 256),
            );
        }
        let mut result = result?;
        // Other wrapper errors can quote the command line.
        if let (Some(registration), Some(error)) = (&command.registration, &mut result.error) {
            *error = error.replace(&format!("{REVIEW_EXEC} {registration} "), "");
        }
        if let Some(id) = &result.session_id
            && (!session::valid_id(id) || turn.resume.is_some_and(|expected| id != expected))
        {
            return Err("Provider returned an unexpected native reviewer session ID.".into());
        }
        Ok(result)
    }
}

/// One review warning for the tool calls that the reviewer's CLI denied.
fn denied_calls(calls: &[String]) -> Option<String> {
    const SHOWN: usize = 5;
    let mut shown: Vec<_> = calls
        .iter()
        .take(SHOWN)
        .map(|call| text::bounded_redaction(call, 200))
        .collect();
    if calls.len() > SHOWN {
        shown.push(format!("{} more", calls.len() - SHOWN));
    }
    (!calls.is_empty()).then(|| format!("Denied reviewer tool calls: {}.", shown.join(", ")))
}

/// Only the first part of an error is kept, so leave out the command line: its
/// reply schema alone can fill the limit.
fn command_failure(provider: &str, exit_code: i32, stdout: &str, stderr: &str) -> String {
    let mut text = format!("{provider} exited with code {exit_code}");
    for output in [stderr.trim(), stdout.trim()] {
        if !output.is_empty() {
            text.push('\n');
            text.push_str(output);
        }
    }
    text
}
