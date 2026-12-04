//! The loop: when a turn is due, and starting, cancelling, resuming and
//! recording it. What a turn is about is up to the caller.

use std::{
    borrow::Cow,
    collections::VecDeque,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use serde_json::Value;
use tokio::{
    sync::{Mutex as AsyncMutex, Notify, OwnedMutexGuard, SemaphorePermit, watch},
    task::JoinHandle,
    time::{Instant, Interval, MissedTickBehavior},
};
use uuid::Uuid;

use crate::{
    Result,
    config::{ReviewerPlan, Settings},
    health::{self, ErrorClass, Failures, Hold, Outcome, frees_at, within_hour},
    limits::limits,
    log,
    reviewer::{Launcher, Reply, Turn},
    session::Event,
    storage::{self, ReviewerStart, RotationReason, SavedReviewer},
    text::bounded_redaction,
};

pub const POLL: Duration = Duration::from_millis(200);
const MANUAL_REPLY_WAIT: Duration = Duration::from_millis(100);
const RETRY_FLOOR: Duration = Duration::from_secs(20);

#[derive(Clone)]
pub struct Control {
    pub settings: Settings,
    pub reviewer: ReviewerPlan,
    pub cwd: PathBuf,
    pub generation: u64,
}

pub struct Live {
    control: watch::Sender<Control>,
    schedule: Arc<Mutex<Schedule>>,
    manual_requested: Arc<Notify>,
    reviewing: Arc<AtomicBool>,
    waiting: Arc<AtomicBool>,
    directory: Arc<Mutex<Directory>>,
    stop: watch::Sender<bool>,
    reviewing_process: Arc<AsyncMutex<()>>,
    join: JoinHandle<Result<()>>,
    restored_at: Option<u64>,
}

#[derive(Clone)]
pub struct Directory {
    /// What a review now would cover.
    pub reviewed: PathBuf,
    /// Where the session is, while reviews stay in its last repository.
    pub session: Option<PathBuf>,
}

#[derive(Default)]
struct Schedule {
    manual: Option<watch::Sender<bool>>,
    manual_at: Option<Instant>,
    /// Set while a review runs, to whether it was requested.
    running: Option<bool>,
    last_review_skip_at: Option<u64>,
    last_request_drop_at: Option<u64>,
    past: Past,
    held: Option<Held>,
    /// The hold that `new_hold` returned last, and since when.
    noted: Option<(Hold, u64)>,
}

/// What the pace of the next turns depends on. It is saved, so that a restart
/// does not reset it. Times are Unix milliseconds.
#[derive(Default)]
pub struct Past {
    /// When the turns of the last hour started.
    pub started: VecDeque<u64>,
    /// When the last turn ended.
    pub ended: Option<u64>,
    /// When the last turn that worked started, while rejected reviews slow it down.
    pub backs_off: Option<u64>,
    pub failures: Option<Failures>,
}

/// A trigger that has not started a review yet.
#[derive(Clone, Copy, serde::Serialize, schemars::JsonSchema)]
pub struct Held {
    /// What the trigger was.
    trigger: &'static str,
    /// What it waits for. `floor` ends with a later trigger.
    reason: Hold,
    /// When it happened, in Unix milliseconds.
    since: u64,
    /// When the wait ends in Unix milliseconds, if that is known.
    #[serde(skip_serializing_if = "Option::is_none")]
    until: Option<u64>,
    /// Whether it starts a review by itself.
    #[serde(skip)]
    #[schemars(skip)]
    pending: bool,
}

#[derive(Clone, Copy, serde::Serialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ReviewNow {
    Queued,
    NothingNew,
    Completed,
    /// The follower stopped, or its hourly budget no longer allows the review.
    Cancelled,
}

#[derive(serde::Serialize, schemars::JsonSchema)]
pub struct Budget {
    /// Maximum reviews in an hour.
    limit: u32,
    /// Reviews used in the current window.
    used: usize,
    /// Earliest budget slot expiry in Unix milliseconds.
    next_available_at: Option<u64>,
}

impl Budget {
    /// From the start times of turns. Below the limit, the next slot is the first
    /// one in use that frees.
    pub fn new(limit: u32, started: &VecDeque<u64>) -> Self {
        let now = storage::now_ms();
        let used = started.iter().filter(|at| within_hour(**at, now)).count();
        Self {
            limit,
            used,
            next_available_at: (limit > 0)
                .then(|| frees_at(started, (limit as usize).min(used), now))
                .flatten(),
        }
    }
}

