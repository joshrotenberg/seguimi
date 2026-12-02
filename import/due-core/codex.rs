use std::{
    collections::VecDeque,
    future::Future,
    io::ErrorKind as IoErrorKind,
    path::{Path, PathBuf},
    pin::Pin,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, SystemTime},
};

use codex_wrapper::{
    Codex, CodexBuilder, CodexCommand, Error, ExecCommand, ExecResumeCommand, JsonLineEvent,
    QueryResult, TerminationSignal, TokenUsage, VersionCommand, exec::run_codex_cancellable,
};

use super::{
    ActivityKind, ActivityStatus, Context, Progress, RunOptions, access, cleanup, output, rollout,
};
use crate::{
    result::{CliProvenance, ErrorKind, RunError, RunResult, Usage},
    types::Provider,
};

enum Turn {
    Fresh(ExecCommand),
    Resume(ExecResumeCommand),
}

impl Turn {
    fn new(run: &RunOptions, prompt: &str, output_path: &str, schema_path: Option<&str>) -> Self {
        // The wrapper has separate typed builders because native exec/resume
        // accept different option sets. Keep that distinction at this boundary.
        let extra_args = access::codex_args(run.access, run.net, &run.native_args);
        if let Some(id) = &run.resume {
            let mut command = ExecResumeCommand::from_stdin(prompt)
                .session_id(id)
                .json()
                .output_last_message(output_path);
            if let Some(model) = &run.model {
                command = command.model(model);
            }
            if let Some(effort) = run.effort {
                command = command.config(format!("model_reasoning_effort=\"{}\"", effort.as_str()));
            }
            if let Some(path) = schema_path {
                command = command.output_schema(path);
            }
            Self::Resume(command.extra_args(extra_args))
        } else {
            let mut command = ExecCommand::from_stdin(prompt)
                .json()
                .output_last_message(output_path);
            if let Some(model) = &run.model {
                command = command.model(model);
            }
            if let Some(effort) = run.effort {
                command = command.config(format!("model_reasoning_effort=\"{}\"", effort.as_str()));
            }
            if run.ephemeral {
                command = command.ephemeral();
            }
            if let Some(path) = schema_path {
                command = command.output_schema(path);
            }
            Self::Fresh(command.extra_args(extra_args))
        }
    }

    fn args(&self) -> Vec<String> {
        match self {
            Self::Fresh(cmd) => cmd.args(),
            Self::Resume(cmd) => cmd.args(),
        }
    }

    // App Server adds larger native error variants; keep the run adapter unchanged.
    #[cfg_attr(feature = "resident", allow(clippy::result_large_err))]
    async fn execute<C>(
        &self,
        client: &Codex,
        cancel: C,
    ) -> codex_wrapper::Result<codex_wrapper::exec::CommandOutput>
    where
        C: Future<Output = ()> + Send,
    {
        match self {
            Self::Fresh(cmd) => cmd.execute_cancellable(client, cancel).await,
            Self::Resume(cmd) => cmd.execute_cancellable(client, cancel).await,
        }
    }

    #[cfg_attr(feature = "resident", allow(clippy::result_large_err))]
    async fn stream<C, F>(&self, client: &Codex, cancel: C, handler: F) -> codex_wrapper::Result<()>
    where
        C: Future<Output = ()> + Send,
        F: FnMut(JsonLineEvent),
    {
        match self {
            Self::Fresh(cmd) => cmd.stream_cancellable(client, cancel, handler).await,
            Self::Resume(cmd) => cmd.stream_cancellable(client, cancel, handler).await,
        }
    }
}

