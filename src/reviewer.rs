//! One-shot native reviewer launches, with policy owned by seguimi.

use std::{
    collections::BTreeMap,
    future::Future,
    io::Read,
    path::{Path, PathBuf},
    sync::atomic::{AtomicBool, Ordering},
    time::Duration,
};

use claude_wrapper::{Claude, OutputFormat, QueryCommand};
use codex_wrapper::{
    Codex, CodexBuilder, CodexCommand, ExecCommand, ExecResumeCommand, SandboxMode, VersionCommand,
    exec,
};
use serde_json::{Value, json};
use tokio::sync::{Mutex, Semaphore};
use tokio::time::Instant;

use crate::{
    Result,
    config::{Effort, ReviewerPlan, validate_model},
    findings,
    session::{self, Provider},
    state::SessionKey,
};

const OUTPUT_LIMIT: usize = 4 * 1024 * 1024;
const STOP_GRACE: Duration = Duration::from_secs(1);

pub struct Launcher {
    pub slots: Semaphore,
    codex_version: Mutex<Option<(PathBuf, String)>>,
}

impl Launcher {
    pub fn new(capacity: usize) -> Self {
        Self {
            slots: Semaphore::new(capacity),
            codex_version: Mutex::default(),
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
        if turn.resume.is_some_and(|id| !SessionKey::valid_id(id)) {
            return Err("Invalid native reviewer session ID.".into());
        }
        let binary = which::which(plan.provider.name())?;
        let env = child_env(plan.provider, depth);
        let result = match plan.provider {
            Provider::Claude => claude(plan, cwd, &binary, &env, turn, stop).await?,
            Provider::Codex => self.codex(plan, cwd, &binary, &env, turn, stop).await?,
        };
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
        binary: &Path,
        env: &Environment,
        turn: Turn<'_>,
        stop: impl Future<Output = ()> + Send,
    ) -> Result<Reply> {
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
        let cancelled = AtomicBool::new(false);
        let mut stop = std::pin::pin!(async {
            stop.await;
            cancelled.store(true, Ordering::Relaxed);
        });
        let version = self
            .codex_version(cwd, binary, env, turn.deadline, stop.as_mut())
            .await;
        if cancelled.load(Ordering::Relaxed) {
            return Err("Codex review cancelled.".into());
        }
        let config = codex_client(cwd, binary, env)
            .disable("plugins")
            .disable("apps")
            .disable("hooks")
            .disable("multi_agent")
            .config("agents.enabled=false")
            .config(r#"approval_policy="never""#);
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
            // Sandbox is an exec option. Put it before the resume subcommand.
            let mut args = command.args();
            args.splice(1..1, ["--sandbox".into(), "read-only".into()]);
            args
        } else {
            let mut command = ExecCommand::from_stdin(turn.prompt)
                .ignore_user_config()
                .ignore_rules()
                .sandbox(SandboxMode::ReadOnly)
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
                version,
                timed_out: true,
                error: Some("Codex review deadline elapsed before launch.".into()),
                ..Reply::default()
            });
        }
        let client = config.timeout(timeout).output_limit(OUTPUT_LIMIT).build()?;
        let output = exec::run_codex_with_stdin_prompt_cancellable(
            &client,
            args,
            turn.prompt,
            stop.as_mut(),
        )
        .await;

        let mut reply = Reply {
            version,
            ..Reply::default()
        };
        let stdout = match output {
            Ok(output) => output.stdout,
            Err(error) => {
                reply.timed_out = codex_timed_out(&error);
                reply.error = Some(error.to_string());
                if let codex_wrapper::Error::CommandFailed { stdout, .. } = error {
                    stdout
                } else {
                    return Ok(reply);
                }
            }
        };
        let mut completed = false;
        let mut diagnostic = None;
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
                Some("turn.completed") => {
                    completed = true;
                    reply.set_usage(&event["usage"]);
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
        // Exec JSON has no model field on current native builds. Read the
        // bounded tail of the same thread's rollout for its turn context.
        if reply.model.is_none()
            && let Some(id) = reply.session_id.as_deref()
        {
            let id = id.to_owned();
            let lookup = tokio::task::spawn_blocking(move || codex_model(&id));
            reply.model = tokio::time::timeout(Duration::from_millis(250), lookup)
                .await
                .ok()
                .and_then(std::result::Result::ok)
                .flatten();
        }
        Ok(reply)
    }

    async fn codex_version(
        &self,
        cwd: &Path,
        binary: &Path,
        env: &Environment,
        deadline: Instant,
        mut stop: impl Future<Output = ()> + Send + Unpin,
    ) -> Option<String> {
        let limit =
            Duration::from_secs(2).min(deadline.saturating_duration_since(Instant::now()) / 4);
        let mut cached = tokio::select! {
            biased;
            () = &mut stop => return None,
            entry = tokio::time::timeout(limit, self.codex_version.lock()) => entry.ok()?,
        };
        if let Some((path, version)) = &*cached
            && path == binary
        {
            return Some(version.clone());
        }
        let client = codex_client(cwd, binary, env)
            .timeout(limit)
            .termination_grace(Duration::ZERO)
            .output_limit(4096)
            .build()
            .ok()?;
        let output = exec::run_codex_cancellable(&client, VersionCommand::new().args(), &mut stop)
            .await
            .ok()?;
        let version = output.stdout.trim().strip_prefix("codex-cli ")?;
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
    pub prompt: &'a str,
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
    pub input_tokens: Option<u64>,
    pub output_tokens: Option<u64>,
    pub timed_out: bool,
    pub error: Option<String>,
}

impl Reply {
    fn set_usage(&mut self, usage: &Value) {
        self.input_tokens = usage["input_tokens"].as_u64();
        self.output_tokens = usage["output_tokens"].as_u64();
    }