impl Schedule {
    fn budget(&mut self, limit: u32) -> Budget {
        let now = storage::now_ms();
        let started = &mut self.past.started;
        started.retain(|at| within_hour(*at, now));
        Budget::new(limit, started)
    }

    fn available(&mut self, hourly: u32) -> bool {
        self.budget(hourly).used < hourly as usize
    }

    /// Why an automatic turn has to wait, and until when.
    fn hold(&mut self, settings: &Settings, now: u64) -> Option<(Hold, Option<u64>)> {
        if let Some(failures) = self.past.failures.filter(|failures| failures.held(now)) {
            return Some((Hold::Failures, failures.until()));
        }
        let limits = limits();
        for (reason, from, seconds) in [
            (Hold::BackOff, self.past.backs_off, limits.back_off_seconds),
            (Hold::Gap, self.past.ended, limits.min_gap_seconds),
        ] {
            let pause = seconds * 1000;
            if let Some(from) = from
                && now.checked_sub(from).is_some_and(|passed| passed < pause)
            {
                return Some((reason, Some(from + pause)));
            }
        }
        let budget = self.budget(settings.reviews_per_hour);
        (budget.used >= budget.limit as usize).then_some((Hold::Budget, budget.next_available_at))
    }

    /// Keeps a trigger that has to wait, so that it starts a turn later.
    fn wait(&mut self, trigger: &'static str, settings: &Settings) -> bool {
        let now = storage::now_ms();
        let Some((reason, until)) = self.hold(settings, now) else {
            return false;
        };
        let waiting = self.held.filter(|held| held.pending);
        self.held = Some(Held {
            trigger,
            reason,
            since: waiting.map_or(now, |held| held.since),
            until,
            pending: true,
        });
        true
    }
}

impl Live {
    /// Starts `run`, which takes the turns of a follower.
    pub fn start<F: Future<Output = Result<()>> + Send + 'static>(
        launcher: Arc<Launcher>,
        follower: Uuid,
        depth: u64,
        control: Control,
        past: Past,
        restored_at: Option<u64>,
        run: impl FnOnce(Turns) -> F,
    ) -> Self {
        let directory = Arc::new(Mutex::new(Directory {
            reviewed: control.cwd.clone(),
            session: None,
        }));
        let (control, settings) = watch::channel(control);
        let (stop, stopped) = watch::channel(false);
        let reviewing_process = Arc::new(AsyncMutex::new(()));
        let schedule = Arc::new(Mutex::new(Schedule {
            past,
            ..Schedule::default()
        }));
        let manual_requested = Arc::new(Notify::new());
        let reviewing = Arc::new(AtomicBool::new(false));
        let waiting = Arc::new(AtomicBool::new(false));
        let mut timer = tokio::time::interval(POLL);
        timer.set_missed_tick_behavior(MissedTickBehavior::Delay);
        let join = tokio::spawn(run(Turns {
            launcher,
            follower,
            depth,
            stopped,
            settings,
            timer,
            schedule: schedule.clone(),
            manual_requested: manual_requested.clone(),
            reviewing: reviewing.clone(),
            waiting: waiting.clone(),
            directory: directory.clone(),
            reviewing_process: reviewing_process.clone(),
            read_at: (Instant::now(), storage::now_ms()),
            last_check: Instant::now(),
            restarting: restored_at.is_some(),
        }));
        Self {
            control,
            schedule,
            manual_requested,
            reviewing,
            waiting,
            directory,
            stop,
            reviewing_process,
            join,
            restored_at,
        }
    }

    pub fn review_now(&self) -> Result<impl Future<Output = ReviewNow> + use<>> {
        let limit = self.control.borrow().settings.reviews_per_hour;
        let mut schedule = self.schedule.lock().unwrap();
        let budget = schedule.budget(limit);
        if budget.used >= budget.limit as usize {
            return Err(match budget.next_available_at {
                Some(at) => format!("Follower review budget is exhausted. The next review becomes available at {at} (Unix milliseconds)."),
                None => "Follower review budget is disabled. Configure reviews_per_hour above zero to make a review available.".into(),
            }.into());
        }
        let mut outcome = schedule
            .manual
            .get_or_insert_with(|| watch::Sender::new(false))
            .subscribe();
        schedule.manual_at = Some(Instant::now());
        self.manual_requested.notify_one();
        Ok(async move {
            if matches!(
                tokio::time::timeout(MANUAL_REPLY_WAIT, outcome.wait_for(|skipped| *skipped)).await,
                Ok(Ok(_))
            ) {
                ReviewNow::NothingNew
            } else {
                ReviewNow::Queued
            }
        })
    }

    pub fn last_review_skip_at(&self) -> Option<u64> {
        self.schedule.lock().unwrap().last_review_skip_at
    }

    /// When a `review_now` request last ended without a review.
    pub fn last_request_drop_at(&self) -> Option<u64> {
        self.schedule.lock().unwrap().last_request_drop_at
    }

    pub fn budget(&self) -> Budget {
        let limit = self.control.borrow().settings.reviews_per_hour;
        self.schedule.lock().unwrap().budget(limit)
    }

    /// The trigger that waits, if there is one.
    pub fn held(&self) -> Option<Held> {
        self.schedule.lock().unwrap().held
    }

    /// Whether a review that `review_now` asked for will still start after
    /// `configure`, which cancels the one that runs.
    pub fn requested(&self) -> bool {
        let limit = self.control.borrow().settings.reviews_per_hour as usize;
        let mut schedule = self.schedule.lock().unwrap();
        // The cancelled one does not count.
        let cancelled = usize::from(schedule.running.is_some());
        (schedule.manual.is_some() || schedule.running == Some(true))
            && schedule.budget(0).used.saturating_sub(cancelled) < limit
    }

    /// Lets a trigger that waits for the end of back-off start a turn.
    pub fn stop_backing_off(&self) {
        self.schedule.lock().unwrap().past.backs_off = None;
    }

    pub fn configure(&self, control: Control) -> impl std::future::Future<Output = ()> + use<> {
        let mut schedule = self.schedule.lock().unwrap();
        schedule.past.failures = None;
        if let Some(held) = &mut schedule.held {
            held.pending = true;
        }
        drop(schedule);
        self.control.send_replace(control);
        let reviewing_process = self.reviewing_process.clone();
        async move { drop(reviewing_process.lock_owned().await) }
    }

    pub fn active(&self) -> bool {
        !self.join.is_finished()
    }

    pub fn reviewing(&self) -> bool {
        self.reviewing.load(Ordering::Relaxed)
    }

    pub fn waiting(&self) -> bool {
        self.waiting.load(Ordering::Relaxed)
    }

    pub fn directory(&self) -> Directory {
        self.directory.lock().unwrap().clone()
    }

    pub fn restored_at(&self) -> Option<u64> {
        self.restored_at
    }

    pub async fn stop(self) -> Result<()> {
        let _ = self.stop.send(true);
        self.join.await?
    }
}

