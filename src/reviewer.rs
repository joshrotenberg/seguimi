//! One-shot native reviewer launches, with policy owned by seguimi.

use std::{
    borrow::Cow,
    collections::{BTreeMap, BTreeSet},
    future::Future,
    io::Read,
    path::{Path, PathBuf},
    sync::atomic::{AtomicBool, Ordering},
    time::Duration,
};

use claude_wrapper::{Claude, OutputFormat, QueryCommand};
use codex_wrapper::{
    Codex, CodexBuilder, CodexCommand, ExecCommand, ExecResumeCommand, VersionCommand, exec,
};
use serde_json::{Value, json};
use tokio::sync::{Mutex, Semaphore};
use tokio::time::Instant;
use uuid::Uuid;

use crate::{
    Result,
    config::{Effort, ReviewerPlan, validate_model},
    findings,
    session::{self, Provider},
    state::{SessionKey, Store},
};

const OUTPUT_LIMIT: usize = 4 * 1024 * 1024;
const CLAUDE_DENY_RULE_LIMIT: usize = 1024;
const STOP_GRACE: Duration = Duration::from_secs(1);
const REVIEW_EXEC: &str = "--seguimi-review-exec";

#[derive(serde::Deserialize, serde::Serialize)]
struct ReviewLaunch {
    state_dir: Vec<u8>,
    binary: Vec<u8>,
    follower: Uuid,
    ticket: Uuid,
    parent: u32,
}

struct ReviewCommand {
    binary: PathBuf,
    registration: Option<String>,
}

#[cfg(unix)]
pub fn exec_registered_review() -> Option<Result<()>> {
    use std::os::unix::{ffi::OsStringExt, process::CommandExt};

    let mut args = std::env::args_os().skip(1);
    (args.next()? == REVIEW_EXEC).then(|| {
        let registration = args.next().ok_or("Missing reviewer launch registration.")?;
        let launch: ReviewLaunch = serde_json::from_slice(registration.as_encoded_bytes())?;
        let store = Store::new(std::ffi::OsString::from_vec(launch.state_dir).into());
        store.register_review_process(launch.follower, launch.ticket, launch.parent)?;
        let binary = std::ffi::OsString::from_vec(launch.binary);
        // Exec preserves the registered PID, start time and process group.
        Err(std::process::Command::new(binary).args(args).exec().into())
    })
}

pub struct Launcher {
    pub slots: Semaphore,
    versions: [Mutex<Option<(PathBuf, String)>>; 2],
    state_dir: PathBuf,
    config_path: Option<PathBuf>,
}

/// What a reviewer has to know about its own shell to read command results.
pub fn shell_note(provider: Provider) -> &'static str {
    match provider {
        // Claude Code runs `COMMAND && pwd -P >| MARKER`, and the sandbox denies
        // the write. A command that fails never gets that far.
        Provider::Claude => concat!(
            " Your shell is read-only. After a command that succeeded, its result can end with ",
            "`operation not permitted: /tmp/claude-.../cwd-...` and exit code 1. ",
            "Ignore that error and use the output."
        ),
        Provider::Codex => "",
    }
}

impl Launcher {
    pub fn new(capacity: usize, state_dir: PathBuf, config_path: Option<PathBuf>) -> Self {
        Self {
            slots: Semaphore::new(capacity),
            versions: Default::default(),
            state_dir,
            config_path,
        }
    }