pub async fn execute<C>(
    run: &RunOptions,
    context: &Context,
    prompt: &str,
    progress: &Progress,
    cancel: C,
) -> RunResult
where
    C: Future<Output = ()> + Send,
{
    // A private per-run directory keeps concurrent invocations independent and
    // distinguishes an absent final message from an intentionally empty one.
    let temporary = match tempfile::Builder::new().prefix("due-").tempdir() {
        Ok(dir) => dir,
        Err(error) => {
            return RunResult::new(Provider::Codex)
                .fail(RunError::io("create final-message directory", error));
        }
    };
    let output_path = temporary.path().join("final-message.txt");
    let Some(path) = output_path.to_str() else {
        return RunResult::new(Provider::Codex).fail(RunError::invalid(
            "Codex requires a UTF-8 temporary directory path",
        ));
    };
    let command = Turn::new(
        run,
        prompt,
        path,
        context.schema.as_ref().map(|schema| schema.path()),
    );
    if run.dry_run {
        return RunResult::planned(Provider::Codex, context.invocation(command.args(), prompt));
    }
    let mut cancel = std::pin::pin!(cancel);
    let report = progress.enabled();
    let cancelled = || {
        let error = Error::Cancelled { grace_seconds: 0 };
        if report {
            StreamState::default().fail(error, &output_path)
        } else {
            failure(error, &output_path)
        }
    };
    let Some(cli) = cli_version(context, run.timeout, cancel.as_mut()).await else {
        return cancelled();
    };
    let rollout = mark_rollout(run, context).await;
    let mut builder = client_builder(context)
        .output_limit(output::STREAM_LIMIT)
        // The CLI owns tool groups that a forced provider-group kill cannot
        // reach. Give its interrupt handler a bounded chance to clean them up.
        .termination_signal(TerminationSignal::Interrupt)
        .termination_grace(super::stop_grace());
    let Some(start) = crate::start::Start::begin_unless(cancel.as_mut()).await else {
        return cancelled();
    };
    let spawned = Arc::new(AtomicBool::new(false));
    let monitor = Arc::new(cleanup::Monitor::default());
    builder = builder.on_spawn(Arc::new({
        let progress = progress.clone();
        let spawned = spawned.clone();
        let monitor = monitor.clone();
        move |info| {
            spawned.store(true, Ordering::Relaxed);
            monitor.started(info.pid, info.pgid);
            start.done();
            if report {
                progress.spawned(info.pid, info.pgid);
            }
        }
    }));
    let client = match builder.build() {
        Ok(client) => client,
        Err(error) => return failure(error, &output_path),
    };
    let mut timed_out = None;
    let stop = monitor.stop(cancel, run.timeout, &mut timed_out);
    let (mut result, turn_started) = if report {
        let mut state = StreamState::default();
        let outcome = command
            .stream(&client, stop, |event| state.observe(event, progress))
            .await;
        let turn_started = state.turn_started;
        // The streaming API discards successful stderr. Failed processes still
        // carry diagnostics in their error; the default buffered path is unchanged.
        let result = match outcome {
            Ok(()) => state.finish(&output_path, run.resume.as_deref()),
            Err(error) => state.fail(restore_timeout(error, timed_out), &output_path),
        };
        (result, turn_started)
    } else {
        match command.execute(&client, stop).await {
            Ok(output) => {
                let mut result = parse(&output.stdout, &output_path, run.resume.as_deref());
                result.diagnostics = super::output::diagnostic(&output.stderr);
                (result, turn_started_in(&output.stdout))
            }
            Err(error) => {
                // Cancellation and timeout keep no stdout, so no turn is known.
                let turn_started = match &error {
                    Error::CommandFailed { stdout, .. } => turn_started_in(stdout),
                    _ => false,
                };
                (
                    failure(restore_timeout(error, timed_out), &output_path),
                    turn_started,
                )
            }
        }
    };
    monitor.finish(&mut result, progress).await;
    if spawned.load(Ordering::Relaxed) {
        result.provenance.cli = cli;
    }
    if !turn_started {
        // A run that failed before its turn, for example on the thread's
        // writer lock, wrote no turn_context of its own.
        return result;
    }
    configure(result, rollout, run.resume.as_deref()).await
}

fn restore_timeout(error: Error, timed_out: Option<u64>) -> Error {
    match (error, timed_out) {
        (Error::Cancelled { .. }, Some(timeout_seconds)) => Error::Timeout { timeout_seconds },
        (Error::CleanupFailed { reason, cleanup }, Some(timeout_seconds))
            if matches!(*reason, Error::Cancelled { .. }) =>
        {
            Error::CleanupFailed {
                reason: Box::new(Error::Timeout { timeout_seconds }),
                cleanup,
            }
        }
        (error, _) => error,
    }
}

fn client_builder(context: &Context) -> CodexBuilder {
    let mut builder = Codex::builder()
        // Spawn on a long-lived runtime thread for the Linux parent-death signal.
        .die_with_parent(true)
        .binary(&context.binary)
        .working_dir(&context.cwd);
    if let Some(vars) = &context.filtered_vars {
        builder.clear_env().envs(vars)
    } else {
        builder = builder.envs(&context.env_changes.set);
        for name in &context.env_changes.removed {
            builder = builder.env_remove(name);
        }
        builder
    }
}

#[derive(PartialEq, Eq)]
struct ExecutableIdentity {
    path: PathBuf,
    size: u64,
    modified: SystemTime,
    #[cfg(unix)]
    device: u64,
    #[cfg(unix)]
    inode: u64,
}

impl ExecutableIdentity {
    fn read(path: &Path) -> std::io::Result<Self> {
        #[cfg(unix)]
        use std::os::unix::fs::MetadataExt;

        // Follow symlinks so replacing the executable behind one invalidates the entry.
        let metadata = std::fs::metadata(path)?;
        Ok(Self {
            path: path.to_owned(),
            size: metadata.len(),
            modified: metadata.modified()?,
            #[cfg(unix)]
            device: metadata.dev(),
            #[cfg(unix)]
            inode: metadata.ino(),
        })
    }
}

type VersionEntry = Arc<tokio::sync::Mutex<Option<CliProvenance>>>;
static VERSION_CACHE: Mutex<VecDeque<(ExecutableIdentity, VersionEntry)>> =
    Mutex::new(VecDeque::new());
const VERSION_CACHE_CAPACITY: usize = 8;

fn version_entry(identity: ExecutableIdentity) -> VersionEntry {
    let mut cache = VERSION_CACHE.lock().unwrap();
    let entry = if let Some(index) = cache.iter().position(|(key, _)| *key == identity) {
        cache.remove(index).expect("matching cache entry")
    } else {
        if cache.len() == VERSION_CACHE_CAPACITY {
            cache.pop_front();
        }
        (identity, VersionEntry::default())
    };
    let value = entry.1.clone();
    cache.push_back(entry);
    value
}