/// What the session did since the last turn that was taken.
pub struct Progress {
    pub dirty: bool,
    pub ended: bool,
    /// Whether the session is in a turn.
    pub running: bool,
    pub tools: u32,
    /// How many of them were there when a trigger was last passed over.
    passed_over: u32,
    /// Tool calls since the last review that worked.
    pub unreviewed: u32,
    /// The last two user prompts, newest first, in Unix milliseconds.
    pub prompts: [u64; 2],
    pub turn: TurnWork,
    pub last_activity: Option<Instant>,
}

/// What the current turn did, to tell when it only handled items.
#[derive(Default)]
pub struct TurnWork {
    pub worked: bool,
    handled: bool,
    /// Whether there was something to review before it.
    pub dirty: bool,
}

impl Progress {
    pub fn new() -> Self {
        Self {
            dirty: false,
            ended: false,
            running: false,
            tools: 0,
            passed_over: 0,
            unreviewed: 0,
            prompts: [0; 2],
            // The start of the first turn may not be in what is read.
            turn: TurnWork {
                worked: true,
                ..TurnWork::default()
            },
            last_activity: None,
        }
    }

    pub fn observe(&mut self, event: &Event) {
        match event {
            Event::Prompt { tag: None, .. } | Event::Tool { .. } | Event::Note { .. } => {
                self.running = true;
            }
            Event::Ended { .. } | Event::Interrupted { .. } => self.running = false,
            _ => {}
        }
        let mut turn_ended = false;
        match event {
            Event::Prompt {
                text, tag: None, ..
            }
            | Event::Note { text, .. }
                if without_hook_lines(text).trim().is_empty() =>
            {
                return;
            }
            Event::Prompt { at, tag: None, .. } => {
                let at = at.and_then(|at| at.try_into().ok());
                self.prompted(at.unwrap_or_else(storage::now_ms));
            }
            Event::Note { .. } => {}
            Event::Tool { name, input, .. } => {
                if is_own_call(name, input.as_deref()) {
                    self.turn.handled = true;
                } else if name != "ToolSearch" {
                    // Claude Code searches for a tool before its first use.
                    self.turn.worked = true;
                    self.tools = self.tools.saturating_add(1);
                    self.unreviewed = self.unreviewed.saturating_add(1);
                }
            }
            Event::ToolResult { .. } => {}
            Event::Ended { .. } | Event::Interrupted { .. } => turn_ended = true,
            _ => return,
        }
        self.dirty = true;
        if turn_ended {
            let turn = std::mem::take(&mut self.turn);
            if turn.handled && !turn.worked {
                // Its activity goes with the next review.
                self.dirty = turn.dirty;
            } else {
                self.ended = true;
            }
            self.turn.dirty = self.dirty;
        }
    }

