//! The loop: when a turn is due, and what starts, cancels and records it.

use std::{
    borrow::Cow,
    collections::VecDeque,
    path::PathBuf,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use tokio::{
    sync::{Mutex as AsyncMutex, Notify, watch},
    task::JoinHandle,
    time::Instant,
};

use crate::{
    Result,
    config::{ReviewerPlan, Settings},
    health::{Failures, Outcome},
    log,
    state::Review,
    storage::{self, RotationReason},
};

const MANUAL_REPLY_WAIT: Duration = Duration::from_millis(100);
const HOUR: Duration = Duration::from_secs(3600);
const RETRY_FLOOR: Duration = Duration::from_secs(20);

#[derive(Clone)]
pub struct Control {
    pub settings: Settings,
    pub reviewer: ReviewerPlan,
    pub cwd: PathBuf,
    pub timeout: Duration,
    pub paused: bool,
    pub generation: u64,
    pub pause_epoch: u64,
}

pub struct Live {
    pub control: watch::Sender<Control>,
    pub schedule: Arc<Mutex<Schedule>>,
    pub manual_requested: Arc<Notify>,
    pub reviewing: Arc<AtomicBool>,
    pub stop: watch::Sender<bool>,
    pub reviewing_process: Arc<AsyncMutex<()>>,
    pub join: JoinHandle<Result<()>>,
    pub restored_at: Option<u64>,
}

#[derive(Default)]
pub struct Schedule {
    pub manual: Option<watch::Sender<bool>>,
    pub manual_at: Option<Instant>,
    pub last_review_skip_at: Option<u64>,
    pub reviews: VecDeque<ReviewUse>,
    pub failures: Option<Failures>,
}

#[derive(Clone, Copy, serde::Serialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ReviewNow {
    Queued,
    NothingNew,
    Completed,
}

pub struct ReviewUse {
    started: Instant,
    frees_at: u64,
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
    pub fn empty(limit: u32) -> Self {
        Self {
            limit,
            used: 0,
            next_available_at: None,
        }
    }
}

impl Schedule {
    pub fn budget(&mut self, limit: u32) -> Budget {
        let now = Instant::now();
        while self
            .reviews
            .front()
            .is_some_and(|time| now.duration_since(time.started) >= HOUR)
        {
            self.reviews.pop_front();
        }
        let used = self.reviews.len();
        let next_available_at = (limit > 0)
            .then(|| {
                self.reviews
                    .get(used.saturating_sub(limit as usize))
                    .map(|review| review.frees_at)
            })
            .flatten();
        Budget {
            limit,
            used,
            next_available_at,
        }
    }

    pub fn available(&mut self, hourly: u32) -> bool {
        self.budget(hourly).used < hourly as usize
    }

    pub fn record_review(&mut self) {
        self.reviews.push_back(ReviewUse {
            started: Instant::now(),
            frees_at: storage::now_ms().saturating_add(HOUR.as_millis() as u64),
        });
    }
}

impl Live {
    pub fn review_now(&self) -> Result<impl Future<Output = ReviewNow> + use<>> {
        let control = self.control.borrow();
        if control.paused {
            return Err("Follower is paused.".into());
        }
        let mut schedule = self.schedule.lock().unwrap();
        let budget = schedule.budget(control.settings.reviews_per_hour);
        if budget.used >= budget.limit as usize {
            schedule.manual = None;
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

    pub fn budget(&self) -> Budget {
        let limit = self.control.borrow().settings.reviews_per_hour;
        self.schedule.lock().unwrap().budget(limit)
    }

    pub fn set_paused(&self, paused: bool) {
        let mut schedule = self.schedule.lock().unwrap();
        if paused {
            schedule.manual = None;
        } else {
            schedule.failures = None;
        }
        drop(schedule);
        self.control.send_modify(|control| {
            if paused && !control.paused {
                control.pause_epoch = control.pause_epoch.wrapping_add(1);
            }
            control.paused = paused;
        });
    }

    pub fn configure(&self, mut control: Control) -> impl std::future::Future<Output = ()> + use<> {
        let previous = self.control.borrow();
        control.pause_epoch = previous.pause_epoch;
        drop(previous);
        let mut schedule = self.schedule.lock().unwrap();
        if !schedule.available(control.settings.reviews_per_hour) {
            schedule.manual = None;
        }
        schedule.failures = None;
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

    pub fn restored_at(&self) -> Option<u64> {
        self.restored_at
    }

    pub async fn stop(self) -> Result<()> {
        let _ = self.stop.send(true);
        self.join.await?
    }
}

/// What the current turn did, to tell when it only handled findings.
#[derive(Default)]
pub struct TurnWork {
    pub worked: bool,
    pub handled: bool,
    /// Whether there was something to review before it.
    pub dirty: bool,
}

/// A call of seguimi's own tools or a read of its resources.
pub fn is_own_call(name: &str, input: Option<&str>) -> bool {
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

pub struct ConsumedTrigger {
    pub manual: bool,
    pub ended: bool,
    pub tools: u32,
}

pub fn log_entry(control: &Control, reason: &str, trigger: &ConsumedTrigger) -> log::Review {
    log::Review {
        trigger: reason.to_owned(),
        tool_calls: trigger.tools,
        directory: control.cwd.clone(),
        started_at: storage::now_ms(),
        duration_ms: 0,
        outcome: Outcome::Nothing,
        error: None,
        input_tokens: None,
        output_tokens: None,
        prompt_bytes: None,
        coverage: None,
        dropped: 0,
        repeats: 0,
        findings: Vec::new(),
    }
}

pub fn rotation_reason(last: Option<&Review>, threshold: u64) -> Option<RotationReason> {
    let last = last?;
    if last.timed_out {
        Some(RotationReason::Timeout)
    } else if threshold > 0 && last.input_tokens.is_some_and(|tokens| tokens > threshold) {
        Some(RotationReason::InputTokens)
    } else {
        None
    }
}

pub fn retry_deadline(review_deadline: Instant, now: Instant) -> Instant {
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
