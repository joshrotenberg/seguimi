use std::{
    borrow::Cow,
    collections::{BTreeSet, VecDeque},
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

use tokio::{task::JoinError, time::Instant};
use uuid::Uuid;

use crate::{
    Result,
    changes::{Captured, DIFF_LIMIT, capture_commits, capture_diff, review_directory},
    config::HISTORY_LIMIT,
    coverage::{self, Coverage},
    health::{ErrorClass, Outcome, frees_at, within_hour},
    items::{self, Attribution, Range, ReviewReply},
    limits::limits,
    log,
    prompt::{self, Context, Known},
    reviewer::{self, Launcher},
    session::{Event, Follow, SessionFile, redact, replay_tail, replay_turn_tail},
    state::{self, Checkpoint, Definition, FileIdentity, Lease, Raised, Review, SessionKey, Store},
    storage::{CommitMark, ReviewerStart, RotationReason, SavedReviewer},
    text::{self, bounded_redaction},
    turns::{
        ConsumedTrigger, Control, Directory, Live, Past, Progress, Record, Request, Response,
        Turns, log_entry, rotation_reason, without_hook_lines,
    },
};

const ACTIVITY_LIMIT: usize = 24 * 1024;
const NO_DIFF: &str = "No diff was captured, because Git found no working tree in the reviewed directory or did not answer in time.";

/// Starts the task of a follower.
pub fn start(
    launcher: Arc<Launcher>,
    store: Store,
    definition: &Definition,
    history: History,
    control: Control,
    lease: Lease,
    restored_at: Option<u64>,
) -> Live {
    let control = Control {
        generation: definition.review_generation,
        ..control
    };
    let cwd = control.cwd.clone();
    let (id, depth) = (definition.id, definition.depth);
    let past = Past {
        started: definition.review_starts.clone(),
        ended: definition
            .last_review
            .as_ref()
            .and_then(|review| review.completed_at),
        backs_off: definition.backs_off(),
        failures: definition.health.failures,
    };
    let mut history = history;
    for at in definition.rejections.prompts {
        history.progress.prompted(at);
    }
    Live::start(launcher, id, depth, control, past, restored_at, |turns| {
        let last_position = history.start;
        let task = Task {
            turns,
            store,
            id,
            depth,
            history,
            last_diff: None,
            started_in: definition.started_in.clone().unwrap_or_else(|| cwd.clone()),
            cwd,
            looked_up: None,
            next_lookup: Instant::now(),
            reviewed: definition.last_review.is_some(),
            last_position,
        };
        task.run(lease)
    })
}

pub struct History {
    file: SessionFile,
    follow: Option<Follow>,
    opened: bool,
    latest_ask: String,
    ask_cut: bool,
    activity: VecDeque<Activity>,
    /// Oldest entries removed from `activity` to keep it within its limit.
    dropped: usize,
    pending_tools: VecDeque<(String, String)>,
    bytes: usize,
    progress: Progress,
    archive_position: Option<u64>,
    start: u64,
    transcript_note: Option<TranscriptNote>,
    baseline: bool,
    initial_limit: Option<usize>,
}

enum TranscriptNote {
    Recovery(&'static str),
    CatchUp(String),
}

impl TranscriptNote {
    fn message(&self) -> &str {
        match self {
            Self::Recovery(note) => note,
            Self::CatchUp(note) => note,
        }
    }
}

struct Activity {
    text: String,
    cut: bool,
    call_id: Option<String>,
    waiting: bool,
}

impl Activity {
    fn bytes(&self) -> usize {
        self.text.len()
            + 1
            + if self.waiting {
                " (still running)".len()
            } else {
                0
            }
    }
}

impl History {
    pub fn open(file: SessionFile, limit: usize) -> Result<Self> {
        Self::open_initial(file, None, None, true, Some(limit))
    }

    pub fn restore(file: SessionFile, saved: Option<Checkpoint>, rotated: bool) -> Result<Self> {
        let baseline = saved.is_none();
        let (checkpoint, note) = match saved {
            Some(saved) => match FileIdentity::read(&file.path) {
                Ok(identity) if identity.continues(&saved, file.compressed) => {
                    match saved.same_samples(&file) {
                        Ok(true) => (Some(saved), None),
                        Ok(false) => (
                            None,
                            Some(
                                "Transcript bytes before the saved position changed. Recovered from the bounded tail.",
                            ),
                        ),
                        Err(_) => (
                            None,
                            Some(
                                "Transcript checkpoint could not be read. Recovered from the bounded tail.",
                            ),
                        ),
                    }
                }
                Ok(_) if rotated => (
                    None,
                    Some("Transcript rotated. Recovered from the bounded tail."),
                ),
                Ok(identity) if !identity.same_file(&saved.file) => (
                    None,
                    Some("Transcript was replaced. Recovered from the bounded tail."),
                ),
                Ok(_) => (
                    None,
                    Some("Transcript was truncated or rewritten. Recovered from the bounded tail."),
                ),
                _ => (
                    None,
                    Some(
                        "Transcript was unavailable at restart. Recovering from the bounded tail.",
                    ),
                ),
            },
            None => (
                None,
                Some("No saved transcript position. Started at the current end."),
            ),
        };
        Self::open_initial(file, checkpoint, note, baseline, None)
    }

    fn open_initial(
        file: SessionFile,
        saved: Option<Checkpoint>,
        transcript_note: Option<&'static str>,
        baseline: bool,
        initial_limit: Option<usize>,
    ) -> Result<Self> {
        let mut history = Self {
            file,
            follow: None,
            opened: false,
            latest_ask: String::new(),
            ask_cut: false,
            activity: VecDeque::new(),
            dropped: 0,
            pending_tools: VecDeque::new(),
            bytes: 0,
            progress: Progress::new(),
            archive_position: None,
            start: 0,
            transcript_note: transcript_note.map(TranscriptNote::Recovery),
            baseline,
            initial_limit,
        };
        match history.initialize(saved.as_ref()) {
            Ok(()) => {}
            Err(error)
                if error.kind() == std::io::ErrorKind::NotFound && initial_limit.is_some() =>
            {
                history.baseline = false;
            }
            Err(error) => return Err(error.into()),
        }
        Ok(history)
    }

    fn initialize(&mut self, saved: Option<&Checkpoint>) -> std::io::Result<()> {
        let mut between_turns = false;
        let (events, open) = if self.file.compressed {
            if let Some(saved) = saved {
                self.start = saved.position;
                self.archive_position = Some(saved.position);
                (Vec::new(), false)
            } else {
                let (events, start, end) = if let Some(limit) = self.initial_limit {
                    replay_turn_tail(&self.file, limit)?
                } else {
                    replay_tail(&self.file, HISTORY_LIMIT)?
                };
                self.start = start;
                self.archive_position = Some(end);
                (events, false)
            }
        } else {
            let (follow, events, start) = if let Some(saved) = saved {
                match Follow::open_tail_after(&self.file, HISTORY_LIMIT, saved.position) {
                    Ok((follow, events, start)) => {
                        if start > saved.position {
                            let mut note = format!(
                                "Catch-up skipped {} transcript bytes outside the bounded tail, from saved byte {} to the first retained byte {start}.",
                                start - saved.position,
                                saved.position,
                            );
                            if let Some(at) = saved.file.modified_at_ms() {
                                note.push_str(&format!(" At the checkpoint, the transcript's last modification time was {at} Unix milliseconds."));
                            }
                            self.transcript_note = Some(TranscriptNote::CatchUp(note));
                        }
                        (follow, events, start)
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::InvalidData => {
                        self.transcript_note = Some(TranscriptNote::Recovery(
                            "Saved position no longer matches a transcript record. Recovered from the bounded tail.",
                        ));
                        Follow::open_tail(&self.file, HISTORY_LIMIT)?
                    }
                    Err(error) => return Err(error),
                }
            } else if let Some(limit) = self.initial_limit {
                Follow::open_turn_tail(&self.file, limit)?
            } else {
                Follow::open_tail(&self.file, HISTORY_LIMIT)?
            };
            self.start = start;
            let counts = follow.counts();
            self.follow = Some(follow);
            let open = counts.open || counts.pending;
            between_turns = !open && counts.ended > 0;
            (events, open)
        };
        self.opened = true;
        for event in events {
            if self.baseline
                && matches!(
                    event,
                    Event::Prompt {
                        during: None,
                        tag: None,
                        ..
                    }
                )
            {
                self.clear_activity();
            }
            self.record(event);
        }
        if self.baseline {
            self.progress.dirty = false;
            self.progress.turn.dirty = false;
            self.progress.ended = false;
            self.progress.tools = 0;
            self.progress.unreviewed = 0;
            if self.transcript_note.is_some() {
                self.start = self.position().unwrap_or(self.start);
                self.latest_ask.clear();
                self.ask_cut = false;
                self.clear_activity();
            }
        }
        if between_turns {
            self.progress.turn.worked = false;
        }
        self.progress.last_activity = (open || self.progress.dirty).then(Instant::now);
        Ok(())
    }

    /// Returns whether it read everything there is.
    fn poll(&mut self) -> std::io::Result<bool> {
        if !self.opened {
            self.initialize(None)?;
        }
        // Yield to other followers and MCP tools even with a busy transcript.
        for _ in 0..128 {
            let Some(event) = self
                .follow
                .as_mut()
                .map(Follow::next)
                .transpose()?
                .flatten()
            else {
                return Ok(true);
            };
            self.progress.last_activity = Some(Instant::now());
            self.record(event);
        }
        Ok(false)
    }

    fn cwd(&self) -> Option<&Path> {
        self.follow.as_ref().and_then(Follow::cwd)
    }

    fn position(&self) -> Option<u64> {
        self.follow
            .as_ref()
            .and_then(Follow::position)
            .or(self.archive_position)
    }

    fn clear_activity(&mut self) {
        self.activity.clear();
        self.bytes = 0;
        self.dropped = 0;
    }

    fn record(&mut self, event: Event) {
        let mut call_id = None;
        let mut waiting = false;
        self.progress.observe(&event);
        let (label, (text, cut)) = match event {
            Event::Prompt {
                text, tag: None, ..
            } => {
                let text = without_hook_lines(&text);
                if text.trim().is_empty() {
                    return;
                }
                (self.latest_ask, self.ask_cut) = shorten(&text, 8192);
                return;
            }
            Event::Tool {
                name, input, id, ..
            } => {
                let args = input.as_deref().map(shorten_tool).unwrap_or_default();
                let name = bounded_redaction(&name, 128);
                if let Some(id) = &id {
                    self.pending_tools.push_back((id.clone(), name.clone()));
                    if self.pending_tools.len() > 128 {
                        self.pending_tools.pop_front();
                    }
                }
                call_id = id;
                waiting = true;
                (format!("Tool {name}"), args)
            }
            Event::ToolResult { id, output } => {
                if let Some(call) = self
                    .activity
                    .iter_mut()
                    .rev()
                    .find(|call| call.waiting && call.call_id.as_ref() == Some(&id))
                {
                    let previous = call.bytes();
                    call.waiting = false;
                    self.bytes -= previous - call.bytes();
                }
                let pending = self
                    .pending_tools
                    .iter()
                    .position(|(key, _)| key == &id)
                    .and_then(|index| self.pending_tools.remove(index));
                let name = pending.map_or_else(|| bounded_redaction(&id, 128), |(_, name)| name);
                let output = output
                    .as_deref()
                    .map_or_else(|| ("(output unavailable)".to_owned(), false), shorten_tool);
                (format!("Tool result for {name}"), output)
            }
            Event::Note { text, .. } => {
                let text = without_hook_lines(&text);
                if text.trim().is_empty() {
                    return;
                }
                ("Assistant".to_owned(), shorten(&text, 4096))
            }
            Event::Ended { text, .. } => {
                let text = without_hook_lines(text.as_deref().unwrap_or_default());
                ("Turn ended".to_owned(), shorten(&text, 4096))
            }
            Event::Interrupted { reason, .. } => (
                "Turn interrupted".to_owned(),
                shorten(&without_hook_lines(&reason), 256),
            ),
            _ => return,
        };
        let entry = Activity {
            text: format!("{label}: {text}"),
            cut,
            call_id,
            waiting,
        };
        self.bytes += entry.bytes();
        self.activity.push_back(entry);
        while self.bytes > ACTIVITY_LIMIT {
            self.bytes -= self.activity.pop_front().unwrap().bytes();
            self.dropped += 1;
        }
    }
}

fn strip_tool_context(value: &mut serde_json::Value) {
    match value {
        serde_json::Value::String(text) => {
            if let Cow::Owned(cleaned) = without_hook_lines(text) {
                *text = cleaned;
            }
        }
        serde_json::Value::Array(items) => items.iter_mut().for_each(strip_tool_context),
        serde_json::Value::Object(items) => items.values_mut().for_each(strip_tool_context),
        _ => {}
    }
}

/// Redact text for the prompt, and mark what did not fit in `limit` bytes.
fn shorten(text: &str, limit: usize) -> (String, bool) {
    let redacted = redact::redact_str(text);
    let head = text::head(&redacted, limit);
    let cut = redacted.len() - head.len();
    let mut kept = head.replace('\u{2014}', "-");
    if cut > 0 {
        kept.push_str(&format!(" [shortened: {cut} bytes left out]"));
    }
    (kept, cut > 0)
}

fn shorten_tool(text: &str) -> (String, bool) {
    if let Ok(mut value) = serde_json::from_str(text) {
        strip_tool_context(&mut value);
        redact::redact_value(&mut value);
        shorten(&value.to_string(), 2048)
    } else {
        shorten(&without_hook_lines(text), 2048)
    }
}

struct Task {
    turns: Turns,
    store: Store,
    id: Uuid,
    depth: u64,
    history: History,
    last_diff: Option<String>,
    /// The directory under review. It replaces the one in the settings.
    cwd: PathBuf,
    /// The session's directory in the last lookup that worked.
    looked_up: Option<PathBuf>,
    /// When a lookup that failed can be repeated.
    next_lookup: Instant,
    started_in: PathBuf,
    reviewed: bool,
    last_position: u64,
}

impl Task {
    async fn run(mut self, _lease: Lease) -> Result<()> {
        let (store, id) = (self.store.clone(), self.id);
        let (stopped, waiting) = (self.turns.stopped.clone(), self.turns.waiting.clone());
        let ended = tokio::spawn(async move { self.poll().await }).await;
        let Some(error) = end_error(ended) else {
            return Ok(());
        };
        let error = bounded_redaction(&error, 1024);
        eprintln!("seguimi: follower {id} ended: {error}");
        store
            .update_when_free(id, stopped, &waiting, |definition| {
                definition.log("error", Some(error.clone()));
                definition.error = Some(error);
                definition.health.task_ended();
                Ok(Some(()))
            })
            .await
            .map(drop)
    }

    async fn poll(&mut self) -> Result<()> {
        while let Some(mut control) = self.turns.next().await {
            self.record_dropped();
            let now = (Instant::now(), state::now_ms());
            match self.history.poll() {
                Ok(true) => self.turns.read_at = now,
                // A requested review includes the latest work.
                Ok(false) if self.turns.requested() => continue,
                Ok(false) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    self.turns.read_at = now;
                }
                Err(error) => return Err(error.into()),
            }
            let Some(position) = self.history.position() else {
                continue;
            };
            let trigger = self.turns.trigger(&control, &self.history.progress);
            self.record_held();
            if let Some(reason) = trigger {
                self.follow_directory().await?;
                control.cwd.clone_from(&self.cwd);
                self.check(&control, reason, position).await?;
            } else if self.history.cwd() != self.looked_up.as_deref()
                && Instant::now() >= self.next_lookup
            {
                self.find_directory().await;
            }
        }
        self.record_dropped();
        Ok(())
    }

    fn record_dropped(&self) {
        if let Some(entry) = self.turns.dropped_request() {
            self.record(entry);
        }
    }

    /// Adds a trigger that has to wait to the history.
    fn record_held(&self) {
        let Some((trigger, reason)) = self.turns.new_hold() else {
            return;
        };
        // The record is optional, so it does not wait for the store.
        let _ = self.store.update(self.id, false, |definition| {
            let reason = serde_json::to_string(&reason)?;
            let text = format!("{trigger}: {}", reason.trim_matches('"'));
            definition.log("held", Some(text));
            Ok(Some(()))
        });
    }

    /// Reviews cover the directory that the session is working in.
    async fn follow_directory(&mut self) -> Result<()> {
        let directory = self.find_directory().await;
        if let Some(directory) = directory.filter(|directory| *directory != self.cwd) {
            self.cwd = directory;
            self.last_diff = None;
            self.save(|definition| {
                definition.target.cwd = Some(self.cwd.clone());
                definition.started_in = Some(self.started_in.clone());
                Ok(Some(()))
            })
            .await?;
        }
        Ok(())
    }

    /// Finds the directory that a review now would cover.
    async fn find_directory(&mut self) -> Option<PathBuf> {
        let named = self.history.cwd()?.to_owned();
        let latest = self.turns.directory.lock().unwrap().reviewed.clone();
        let (reviewed, kept) = if named == self.cwd && latest == self.cwd {
            (latest, false)
        } else {
            let found = review_directory(&self.started_in, &self.cwd, &latest, &named);
            let Some(found) = self.turns.unless_stopped(found).await? else {
                self.looked_up = None;
                self.next_lookup = Instant::now() + Duration::from_secs(30);
                return None;
            };
            found
        };
        self.looked_up = Some(named.clone());
        *self.turns.directory.lock().unwrap() = Directory {
            reviewed: reviewed.clone(),
            session: kept.then_some(named),
        };
        Some(reviewed)
    }

    async fn check(
        &mut self,
        control: &Control,
        reason: &'static str,
        position: u64,
    ) -> Result<()> {
        let known_at = state::now_ms();
        let saved = match self.store.get(self.id) {
            Err(error) if state::is_busy(&error) => return Ok(()),
            saved => saved?,
        };
        let Some(definition) = saved else {
            return Ok(());
        };
        if definition.review_generation != control.generation {
            return Ok(());
        }
        let last_review = definition.last_review.as_ref();
        let rotate = last_review.and_then(|last| {
            let threshold = limits().rotate_after_input_tokens;
            rotation_reason(last.timed_out, last.input_tokens, threshold)
        });
        self.turns.last_check = Instant::now();
        let Some(subject) = self.subject(control, reason, &definition).await? else {
            return Ok(());
        };
        if reason != "manual" && self.backs_off(control, reason).await? {
            return Ok(());
        }
        let (body, cuts) = self.prompt(control, reason, &subject)?;
        let range = Range {
            start_byte: self.last_position.max(self.history.start),
            end_byte: position,
        };
        let (checkpoint, transcript_note) = self.checkpoint(position).await?;
        let launcher = self.turns.launcher.clone();
        let Some(admission) = self.turns.admit(&launcher, control).await? else {
            return Ok(());
        };
        let progress = &mut self.history.progress;
        let (trigger, reviewing) = self.turns.begin(reason, progress);
        let mut entry = log_entry(control, reason, &trigger);
        entry.range = Some((range.start_byte, range.end_byte));
        let input = Input {
            body,
            cuts,
            // A diff that is now empty is something to look at.
            empty: self.history.activity.is_empty()
                && subject.diffs().is_empty()
                && !subject.diff_changed,
            diffs: subject.diffs(),
            diff_note: match subject.no_diff {
                Some(why) => Some(why.to_owned()),
                None => self.repository_note(control),
            },
        };
        let result = self
            .review(control, reason, input, transcript_note, &definition, rotate)
            .await;
        drop(reviewing);
        // Saving can wait for the store, which must not hold up other reviews.
        drop(admission);
        let completed = result?;
        entry.duration_ms = state::now_ms().saturating_sub(entry.started_at);
        let Some(completed) = completed else {
            self.turns
                .restore_trigger(trigger, &mut self.history.progress);
            self.record_cancelled(entry).await;
            return Ok(());
        };
        entry.error = completed.failure;
        entry.input_tokens = completed.review.input_tokens;
        entry.output_tokens = completed.review.output_tokens;
        entry.prompt_bytes = completed.review.prompt_bytes;
        entry.coverage = completed.review.coverage.as_ref().map(|seen| seen.level);
        entry.dropped = completed.review.dropped;
        // Saving corrects it, and can fail.
        entry.outcome = match completed.failure {
            Some(_) => Outcome::Failed,
            None if completed.reply.items.is_empty() => Outcome::Nothing,
            None => Outcome::Items,
        };
        let succeeded = completed.failure.is_none();
        // With nothing saved yet, a restart repeats the activity of a failed
        // review. An archive can only be resumed at its end.
        let checkpoint = if succeeded || self.history.file.compressed {
            checkpoint
        } else {
            Checkpoint::read(&self.history.file, range.start_byte)
        };
        let mut failures = None;
        let finished = Finished {
            completed,
            range,
            known_at,
            next_mark: subject.next_mark,
            checkpoint,
        };
        let saving = self.save(|definition| {
            if definition.review_generation != control.generation {
                return Ok(None);
            }
            finished.apply(definition, &mut entry);
            self.turns.back_off(definition.backs_off());
            failures = definition.health.failures;
            Ok(Some(()))
        });
        let committed = saving.await;
        if let Ok(None) = committed {
            self.turns
                .restore_trigger(trigger, &mut self.history.progress);
            self.record_cancelled(entry).await;
            return Ok(());
        }
        self.record_unsaved(&committed, entry);
        committed?;
        self.turns.finish(failures, succeeded);
        if !succeeded {
            return Ok(());
        }
        if let Some((diff, _)) = subject.diff {
            self.last_diff = Some(diff);
        }
        self.reviewed = true;
        self.last_position = position;
        self.history.clear_activity();
        self.history.transcript_note = None;
        self.history.progress.dirty = false;
        self.history.progress.unreviewed = 0;
        self.history.progress.turn.dirty = false;
        Ok(())
    }

    /// Names the repository, when the session is not or may not be in it.
    fn repository_note(&self, control: &Control) -> Option<String> {
        let named = self.history.cwd()?;
        let (elsewhere, why) = if self.looked_up.as_deref() == Some(named) {
            let left = self.turns.directory.lock().unwrap().session.is_some();
            (left, "which the session has left")
        } else {
            // The review stays where the last one was.
            let why = "because the session's directory could not be checked";
            (named != control.cwd, why)
        };
        (control.settings.capture_diff && elsewhere)
            .then(|| format!("The diff is from {}, {why}.", control.cwd.display()))
    }

    /// Whether this trigger has to wait, because the last reviews were rejected.
    async fn backs_off(&self, control: &Control, reason: &'static str) -> Result<bool> {
        let prompts = self.history.progress.prompts;
        let saving = self.save(|definition| {
            if !definition.is_own() || definition.review_generation != control.generation {
                return Ok(None);
            }
            let changed = definition.rejections.decide(&definition.findings, prompts);
            let since = definition.backs_off();
            definition.check_back_off(state::now_ms());
            self.turns.back_off(since);
            Ok((changed || since.is_some()).then_some(()))
        });
        saving.await?;
        Ok(self.turns.wait(reason, control))
    }

    /// What there is to review. With nothing, the trigger is used up and the
    /// review is recorded as skipped.
    async fn subject(
        &mut self,
        control: &Control,
        reason: &'static str,
        definition: &Definition,
    ) -> Result<Option<Subject>> {
        let last_review = definition.last_review.as_ref();
        let last_review_failed = last_review.is_some_and(|review| review.error.is_some());
        let provider = control.reviewer.provider;
        let launcher = &self.turns.launcher;
        let denied = launcher.denied_files(provider, &control.cwd, &self.started_in);
        let diff = if control.settings.capture_diff {
            let capture = capture_diff(&control.cwd, &denied, self.store.root());
            let Some(captured) = self.turns.unless_stopped(capture).await else {
                return Ok(None);
            };
            captured
        } else {
            None
        };
        let no_diff = diff.is_none();
        let diff_changed = diff.as_ref().is_some_and(|(current, _)| {
            self.last_diff
                .as_ref()
                .map_or(!current.is_empty(), |last| last != current)
        });
        let first_manual =
            reason == "manual" && !self.reviewed && !self.history.latest_ask.is_empty();
        let retry_failed = reason == "manual"
            && last_review_failed
            && (!self.history.latest_ask.is_empty()
                || !self.history.activity.is_empty()
                || diff.as_ref().is_some_and(|(diff, _)| !diff.is_empty()));
        let dirty = self.history.progress.is_due(reason);
        if !dirty && !diff_changed && !first_manual && !retry_failed {
            if !self.turns.reconfigured() {
                let progress = &mut self.history.progress;
                let trigger = self.turns.consume_trigger(reason, true, progress);
                self.record_skipped(control, reason, &trigger);
            }
            return Ok(None);
        }
        let unreviewed = self.history.progress.unreviewed;
        // After a restart, an unchanged tree cannot be told from a changed one.
        let changed = diff_changed && (self.last_diff.is_some() || unreviewed > 0);
        if reason != "manual" && unreviewed < limits().min_tool_calls && !changed {
            if !self.turns.reconfigured() {
                self.turns.pass_over(reason, &mut self.history.progress);
            }
            return Ok(None);
        }
        let mut subject = Subject {
            send_diff: diff_changed || last_review_failed,
            diff,
            diff_changed,
            committed: None,
            next_mark: None,
            no_diff: (control.settings.capture_diff && no_diff).then_some(NO_DIFF),
        };
        if control.settings.capture_diff
            && let Some(mark) = &definition.commit_mark
        {
            let limit =
                DIFF_LIMIT.saturating_sub(subject.changed().map_or(0, |(diff, _)| diff.len()));
            let capture = capture_commits(&control.cwd, mark, limit, &denied);
            let Some(captured) = self.turns.unless_stopped(capture).await else {
                return Ok(None);
            };
            (subject.next_mark, subject.committed) = captured;
        }
        Ok(Some(subject))
    }

    /// The transcript position to save, and what to note about it.
    async fn checkpoint(
        &self,
        position: u64,
    ) -> Result<(std::io::Result<Checkpoint>, Option<String>)> {
        let file = self.history.file.clone();
        let checkpoint = if file.compressed {
            tokio::task::spawn_blocking(move || Checkpoint::read(&file, position)).await?
        } else {
            Checkpoint::read(&file, position)
        };
        let mut transcript_note = self
            .history
            .transcript_note
            .as_ref()
            .map(|note| note.message().to_owned());
        if let Err(error) = &checkpoint {
            let note = format!(
                "Transcript checkpoint unavailable ({error}). Reviewed activity already in memory."
            );
            transcript_note = Some(match transcript_note {
                Some(previous) => format!("{previous} {note}"),
                None => note,
            });
        }
        Ok((checkpoint, transcript_note))
    }

    async fn save<T>(
        &self,
        change: impl FnOnce(&mut Definition) -> Result<Option<T>>,
    ) -> Result<Option<T>> {
        let stopped = self.turns.stopped.clone();
        self.store
            .update_when_free(self.id, stopped, &self.turns.waiting, change)
            .await
    }

    fn entry(&self, review: log::Review) -> log::Entry {
        let session = SessionKey {
            provider: self.history.file.provider,
            id: self.history.file.id.clone(),
        };
        log::Entry::new(Some(&session), Some(self.id), log::Event::Review(review))
    }

    fn record_skipped(&self, control: &Control, reason: &str, trigger: &ConsumedTrigger) {
        let mut entry = log_entry(control, reason, trigger);
        entry.outcome = Outcome::Skipped;
        self.record(entry);
    }

    fn record(&self, entry: log::Review) {
        // It does not wait for the store, because the review log can take it.
        let recorded = self.store.update(self.id, false, |definition| {
            definition.record_review(entry.clone());
            Ok(Some(()))
        });
        self.record_unsaved(&recorded, entry);
    }

    /// The review log takes a review that the history of the follower does not
    /// have, because the store was busy or the follower was removed.
    fn record_unsaved(&self, recorded: &Result<Option<()>>, review: log::Review) {
        if !matches!(recorded, Ok(Some(()))) {
            self.store.log().write(&self.entry(review));
        }
    }

    async fn record_cancelled(&self, mut entry: log::Review) {
        entry.outcome = Outcome::Cancelled;
        entry.findings.clear();
        let review = entry.clone();
        let saving = self.save(|definition| {
            // The conversation can hold a reply that was not recorded.
            definition.raised = None;
            definition
                .health
                .record(Outcome::Cancelled, state::now_ms());
            definition.record_review(entry);
            Ok(Some(()))
        });
        let recorded = saving.await;
        self.record_unsaved(&recorded, review);
        if let Err(error) = recorded {
            eprintln!(
                "seguimi: could not record a cancelled review of {}: {}",
                self.id,
                bounded_redaction(&error.to_string(), 256)
            );
        }
    }

    fn prompt(
        &self,
        control: &Control,
        reason: &str,
        subject: &Subject,
    ) -> Result<(String, Option<String>)> {
        let (diff, committed) = (subject.changed(), subject.committed.as_ref());
        let focus = bounded_redaction(&control.settings.focus, 4096);
        let ask = &self.history.latest_ask;
        let dropped = self.history.dropped;
        let activity = (dropped > 0)
            .then(|| format!("[shortened: {dropped} earlier entries left out]"))
            .into_iter()
            .chain(self.history.activity.iter().map(|entry| {
                if entry.waiting {
                    format!("{} (still running)", entry.text)
                } else {
                    entry.text.clone()
                }
            }))
            .collect::<Vec<_>>()
            .join("\n");
        let body = Context {
            trigger: reason,
            running: self.history.progress.running,
            focus: &focus,
            ask,
            activity: &activity,
            diff: diff.map(|(diff, _)| diff.as_str()).or(subject.no_diff),
            catch_up: match &self.history.transcript_note {
                Some(TranscriptNote::CatchUp(note)) => Some(note),
                _ => None,
            },
            committed: committed.map(|(diff, _)| diff.as_str()),
            shell: reviewer::shell_note(control.reviewer.provider),
        }
        .body();
        Ok((body, self.cuts(diff, committed)))
    }

    fn cuts(&self, diff: Option<&Captured>, committed: Option<&Captured>) -> Option<String> {
        let history = &self.history;
        let shortened = history.activity.iter().filter(|entry| entry.cut).count();
        let cuts: Vec<_> = [
            (history.ask_cut, "latest ask".to_owned()),
            (shortened > 0, format!("activity entries ({shortened})")),
            (
                history.dropped > 0,
                format!("earlier entries left out ({})", history.dropped),
            ),
            (
                diff.is_some_and(|(_, cut)| *cut),
                "working-tree diff".into(),
            ),
            (
                committed.is_some_and(|(_, cut)| *cut),
                "committed diff".into(),
            ),
        ]
        .into_iter()
        .filter_map(|(cut, what)| cut.then_some(what))
        .collect();
        (!cuts.is_empty()).then(|| format!("{}{}.", state::SHORTENED, cuts.join(", ")))
    }

    async fn review(
        &mut self,
        control: &Control,
        reason: &str,
        input: Input<'_>,
        transcript_note: Option<String>,
        definition: &Definition,
        rotate: Option<RotationReason>,
    ) -> Result<Option<CompletedReview>> {
        let others = self.others(control, definition, rotate.is_some()).await;
        let record = Record::start();
        let response = match others {
            Ok(Some(others)) => {
                let Some(response) = self
                    .take(
                        control,
                        record,
                        &input,
                        definition,
                        &others,
                        rotate.is_some(),
                    )
                    .await
                else {
                    return Ok(None);
                };
                response
            }
            Ok(None) => return Ok(None),
            Err(error) => record.failed(&error),
        };
        let record = response.record;
        let mut review = Review {
            start: state::ReviewStartTime {
                started_at: record.started_at,
            },
            read_at: Some(self.turns.read_at.1),
            id: Some(Uuid::new_v4()),
            completed_at: Some(record.completed_at),
            reason: reason.to_owned(),
            reviewer_session: record.session_id,
            reviewer_provider: Some(control.reviewer.provider),
            reviewer_selection: Some(control.reviewer.selection),
            reviewer_start: record.start,
            resume_error: record.resume_error,
            transcript_note,
            provenance: record.provenance,
            duration_ms: Some(record.duration_ms),
            retried: record.retried,
            input_tokens: record.input_tokens,
            output_tokens: record.output_tokens,
            prompt_bytes: record.prompt_bytes,
            coverage: None,
            repeats: 0,
            dropped: 0,
            more: false,
            findings: Default::default(),
            timed_out: record.timed_out,
            rotation_reason: rotate,
            error: None,
            warnings: input.cuts.into_iter().chain(record.warnings).collect(),
            unknown: Default::default(),
        };
        let mut failure = None;
        let reply = match response.reply {
            Ok(mut reply) => {
                review.dropped = reply.keep(limits().max_items);
                review.more = reply.more || review.dropped > 0;
                if reply.skipped > 0 {
                    review
                        .warnings
                        .push(format!("Skipped {} unreadable item(s).", reply.skipped));
                }
                review.warnings.extend(reply.warnings.iter().cloned());
                let path = coverage::needed(
                    &record.denied,
                    &control.cwd,
                    &control.settings.focus,
                    &input.diffs,
                )
                .map(|path| path.to_string_lossy());
                let said = reply.coverage.take().unwrap_or(Coverage::UNKNOWN);
                let seen = said.checked(input.empty, path.as_deref());
                review.coverage = Some(match &input.diff_note {
                    Some(note) => seen.with_note(note),
                    None => seen,
                });
                reply
            }
            Err(failed) => {
                failure = Some(failed.class);
                review.error = Some(failed.error);
                ReviewReply::default()
            }
        };
        let attribution = Attribution {
            id: review.id.unwrap_or_default(),
            completed_at: record.completed_at,
            reviewer_provider: review.reviewer_provider,
            reviewer_selection: review.reviewer_selection,
            provenance: review.provenance.clone(),
            reviewer_start: review.reviewer_start,
            resume_error: review.resume_error.clone(),
            transcript_note: review.transcript_note.clone(),
            warnings: review.warnings.clone(),
        };
        Ok(Some(CompletedReview {
            review,
            reply,
            attribution,
            saved: response.conversation,
            failure,
        }))
    }

    /// The session's other followers, for the prompt. `None` when the settings
    /// have changed.
    async fn others(
        &self,
        control: &Control,
        definition: &Definition,
        rotated: bool,
    ) -> Result<Option<Vec<Definition>>> {
        if rotated {
            // Discard the old conversation even if this launch fails.
            let saving = self.save(|definition| {
                if definition.review_generation != control.generation {
                    return Ok(None);
                }
                definition.saved_session = None;
                definition.reviewer_reviews = 0;
                Ok(Some(()))
            });
            if saving.await?.is_none() || self.turns.reconfigured() {
                return Ok(None);
            }
        }
        // A review can do without them when the store is busy.
        let followers = self.store.session_followers(&definition.target.key);
        let others = followers
            .unwrap_or_default()
            .into_iter()
            .filter(|id| *id != self.id)
            .filter_map(|id| self.store.get_readable(id))
            .collect();
        Ok(Some(others))
    }

    async fn take(
        &self,
        control: &Control,
        record: Record,
        input: &Input<'_>,
        definition: &Definition,
        others: &[Definition],
        rotated: bool,
    ) -> Option<Response<ReviewReply>> {
        let prompt = |resumed: Option<&SavedReviewer>| {
            let known = resumed.map_or(Known::Nothing, |saved| {
                let raised = definition.raised.as_ref();
                raised
                    .filter(|raised| raised.conversation == saved.native_id)
                    .map_or(Known::Unsure, |raised| Known::Until(raised.at))
            });
            let raised = prompt::already_raised(definition, others, known);
            let earlier = resumed.is_none().then(|| {
                let reviews = self.store.recent_reviews(self.id).unwrap_or_default();
                prompt::earlier_reviews(&reviews, state::now_ms())
            });
            let known: Vec<_> = earlier.flatten().into_iter().chain(raised).collect();
            let known = (!known.is_empty()).then(|| known.join("\n"));
            prompt::review(limits().max_items, known.as_deref(), &input.body)
        };
        let seen = |id: &str| {
            let key = SessionKey {
                provider: control.reviewer.provider,
                id: id.to_owned(),
            };
            self.store
                .record_reviewer_logged(self.id, &key, self.depth.saturating_add(1));
        };
        let request = Request {
            saved: definition.saved_session.as_ref(),
            rotated,
            prompt: &prompt,
            retry: prompt::retry,
            schema: &items::reply_schema().to_string(),
            started_in: &self.started_in,
            seen: &seen,
        };
        self.turns.take(control, record, &request, read_reply).await
    }
}

fn read_reply(native: &reviewer::Reply) -> std::result::Result<ReviewReply, String> {
    if let Some(structured) = &native.structured {
        items::parse_structured(structured)
    } else if let Ok(value) = serde_json::from_str::<serde_json::Value>(&native.text)
        && items::is_reply(&value)
    {
        items::parse_structured(&value)
    } else {
        items::parse(&native.text)
    }
}

/// What there is to review besides the session's activity.
struct Subject {
    diff: Option<Captured>,
    diff_changed: bool,
    /// Whether the diff goes into the prompt.
    send_diff: bool,
    committed: Option<Captured>,
    next_mark: Option<CommitMark>,
    /// Why there is no diff, when there should be one.
    no_diff: Option<&'static str>,
}

impl Subject {
    fn changed(&self) -> Option<&Captured> {
        self.diff.as_ref().filter(|_| self.send_diff)
    }

    fn diffs(&self) -> Vec<&str> {
        self.changed()
            .into_iter()
            .chain(&self.committed)
            .map(|(diff, _)| diff.as_str())
            .filter(|diff| !diff.is_empty())
            .collect()
    }
}

/// What one review looks at.
struct Input<'a> {
    body: String,
    /// What was shortened in it.
    cuts: Option<String>,
    diffs: Vec<&'a str>,
    /// Where the diff is from, or why there is none.
    diff_note: Option<String>,
    /// There was no activity and no diff.
    empty: bool,
}

struct CompletedReview {
    review: Review,
    reply: ReviewReply,
    attribution: Attribution,
    saved: Option<SavedReviewer>,
    failure: Option<ErrorClass>,
}

/// A review that ended, and what it looked at.
struct Finished {
    completed: CompletedReview,
    range: Range,
    /// When the follower's items were read for the prompt.
    known_at: u64,
    next_mark: Option<CommitMark>,
    checkpoint: std::io::Result<Checkpoint>,
}

impl Finished {
    /// Applies the reply to the follower, and completes the log entry.
    fn apply(self, definition: &mut Definition, entry: &mut log::Review) {
        let completed = self.completed;
        let succeeded = completed.failure.is_none();
        // The conversation holds these items, and nothing else does.
        let lost = completed.reply.skipped > 0
            || completed.review.dropped > 0
            || !completed.reply.warnings.is_empty();
        let returned = completed.reply.items.len();
        let read_at = completed.review.read_at.unwrap_or_default();
        let updates = definition.update_count();
        let repeats = definition.add(
            completed.reply.items,
            &completed.attribution,
            self.range,
            read_at,
        );
        let at = completed.attribution.completed_at;
        entry.repeats = repeats.dropped;
        entry.findings = definition
            .updates_after(updates)
            .map(|(_, index)| index)
            .collect();
        if let Some(class) = completed.failure {
            definition.health.failed(class, at);
            entry.outcome = Outcome::Failed;
        } else {
            definition.health.clear_failures(at);
            if let Some(coverage) = &completed.review.coverage {
                definition.health.covered(coverage.level, at);
            }
            let outcome = if definition.update_count() > updates {
                Outcome::Items
            } else {
                Outcome::Nothing
            };
            definition.health.record(outcome, at);
            entry.outcome = outcome;
            // A review that was right about one point is not rejected.
            let (judged, rejected) = if repeats.at_limit {
                (&[][..], 0)
            } else {
                (&entry.findings[..], repeats.dropped)
            };
            definition.rejections.reviewed(returned, judged, rejected);
            entry.rejected = std::mem::take(&mut definition.rejections.unlogged);
            definition.check_back_off(at);
            let starts = &mut definition.review_starts;
            starts.retain(|start| within_hour(*start, at));
            starts.push_back(entry.started_at);
            let limit = definition.settings.reviews_per_hour as usize;
            let spent = frees_at(starts, limit, at).is_some();
            definition.health.budget_spent(spent, at);
            if spent {
                definition.log("budget_spent", None);
            }
        }
        definition.record_review(entry.clone());
        if completed.review.reviewer_session.is_some() {
            let fresh = matches!(
                completed.review.reviewer_start,
                Some(
                    ReviewerStart::Fresh
                        | ReviewerStart::FreshAfterRestart
                        | ReviewerStart::Rotated
                )
            );
            if !fresh || succeeded || definition.saved_session.is_none() {
                definition.reviewer_reviews = if fresh {
                    1
                } else {
                    definition.reviewer_reviews.saturating_add(1)
                };
            }
        }
        definition.raised = completed
            .saved
            .as_ref()
            .filter(|_| succeeded && !lost)
            .map(|saved| Raised {
                conversation: saved.native_id.clone(),
                at: self.known_at,
            });
        if succeeded {
            definition.saved_session = completed.saved;
            if self.next_mark.is_some() {
                definition.commit_mark = self.next_mark;
            }
        }
        if (succeeded || definition.transcript.is_none())
            && let Ok(checkpoint) = self.checkpoint
        {
            definition.transcript = Some(checkpoint);
        }
        let mut review = completed.review;
        review.repeats = entry.repeats;
        let changed: BTreeSet<_> = definition
            .updates_after(updates)
            .map(|(_, index)| index)
            .collect();
        for index in changed {
            if let Some(record) = definition.findings.get(&index) {
                let severity = record.item.rating();
                let name = severity.map_or(&*record.item.kind, |severity| severity.label());
                *review.findings.entry(name.to_owned()).or_default() += 1;
            }
        }
        definition.last_review = Some(review);
    }
}

/// Why a follower's task ended, unless it was asked to stop.
fn end_error(ended: std::result::Result<Result<()>, JoinError>) -> Option<String> {
    match ended {
        Ok(result) => result.err().map(|error| error.to_string()),
        Err(error) => error
            .is_panic()
            .then(|| "The follower task panicked.".to_owned()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_panic_ends_a_follower_with_an_error() {
        let stopped = tokio::spawn(async { Ok(()) }).await;
        assert_eq!(end_error(stopped), None);
        let panicked = tokio::spawn(async { panic!("expected by this test") }).await;
        assert_eq!(
            end_error(panicked).as_deref(),
            Some("The follower task panicked.")
        );
    }
}