    /// Adds a user prompt. One that was read before changes nothing.
    pub fn prompted(&mut self, at: u64) {
        let now = storage::now_ms();
        // Forget a time from a clock that was ahead.
        self.prompts = self.prompts.map(|at| if at > now { 0 } else { at });
        let at = at.min(now);
        if !self.prompts.contains(&at) {
            let mut times = [at, self.prompts[0], self.prompts[1]];
            times.sort_by_key(|at| std::cmp::Reverse(*at));
            self.prompts = [times[0], times[1]];
        }
    }

    /// Whether there is new activity for a turn with this trigger.
    pub fn is_due(&self, reason: &str) -> bool {
        // A turn that has only handled items so far can wait.
        self.dirty && (reason != "interval" || self.turn.dirty || self.turn.worked)
    }
}

/// A call of seguimi's own tools or a read of its resources.
fn is_own_call(name: &str, input: Option<&str>) -> bool {
    let mut parts = name.split("__");
    parts.next() == Some("mcp")
        && parts
            .next()
            .is_some_and(|server| server == "seguimi" || server.ends_with("_seguimi"))
        || matches!(name, "ReadMcpResourceTool" | "read_mcp_resource")
            && input.is_some_and(|input| input.contains("seguimi://"))
}

pub fn without_hook_lines(text: &str) -> Cow<'_, str> {
    let injected = |line: &str| line.trim_start().starts_with("[seguimi]");
    if text.lines().any(injected) {
        Cow::Owned(
            text.lines()
                .filter(|line| !injected(line))
                .collect::<Vec<_>>()
                .join("\n"),
        )
    } else {
        Cow::Borrowed(text)
    }
}

/// What one turn is asked. The event that started it is the trigger that
/// `Turns::trigger` returned, and `Control` holds the provider and the limits.
pub struct Request<'a> {
    /// The conversation of the last turn. It is resumed when the provider and
    /// the directory are the same and `rotated` is false.
    pub saved: Option<&'a SavedReviewer>,
    pub rotated: bool,
    /// The prompt for a conversation: the resumed one, or a new one.
    pub prompt: &'a (dyn Fn(Option<&SavedReviewer>) -> String + Sync),
    /// The prompt that asks for an unreadable reply again, with the reason.
    pub retry: fn(&str) -> String,
    /// The JSON Schema of the reply.
    pub schema: &'a str,
    /// Where turns began. Its deny rules apply as well.
    pub started_in: &'a Path,
    /// Called with each conversation that the provider names.
    pub seen: &'a (dyn Fn(&str) + Sync),
}

/// The response to a request. A cancelled turn has none.
pub struct Response<T> {
    /// The reply, as the caller read it.
    pub reply: std::result::Result<T, Failure>,
    pub record: Record,
    /// The conversation that the next turn can resume.
    pub conversation: Option<SavedReviewer>,
}

pub struct Failure {
    pub class: ErrorClass,
    pub error: String,
}

/// What is known about a turn, whether it replied or failed.
pub struct Record {
    clock: Instant,
    pub started_at: u64,
    pub completed_at: u64,
    pub duration_ms: u64,
    pub session_id: Option<String>,
    pub start: Option<ReviewerStart>,
    pub resume_error: Option<String>,
    pub provenance: Option<Value>,
    pub retried: bool,
    pub timed_out: bool,
    pub input_tokens: Option<u64>,
    pub output_tokens: Option<u64>,
    pub prompt_bytes: Option<usize>,
    pub warnings: Vec<String>,
    /// Paths that could not be read.
    pub denied: Vec<PathBuf>,
}

impl Record {
    /// Starts the clock of a turn.
    pub fn start() -> Self {
        Self {
            clock: Instant::now(),
            started_at: storage::now_ms(),
            completed_at: 0,
            duration_ms: 0,
            session_id: None,
            start: None,
            resume_error: None,
            provenance: None,
            retried: false,
            timed_out: false,
            input_tokens: None,
            output_tokens: None,
            prompt_bytes: None,
            warnings: Vec::new(),
            denied: Vec::new(),
        }
    }