/// Probe failure yields empty evidence. None means the run itself was cancelled.
async fn cli_version<C>(
    context: &Context,
    timeout: Option<Duration>,
    mut cancel: Pin<&mut C>,
) -> Option<CliProvenance>
where
    C: Future<Output = ()> + Send,
{
    let maximum = Duration::from_secs(5);
    let limit = timeout.map_or(maximum, |timeout| maximum.min(timeout / 4));
    let Ok(identity) = ExecutableIdentity::read(&context.binary) else {
        return probe_version(context, limit, cancel).await;
    };
    let entry = version_entry(identity);
    // Concurrent callers share the probe for this executable. A caller with a
    // shorter budget can proceed while another caller's probe is still running.
    let value = tokio::select! {
        biased;
        () = cancel.as_mut() => return None,
        value = tokio::time::timeout(limit, entry.lock()) => value,
    };
    let Ok(mut value) = value else {
        return Some(CliProvenance::default());
    };
    if let Some(cli) = &*value {
        return Some(cli.clone());
    }
    if limit.is_zero() {
        return Some(CliProvenance::default());
    }
    let cli = probe_version(context, limit, cancel).await?;
    // Cache only a version. A failed or slow probe is retried on the next run.
    if cli.version.is_some() {
        *value = Some(cli.clone());
    }
    Some(cli)
}

async fn probe_version<C>(
    context: &Context,
    limit: Duration,
    mut cancel: Pin<&mut C>,
) -> Option<CliProvenance>
where
    C: Future<Output = ()> + Send,
{
    if limit.is_zero() {
        return Some(CliProvenance::default());
    }
    let start = crate::start::Start::begin_unless(cancel.as_mut()).await?;
    // The wrapper owns the process group, closes stdin and reaps the child.
    // No grace period is needed for a version command.
    let client = client_builder(context)
        .timeout(limit)
        .termination_grace(Duration::ZERO)
        .output_limit(4096)
        .on_spawn(Arc::new(move |_| start.done()))
        .build();
    let Ok(client) = client else {
        return Some(CliProvenance::default());
    };
    match run_codex_cancellable(&client, VersionCommand::new().args(), cancel).await {
        Ok(output) => Some(super::provenance::codex_version(&output.stdout)),
        Err(Error::Cancelled { .. }) => None,
        Err(Error::CleanupFailed { reason, .. }) if matches!(*reason, Error::Cancelled { .. }) => {
            None
        }
        Err(_) => Some(CliProvenance::default()),
    }
}

/// Native events that exist only once the run's turn has started.
fn starts_turn(event: &JsonLineEvent) -> bool {
    matches!(
        event.event_type.as_str(),
        "turn.started"
            | "turn.completed"
            | "turn.failed"
            | "item.started"
            | "item.updated"
            | "item.completed"
    )
}

/// Whether buffered native output shows the run's turn starting.
fn turn_started_in(stdout: &str) -> bool {
    stdout
        .lines()
        .filter(|line| line.trim_start().starts_with('{'))
        .filter_map(|line| serde_json::from_str::<JsonLineEvent>(line).ok())
        .any(|event| starts_turn(&event))
}

/// Where to find this run's turn_context. A fresh rollout holds only this
/// run. A resumed one must be found before launch, or none of its records can
/// be attributed to the run. Ephemeral runs write no rollout.
async fn mark_rollout(run: &RunOptions, context: &Context) -> Option<rollout::Mark> {
    if run.ephemeral {
        return None;
    }
    let home = context.codex_home.clone()?;
    let Some(id) = run.resume.clone() else {
        return Some(rollout::Mark::fresh(home));
    };
    rollout::blocking(rollout::DEADLINE, move || rollout::Mark::resumed(home, &id))
        .await
        .flatten()
}

/// Record the model and effort from the turn_context of the run's turn,
/// whatever the outcome, once the process has settled. A lookup that misses
/// its deadline leaves them unknown.
async fn configure(
    mut result: RunResult,
    rollout: Option<rollout::Mark>,
    requested: Option<&str>,
) -> RunResult {
    let Some(mark) = rollout else {
        return result;
    };
    let Some(id) = requested
        .map(str::to_owned)
        .or_else(|| result.session_id.clone())
    else {
        return result;
    };
    if let Some(configured) =
        rollout::blocking(rollout::DEADLINE, move || mark.configured(&id)).await
    {
        result.provenance.configured = configured;
    }
    result
}

#[derive(Default)]
struct StreamState {
    identity: Identity,
    usage: Option<TokenUsage>,
    completed: bool,
    // The run's turn started; only then can a rollout record belong to it.
    turn_started: bool,
    terminal_error: Option<RunError>,
    // Keep only the latest message for a partial failed response, never the
    // event history or tool contents. Successful text comes from the final file.
    last_assistant: String,
}

#[derive(Default)]
struct Identity {
    thread_id: Option<String>,
    fallback_id: Option<String>,
    conflict: Option<(String, String)>,
}

impl Identity {
    fn observe<'a>(&mut self, event: &'a JsonLineEvent) -> Option<&'a str> {
        let thread = (event.event_type == "thread.started")
            .then(|| event.thread_id())
            .flatten()
            .filter(|id| !id.is_empty());
        let fallback = event.session_id().filter(|id| !id.is_empty());
        let mut first = self.thread_id.as_deref().or(self.fallback_id.as_deref());
        for id in [thread, fallback].into_iter().flatten() {
            if let Some(first) = first
                && !first.eq_ignore_ascii_case(id)
                && self.conflict.is_none()
            {
                self.conflict = Some((first.to_owned(), id.to_owned()));
            }
            first = first.or(Some(id));
        }
        if self.thread_id.is_none() {
            self.thread_id = thread.map(str::to_owned);
        }
        if self.fallback_id.is_none() {
            self.fallback_id = fallback.map(str::to_owned);
        }
        thread.or(fallback)
    }

    fn observed(&self) -> Option<String> {
        self.thread_id.clone().or_else(|| self.fallback_id.clone())
    }

    fn error(&self, requested: Option<&str>) -> Option<RunError> {
        if let Some((first, next)) = &self.conflict {
            return Some(RunError::protocol(format!(
                "Codex reported conflicting session IDs: {first} and {next}"
            )));
        }
        let requested = requested?;
        match self.thread_id.as_deref() {
            Some(id) if id.eq_ignore_ascii_case(requested) => None,
            Some(id) => Some(RunError::protocol(format!(
                "Codex resumed thread {id} instead of requested thread {requested}"
            ))),
            None => Some(RunError::protocol(format!(
                "Codex did not emit a nonempty thread.started thread_id for requested thread {requested}"
            ))),
        }
    }
}