    pub fn provenance(&self, plan: &ReviewerPlan) -> Value {
        let (configured_source, cli_source) = match plan.provider {
            Provider::Claude => ("claude_init", "claude_init"),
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
    binary: &Path,
    env: &Environment,
    turn: Turn<'_>,
    stop: impl Future<Output = ()> + Send,
) -> Result<Reply> {
    let settings = claude_settings(cwd)?;
    let mut command = QueryCommand::new(turn.prompt)
        .prompt_via_stdin(true)
        .output_format(OutputFormat::Json)
        .verbose(true)
        .json_schema(findings::reply_schema().to_string())
        .extra_args([
            "--strict-mcp-config",
            "--mcp-config",
            r#"{"mcpServers":{}}"#,
            "--setting-sources",
            "",
            "--settings",
            &settings,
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
    let client = Claude::builder()
        .binary(binary)
        .working_dir(cwd)
        .clear_env()
        .envs(env)
        .process_group(true)
        .die_with_parent(true)
        .output_limit(OUTPUT_LIMIT)
        .termination_signal(claude_wrapper::TerminationSignal::Interrupt)
        .kill_grace(STOP_GRACE)
        .timeout(turn.deadline.saturating_duration_since(Instant::now()))
        .build()?;
    let output = match command.execute_cancellable(&client, stop).await {
        Ok(output) => output,
        Err(error) => {
            return Ok(Reply {
                timed_out: matches!(error, claude_wrapper::Error::Timeout { .. }),
                error: Some(error.to_string()),
                ..Reply::default()
            });
        }
    };
    let value: Value = serde_json::from_str(&output.stdout)?;
    let records = value
        .as_array()
        .map_or(std::slice::from_ref(&value), Vec::as_slice);
    let mut reply = Reply::default();
    for record in records {
        match (record["type"].as_str(), record["subtype"].as_str()) {
            (Some("system"), Some("init")) if record["parent_tool_use_id"].is_null() => {
                reply.model = record["model"].as_str().map(str::to_owned);
                reply.version = record["claude_code_version"].as_str().map(str::to_owned);
            }
            (Some("result"), _) => {
                reply.session_id = record["session_id"].as_str().map(str::to_owned);
                reply.set_usage(&record["usage"]);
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
        return Err("Claude did not report a completed review and native session ID.".into());
    }
    Ok(reply)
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

fn codex_model(id: &str) -> Option<String> {
    let file = session::find_active(&session::Roots::from_env(), Provider::Codex, id).ok()?;
    let (tail, _) = session::transcript_tail(&file, 512 * 1024).ok()?;
    tail.rsplit(|byte| *byte == b'\n').find_map(|line| {
        let record = serde_json::from_slice::<Value>(line).ok()?;
        (record["type"] == "turn_context")
            .then(|| record["payload"]["model"].as_str().map(str::to_owned))
            .flatten()
    })
}

fn claude_settings(cwd: &Path) -> Result<String> {
    let directory = cwd
        .to_str()
        .ok_or("Claude requires a UTF-8 working directory path.")?;
    if directory.contains(['*', '?', '[', ']', '{', '}', '\\', '(', ')']) {
        return Err(
            "Claude sandbox cannot quote pattern characters in the working directory.".into(),
        );
    }
    #[cfg(unix)]
    // SAFETY: getuid takes no arguments and cannot fail.
    let uid = unsafe { libc::getuid() };
    #[cfg(not(unix))]
    let uid: u32 = return Err("The Claude reviewer sandbox requires Unix.".into());

    Ok(json!({
        "disableAllHooks": true,
        "crossSessionInbound": "refuse",
        "sandbox": {
            "enabled": true,
            "failIfUnavailable": true,
            "allowUnsandboxedCommands": false,
            "autoAllowBashIfSandboxed": true,
            "filesystem": {"denyWrite": [
                "//**",
                format!("/{}/**", directory.trim_end_matches('/')),
                format!("//tmp/claude-{uid}/-*"),
                format!("//private/tmp/claude-{uid}/-*")
            ]},
            "network": {"allowedDomains": [], "allowUnixSockets": [], "allowLocalBinding": false}
        }
    })
    .to_string())
}

type Environment = BTreeMap<String, String>;

fn child_env(provider: Provider, depth: u64) -> Environment {
    let mut vars: Environment = std::env::vars_os()
        .filter_map(|(key, value)| {
            let key = key.into_string().ok()?;
            let value = value.into_string().ok()?;
            let auth = match provider {
                Provider::Claude => CLAUDE_AUTH.contains(&key.as_str()),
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