    pub async fn review(
        &self,
        plan: &ReviewerPlan,
        cwd: &Path,
        depth: u64,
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
        let binary = which::which(plan.provider.name())?;
        let env = child_env(plan.provider, depth);
        let cancelled = AtomicBool::new(false);
        let mut stop = std::pin::pin!(async {
            stop.await;
            cancelled.store(true, Ordering::Relaxed);
        });
        let version = self
            .version(
                plan.provider,
                cwd,
                &binary,
                &env,
                turn.deadline,
                stop.as_mut(),
            )
            .await;
        if cancelled.load(Ordering::Relaxed) {
            return Err("Review cancelled.".into());
        }
        let store = Store::new(self.state_dir.clone());
        // On Linux, the path no longer exists after the running binary is
        // replaced. The review then runs without a process record.
        let shim = std::env::current_exe()
            .ok()
            .filter(|path| cfg!(any(target_os = "linux", target_os = "macos")) && path.exists());
        let command = if let Some(shim) = shim {
            // Clear what a failed cleanup left, or it would block every review.
            store.finish_review_process(turn.follower).await?;
            ReviewCommand {
                binary: shim,
                registration: Some(serde_json::to_string(&ReviewLaunch {
                    state_dir: self.state_dir.as_os_str().as_encoded_bytes().into(),
                    binary: binary.as_os_str().as_encoded_bytes().into(),
                    follower: turn.follower,
                    ticket: store.prepare_review_process(turn.follower)?,
                    parent: std::process::id(),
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
                async {
                    let (settings, warnings) = claude_settings(
                        cwd,
                        turn.started_in,
                        &self.state_dir,
                        self.config_path.as_deref(),
                        &env,
                    )?;
                    let mut reply =
                        claude(plan, cwd, &command, &env, turn, &settings, stop).await?;
                    reply.warnings.extend(warnings);
                    Ok(reply)
                }
                .await
            }
            Provider::Codex => self.codex(plan, cwd, &command, &env, turn, stop).await,
        };
        if command.registration.is_some()
            && let Err(error) = store.finish_review_process(turn.follower).await
        {
            eprintln!(
                "seguimi: could not clear reviewer process record for {}: {}",
                turn.follower,
                findings::bounded_redaction(&error.to_string(), 256),
            );
        }
        let mut result = result?;
        // Other wrapper errors can quote the command line.
        if let (Some(registration), Some(error)) = (&command.registration, &mut result.error) {
            *error = error.replace(&format!("{REVIEW_EXEC} {registration} "), "");
        }
        if version.is_some() {
            result.version = version;
            result.version_from_probe = true;
        }
        if let Some(id) = &result.session_id
            && (!SessionKey::valid_id(id) || turn.resume.is_some_and(|expected| id != expected))
        {
            return Err("Provider returned an unexpected native reviewer session ID.".into());
        }
        Ok(result)
    }

    async fn codex(
        &self,
        plan: &ReviewerPlan,
        cwd: &Path,
        program: &ReviewCommand,
        env: &Environment,
        turn: Turn<'_>,
        stop: impl Future<Output = ()> + Send,
    ) -> Result<Reply> {
        let (permissions, default_permissions) =
            codex_permissions(cwd, &self.state_dir, self.config_path.as_deref())?;
        let temporary = tempfile::Builder::new()
            .prefix("seguimi-review-")
            .tempdir()?;
        let schema_path = temporary.path().join("schema.json");
        let output_path = temporary.path().join("reply.json");
        std::fs::write(&schema_path, findings::reply_schema().to_string())?;
        let schema = schema_path
            .to_str()
            .ok_or("Codex requires a UTF-8 schema path.")?;
        let output = output_path
            .to_str()
            .ok_or("Codex requires a UTF-8 reply path.")?;
        let config = codex_client(cwd, &program.binary, env);
        let config = match &program.registration {
            Some(registration) => config.arg(REVIEW_EXEC).arg(registration),
            None => config,
        };
        let config = config
            .disable("plugins")
            .disable("apps")
            .disable("hooks")
            .disable("multi_agent")
            .disable("image_generation")
            .disable("browser_use")
            .disable("browser_use_external")
            .disable("computer_use")
            .disable("in_app_browser")
            .disable("goals")
            .config(r#"web_search="disabled""#)
            .config("agents.enabled=false")
            .config(r#"approval_policy="never""#)
            .config(permissions)
            .config(default_permissions);
        let config = if let Some(effort) = plan.effort {
            config.config(format!("model_reasoning_effort={}", effort.name()))
        } else {
            config
        };

        let args = if let Some(id) = turn.resume {
            let mut command = ExecResumeCommand::from_stdin(turn.prompt)
                .session_id(id)
                .ignore_user_config()
                .ignore_rules()
                .skip_git_repo_check()
                .json()
                .output_last_message(output)
                .output_schema(schema);
            if let Some(model) = &plan.model {
                command = command.model(model);
            }
            command.args()
        } else {
            let mut command = ExecCommand::from_stdin(turn.prompt)
                .ignore_user_config()
                .ignore_rules()
                .skip_git_repo_check()
                .json()
                .output_last_message(output)
                .output_schema(schema);
            if let Some(model) = &plan.model {
                command = command.model(model);
            }
            command.args()
        };
        let timeout = turn.deadline.saturating_duration_since(Instant::now());
        if timeout.is_zero() {
            return Ok(Reply {
                timed_out: true,
                error: Some("Codex review deadline elapsed before launch.".into()),
                ..Reply::default()
            });
        }
        let client = config.timeout(timeout).output_limit(OUTPUT_LIMIT).build()?;
        let output =
            exec::run_codex_with_stdin_prompt_cancellable(&client, args, turn.prompt, stop).await;

        let mut reply = Reply::default();
        let stdout = match output {
            Ok(output) => output.stdout,
            Err(error) => {
                reply.timed_out = codex_timed_out(&error);
                if let codex_wrapper::Error::CommandFailed {
                    exit_code,
                    stdout,
                    stderr,
                    ..
                } = error
                {
                    reply.error = Some(command_failure("codex", exit_code, &stdout, &stderr));
                    stdout
                } else {
                    reply.error = Some(error.to_string());
                    return Ok(reply);
                }
            }
        };
        let mut completed = false;
        let mut diagnostic = None;
        let mut declined = Vec::new();
        for line in stdout.lines() {
            let Ok(event) = serde_json::from_str::<Value>(line) else {
                continue;
            };
            match event["type"].as_str() {
                Some("thread.started") => {
                    if let Some(id) = event["thread_id"].as_str() {
                        if reply
                            .session_id
                            .as_deref()
                            .is_some_and(|previous| previous != id)
                        {
                            return Err("Codex reported conflicting reviewer session IDs.".into());
                        }
                        reply.session_id = Some(id.to_owned());
                    }
                    reply.model = event["model"].as_str().map(str::to_owned);
                }
                Some("turn.completed") => completed = true,
                Some("item.completed") if event["item"]["status"] == "declined" => {
                    let kind = event["item"]["type"].as_str().unwrap_or("call");
                    declined.push(kind.to_owned());
                }
                Some("turn.failed") => {
                    reply.error = Some(
                        event["error"]["message"]
                            .as_str()
                            .unwrap_or("Codex review failed.")
                            .to_owned(),
                    );
                }
                Some("error") => diagnostic = event["message"].as_str().map(str::to_owned),
                _ => {}
            }
        }
        reply.warnings.extend(denied_calls(&declined));
        if reply.error.is_some() {
            return Ok(reply);
        }
        if !completed || reply.session_id.is_none() {
            return Err(diagnostic
                .unwrap_or_else(|| {
                    "Codex did not report a completed review and native session ID.".into()
                })
                .into());
        }
        reply.text = read_reply(&output_path)?;
        // Exec JSON reports thread totals. Read the rollout for this turn's
        // usage and the model when absent from stdout.
        if let Some(id) = reply.session_id.as_deref() {
            let id = id.to_owned();
            let resumed = turn.resume.is_some();
            let lookup = tokio::task::spawn_blocking(move || codex_rollout(&id, resumed));
            if let Ok(Ok(Some((model, input, output)))) =
                tokio::time::timeout(Duration::from_secs(2), lookup).await
            {
                reply.model = reply.model.or(model);
                reply.input_tokens = input;
                reply.output_tokens = output;
            }
        }
        Ok(reply)
    }

    async fn version(
        &self,
        provider: Provider,
        cwd: &Path,
        binary: &Path,
        env: &Environment,
        deadline: Instant,
        mut stop: impl Future<Output = ()> + Send + Unpin,
    ) -> Option<String> {
        let limit =
            Duration::from_secs(2).min(deadline.saturating_duration_since(Instant::now()) / 4);
        let index = match provider {
            Provider::Claude => 0,
            Provider::Codex => 1,
        };
        let mut cached = tokio::select! {
            biased;
            () = &mut stop => return None,
            entry = tokio::time::timeout(limit, self.versions[index].lock()) => entry.ok()?,
        };
        if let Some((path, version)) = &*cached
            && path == binary
        {
            return Some(version.clone());
        }
        let stdout = match provider {
            Provider::Codex => {
                let client = codex_client(cwd, binary, env)
                    .timeout(limit)
                    .termination_grace(Duration::ZERO)
                    .output_limit(4096)
                    .build()
                    .ok()?;
                exec::run_codex_cancellable(&client, VersionCommand::new().args(), &mut stop)
                    .await
                    .ok()?
                    .stdout
            }
            Provider::Claude => {
                let client = claude_client(cwd, binary, env)
                    .timeout(limit)
                    .kill_grace(Duration::ZERO)
                    .output_limit(4096)
                    .build()
                    .ok()?;
                claude_wrapper::exec::run_claude_cancellable(
                    &client,
                    vec!["--version".into()],
                    &mut stop,
                )
                .await
                .ok()?
                .stdout
            }
        };
        let version = match provider {
            Provider::Codex => stdout.trim().strip_prefix("codex-cli ")?,
            Provider::Claude => stdout.split_ascii_whitespace().next()?,
        };
        if version.is_empty()
            || version.len() > 64
            || !version
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b".+-".contains(&byte))
        {
            return None;
        }
        *cached = Some((binary.to_owned(), version.to_owned()));
        Some(version.to_owned())
    }
}

#[derive(Clone, Copy)]
pub struct Turn<'a> {
    pub follower: Uuid,
    pub prompt: &'a str,
    /// Its Claude deny rules apply as well as those of the working directory.
    pub started_in: &'a Path,
    pub resume: Option<&'a str>,
    pub deadline: Instant,
}

#[derive(Default)]
pub struct Reply {
    pub session_id: Option<String>,
    pub text: String,
    pub structured: Option<Value>,
    model: Option<String>,
    version: Option<String>,
    version_from_probe: bool,
    model_from_usage: bool,
    pub warnings: Vec<String>,
    pub input_tokens: Option<u64>,
    pub output_tokens: Option<u64>,
    pub timed_out: bool,
    pub error: Option<String>,
}

impl Reply {
    pub fn provenance(&self, plan: &ReviewerPlan) -> Value {
        let (configured_source, cli_source) = match plan.provider {
            Provider::Claude => (
                if self.model_from_usage {
                    "claude_model_usage"
                } else {
                    "claude_init"
                },
                if self.version_from_probe {
                    "claude_version"
                } else {
                    "claude_init"
                },
            ),
            Provider::Codex => ("codex_turn_context", "codex_version"),
        };
        json!({
            "requested": {"model": plan.model, "effort": plan.effort},
            "configured": {"model": self.model, "effort": null, "source": self.model.as_ref().map(|_| configured_source)},
            "cli": {"version": self.version, "source": self.version.as_ref().map(|_| cli_source)},
        })
    }
}

async fn claude(
    plan: &ReviewerPlan,
    cwd: &Path,
    program: &ReviewCommand,
    env: &Environment,
    turn: Turn<'_>,
    settings: &str,
    stop: impl Future<Output = ()> + Send,
) -> Result<Reply> {
    let mut command = QueryCommand::new(turn.prompt)
        .prompt_via_stdin(true)
        .output_format(OutputFormat::Json)
        .json_schema(findings::reply_schema().to_string())
        .extra_args([
            "--strict-mcp-config",
            "--mcp-config",
            r#"{"mcpServers":{}}"#,
            "--setting-sources",
            "",
            "--settings",
            settings,
            "--permission-mode",
            "dontAsk",
            "--disable-slash-commands",
            "--no-chrome",
            "--tools",
            "Read,Glob,Grep,Bash",
            "--allowedTools",
            "Bash",
            "Read",
        ]);
    if let Some(model) = &plan.model {
        command = command.model(model);
    }
    if let Some(effort) = plan.effort {
        command = command.effort(match effort {
            Effort::Low => claude_wrapper::Effort::Low,
            Effort::Medium => claude_wrapper::Effort::Medium,
            Effort::High => claude_wrapper::Effort::High,
        });
    }
    if let Some(id) = turn.resume {
        command = command.resume(id);
    }
    let client = claude_client(cwd, &program.binary, env);
    let client = match &program.registration {
        Some(registration) => client.arg(REVIEW_EXEC).arg(registration),
        None => client,
    };
    let client = client
        .output_limit(OUTPUT_LIMIT)
        .timeout(turn.deadline.saturating_duration_since(Instant::now()))
        .build()?;
    let output = match command.execute_cancellable(&client, stop).await {
        Ok(output) => output,
        Err(error) => {
            let (text, stdout) = match &error {
                claude_wrapper::Error::CommandFailed {
                    exit_code,
                    stdout,
                    stderr,
                    ..
                } => (
                    command_failure("claude", *exit_code, stdout, stderr),
                    stdout.as_str(),
                ),
                // The wrapper's own text starts with the command line.
                claude_wrapper::Error::Auth {
                    kind,
                    exit_code,
                    message,
                    ..
                } => {
                    let mut text = command_failure("claude", *exit_code, "", message);
                    // With text on stderr it leaves out stdout, which can hold
                    // this reason.
                    if *kind == claude_wrapper::auth::AuthErrorKind::NotAuthenticated
                        && serde_json::from_str::<Value>(message).is_err()
                    {
                        text = format!("Claude is not logged in. {text}");
                    }
                    (text, message.as_str())
                }
                _ => (error.to_string(), ""),
            };
            return Ok(Reply {
                timed_out: matches!(error, claude_wrapper::Error::Timeout { .. }),
                error: Some(text),
                warnings: serde_json::from_str(stdout)
                    .ok()
                    .and_then(|result| claude_denials(&result))
                    .into_iter()
                    .collect(),
                ..Reply::default()
            });
        }
    };
    let mut reply = Reply::default();
    let value: Value = match serde_json::from_str(&output.stdout) {
        Ok(value) => value,
        Err(error) => {
            reply.error = Some(format!("Invalid Claude result JSON: {error}"));
            return Ok(reply);
        }
    };
    reply.warnings.extend(claude_denials(&value));
    for record in claude_records(&value) {
        match (record["type"].as_str(), record["subtype"].as_str()) {
            (Some("system"), Some("init")) if record["parent_tool_use_id"].is_null() => {
                reply.model = record["model"].as_str().map(str::to_owned);
                reply.version = record["claude_code_version"].as_str().map(str::to_owned);
            }
            (Some("result"), _) => {
                reply.session_id = record["session_id"].as_str().map(str::to_owned);
                let usage = &record["usage"];
                reply.input_tokens = usage["iterations"]
                    .as_array()
                    .and_then(|iterations| iterations.last())
                    .and_then(|last| {
                        last["input_tokens"]
                            .as_u64()?
                            .checked_add(last["cache_read_input_tokens"].as_u64()?)?
                            .checked_add(last["cache_creation_input_tokens"].as_u64()?)
                    });
                reply.output_tokens = usage["output_tokens"].as_u64();
                if let Some(models) = record["modelUsage"]
                    .as_object()
                    .filter(|models| models.len() == 1)
                {
                    reply.model = models.keys().next().cloned();
                    reply.model_from_usage = true;
                }
                if record["is_error"] == true {
                    reply.error = Some(
                        record["result"]
                            .as_str()
                            .or_else(|| record["errors"][0].as_str())
                            .unwrap_or("Claude review failed.")
                            .to_owned(),
                    );
                } else {
                    let structured = &record["structured_output"];
                    reply.structured = structured.is_object().then(|| structured.clone());
                    reply.text = structured
                        .as_str()
                        .or_else(|| record["result"].as_str())
                        .unwrap_or_default()
                        .to_owned();
                }
            }
            _ => {}
        }
    }
    if reply.error.is_none() && reply.session_id.is_none() {
        reply.error =
            Some("Claude did not report a completed review and native session ID.".into());
    }
    Ok(reply)
}

fn claude_records(output: &Value) -> &[Value] {
    output
        .as_array()
        .map_or(std::slice::from_ref(output), Vec::as_slice)
}

fn claude_denials(output: &Value) -> Option<String> {
    let calls: Vec<_> = claude_records(output)
        .iter()
        .filter_map(|record| record["permission_denials"].as_array())
        .flatten()
        .map(|call| {
            let tool = call["tool_name"].as_str().unwrap_or("call");
            let input = &call["tool_input"];
            match input["file_path"].as_str().or(input["path"].as_str()) {
                Some(path) => format!("{tool} {path}"),
                None => tool.to_owned(),
            }
        })
        .collect();
    denied_calls(&calls)
}

/// One review warning for the tool calls that the reviewer's CLI denied.
fn denied_calls(calls: &[String]) -> Option<String> {
    const SHOWN: usize = 5;
    let mut shown: Vec<_> = calls
        .iter()
        .take(SHOWN)
        .map(|call| findings::bounded_redaction(call, 200))
        .collect();
    if calls.len() > SHOWN {
        shown.push(format!("{} more", calls.len() - SHOWN));
    }
    (!calls.is_empty()).then(|| format!("Denied reviewer tool calls: {}.", shown.join(", ")))
}

fn claude_client(cwd: &Path, binary: &Path, env: &Environment) -> claude_wrapper::ClaudeBuilder {
    Claude::builder()
        .binary(binary)
        .working_dir(cwd)
        .clear_env()
        .envs(env)
        .process_group(true)
        .die_with_parent(true)
        .termination_signal(claude_wrapper::TerminationSignal::Interrupt)
        .kill_grace(STOP_GRACE)
}

fn codex_client(cwd: &Path, binary: &Path, env: &Environment) -> CodexBuilder {
    Codex::builder()
        .binary(binary)
        .working_dir(cwd)
        .clear_env()
        .envs(env)
        .process_group(true)
        .die_with_parent(true)
        .termination_signal(codex_wrapper::TerminationSignal::Interrupt)
        .termination_grace(STOP_GRACE)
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

fn codex_timed_out(error: &codex_wrapper::Error) -> bool {
    match error {
        codex_wrapper::Error::Timeout { .. } => true,
        codex_wrapper::Error::CleanupFailed { reason, .. } => codex_timed_out(reason),
        _ => false,
    }
}

fn read_reply(path: &Path) -> Result<String> {
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NONBLOCK | libc::O_NOFOLLOW);
    }
    let file = options.open(path)?;
    if !file.metadata()?.is_file() {
        return Err("Codex final reply was not a regular file.".into());
    }
    let mut text = String::new();
    file.take(OUTPUT_LIMIT as u64 + 1)
        .read_to_string(&mut text)?;
    if text.len() > OUTPUT_LIMIT {
        return Err("Codex final reply exceeded the output limit.".into());
    }
    Ok(text)
}

fn codex_rollout(id: &str, resumed: bool) -> Option<(Option<String>, Option<u64>, Option<u64>)> {
    let file = session::find_active(&session::Roots::from_env(), Provider::Codex, id).ok()?;
    let (tail, _) = session::transcript_tail(&file, 512 * 1024).ok()?;
    let mut model = None;
    let mut usage = None;
    let mut previous = None;
    let mut before_turn = false;
    for line in tail.rsplit(|byte| *byte == b'\n') {
        let Ok(record) = serde_json::from_slice::<Value>(line) else {
            continue;
        };
        let payload = &record["payload"];
        match (record["type"].as_str(), payload["type"].as_str()) {
            (Some("turn_context"), _) if model.is_none() => {
                model = payload["model"].as_str().map(str::to_owned);
            }
            (Some("event_msg"), Some("task_started")) => before_turn = true,
            (Some("event_msg"), Some("token_count")) if payload["info"].is_object() => {
                if before_turn {
                    if previous.is_none() {
                        previous = Some(payload["info"]["total_token_usage"].clone());
                    }
                } else if usage.is_none() {
                    usage = Some(payload["info"].clone());
                }
            }
            _ => {}
        }
        if before_turn && model.is_some() && (!resumed || previous.is_some() || usage.is_none()) {
            break;
        }
    }
    let Some(usage) = usage else {
        return Some((model, None, None));
    };
    let total = &usage["total_token_usage"];
    // A rate-limit event can repeat the restored usage before any new call.
    if previous.as_ref() == Some(total) && total.is_object() {
        return Some((model, None, None));
    }
    let input = usage["last_token_usage"]["input_tokens"].as_u64();
    let baseline = if resumed {
        previous.and_then(|previous| previous["output_tokens"].as_u64())
    } else {
        Some(0)
    };
    let output =
        baseline.and_then(|baseline| total["output_tokens"].as_u64()?.checked_sub(baseline));
    Some((model, input, output))
}

struct PrivatePaths {
    claude_home: PathBuf,
    paths: Vec<(PathBuf, bool)>,
}

fn private_paths(
    reviewer: &str,
    cwd: &Path,
    state_dir: &Path,
    config_path: Option<&Path>,
    claude_config_dir: Option<PathBuf>,
) -> Result<PrivatePaths> {
    let home = std::env::home_dir()
        .filter(|path| path.is_absolute())
        .ok_or_else(|| format!("{reviewer} reviewer requires an absolute home directory."))?;
    let claude_home = claude_config_dir
        .filter(|path| !path.as_os_str().is_empty())
        .unwrap_or_else(|| home.join(".claude"));
    let codex_home = std::env::var_os("CODEX_HOME")
        .filter(|path| !path.is_empty())
        .map_or_else(|| home.join(".codex"), PathBuf::from);
    let mut paths = PRIVATE_PATHS
        .iter()
        .map(|(path, directory)| (home.join(path), *directory))
        .collect::<Vec<_>>();
    // Protect native data even when a provider's home is overridden.
    let claude_home = cwd.join(claude_home);
    let codex_home = cwd.join(codex_home);
    paths.extend([
        (claude_home.join(".credentials.json"), false),
        (claude_home.join(".claude.json"), false),
        (claude_home.join("projects"), true),
        (claude_home.join("history.jsonl"), false),
        (claude_home.join("file-history"), true),
        (codex_home.join("auth.json"), false),
        (codex_home.join("sessions"), true),
        (codex_home.join("history.jsonl"), false),
        (codex_home.join("archived_sessions"), true),
        (state_dir.to_owned(), true),
    ]);
    if let Some(path) = config_path {
        paths.push((path.to_owned(), false));
    }
    // Shell history is often linked to /dev/null. Denying that breaks Git.
    paths.retain(|(path, _)| {
        !path
            .canonicalize()
            .is_ok_and(|path| path == Path::new("/dev/null"))
    });
    Ok(PrivatePaths { claude_home, paths })
}

fn codex_permissions(
    cwd: &Path,
    state_dir: &Path,
    config_path: Option<&Path>,
) -> Result<(String, String)> {
    let private = private_paths(
        "Codex",
        cwd,
        state_dir,
        config_path,
        std::env::var_os("CLAUDE_CONFIG_DIR").map(PathBuf::from),
    )?;
    let mut deny = BTreeSet::new();
    for (path, _) in private.paths {
        for path in literal_and_canonical(&path) {
            deny.insert(codex_deny_path(&path)?.to_owned());
        }
    }
    deny.extend(ENV_PATTERNS.map(|pattern| format!("/{pattern}")));
    let profile = format!("seguimi_{}", Uuid::new_v4().simple());
    let mut filesystem = format!(r#"permissions.{profile}.filesystem={{":root"="read""#);
    for path in deny {
        filesystem.push_str(&format!(r#",{}="deny""#, json!(path)));
    }
    filesystem.push('}');
    Ok((filesystem, format!(r#"default_permissions="{profile}""#)))
}

fn claude_settings(
    cwd: &Path,
    started_in: &Path,
    state_dir: &Path,
    config_path: Option<&Path>,
    env: &Environment,
) -> Result<(String, Vec<String>)> {
    #[cfg(unix)]
    // SAFETY: getuid takes no arguments and cannot fail.
    let uid = unsafe { libc::getuid() };
    #[cfg(not(unix))]
    let uid: u32 = return Err("The Claude reviewer sandbox requires Unix.".into());

    let PrivatePaths { claude_home, paths } = private_paths(
        "Claude",
        cwd,
        state_dir,
        config_path,
        env.get("CLAUDE_CONFIG_DIR").map(PathBuf::from),
    )?;
    let mut read = Vec::new();
    let mut fixed_deny = Vec::new();
    for (path, directory) in paths {
        for path in literal_and_canonical(&path) {
            let path = claude_path_pattern(&path)?;
            if !read.contains(&path) {
                fixed_deny.push(if directory {
                    let separator = if path == "//" { "" } else { "/" };
                    format!("Read({path}{separator}**)")
                } else {
                    format!("Read({path})")
                });
                read.push(path);
            }
        }
    }
    for pattern in ENV_PATTERNS {
        read.push(pattern.to_owned());
        fixed_deny.push(format!("Read({pattern})"));
    }
    fixed_deny.extend(
        [
            "Bash(security:*)",
            "Bash(gh auth:*)",
            "Bash(git credential:*)",
        ]
        .map(str::to_owned),
    );
    let mut deny = Vec::new();
    let mut warnings = Vec::new();
    // Bytes after rewriting, bytes in the source and rules, for the first
    // directory and for the one a session moved to. Preserve source limits and
    // fail if rewriting makes accepted rules too large.
    let mut limits = [(64 * 1024_usize, 64 * 1024_usize, 500); 2];
    let mut sources = vec![(
        "user settings.json",
        claude_home.join("settings.json"),
        claude_home.as_path(),
        false,
    )];
    // A session that moved on is still bound by the rules it started with.
    let moved = cwd != started_in;
    let projects = [Some((started_in, false)), moved.then_some((cwd, true))];
    for (root, new) in projects.into_iter().flatten() {
        sources.extend([
            (
                "project settings.json",
                root.join(".claude/settings.json"),
                root,
                new,
            ),
            (
                "project settings.local.json",
                root.join(".claude/settings.local.json"),
                root,
                new,
            ),
        ]);
    }
    for (label, path, root, new) in sources {
        let (budget, source_budget, remaining) = &mut limits[usize::from(new)];
        match read_deny_rules(&path) {
            Ok(Some(settings)) => {
                if let Some(rules) = settings
                    .pointer("/permissions/deny")
                    .and_then(Value::as_array)
                {
                    let mut invalid = false;
                    let mut limited = false;
                    for entry in rules {
                        let Some(rule) = entry.as_str() else {
                            invalid = true;
                            continue;
                        };
                        let Some(rule) = import_deny_rule(rule, root)? else {
                            invalid = true;
                            continue;
                        };
                        let source_bytes = entry.to_string().len() + 1;
                        if limited || *remaining == 0 || source_bytes > *source_budget {
                            limited = true;
                            continue;
                        }
                        let mut anchored = Vec::new();
                        if moved && !new {
                            for directory in literal_and_canonical(started_in) {
                                anchored.extend(anchor_deny_rule(&rule, &directory)?);
                            }
                        }
                        if anchored
                            .iter()
                            .map(String::len)
                            .chain([rule.len()])
                            .any(|length| length > CLAUDE_DENY_RULE_LIMIT)
                        {
                            return Err(
                                format!("Claude reviewer cannot run here. A deny rule from {label} exceeds {CLAUDE_DENY_RULE_LIMIT} bytes after rewriting.").into()
                            );
                        }
                        let bytes = serde_json::to_string(&rule)?.len() + 1;
                        *budget = budget.checked_sub(bytes).ok_or(
                            "Claude reviewer cannot run here. Imported deny rules exceed 64 KiB after rewriting.",
                        )?;
                        for rule in anchored.into_iter().chain([rule.into_owned()]) {
                            if !deny.contains(&rule) {
                                deny.push(rule);
                            }
                        }
                        *remaining -= 1;
                        *source_budget -= source_bytes;
                    }
                    let warning = match (invalid, limited) {
                        (true, true) => {
                            "Invalid deny entries were ignored and deny rules exceeded the launch limit."
                        }
                        (true, false) => "Invalid deny entries were ignored.",
                        (false, true) => "Deny rules exceeded the launch limit.",
                        (false, false) => "",
                    };
                    if !warning.is_empty() {
                        warnings.push(format!("Claude {label}: {warning}"));
                    }
                }
            }
            Err(reason) => warnings.push(format!("Claude {label}: {reason}")),
            Ok(None) => {}
        }
    }
    deny.extend(fixed_deny);

    let mut write = vec!["//**".to_owned()];
    for directory in literal_and_canonical(cwd) {
        let path = claude_path_pattern(&directory)?;
        if path != "//" {
            write.push(format!("{path}/**"));
        }
    }
    write.extend([
        format!("//tmp/claude-{uid}/-*"),
        format!("//private/tmp/claude-{uid}/-*"),
    ]);

    let settings = json!({
        "permissions": {"deny": deny},
        "disableAllHooks": true,
        "crossSessionInbound": "refuse",
        "sandbox": {
            "enabled": true,
            "failIfUnavailable": true,
            "allowUnsandboxedCommands": false,
            "autoAllowBashIfSandboxed": true,
            "filesystem": {"denyRead": read, "denyWrite": write},
            "network": {"allowedDomains": [], "allowUnixSockets": [], "allowLocalBinding": false}
        }
    })
    .to_string();
    if settings.len() >= 128 * 1024 {
        return Err("Claude reviewer settings exceed the launch argument limit.".into());
    }
    Ok((settings, warnings))
}

fn literal_and_canonical(path: &Path) -> impl Iterator<Item = PathBuf> + use<> {
    let canonical = path.canonicalize().ok().filter(|resolved| resolved != path);
    std::iter::once(path.to_owned()).chain(canonical)
}

fn path_error(reviewer: &str, path: &Path, reason: &str) -> String {
    let path = findings::bounded_redaction(&path.to_string_lossy(), 512);
    format!("{reviewer} reviewer cannot run here. {reason} ({path:?}).")
}

fn codex_deny_path(path: &Path) -> Result<&str> {
    let absolute = path
        .to_str()
        .filter(|_| path.is_absolute())
        .ok_or_else(|| path_error("Codex", path, "Path must be absolute and valid UTF-8"))?;
    if let Some(character) = absolute
        .chars()
        .find(|character| GLOB_CHARACTERS.contains(character) || character.is_control())
    {
        return Err(path_error(
            "Codex",
            path,
            &format!("Path contains unsupported character {character:?}"),
        )
        .into());
    }
    Ok(absolute)
}

fn claude_path_pattern(path: &Path) -> Result<String> {
    let error = |reason: &str| path_error("Claude", path, reason);
    let absolute = path
        .to_str()
        .ok_or_else(|| error("Path must be valid UTF-8"))?
        .strip_prefix('/')
        .ok_or_else(|| error("Path must be absolute"))?;
    let mut depth = 0;
    for character in absolute.chars() {
        match character {
            '(' => depth += 1,
            ')' if depth > 0 => depth -= 1,
            ')' => return Err(error("Path contains an unbalanced ')'").into()),
            character if GLOB_CHARACTERS.contains(&character) => {
                return Err(error(&format!(
                    "Path contains unsupported character {character:?}"
                ))
                .into());
            }
            character if character.is_control() => {
                return Err(
                    error(&format!("Path contains control character {character:?}")).into(),
                );
            }
            _ => {}
        }
    }
    if depth != 0 {
        return Err(error("Path contains an unbalanced '('").into());
    }
    Ok(format!("//{}", absolute.trim_end_matches('/')))
}

fn import_deny_rule<'a>(rule: &'a str, root: &Path) -> Result<Option<Cow<'a, str>>> {
    if !valid_deny_rule(rule) {
        return Ok(None);
    }
    if let Some((name, pattern)) = rule.split_once('(')
        && matches!(
            name,
            "Read" | "Edit" | "Glob" | "Grep" | "Write" | "NotebookEdit" | "MultiEdit"
        )
        && let Some(pattern) = pattern.strip_suffix(')')
    {
        let pattern = pattern.trim_start_matches(|c: char| c.is_whitespace() || c == '\u{feff}');
        // Claude also reads `./!path` as a negation.
        if pattern.trim_start_matches("./").starts_with('!') {
            return Ok(None);
        }
        if let Some(relative) = pattern
            .strip_prefix('/')
            .filter(|path| !path.starts_with('/'))
        {
            let root = claude_path_pattern(root)?;
            let separator = if root == "//" { "" } else { "/" };
            return Ok(Some(Cow::Owned(format!(
                "{name}({root}{separator}{relative})"
            ))));
        }
    }
    Ok(Some(Cow::Borrowed(rule)))
}

/// Claude resolves a relative pattern in the reviewer's working directory. These
/// copies of `rule` protect the same paths in `root`.
fn anchor_deny_rule(rule: &str, root: &Path) -> Result<Vec<String>> {
    let Some((name @ ("Read" | "Glob" | "Grep"), pattern)) =
        rule.strip_suffix(')').and_then(|rule| rule.split_once('('))
    else {
        return Ok(Vec::new());
    };
    let mut pattern = pattern.trim_start_matches(|c: char| c.is_whitespace() || c == '\u{feff}');
    if pattern.starts_with(['/', '~']) {
        return Ok(Vec::new());
    }
    // A name on its own matches at any depth.
    let name_only = !pattern.trim_end_matches('/').contains('/');
    let mut base = root;
    loop {
        if let Some(rest) = pattern.strip_prefix("./") {
            pattern = rest;
        } else if let Some(rest) = pattern.strip_prefix("../") {
            pattern = rest;
            base = base.parent().unwrap_or(base);
        } else {
            break;
        }
    }
    let path = claude_path_pattern(base)?;
    let path = path.trim_end_matches('/');
    let path = if path.is_empty() { "/" } else { path };
    let mut rules = vec![format!("{name}({path}/{pattern})")];
    if name_only {
        rules.push(format!("{name}({path}/**/{pattern})"));
    }
    Ok(rules)
}

fn valid_deny_rule(rule: &str) -> bool {
    if rule.len() > CLAUDE_DENY_RULE_LIMIT || rule.chars().any(char::is_control) {
        return false;
    }
    let (name, pattern) = match rule.split_once('(') {
        Some((name, pattern)) => (name, Some(pattern)),
        None => (rule, None),
    };
    let valid_name = if let Some(name) = name.strip_prefix("mcp__") {
        !name.is_empty()
            && name
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b"_.-*".contains(&byte))
    } else {
        name.as_bytes().first().is_some_and(u8::is_ascii_alphabetic)
            && name
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
    };
    if !valid_name {
        return false;
    }
    let Some(pattern) = pattern else { return true };
    let mut depth = 1;
    for (index, byte) in pattern.bytes().enumerate() {
        match byte {
            b'(' => depth += 1,
            b')' => {
                depth -= 1;
                if depth == 0 {
                    return index + 1 == pattern.len();
                }
            }
            _ => {}
        }
    }
    false
}

fn read_deny_rules(path: &Path) -> std::result::Result<Option<Value>, &'static str> {
    const LIMIT: u64 = 1024 * 1024;
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NONBLOCK);
    }
    let Ok(file) = options.open(path) else {
        return Ok(None);
    };
    if !file.metadata().is_ok_and(|meta| meta.is_file()) {
        return Ok(None);
    }
    let mut bytes = Vec::new();
    if file.take(LIMIT + 1).read_to_end(&mut bytes).is_err() {
        return Ok(None);
    }
    if bytes.len() as u64 > LIMIT {
        return Err("exceeds 1 MiB. Deny rules ignored.");
    }
    serde_json::from_slice(&bytes)
        .map(Some)
        .map_err(|_| "invalid JSON. Deny rules ignored.")
}

const GLOB_CHARACTERS: [char; 7] = ['*', '?', '[', ']', '{', '}', '\\'];
const ENV_PATTERNS: [&str; 3] = ["**/.env", "**/.env.*", "**/.envrc"];
const PRIVATE_PATHS: &[(&str, bool)] = &[
    (".ssh", true),
    (".aws", true),
    (".gnupg", true),
    (".netrc", false),
    (".git-credentials", false),
    (".config/gh", true),
    (".config/gcloud", true),
    (".azure", true),
    (".kube", true),
    (".docker/config.json", false),
    (".npmrc", false),
    (".pypirc", false),
    (".cargo/credentials.toml", false),
    (".cargo/credentials", false),
    (".codex/auth.json", false),
    (".claude/.credentials.json", false),
    (".claude/projects", true),
    (".codex/sessions", true),
    (".zsh_history", false),
    (".bash_history", false),
    (".claude.json", false),
    (".claude/history.jsonl", false),
    (".claude/file-history", true),
    (".codex/history.jsonl", false),
    (".codex/archived_sessions", true),
    (".pgpass", false),
    (".vault-token", false),
];

type Environment = BTreeMap<String, String>;

fn child_env(provider: Provider, depth: u64) -> Environment {
    let cloud_auth: Vec<_> = CLOUD_AUTH
        .iter()
        .filter(|(switch, _)| {
            provider == Provider::Claude
                && std::env::var(switch).is_ok_and(|value| {
                    matches!(
                        value.trim().to_ascii_lowercase().as_str(),
                        "1" | "true" | "yes" | "on"
                    )
                })
        })
        .flat_map(|(_, names)| names.iter().copied())
        .collect();
    let mut vars: Environment = std::env::vars_os()
        .filter_map(|(key, value)| {
            let key = key.into_string().ok()?;
            let value = value.into_string().ok()?;
            let auth = match provider {
                Provider::Claude => {
                    CLAUDE_AUTH.contains(&key.as_str()) || cloud_auth.contains(&key.as_str())
                }
                Provider::Codex => {
                    codex_wrapper::auth::AUTH_ENV_VARS.contains(&key.as_str())
                        || key == "OPENAI_BASE_URL"
                }
            };
            let allowed = auth
                || BASELINE.contains(&key.as_str())
                || match provider {
                    Provider::Claude => CLAUDE_ROUTING.contains(&key.as_str()),
                    Provider::Codex => {
                        matches!(key.as_str(), "CODEX_HOME" | "CODEX_CA_CERTIFICATE")
                    }
                };
            (allowed
                && !url_has_password(&value)
                && (auth || session::redact::redact_str(&value) == value))
                .then_some((key, value))
        })
        .collect();
    vars.insert("SEGUIMI_REVIEWER_DEPTH".into(), depth.to_string());
    if provider == Provider::Claude {
        for name in [
            "CLAUDE_CODE_DISABLE_BACKGROUND_TASKS",
            "CLAUDE_CODE_DISABLE_AUTO_MEMORY",
            "CLAUDE_CODE_DISABLE_CLAUDE_MDS",
        ] {
            vars.insert(name.into(), "1".into());
        }
    }
    vars
}

const CLAUDE_AUTH: &[&str] = &[
    "ANTHROPIC_API_KEY",
    "ANTHROPIC_AUTH_TOKEN",
    "ANTHROPIC_BASE_URL",
    "ANTHROPIC_BEDROCK_BASE_URL",
    "ANTHROPIC_VERTEX_BASE_URL",
    "CLAUDE_CODE_OAUTH_TOKEN",
];
const CLAUDE_ROUTING: &[&str] = &[
    "CLAUDE_CONFIG_DIR",
    "AWS_REGION",
    "AWS_DEFAULT_REGION",
    "AWS_PROFILE",
    "AWS_CONFIG_FILE",
    "CLOUD_ML_REGION",
    "ANTHROPIC_VERTEX_PROJECT_ID",
    "CLAUDE_CODE_USE_BEDROCK",
    "CLAUDE_CODE_USE_VERTEX",
];

const BASELINE: &[&str] = &[
    "PATH",
    "HOME",
    "USER",
    "LOGNAME",
    "SHELL",
    "TMPDIR",
    "TZ",
    "LANG",
    "LANGUAGE",
    "LC_ALL",
    "LC_CTYPE",
    "LC_COLLATE",
    "LC_MESSAGES",
    "LC_MONETARY",
    "LC_NUMERIC",
    "LC_TIME",
    "LC_ADDRESS",
    "LC_IDENTIFICATION",
    "LC_MEASUREMENT",
    "LC_NAME",
    "LC_PAPER",
    "LC_TELEPHONE",
    "TERM",
    "COLORTERM",
    "XDG_CONFIG_HOME",
    "XDG_CACHE_HOME",
    "XDG_DATA_HOME",
    "XDG_STATE_HOME",
    "XDG_RUNTIME_DIR",
    "HTTP_PROXY",
    "HTTPS_PROXY",
    "ALL_PROXY",
    "NO_PROXY",
    "http_proxy",
    "https_proxy",
    "all_proxy",
    "no_proxy",
    "SSL_CERT_FILE",
    "SSL_CERT_DIR",
    "NODE_EXTRA_CA_CERTS",
];

fn url_has_password(value: &str) -> bool {
    value.match_indices("://").any(|(index, delimiter)| {
        let scheme = value[..index]
            .rsplit(|ch: char| !(ch.is_ascii_alphanumeric() || matches!(ch, '+' | '-' | '.')))
            .next()
            .unwrap_or_default();
        if !scheme.starts_with(|ch: char| ch.is_ascii_alphabetic()) {
            return false;
        }
        let authority = value[index + delimiter.len()..]
            .trim_start_matches(['/', '\\'])
            .split(|ch: char| {
                ch.is_whitespace() || matches!(ch, '/' | '?' | '#' | '"' | '\'' | '<' | '>')
            })
            .next()
            .unwrap_or_default();
        authority.rsplit_once('@').is_some_and(|(userinfo, host)| {
            !host.is_empty()
                && userinfo
                    .split_once(':')
                    .is_some_and(|(_, password)| !password.is_empty())
        })
    })
}
const CLOUD_AUTH: &[(&str, &[&str])] = &[
    (
        "CLAUDE_CODE_USE_BEDROCK",
        &[
            "AWS_ACCESS_KEY_ID",
            "AWS_BEARER_TOKEN_BEDROCK",
            "AWS_CONTAINER_AUTHORIZATION_TOKEN",
            "AWS_CONTAINER_AUTHORIZATION_TOKEN_FILE",
            "AWS_CONTAINER_CREDENTIALS_FULL_URI",
            "AWS_CONTAINER_CREDENTIALS_RELATIVE_URI",
            "AWS_SECRET_ACCESS_KEY",
            "AWS_SECURITY_TOKEN",
            "AWS_SESSION_TOKEN",
            "AWS_SHARED_CREDENTIALS_FILE",
            "AWS_WEB_IDENTITY_TOKEN_FILE",
        ],
    ),
    (
        "CLAUDE_CODE_USE_VERTEX",
        &[
            "CLOUDSDK_AUTH_ACCESS_TOKEN",
            "CLOUDSDK_AUTH_ACCESS_TOKEN_FILE",
            "CLOUDSDK_AUTH_AUTHORIZATION_TOKEN_FILE",
            "CLOUDSDK_AUTH_CREDENTIAL_FILE_OVERRIDE",
            "GOOGLE_APPLICATION_CREDENTIALS",
            "GOOGLE_OAUTH_ACCESS_TOKEN",
        ],
    ),
];

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unquotable_deny_rule_root_fails_with_a_bounded_redacted_path() {
        let secret = "ghp_abcdefghijklmnopqrstuvwxyz123456";
        for character in ['(', ')', '[', ']', '{', '}', '*', '?', '\\', '\n'] {
            let root = format!("/project/{secret}/{character}/{}", "x".repeat(1024));
            let error = import_deny_rule("Read(/secrets/**)", Path::new(&root))
                .unwrap_err()
                .to_string();
            assert!(error.contains("Claude reviewer cannot run here"), "{error}");
            assert!(error.contains(&format!("{character:?}")), "{error}");
            assert!(error.contains("/project/[redacted:github]"), "{error}");
            assert!(!error.contains(secret));
            assert!(error.len() < 640);
        }
    }
}