impl StreamState {
    fn observe(&mut self, event: JsonLineEvent, progress: &Progress) {
        let previous = self.identity.observed();
        if let Some(id) = self.identity.observe(&event)
            && previous.is_none()
        {
            progress.session(id);
        }
        self.turn_started |= starts_turn(&event);
        match event.event_type.as_str() {
            "turn.started" => progress.phase("turn_started"),
            "turn.completed" => {
                self.completed = true;
                self.usage = event.usage();
                progress.phase("turn_completed");
            }
            "turn.failed" => {
                self.terminal_error = Some(terminal_error(&event));
                progress.phase("turn_failed");
            }
            "error" => progress.phase("provider_error"),
            "item.started" | "item.updated" | "item.completed"
                if event.item_type() == Some("error") =>
            {
                // A native error item is a diagnostic, not an activity, and does
                // not decide the turn outcome. Only turn.failed does that.
                // Report completion only, just as assistant messages do. No
                // item history or raw diagnostic content needs to be retained.
                if event.event_type == "item.completed" {
                    progress.phase("provider_error");
                }
            }
            "item.started" | "item.updated" | "item.completed" => {
                emit_activity(&event, progress);
                if let Some(text) = event.agent_message_text() {
                    progress.assistant(text.len(), assistant_detail(&event));
                    self.last_assistant = text;
                }
            }
            _ => (),
        }
    }

    fn finish(self, output_path: &Path, requested: Option<&str>) -> RunResult {
        let mut result = RunResult {
            text: self.last_assistant,
            session_id: self.identity.observed(),
            usage: self.usage.map(normalize_usage),
            ..RunResult::new(Provider::Codex)
        };
        if let Some(error) = self.terminal_error {
            result.text = output::final_message(output_path)
                .map(normalize_final_newline)
                .unwrap_or(result.text);
            if let Some(conflict) = self.identity.error(None) {
                return result.fail(conflict);
            }
            return result.fail(error);
        }
        if !self.completed {
            return result.fail(RunError::protocol("Codex did not emit turn.completed"));
        }
        match output::final_message(output_path) {
            Ok(text) => result.text = normalize_final_newline(text),
            Err(error) => {
                return result.fail(RunError::protocol(format!(
                    "Codex did not produce a readable final-message file: {error}"
                )));
            }
        }
        if let Some(error) = self.identity.error(requested) {
            return result.fail(error);
        }
        result
    }

    fn fail(self, error: Error, output_path: &Path) -> RunResult {
        let terminal_failed = self.terminal_error.is_some();
        let mut result = self.finish(output_path, None);
        let mut process = match error {
            Error::Json { source, .. } => RunResult::new(Provider::Codex)
                .fail(RunError::protocol(format!("invalid Codex JSONL: {source}"))),
            other => failure(other, output_path),
        };
        result.diagnostics = output::diagnostic(&process.diagnostics);
        let error = process
            .error
            .take()
            .expect("process failure carries an error");
        if terminal_failed && error.kind == ErrorKind::Provider {
            // Streaming errors have no stdout. Preserve the terminal event's
            // explanation and partial result while adding the process exit code.
            result.error.as_mut().unwrap().provider_exit_code = error.provider_exit_code;
            result
        } else {
            // Cancellation, timeout, and transport errors override an earlier
            // native terminal event only after the wrapper has settled cleanup.
            result.fail(error)
        }
    }
}

// Detail must use explicit user-facing text fields, independently of the
// wrapper's permissive final-message compatibility fallback.
fn assistant_detail(event: &JsonLineEvent) -> Option<&str> {
    if event.item_type() != Some("agent_message") {
        return None;
    }
    let item = event.extra.get("item")?;
    item.get("text")
        .and_then(serde_json::Value::as_str)
        .or_else(|| {
            item.get("content")?.as_array()?.iter().find_map(|block| {
                (block.get("type").and_then(serde_json::Value::as_str) == Some("text"))
                    .then(|| block.get("text").and_then(serde_json::Value::as_str))
                    .flatten()
            })
        })
}

fn activity_kind(item_type: &str) -> Option<ActivityKind> {
    Some(match item_type {
        // These are assistant content, not tools or observable actions.
        "agent_message" | "reasoning" => return None,
        // Native diagnostics are reported as provider_error phases instead.
        "error" => return None,
        "command_execution" => ActivityKind::Command,
        "file_change" => ActivityKind::FileChange,
        "mcp_tool_call" => ActivityKind::McpCall,
        "web_search" => ActivityKind::WebSearch,
        "todo_list" | "plan" => ActivityKind::PlanUpdate,
        "status_update" => ActivityKind::StatusUpdate,
        _ => ActivityKind::Unknown,
    })
}

fn activity_status(item: &serde_json::Value) -> ActivityStatus {
    match (
        item.get("status").and_then(serde_json::Value::as_str),
        item.get("exit_code").and_then(serde_json::Value::as_i64),
    ) {
        (Some("cancelled"), _) => ActivityStatus::Cancelled,
        (_, Some(code)) if code != 0 => ActivityStatus::Failed,
        (Some("failed"), _) => ActivityStatus::Failed,
        (Some("completed" | "succeeded"), _) | (_, Some(0)) => ActivityStatus::Succeeded,
        _ => ActivityStatus::Unknown,
    }
}