    pub fn failed<T>(self, error: &crate::Error) -> Response<T> {
        let error = error.to_string();
        let class = if self.timed_out {
            ErrorClass::Timeout
        } else {
            ErrorClass::of(&error)
        };
        self.response(Err(Failure::new(class, &health::summary(&error))), None)
    }

    fn response<T>(
        mut self,
        reply: std::result::Result<T, Failure>,
        conversation: Option<SavedReviewer>,
    ) -> Response<T> {
        self.duration_ms = self
            .clock
            .elapsed()
            .as_millis()
            .try_into()
            .unwrap_or(u64::MAX);
        self.completed_at = storage::now_ms();
        Response {
            reply,
            record: self,
            conversation,
        }
    }
}

impl Failure {
    fn new(class: ErrorClass, error: &str) -> Self {
        Self {
            class,
            error: bounded_redaction(error, 1024),
        }
    }
}

/// The right to take one turn, until it is dropped.
pub struct Admission<'a> {
    _slot: SemaphorePermit<'a>,
    _process: OwnedMutexGuard<()>,
}

/// Shows a follower as reviewing until it is dropped.
pub struct Reviewing(Arc<AtomicBool>);

impl Drop for Reviewing {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Relaxed);
    }
}

/// Paces and takes the turns of one follower.
pub struct Turns {
    pub launcher: Arc<Launcher>,
    follower: Uuid,
    depth: u64,
    pub stopped: watch::Receiver<bool>,
    settings: watch::Receiver<Control>,
    timer: Interval,
    schedule: Arc<Mutex<Schedule>>,
    manual_requested: Arc<Notify>,
    reviewing: Arc<AtomicBool>,
    /// Set while the caller waits to save what a turn changed.
    pub waiting: Arc<AtomicBool>,
    pub directory: Arc<Mutex<Directory>>,
    reviewing_process: Arc<AsyncMutex<()>>,
    /// When the activity in memory was read.
    pub read_at: (Instant, u64),
    pub last_check: Instant,
    restarting: bool,
}

impl Turns {
    /// Waits until there may be something to do. `None` means to stop.
    pub async fn next(&mut self) -> Option<Control> {
        tokio::select! {
            biased;
            _ = self.stopped.wait_for(|stopped| *stopped) => return None,
            _ = self.timer.tick() => {}
            _ = self.manual_requested.notified() => {}
            changed = self.settings.changed() => { if changed.is_err() { return None } }
        }
        Some(self.settings.borrow_and_update().clone())
    }

    /// Whether `review_now` is waiting for a turn.
    pub fn requested(&self) -> bool {
        self.schedule.lock().unwrap().manual.is_some()
    }

    /// Takes a `review_now` request that cannot start, because the follower stops or
    /// the hourly budget no longer allows it. Its caller was told that it is queued.
    pub fn dropped_request(&self) -> Option<log::Review> {
        let control = self.settings.borrow();
        let mut schedule = self.schedule.lock().unwrap();
        if !*self.stopped.borrow() && schedule.available(control.settings.reviews_per_hour) {
            return None;
        }
        schedule.manual.take()?;
        schedule.last_request_drop_at = Some(storage::now_ms());
        let trigger = ConsumedTrigger {
            manual: true,
            held: None,
            ended: false,
            tools: 0,
        };
        let mut entry = log_entry(&control, "manual", &trigger);
        entry.outcome = Outcome::Cancelled;
        Some(entry)
    }

    /// Whether `Control` changed since the last `next`.
    pub fn reconfigured(&self) -> bool {
        self.settings.has_changed().unwrap_or(true)
    }

    /// `None` when the follower was stopped first.
    pub async fn unless_stopped<T>(&mut self, work: impl Future<Output = T>) -> Option<T> {
        tokio::select! {
            biased;
            _ = self.stopped.wait_for(|stopped| *stopped) => None,
            done = work => Some(done),
        }
    }