fn emit_activity(event: &JsonLineEvent, progress: &Progress) {
    if !matches!(event.event_type.as_str(), "item.started" | "item.completed") {
        return;
    }
    let Some(item_type) = event.item_type() else {
        return;
    };
    let Some(kind) = activity_kind(item_type) else {
        return;
    };
    let Some(item) = event.extra.get("item") else {
        return;
    };
    let id = item.get("id").and_then(serde_json::Value::as_str);
    // Keep tool names static: native command text, MCP identifiers, search
    // queries, paths, and unfamiliar item type strings never enter the trace.
    let tool = match item_type {
        "command_execution" => Some("command_execution"),
        "mcp_tool_call" => Some("mcp_tool_call"),
        _ => None,
    };
    let detail = if progress.detail_enabled() {
        match item_type {
            "command_execution" => item.get("command").and_then(serde_json::Value::as_str),
            "file_change" => item
                .pointer("/changes/0/path")
                .and_then(serde_json::Value::as_str),
            "mcp_tool_call" => item.get("tool").and_then(serde_json::Value::as_str),
            _ => None,
        }
    } else {
        None
    };
    if event.event_type == "item.started" {
        progress.activity_started(id, kind, tool, detail);
    } else {
        progress.activity_completed(id, kind, activity_status(item), tool, detail);
    }
}

fn normalize_usage(usage: TokenUsage) -> Usage {
    Usage {
        input_tokens: usage.input_tokens,
        cached_input_tokens: usage.cached_input_tokens,
        cache_write_input_tokens: usage.cache_write_input_tokens,
        output_tokens: usage.output_tokens,
        reasoning_output_tokens: usage.reasoning_output_tokens,
        total_tokens: usage.total_tokens,
    }
}

fn parse(stdout: &str, output_path: &Path, requested: Option<&str>) -> RunResult {
    let mut events = Vec::new();
    let mut protocol_error = None;
    for (index, line) in stdout.lines().enumerate() {
        // Match the wrapper's streaming admission policy. Non-object lines are
        // diagnostics, not events, and are outside trace completeness accounting.
        if !line.trim_start().starts_with('{') {
            continue;
        }
        match serde_json::from_str::<JsonLineEvent>(line) {
            Ok(event) => events.push(event),
            Err(error) => {
                protocol_error = Some(RunError::protocol(format!(
                    "invalid Codex JSONL on line {}: {error}",
                    index + 1
                )));
                break;
            }
        }
    }
    let mut result = parse_events(events, output_path, requested);
    if let Some(error) = protocol_error {
        // A prior terminal success cannot hide a rejected record. Only the
        // accepted prefix contributes response data.
        result = result.fail(error);
    }
    result
}

fn parse_events(
    events: Vec<JsonLineEvent>,
    output_path: &Path,
    requested: Option<&str>,
) -> RunResult {
    let query = QueryResult::from_events(events);
    let mut identity = Identity::default();
    for event in &query.events {
        identity.observe(event);
    }
    let mut result = RunResult {
        // Retain the last received assistant message even if the turn stops
        // before its terminal event. Success still requires the final file.
        text: query
            .events
            .iter()
            .rev()
            .find_map(JsonLineEvent::agent_message_text)
            .unwrap_or_default(),
        session_id: identity.observed(),
        usage: query.usage.map(|usage| Usage {
            input_tokens: usage.input_tokens,
            cached_input_tokens: usage.cached_input_tokens,
            cache_write_input_tokens: usage.cache_write_input_tokens,
            output_tokens: usage.output_tokens,
            reasoning_output_tokens: usage.reasoning_output_tokens,
            total_tokens: usage.total_tokens,
        }),
        ..RunResult::new(Provider::Codex)
    };
    if let Some(failed) = query
        .events
        .iter()
        .rev()
        .find(|event| event.is_turn_failed())
    {
        // Preserve useful partial text in JSON, but never print it as a successful
        // text-mode answer. Native failures may not write the final-message file.
        result.text = output::final_message(output_path)
            .map(normalize_final_newline)
            .unwrap_or(result.text);
        if let Some(conflict) = identity.error(None) {
            return result.fail(conflict);
        }
        return result.fail(terminal_error(failed));
    }
    if !query.events.iter().any(JsonLineEvent::is_turn_completed) {
        return result.fail(RunError::protocol("Codex did not emit turn.completed"));
    }
    match output::final_message(output_path) {
        Ok(text) => result.text = normalize_final_newline(text),
        Err(error) => {
            return result.fail(RunError::protocol(format!(
                "Codex did not produce a readable final-message file: {error}"
            )));
        }
    }
    if let Some(error) = identity.error(requested) {
        return result.fail(error);
    }
    result
}

fn normalize_final_newline(mut text: String) -> String {
    // The CLI's output file adds a line terminator. Leave other whitespace alone.
    if text.ends_with('\n') {
        text.pop();
        if text.ends_with('\r') {
            text.pop();
        }
    }
    text
}

fn terminal_error(event: &JsonLineEvent) -> RunError {
    // This machine-readable code is captured by the pinned wrapper. Unknown
    // API codes and prose (including rollout-budget text) stay provider errors.
    let kind = match event
        .turn_failure_api_error()
        .and_then(|failure| failure.code)
        .as_deref()
    {
        Some("invalid_json_schema") => ErrorKind::Configuration,
        _ => ErrorKind::Provider,
    };
    RunError::new(
        kind,
        event
            .turn_failure_message()
            .unwrap_or("Codex reported a failed turn"),
    )
}