    /// The trigger that makes a turn due now. One that has to wait is kept and
    /// starts a single turn later.
    pub fn trigger(&self, control: &Control, progress: &Progress) -> Option<&'static str> {
        let settings = &control.settings;
        let mut schedule = self.schedule.lock().unwrap();
        if schedule.manual.is_some() && schedule.available(settings.reviews_per_hour) {
            return Some("manual");
        }
        if !settings.automatic {
            return None;
        }
        let waiting = schedule.held.filter(|held| held.pending);
        let trigger = self
            .automatic(progress)
            .or(waiting.map(|held| held.trigger))?;
        (!schedule.wait(trigger, settings)).then_some(trigger)
    }

    /// Whether this trigger has to wait after all.
    pub fn wait(&self, trigger: &'static str, control: &Control) -> bool {
        let mut schedule = self.schedule.lock().unwrap();
        schedule.wait(trigger, &control.settings)
    }

    /// Called while the follower is being saved, so that a later end of back-off is
    /// not lost.
    pub fn back_off(&self, since: Option<u64>) {
        self.schedule.lock().unwrap().past.backs_off = since;
    }

    /// The trigger that has to wait and the reason, once for each reason.
    pub fn new_hold(&self) -> Option<(&'static str, Hold)> {
        let mut schedule = self.schedule.lock().unwrap();
        let held = schedule.held?;
        let hold = Some((held.reason, held.since));
        (std::mem::replace(&mut schedule.noted, hold) != hold)
            .then_some((held.trigger, held.reason))
    }

    fn automatic(&self, progress: &Progress) -> Option<&'static str> {
        let now = Instant::now();
        let limits = limits();
        if limits.turn_end && progress.ended {
            return Some("turn_end");
        }
        if progress.tools.saturating_sub(progress.passed_over) >= limits.tool_calls {
            return Some("tool_calls");
        }
        let interval = Duration::from_secs(limits.interval_seconds);
        let idle = Duration::from_secs(limits.idle_seconds);
        (now.duration_since(self.last_check) >= interval
            && progress
                .last_activity
                .is_some_and(|last| now.duration_since(last) <= idle))
        .then_some("interval")
    }

    /// Leaves the activity to the turn of a later trigger.
    pub fn pass_over(&self, trigger: &'static str, progress: &mut Progress) {
        progress.ended = false;
        progress.passed_over = progress.tools;
        self.schedule.lock().unwrap().held = Some(Held {
            trigger,
            reason: Hold::Floor,
            since: storage::now_ms(),
            until: None,
            pending: false,
        });
    }

    /// Waits for a free slot. A queued turn does not spend its timeout or budget
    /// before that. `None` when it should no longer run.
    pub async fn admit<'a>(
        &mut self,
        launcher: &'a Launcher,
        control: &Control,
    ) -> Result<Option<Admission<'a>>> {
        let mut updates = self.settings.clone();
        let admission = async {
            let _ = updates
                .wait_for(|latest| latest.generation != control.generation)
                .await;
        };
        #[cfg(debug_assertions)]
        if launcher.slots.available_permits() == 0
            && std::env::var_os("SEGUIMI_TEST_LOG_REVIEW_QUEUE").is_some()
        {
            eprintln!("seguimi test: waiting for a review slot: {}", self.follower);
        }
        let slot = tokio::select! {
            biased;
            _ = self.stopped.wait_for(|stopped| *stopped) => return Ok(None),
            () = admission => return Ok(None),
            permit = launcher.slots.acquire() => permit?,
        };
        let process = self.reviewing_process.clone().lock_owned().await;
        if *self.stopped.borrow() || self.reconfigured() {
            return Ok(None);
        }
        Ok(Some(Admission {
            _slot: slot,
            _process: process,
        }))
    }

    /// Uses the trigger and one turn of the hourly budget.
    pub fn begin(&mut self, reason: &str, progress: &mut Progress) -> (ConsumedTrigger, Reviewing) {
        let trigger = self.consume_trigger(reason, false, progress);
        let mut schedule = self.schedule.lock().unwrap();
        schedule.past.started.push_back(storage::now_ms());
        schedule.running = Some(trigger.manual);
        drop(schedule);
        self.reviewing.store(true, Ordering::Relaxed);
        (trigger, Reviewing(self.reviewing.clone()))
    }

    /// Settles the budget and the schedule after a recorded turn.
    pub fn finish(&mut self, failures: Option<Failures>, succeeded: bool) {
        let mut schedule = self.schedule.lock().unwrap();
        schedule.past.failures = failures;
        schedule.past.ended = Some(storage::now_ms());
        schedule.running = None;
        if !succeeded {
            // The next review covers the same activity, so this one is free.
            schedule.past.started.pop_back();
            return;
        }
        self.restarting = false;
    }

    /// With `skipped`, there was nothing to take a turn for.
    pub fn consume_trigger(
        &self,
        reason: &str,
        skipped: bool,
        progress: &mut Progress,
    ) -> ConsumedTrigger {
        let mut schedule = self.schedule.lock().unwrap();
        let manual = if reason == "manual" {
            // A later request stays, because this check did not read the work before it.
            let read = schedule.manual_at.is_none_or(|at| at <= self.read_at.0);
            let manual = schedule.manual.take_if(|_| read);
            if skipped && let Some(outcome) = &manual {
                outcome.send_replace(true);
                schedule.last_review_skip_at = Some(storage::now_ms());
            }
            manual.is_some()
        } else {
            false
        };
        progress.passed_over = 0;
        ConsumedTrigger {
            manual,
            held: schedule.held.take().filter(|held| held.pending),
            ended: std::mem::take(&mut progress.ended),
            tools: std::mem::take(&mut progress.tools),
        }
    }

    /// Gives back the trigger and the budget of a cancelled turn.
    pub fn restore_trigger(&self, trigger: ConsumedTrigger, progress: &mut Progress) {
        if *self.stopped.borrow() {
            return;
        }
        let latest = self.settings.borrow();
        let mut schedule = self.schedule.lock().unwrap();
        // The review runs again, so the cancelled launch does not count.
        schedule.past.started.pop_back();
        schedule.running = None;
        schedule.held = trigger.held;
        if trigger.manual {
            if schedule.available(latest.settings.reviews_per_hour) {
                schedule
                    .manual
                    .get_or_insert_with(|| watch::Sender::new(false));
            } else {
                schedule.last_request_drop_at = Some(storage::now_ms());
            }
        }
        progress.ended = trigger.ended;
        progress.tools = trigger.tools;
    }

    /// Takes one turn. A conversation that cannot be resumed is replaced by a new
    /// one, and a reply that `read` rejects is asked for once more. Returns `None`
    /// when the turn was cancelled.
    pub async fn take<T>(
        &self,
        control: &Control,
        mut record: Record,
        request: &Request<'_>,
        read: impl Fn(&Reply) -> std::result::Result<T, String>,
    ) -> Option<Response<T>> {
        match self.perform(control, &mut record, request, read).await {
            Ok(Some((reply, conversation))) => Some(record.response(reply, conversation)),
            Ok(None) => None,
            Err(error) => Some(record.failed(&error)),
        }
    }

    async fn perform<T>(
        &self,
        control: &Control,
        record: &mut Record,
        request: &Request<'_>,
        read: impl Fn(&Reply) -> std::result::Result<T, String>,
    ) -> Result<Option<(std::result::Result<T, Failure>, Option<SavedReviewer>)>> {
        let timeout = Duration::from_secs(limits().timeout_seconds);
        let mut deadline = record.clock + timeout;
        let saved = request.saved.filter(|saved| {
            !request.rotated
                && saved.provider == control.reviewer.provider
                && saved.cwd == control.cwd
        });
        let mut result = None;
        if let Some(saved) = saved {
            let prompt = (request.prompt)(Some(saved));
            record.start = Some(ReviewerStart::Resumed);
            record.prompt_bytes = Some(prompt.len());
            match self
                .assignment(control, request, Some(&saved.native_id), &prompt, deadline)
                .await
            {
                Ok(None) => return Ok(None),
                Ok(Some(native)) if native.error.is_none() || native.timed_out => {
                    if native.error.is_some() && native.session_id.is_none() {
                        // It ended before the CLI confirmed the conversation.
                        record.start = None;
                    }
                    result = Some(native)
                }
                Ok(Some(native)) => {
                    record.output_tokens = native.output_tokens;
                    record.resume_error = native
                        .error
                        .map(|error| bounded_redaction(&health::summary(&error), 1024));
                }
                Err(error) => {
                    record.resume_error = Some(bounded_redaction(&error.to_string(), 1024));
                }
            }
        }
        let mut native = if let Some(native) = result {
            native
        } else {
            record.start = Some(if request.rotated {
                ReviewerStart::Rotated
            } else if self.restarting || saved.is_some() {
                ReviewerStart::FreshAfterRestart
            } else {
                ReviewerStart::Fresh
            });
            let prompt = (request.prompt)(None);
            record.prompt_bytes = Some(prompt.len());
            // A resume that failed late must leave time for a useful attempt.
            deadline = deadline.max(Instant::now() + timeout / 2);
            let Some(native) = self
                .assignment(control, request, None, &prompt, deadline)
                .await?
            else {
                return Ok(None);
            };
            native
        };
        loop {
            record.denied.append(&mut native.denied);
            record.session_id.clone_from(&native.session_id);
            record.provenance = Some(native.provenance(&control.reviewer));
            for warning in std::mem::take(&mut native.warnings) {
                if !record.warnings.contains(&warning) {
                    record.warnings.push(warning);
                }
            }
            record.input_tokens = native.input_tokens.or(record.input_tokens);
            if let Some(output) = native.output_tokens {
                record.output_tokens =
                    Some(record.output_tokens.unwrap_or(0).saturating_add(output));
            }
            record.timed_out = native.timed_out;
            if native.timed_out {
                // The CLI wrapper names what was left of the limit at launch.
                return Err(format!(
                    "The {} review did not finish within {} seconds.",
                    control.reviewer.provider,
                    timeout.as_secs()
                )
                .into());
            }
            if let Some(error) = native.error {
                return Err(error.into());
            }
            match read(&native) {
                Ok(reply) => {
                    let conversation = native.session_id.map(|native_id| SavedReviewer {
                        native_id,
                        provider: control.reviewer.provider,
                        cwd: control.cwd.clone(),
                    });
                    return Ok(Some((Ok(reply), conversation)));
                }
                Err(error) if record.retried => {
                    // The text of an unreadable reply says nothing about the CLI.
                    return Ok(Some((Err(Failure::new(ErrorClass::Other, &error)), None)));
                }
                Err(error) => {
                    let retry = (request.retry)(&bounded_redaction(&error, 1024));
                    record.retried = true;
                    let Some(next) = self
                        .assignment(
                            control,
                            request,
                            native.session_id.as_deref(),
                            &retry,
                            retry_deadline(deadline, Instant::now()),
                        )
                        .await?
                    else {
                        return Ok(None);
                    };
                    native = next;
                }
            }
        }
    }

    async fn assignment(
        &self,
        control: &Control,
        request: &Request<'_>,
        resume: Option<&str>,
        prompt: &str,
        deadline: Instant,
    ) -> Result<Option<Reply>> {
        let mut stopped = self.stopped.clone();
        let mut updates = self.settings.clone();
        let cancelled =
            || *self.stopped.borrow() || self.settings.borrow().generation != control.generation;
        if cancelled() {
            return Ok(None);
        }
        let stop = async {
            tokio::select! {
                _ = stopped.wait_for(|stopped| *stopped) => {}
                _ = updates.wait_for(|latest| latest.generation != control.generation) => {}
            }
        };
        let result = self
            .launcher
            .review(
                &control.reviewer,
                &control.cwd,
                self.depth.saturating_add(1),
                Turn {
                    follower: self.follower,
                    prompt,
                    started_in: request.started_in,
                    resume,
                    schema: request.schema,
                    deadline,
                },
                stop,
            )
            .await;
        if let Ok(result) = &result
            && let Some(id) = &result.session_id
        {
            (request.seen)(id);
        }
        if cancelled() {
            return Ok(None);
        }
        result.map(Some)
    }
}