fn has_failed_turn_identity_conflict(stdout: &str, parsed: &RunResult) -> bool {
    let mut identity = Identity::default();
    let mut turn_failed = false;
    for line in stdout.lines() {
        // Match parse(): non-object lines are diagnostics, not admitted events.
        if !line.trim_start().starts_with('{') {
            continue;
        }
        let Ok(event) = serde_json::from_str::<JsonLineEvent>(line) else {
            return false;
        };
        turn_failed |= event.is_turn_failed();
        identity.observe(&event);
    }
    turn_failed
        && identity.conflict.is_some()
        && parsed
            .error
            .as_ref()
            .is_some_and(|error| error.kind == ErrorKind::Protocol)
}

fn failure(error: Error, output_path: &Path) -> RunResult {
    let mut result = RunResult::new(Provider::Codex);
    let failure = match error {
        Error::CommandFailed {
            exit_code,
            stdout,
            stderr,
            ..
        } => {
            let parsed = parse(&stdout, output_path, None);
            if !has_failed_turn_identity_conflict(&stdout, &parsed)
                && matches!(
                    parsed.error.as_ref().map(|error| error.kind),
                    Some(ErrorKind::Protocol)
                )
            {
                // A failed process can stop before its terminal event or final
                // file. Preserve observed text and metadata while reporting the
                // actual process failure, just as the streaming path does.
                result.text = parsed.text;
                result.session_id = parsed.session_id;
                result.usage = parsed.usage;
            } else {
                result = parsed;
            }
            result.diagnostics = output::diagnostic(&stderr);
            result
                .error
                .take()
                .unwrap_or_else(|| {
                    let message = if result.diagnostics.trim().is_empty() {
                        format!("Codex exited with status {exit_code}")
                    } else {
                        result.diagnostics.trim().to_owned()
                    };
                    RunError::new(ErrorKind::Provider, message)
                })
                .with_exit_code(exit_code)
        }
        Error::Auth {
            message, exit_code, ..
        } => RunError::new(ErrorKind::Authentication, message).with_exit_code(exit_code),
        Error::Config {
            message, exit_code, ..
        }
        | Error::NotTrustedDirectory {
            message, exit_code, ..
        } => RunError::new(ErrorKind::Configuration, message).with_exit_code(exit_code),
        Error::SessionNotFound {
            message, exit_code, ..
        } => RunError::new(ErrorKind::SessionNotFound, message).with_exit_code(exit_code),
        Error::NotFound => RunError::new(ErrorKind::NotFound, "codex was not found on PATH"),
        Error::Timeout { timeout_seconds } => RunError::new(
            ErrorKind::Timeout,
            format!("Codex exceeded its execution timeout ({timeout_seconds}s)"),
        ),
        Error::Cancelled { .. } => RunError::new(ErrorKind::Cancelled, "Codex run cancelled"),
        Error::OutputLimitExceeded {
            stream,
            limit_bytes,
        } => RunError::new(
            ErrorKind::Protocol,
            format!("Codex {stream} exceeded the {limit_bytes}-byte captured stream limit"),
        ),
        Error::Io { source, .. } if source.kind() == IoErrorKind::NotFound => {
            RunError::new(ErrorKind::NotFound, source.to_string())
        }
        Error::Io { source, .. } => RunError::io("Codex process I/O", source),
        other => RunError::new(ErrorKind::Provider, other.to_string()),
    };
    result.fail(failure)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn schema_path_is_forwarded_for_fresh_and_resumed_turns() {
        for resume in [false, true] {
            let mut run = RunOptions::new(Provider::Codex);
            run.resume = resume.then(|| "thread-1".into());
            let command = Turn::new(&run, "prompt", "/tmp/final-message", Some("/tmp/schema"));
            let argv = command.args();
            let schema = argv
                .iter()
                .position(|arg| arg == "--output-schema")
                .unwrap();
            assert_eq!(argv[schema + 1], "/tmp/schema");
            assert_eq!(argv.last().unwrap(), "-");
            if resume {
                let session = argv.iter().position(|arg| arg == "thread-1").unwrap();
                assert!(schema < session);
            }
            assert!(
                !Turn::new(&run, "prompt", "/tmp/final-message", None)
                    .args()
                    .iter()
                    .any(|arg| arg == "--output-schema")
            );
        }
    }

    #[test]
    fn only_turn_events_show_that_the_run_started_a_turn() {
        assert!(!turn_started_in(""));
        assert!(!turn_started_in(concat!(
            "{\"type\":\"thread.started\",\"thread_id\":\"t\"}\n",
            "{\"type\":\"error\",\"message\":\"thread is held by another writer\"}\n",
            "not json, turn.started\n",
        )));
        for event in [
            "turn.started",
            "turn.completed",
            "turn.failed",
            "item.started",
            "item.updated",
            "item.completed",
        ] {
            let stdout = format!("{{\"type\":\"thread.started\"}}\n{{\"type\":\"{event}\"}}\n");
            assert!(turn_started_in(&stdout), "{event}");
            let mut state = StreamState::default();
            for line in stdout.lines() {
                state.observe(
                    serde_json::from_str(line).unwrap(),
                    &(Arc::new(()) as Progress),
                );
            }
            assert!(state.turn_started, "{event}");
        }
    }

    #[test]
    fn native_activity_kinds_do_not_treat_assistant_content_as_activity() {
        for (native, expected) in [
            ("command_execution", ActivityKind::Command),
            ("file_change", ActivityKind::FileChange),
            ("mcp_tool_call", ActivityKind::McpCall),
            ("web_search", ActivityKind::WebSearch),
            ("todo_list", ActivityKind::PlanUpdate),
            ("plan", ActivityKind::PlanUpdate),
            ("status_update", ActivityKind::StatusUpdate),
            ("future_native_item", ActivityKind::Unknown),
        ] {
            assert_eq!(activity_kind(native), Some(expected));
        }
        assert_eq!(activity_kind("agent_message"), None);
        assert_eq!(activity_kind("reasoning"), None);
        assert_eq!(activity_kind("error"), None);
    }

    #[test]
    fn native_error_items_are_diagnostics_that_keep_turn_outcomes() {
        use serde_json::json;
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("final-message.txt");
        let diagnostic = |kind: &str, id: &str| {
            serde_json::from_value::<JsonLineEvent>(json!({
                "type":kind,
                "item":{"id":id,"type":"error","message":"SECRET_DIAGNOSTIC_MESSAGE"}
            }))
            .unwrap()
        };
        for failed in [false, true] {
            let mut state = StreamState::default();
            let mut events = vec![diagnostic("item.completed", "item_0")];
            for kind in ["item.started", "item.updated", "item.completed"] {
                events.push(diagnostic(kind, "item_1"));
            }
            events.push(serde_json::from_value(json!({"type":"turn.started"})).unwrap());
            events.push(
                serde_json::from_value(if failed {
                    json!({"type":"turn.failed","error":{"message":"native terminal failure"}})
                } else {
                    json!({"type":"turn.completed"})
                })
                .unwrap(),
            );
            for event in events {
                state.observe(event, &(Arc::new(()) as Progress));
            }
            assert!(state.last_assistant.is_empty());
            std::fs::write(&path, "final answer\n").unwrap();
            let result = state.finish(&path, None);
            if failed {
                let error = result.error.unwrap();
                assert_eq!(error.kind, ErrorKind::Provider);
                assert_eq!(error.message, "native terminal failure");
            } else {
                assert!(result.error.is_none());
                assert_eq!(result.text, "final answer");
            }
        }
    }

    #[test]
    fn activity_completion_requires_native_outcome_evidence() {
        use serde_json::json;
        for (item, expected) in [
            (json!({}), ActivityStatus::Unknown),
            (json!({"status":"in_progress"}), ActivityStatus::Unknown),
            (json!({"status":"future_status"}), ActivityStatus::Unknown),
            (json!({"exit_code":"0"}), ActivityStatus::Unknown),
            (json!({"exit_code":0}), ActivityStatus::Succeeded),
            (json!({"status":"completed"}), ActivityStatus::Succeeded),
            (json!({"status":"succeeded"}), ActivityStatus::Succeeded),
            (
                json!({"status":"failed","exit_code":0}),
                ActivityStatus::Failed,
            ),
            (
                json!({"status":"completed","exit_code":1}),
                ActivityStatus::Failed,
            ),
            (
                json!({"status":"cancelled","exit_code":1}),
                ActivityStatus::Cancelled,
            ),
        ] {
            assert_eq!(activity_status(&item), expected);
        }
    }

    #[test]
    fn typed_wrapper_errors_preserve_common_categories_and_exit_codes() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("not-written.txt");
        for (error, expected) in [
            (
                Error::Auth {
                    message: "login required".into(),
                    command: "unused".into(),
                    exit_code: 7,
                    working_dir: None,
                },
                ErrorKind::Authentication,
            ),
            (
                Error::Config {
                    message: "invalid config".into(),
                    command: "unused".into(),
                    exit_code: 7,
                    working_dir: None,
                },
                ErrorKind::Configuration,
            ),
            (
                Error::NotTrustedDirectory {
                    message: "directory not trusted".into(),
                    command: "unused".into(),
                    exit_code: 7,
                    working_dir: None,
                },
                ErrorKind::Configuration,
            ),
            (
                Error::SessionNotFound {
                    message: "session does not exist".into(),
                    command: "unused".into(),
                    exit_code: 7,
                    working_dir: None,
                },
                ErrorKind::SessionNotFound,
            ),
        ] {
            let error = failure(error, &path).error.unwrap();
            assert_eq!(error.kind, expected);
            assert_eq!(error.provider_exit_code, Some(7));
            assert_eq!(error.exit_code(), 1);
        }
    }

    #[test]
    fn only_verified_terminal_codes_are_classified_across_execution_modes() {
        use serde_json::json;
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("not-written.txt");
        for (code, expected) in [
            ("invalid_json_schema", ErrorKind::Configuration),
            ("future_schema_error", ErrorKind::Provider),
        ] {
            let message = json!({
                "type":"error",
                "error":{"type":"invalid_request_error","code":code},
                "status":400
            })
            .to_string();
            let event: JsonLineEvent = serde_json::from_value(json!({
                "type":"turn.failed", "error":{"message":message}
            }))
            .unwrap();
            assert_eq!(terminal_error(&event).kind, expected);
            let stdout = serde_json::to_string(&event).unwrap();
            let buffered = failure(
                Error::CommandFailed {
                    command: "unused".into(),
                    exit_code: 9,
                    stdout,
                    stderr: String::new(),
                    working_dir: None,
                },
                &path,
            );
            let mut state = StreamState::default();
            state.observe(event, &(Arc::new(()) as Progress));
            let streamed = state.fail(
                Error::CommandFailed {
                    command: "unused".into(),
                    exit_code: 9,
                    stdout: String::new(),
                    stderr: String::new(),
                    working_dir: None,
                },
                &path,
            );
            for result in [buffered, streamed] {
                let error = result.error.unwrap();
                assert_eq!(error.kind, expected);
                assert_eq!(error.message, message);
                assert_eq!(error.provider_exit_code, Some(9));
            }
        }
        let plain: JsonLineEvent = serde_json::from_value(json!({
            "type":"turn.failed", "error":{"message":"invalid_json_schema"}
        }))
        .unwrap();
        assert_eq!(terminal_error(&plain).kind, ErrorKind::Provider);
    }

    #[test]
    fn process_failure_preserves_observed_metadata_without_a_complete_response() {
        use serde_json::json;
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("not-written.txt");
        for completed in [false, true] {
            let mut events = vec![json!({"type":"thread.started","thread_id":"thread-partial"})];
            if completed {
                events.push(json!({
                    "type":"turn.completed",
                    "usage":{"input_tokens":11,"output_tokens":3}
                }));
            }
            let stdout = events
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join("\n");
            let buffered = failure(
                Error::CommandFailed {
                    command: "unused".into(),
                    exit_code: 7,
                    stdout,
                    stderr: "process interrupted".into(),
                    working_dir: None,
                },
                &path,
            );
            let mut state = StreamState::default();
            for event in events {
                state.observe(
                    serde_json::from_value(event).unwrap(),
                    &(Arc::new(()) as Progress),
                );
            }
            let streamed = state.fail(
                Error::CommandFailed {
                    command: "unused".into(),
                    exit_code: 7,
                    stdout: String::new(),
                    stderr: "process interrupted".into(),
                    working_dir: None,
                },
                &path,
            );
            for result in [buffered, streamed] {
                assert_eq!(result.session_id.as_deref(), Some("thread-partial"));
                assert_eq!(result.usage.is_some(), completed);
                if let Some(usage) = result.usage {
                    assert_eq!(usage.input_tokens, Some(11));
                    assert_eq!(usage.output_tokens, Some(3));
                }
                let error = result.error.unwrap();
                assert_eq!(error.kind, ErrorKind::Provider);
                assert_eq!(error.provider_exit_code, Some(7));
                assert_eq!(error.exit_code(), 1);
            }
        }
    }

    #[test]
    fn incomplete_conflicting_ids_keep_native_process_failure() {
        let directory = tempfile::tempdir().unwrap();
        let result = failure(
            Error::CommandFailed {
                command: "unused".into(),
                exit_code: 9,
                stdout: concat!(
                    "{\"type\":\"thread.started\",\"thread_id\":\"first\"}\n",
                    "{\"type\":\"thread.started\",\"thread_id\":\"second\"}\n"
                )
                .into(),
                stderr: String::new(),
                working_dir: None,
            },
            &directory.path().join("not-written.txt"),
        );
        assert_eq!(result.session_id.as_deref(), Some("first"));
        let error = result.error.unwrap();
        assert_eq!(error.kind, ErrorKind::Provider);
        assert_eq!(error.provider_exit_code, Some(9));
    }

    #[test]
    fn streamed_terminal_failure_survives_a_process_error_without_stdout() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("not-written.txt");
        let state = StreamState {
            identity: Identity {
                thread_id: Some("thread-1".into()),
                ..Identity::default()
            },
            terminal_error: Some(RunError::new(
                ErrorKind::Provider,
                "native terminal failure",
            )),
            last_assistant: "partial answer".into(),
            ..StreamState::default()
        };
        let result = state.fail(
            Error::CommandFailed {
                command: "unused command".into(),
                exit_code: 9,
                stdout: String::new(),
                stderr: "native diagnostic".into(),
                working_dir: None,
            },
            &path,
        );
        assert_eq!(result.session_id.as_deref(), Some("thread-1"));
        assert_eq!(result.text, "partial answer");
        assert_eq!(result.diagnostics, "native diagnostic");
        let error = result.error.unwrap();
        assert_eq!(error.kind, ErrorKind::Provider);
        assert_eq!(error.message, "native terminal failure");
        assert_eq!(error.provider_exit_code, Some(9));
    }

    #[test]
    fn streamed_cancellation_and_timeout_override_native_terminal_failure() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("not-written.txt");
        for (error, expected) in [
            (Error::Cancelled { grace_seconds: 5 }, ErrorKind::Cancelled),
            (Error::Timeout { timeout_seconds: 5 }, ErrorKind::Timeout),
        ] {
            let state = StreamState {
                terminal_error: Some(RunError::new(ErrorKind::Provider, "earlier native failure")),
                ..StreamState::default()
            };
            assert_eq!(state.fail(error, &path).error.unwrap().kind, expected);
        }
    }

    #[test]
    fn streamed_success_requires_terminal_and_reads_final_file_not_commentary() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("final-message.txt");
        std::fs::write(&path, "final answer\n").unwrap();
        let incomplete = StreamState::default().finish(&path, None);
        assert_eq!(incomplete.error.unwrap().kind, ErrorKind::Protocol);
        let state = StreamState {
            completed: true,
            last_assistant: "earlier commentary".into(),
            ..StreamState::default()
        };
        let result = state.finish(&path, None);
        assert!(result.error.is_none());
        assert_eq!(result.text, "final answer");
        std::fs::remove_file(&path).unwrap();
        let missing_file = StreamState {
            completed: true,
            ..StreamState::default()
        }
        .finish(&path, None);
        assert_eq!(missing_file.error.unwrap().kind, ErrorKind::Protocol);
    }
}