pub struct ConsumedTrigger {
    manual: bool,
    held: Option<Held>,
    ended: bool,
    tools: u32,
}

pub fn log_entry(control: &Control, reason: &str, trigger: &ConsumedTrigger) -> log::Review {
    log::Review {
        trigger: reason.to_owned(),
        tool_calls: trigger.tools,
        held: trigger
            .held
            .filter(|_| !trigger.manual)
            .map(|held| held.reason),
        directory: control.cwd.clone(),
        started_at: storage::now_ms(),
        duration_ms: 0,
        outcome: Outcome::Nothing,
        error: None,
        input_tokens: None,
        output_tokens: None,
        prompt_bytes: None,
        coverage: None,
        range: None,
        dropped: 0,
        repeats: 0,
        rejected: 0,
        findings: Vec::new(),
    }
}

/// Why the next turn starts a new conversation, from how the last one ended.
pub fn rotation_reason(
    timed_out: bool,
    input_tokens: Option<u64>,
    threshold: u64,
) -> Option<RotationReason> {
    if timed_out {
        Some(RotationReason::Timeout)
    } else if input_tokens.is_some_and(|tokens| tokens > threshold) {
        Some(RotationReason::InputTokens)
    } else {
        None
    }
}

fn retry_deadline(review_deadline: Instant, now: Instant) -> Instant {
    review_deadline.max(now + RETRY_FLOOR)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn retry_uses_the_review_deadline_unless_the_floor_is_larger() {
        let now = Instant::now();
        let deadline = now + Duration::from_secs(30);
        assert_eq!(retry_deadline(deadline, now), deadline);
        assert_eq!(
            retry_deadline(deadline, now + Duration::from_secs(25)),
            now + Duration::from_secs(45)
        );
        assert_eq!(
            retry_deadline(deadline, now + Duration::from_secs(35)),
            now + Duration::from_secs(55)
        );
    }
}
