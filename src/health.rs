//! How a follower's reviews end, when a failed one runs again, and what the
//! session is told about it.

use std::collections::VecDeque;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::storage::Unknown;

const MINUTE: u64 = 60 * 1000;
pub const HOUR: u64 = 60 * MINUTE;

#[derive(Clone, Copy, Debug, Deserialize, Eq, JsonSchema, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ErrorClass {
    SignIn,
    Cli,
    Sandbox,
    Path,
    Timeout,
    Limit,
    Network,
    /// Anything else, including a class written by another build.
    #[serde(other)]
    Other,
}

impl ErrorClass {
    /// The class of a reviewer's error text. CLIs report most failures only as
    /// text, so a reworded message becomes `Other`, which is retried.
    pub fn of(error: &str) -> Self {
        const SIGNS: &[(ErrorClass, &[&str])] = &[
            (ErrorClass::Path, &["reviewer cannot run here"]),
            (
                ErrorClass::Cli,
                &[
                    "cannot find binary path",
                    "binary not found in path",
                    "unknown option",
                    "unexpected argument",
                    "codex rejected the configuration",
                    "issue with the selected model",
                    "model is not supported when using",
                ],
            ),
            (
                ErrorClass::Sandbox,
                &[
                    "sandbox required",
                    "sandbox requires",
                    "sandbox is required",
                    "sandbox unavailable",
                    "sandbox is unavailable",
                    "sandbox is not available",
                ],
            ),
            (
                ErrorClass::SignIn,
                &[
                    "codex authentication failed",
                    "401 unauthorized",
                    "missing bearer or basic authentication",
                    "authentication_error",
                    "invalid api key",
                    "not logged in",
                    "run /login",
                    "claude login",
                    "codex login",
                    "oauth token has expired",
                ],
            ),
            (
                ErrorClass::Limit,
                &[
                    "rate limit",
                    "rate_limit",
                    "usage limit",
                    "hit your limit",
                    "limit reached",
                    "too many requests",
                    "quota",
                    "overloaded",
                ],
            ),
            (
                ErrorClass::Network,
                &[
                    "connection error",
                    "connection refused",
                    "connection reset",
                    "could not resolve",
                    "error sending request",
                    "stream disconnected",
                    "fetch failed",
                    "econn",
                    "enotfound",
                    "network error",
                    "service unavailable",
                ],
            ),
        ];
        let text = diagnostics(error).to_ascii_lowercase();
        SIGNS
            .iter()
            .find(|(_, signs)| signs.iter().any(|sign| text.contains(sign)))
            .map_or(Self::Other, |(class, _)| *class)
    }

    /// Whether the same review fails again until someone changes something.
    fn permanent(self) -> bool {
        matches!(self, Self::SignIn | Self::Cli | Self::Sandbox | Self::Path)
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::SignIn => "sign-in",
            Self::Cli => "reviewer CLI or its options",
            Self::Sandbox => "missing sandbox, which needs bubblewrap and socat on Linux",
            Self::Path => "unsafe path",
            Self::Timeout => "timeout",
            Self::Limit => "rate or usage limit",
            Self::Network => "network",
            Self::Other => "unrecognized error",
        }
    }
}

/// What to keep of a reviewer's error text.
pub fn summary(error: &str) -> String {
    const UNKNOWN_MODEL: &[&str] = &[
        "unrecognized_model",
        "issue with the selected model",
        "model is not supported when using",
    ];
    let mut text = diagnostics(error);
    if text.lines().count() < 2 {
        // A result without an error text can still say why it ended.
        error
            .lines()
            .filter_map(|line| serde_json::from_str::<Value>(line).ok())
            .filter(|event| event["type"] == "result")
            .filter_map(|event| {
                let reason = event["terminal_reason"].as_str();
                reason.or(event["subtype"].as_str()).map(str::to_owned)
            })
            .for_each(|reason| push_line(&reason, &mut text));
    }
    if text.trim().is_empty() {
        text = "The reviewer failed without an error message.".to_owned();
    }
    if UNKNOWN_MODEL.iter().any(|sign| text.contains(sign)) {
        text.insert_str(
            0,
            "The reviewer CLI does not know the model in the `model` setting.\n",
        );
    }
    text.truncate(text.trim_end().len());
    text
}

/// Whether an error message is the JSON body of a response, and not an event of the
/// CLI, which can quote what the reviewer read.
fn is_error_body(error: &str) -> bool {
    serde_json::from_str::<Value>(error).is_ok_and(|body| {
        let kind = &body["type"];
        body.is_object()
            && (kind.is_null() || kind.as_str().is_some_and(|kind| kind.ends_with("error")))
    })
}

/// Leave out everything but the errors from lines that are JSON events. The
/// rest can quote files and command output the reviewer read.
fn diagnostics(error: &str) -> String {
    let mut text = String::new();
    for line in error.lines() {
        match serde_json::from_str::<Value>(line) {
            Ok(Value::Array(events)) => events
                .iter()
                .for_each(|event| event_error(event, &mut text)),
            Ok(event @ Value::Object(_)) => event_error(&event, &mut text),
            _ => push_line(line, &mut text),
        }
    }
    // The body of a response can have its message in another field.
    if text.trim().is_empty() && is_error_body(error) {
        error.clone_into(&mut text);
    }
    text
}

fn event_error(event: &Value, text: &mut String) {
    let failed = event["is_error"] == true;
    let message = event["type"] == "error";
    let errors = event["errors"].as_array().filter(|_| failed);
    [
        event["result"].as_str().filter(|_| failed),
        event["message"].as_str().filter(|_| message),
        event["error"].as_str(),
        event["error"]["message"].as_str(),
    ]
    .into_iter()
    .chain(errors.into_iter().flatten().map(Value::as_str))
    .flatten()
    .for_each(|error| push_line(error, text));
}

fn push_line(line: &str, text: &mut String) {
    text.push_str(line);
    text.push('\n');
}

/// Reviews that failed since the last one that worked.
#[derive(Clone, Copy, Debug, Deserialize, JsonSchema, Serialize)]
pub struct Failures {
    /// Failed reviews in a row.
    pub count: u32,
    /// Class of the last error.
    pub class: ErrorClass,
    /// Time of the last failure in Unix milliseconds.
    pub at: u64,
    /// Two errors in a row that retrying does not fix. The follower waits for
    /// `configure` or `review_now`.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub stopped: bool,
}

impl Failures {
    /// Whether automatic reviews wait. A manual review never does.
    pub fn held(self, now: u64) -> bool {
        if self.class.permanent() {
            return self.stopped;
        }
        now.checked_sub(self.at)
            .is_some_and(|elapsed| elapsed < self.delay())
    }

    fn delay(self) -> u64 {
        match self.count {
            1 => 5 * MINUTE,
            2 => 15 * MINUTE,
            _ => HOUR,
        }
    }

    /// When a wait ends by itself.
    pub fn until(self) -> Option<u64> {
        (!self.stopped).then(|| self.at + self.delay())
    }
}

/// Why a trigger has not started a review.
#[derive(Clone, Copy, Debug, Deserialize, Eq, JsonSchema, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Hold {
    /// Few tool calls, and no changed files.
    Floor,
    /// Too soon after the last review.
    Gap,
    /// No review left under `reviews_per_hour`.
    Budget,
    /// The last reviews were rejected.
    BackOff,
    /// The last review failed.
    Failures,
    /// Written by another build.
    #[serde(other)]
    #[schemars(skip)]
    Other,
}

#[derive(Clone, Copy, Debug, Deserialize, JsonSchema, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Outcome {
    /// The review added something to `updates`.
    Items,
    Nothing,
    Failed,
    Cancelled,
    /// Nothing had changed, so no reviewer ran. Only in the review log.
    #[schemars(skip)]
    Skipped,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, JsonSchema, PartialEq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Level {
    Full,
    Partial,
    None,
    /// The reviewer did not say, or another build wrote it.
    #[serde(other)]
    Unknown,
}

impl Level {
    pub fn label(self) -> &'static str {
        match self {
            Self::Full => "full",
            Self::Partial => "partial",
            Self::None => "none",
            Self::Unknown => "unknown",
        }
    }
}

#[derive(Clone, Copy, Debug, Deserialize, JsonSchema, Serialize)]
pub struct LastOutcome {
    pub outcome: Outcome,
    /// When the review ended, in Unix milliseconds.
    pub at: u64,
}

/// Something the session is told once, until it clears.
#[derive(Debug, Default, Deserialize, Serialize)]
#[serde(default)]
struct Condition {
    active: bool,
    told: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    told_at: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    cleared_at: Option<u64>,
}

impl Condition {
    /// Returns whether it changed.
    fn set(&mut self, active: bool, now: u64) -> bool {
        let changed = self.active != active;
        if active {
            self.active = true;
        } else {
            self.clear(now);
        }
        changed
    }

    fn clear(&mut self, now: u64) {
        if self.told {
            self.cleared_at = Some(now);
        }
        self.active = false;
        self.told = false;
    }

    fn tell(&mut self, line: String, now: u64) -> String {
        self.told = true;
        self.told_at = Some(now);
        line
    }

    /// One that comes back soon after the session was told waits out the hour.
    fn due(&self, now: u64) -> bool {
        self.active && !self.told && !self.cleared_at.is_some_and(|at| within_hour(at, now))
    }
}

pub fn within_hour(at: u64, now: u64) -> bool {
    now.checked_sub(at).is_some_and(|elapsed| elapsed < HOUR)
}

/// When the next of at most `limit` events in an hour is possible, if none is
/// possible now.
pub fn frees_at(times: &VecDeque<u64>, limit: usize, now: u64) -> Option<u64> {
    let recent = || times.iter().filter(|at| within_hour(**at, now));
    let first = recent().count().checked_sub(limit)?;
    recent().nth(first).map(|at| at + HOUR)
}

/// When limits that are spent return.
pub struct Returns {
    pub budget: Option<u64>,
    pub lines: Option<u64>,
}

#[derive(Debug, Default, Deserialize, Serialize)]
pub struct Health {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_outcome: Option<LastOutcome>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failures: Option<Failures>,
    #[serde(default)]
    failing: Condition,
    #[serde(default)]
    stopped: Condition,
    #[serde(default)]
    ended: Condition,
    #[serde(default)]
    unrestored: Condition,
    #[serde(default)]
    blind: Condition,
    #[serde(default)]
    backing_off: Condition,
    #[serde(default)]
    budget: Condition,
    #[serde(default)]
    lines: Condition,
    #[serde(default)]
    first: Condition,
    /// Whether no review of a new follower has worked yet.
    #[serde(default)]
    unproven: bool,
    /// Whether that review had items.
    #[serde(default)]
    first_items: bool,
    /// Reviews in a row that did not see everything.
    #[serde(default)]
    partial: u32,
    #[serde(flatten)]
    unknown: Unknown,
}

impl Health {
    /// For a new follower, which reports its first review.
    pub fn new() -> Self {
        Self {
            unproven: true,
            ..Self::default()
        }
    }

    pub fn record(&mut self, outcome: Outcome, at: u64) {
        self.last_outcome = Some(LastOutcome { outcome, at });
        if matches!(outcome, Outcome::Items | Outcome::Nothing) && self.unproven {
            self.unproven = false;
            self.first.active = true;
            self.first_items = matches!(outcome, Outcome::Items);
        }
    }

    pub fn failed(&mut self, class: ErrorClass, at: u64) {
        self.record(Outcome::Failed, at);
        let previous = self.failures;
        let count = previous.map_or(0, |failures| failures.count) + 1;
        let stopped =
            class.permanent() && previous.is_some_and(|failures| failures.class.permanent());
        self.failures = Some(Failures {
            count,
            class,
            at,
            stopped,
        });
        // Trying again does not add a sandbox.
        self.failing.active = count > 1 || class == ErrorClass::Sandbox;
        if stopped {
            self.stopped.active = true;
        } else {
            self.stopped.clear(at);
        }
    }

    pub fn clear_failures(&mut self, now: u64) {
        self.failures = None;
        self.failing.clear(now);
        self.stopped.clear(now);
    }

    /// One review that saw nothing is reported, and so are two in a row that saw
    /// a part.
    pub fn covered(&mut self, level: Level, now: u64) {
        match level {
            Level::Full => {
                self.partial = 0;
                self.blind.clear(now);
            }
            Level::Partial | Level::None => {
                self.partial += 1;
                self.blind.active |= level == Level::None || self.partial > 1;
            }
            Level::Unknown => {}
        }
    }

    /// Drops what `notify` has not told the session yet.
    pub fn drop_notices(&mut self) {
        for condition in [
            &mut self.blind,
            &mut self.backing_off,
            &mut self.budget,
            &mut self.lines,
            &mut self.first,
        ] {
            condition.active &= condition.told;
        }
    }

    /// Returns whether it changed.
    pub fn backed_off(&mut self, active: bool, now: u64) -> bool {
        self.backing_off.set(active, now)
    }

    pub fn budget_spent(&mut self, active: bool, now: u64) {
        self.budget.set(active, now);
    }

    pub fn lines_spent(&mut self, active: bool, now: u64) {
        self.lines.set(active, now);
    }

    pub fn task_ended(&mut self) {
        self.ended.active = true;
    }

    pub fn not_restored(&mut self) {
        self.unrestored.active = true;
    }

    pub fn is_unrestored(&self) -> bool {
        self.unrestored.active
    }

    pub fn task_started(&mut self, now: u64) {
        self.ended.clear(now);
        self.unrestored.clear(now);
    }

    /// How many status lines about this follower went out in the last hour.
    pub fn told_within_hour(&self, now: u64) -> usize {
        [
            &self.failing,
            &self.stopped,
            &self.ended,
            &self.unrestored,
            &self.blind,
            &self.backing_off,
            &self.budget,
            &self.lines,
            &self.first,
        ]
        .into_iter()
        .filter(|condition| condition.told_at.is_some_and(|at| within_hour(at, now)))
        .count()
    }

    /// The next status line and the condition it reports. Fixed text only.
    fn due(&mut self, follower: &str, paused: bool, now: u64) -> Option<(String, &mut Condition)> {
        let (text, condition) = if self.unrestored.due(now) {
            (
                "was not restored after a reload".to_owned(),
                &mut self.unrestored,
            )
        } else if self.ended.due(now) {
            ("ended unexpectedly".to_owned(), &mut self.ended)
        } else {
            let failures = self.failures.filter(|_| !paused)?;
            let (state, condition) = if failures.stopped {
                ("stopped after failed reviews", &mut self.stopped)
            } else if failures.count == 1 {
                ("cannot review", &mut self.failing)
            } else {
                ("keeps failing its reviews", &mut self.failing)
            };
            if !condition.due(now) {
                return None;
            }
            (format!("{state} ({})", failures.class.label()), condition)
        };
        let line = format!(
            "[seguimi] status, not a review item. Follower {follower} {text}. Tell the user."
        );
        Some((line, condition))
    }

    /// Takes the next status line when `allowed` accepts it.
    pub fn tell(
        &mut self,
        follower: &str,
        paused: bool,
        now: u64,
        allowed: impl FnOnce(&str) -> bool,
    ) -> Option<String> {
        let (line, condition) = self.due(follower, paused, now)?;
        allowed(&line).then(|| condition.tell(line, now))
    }

    /// The same for a follower that works.
    pub fn notify(
        &mut self,
        follower: &str,
        now: u64,
        returns: &Returns,
        allowed: impl FnOnce(&str) -> bool,
    ) -> Option<String> {
        const TUNE: &str = "See the tuning table in seguimi://skills/patterns.";
        let minutes = |at: u64| at.saturating_sub(now).div_ceil(MINUTE);
        let (text, condition) = if self.blind.due(now) {
            (
                "did not see all of what it reviews. Check `followers`.".to_owned(),
                &mut self.blind,
            )
        } else if self.backing_off.due(now) {
            (
                format!("reviews less often, because its items were not used. {TUNE}"),
                &mut self.backing_off,
            )
        } else if let Some(at) = returns.budget.filter(|_| self.budget.due(now)) {
            let text = format!("has no review left for {} min. {TUNE}", minutes(at));
            (text, &mut self.budget)
        } else if let Some(at) = returns.lines.filter(|_| self.lines.due(now)) {
            let text = format!("sends no more items for {} min. {TUNE}", minutes(at));
            (text, &mut self.lines)
        } else if self.first.due(now) {
            let items = if self.first_items {
                "items"
            } else {
                "no items"
            };
            let text = format!("works. Its first review had {items}.");
            (text, &mut self.first)
        } else {
            return None;
        };
        let line = format!("[seguimi] status, not a review item. Follower {follower} {text}");
        allowed(&line).then(|| condition.tell(line, now))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const UNSUPPORTED_MODEL: &str =
        "The 'no-such-model' model is not supported when using Codex with a ChatGPT account.";

    #[test]
    fn error_text_has_a_class() {
        for (error, class) in [
            (
                "Claude reviewer cannot run here. Path must be absolute (\"x\").",
                ErrorClass::Path,
            ),
            ("cannot find binary path", ErrorClass::Cli),
            (
                "claude exited with code 1\nerror: unknown option '--no-chrome'",
                ErrorClass::Cli,
            ),
            (
                "The Claude reviewer sandbox requires Unix.",
                ErrorClass::Sandbox,
            ),
            ("Invalid API key · Please run /login", ErrorClass::SignIn),
            (
                "codex exited with code 1\n{\"type\":\"error\",\"message\":\"unexpected status 401 Unauthorized\"}",
                ErrorClass::SignIn,
            ),
            (
                "claude exited with code 1\n[{\"type\":\"result\",\"is_error\":true,\"result\":\"API Error: 429 rate_limit_error\"}]",
                ErrorClass::Limit,
            ),
            (
                "codex exited with code 1\n{\"type\":\"turn.failed\",\"error\":{\"message\":\"stream disconnected before completion\"}}",
                ErrorClass::Network,
            ),
            (UNSUPPORTED_MODEL, ErrorClass::Cli),
            (
                r#"{"detail":"The 'x' model is not supported when using Codex with a ChatGPT account."}"#,
                ErrorClass::Cli,
            ),
            ("Codex review failed.", ErrorClass::Other),
        ] {
            assert_eq!(ErrorClass::of(error), class, "{error}");
        }
    }

    #[test]
    fn a_failed_review_always_has_an_error_text() {
        let detail = r#"{"detail":"The 'x' model is not supported"}"#;
        let typed = r#"{"type":"invalid_request_error","detail":"Bad request"}"#;
        for message in [detail, typed, "Codex review failed."] {
            assert_eq!(summary(message), message);
        }
        let nested = r#"{"type":"error","error":{"type":"x","message":"Bad request"}}"#;
        assert_eq!(summary(nested), "Bad request");
        let model = summary(UNSUPPORTED_MODEL);
        assert!(model.contains("`model` setting"), "{model}");
        assert!(model.ends_with(UNSUPPORTED_MODEL), "{model}");

        let read = r#"{"type":"item.completed","item":{"aggregated_output":"SECRET"}}"#;
        let result = r#"{"type":"result","is_error":false,"result":"SECRET"}"#;
        for events in [
            read.to_owned(),
            result.to_owned(),
            format!("{read}\n{detail}"),
            format!("[{read}]"),
            String::new(),
        ] {
            let text = summary(&events);
            assert!(!text.is_empty(), "{events}");
            assert!(!text.contains("SECRET"), "{text}");
        }
    }

    #[test]
    fn text_the_reviewer_read_does_not_set_the_class() {
        let error = concat!(
            "codex exited with code 1\n",
            r#"{"type":"item.completed","item":{"aggregated_output":"401 Unauthorized, run /login"}}"#,
            "\n",
            r#"{"type":"result","is_error":false,"result":"unknown option"}"#,
        );
        assert_eq!(ErrorClass::of(error), ErrorClass::Other);
    }

    #[test]
    fn a_follower_that_came_back_can_be_reported_again_after_an_hour() {
        let id = "a";
        let mut health = Health::default();
        health.not_restored();
        assert!(health.tell(id, false, HOUR, |_| true).is_some());
        assert!(health.tell(id, false, 9 * HOUR, |_| true).is_none());
        health.task_started(9 * HOUR);
        assert!(!health.is_unrestored());
        health.not_restored();
        assert!(health.tell(id, false, 10 * HOUR - 1, |_| true).is_none());
        assert!(health.tell(id, false, 10 * HOUR, |_| true).is_some());
    }

    #[test]
    fn a_class_from_another_build_is_readable() {
        let class: ErrorClass = serde_json::from_str(r#""later""#).unwrap();
        assert_eq!(class, ErrorClass::Other);
    }

    #[test]
    fn transient_failures_wait_longer_each_time_and_permanent_ones_stop() {
        let failed = |count, class| Failures {
            count,
            class,
            at: 1000,
            stopped: false,
        };
        for (count, minutes) in [(1, 5), (2, 15), (3, 60), (9, 60)] {
            let failures = failed(count, ErrorClass::Timeout);
            assert!(failures.held(1000 + minutes * MINUTE - 1));
            assert!(!failures.held(1000 + minutes * MINUTE));
        }
        assert!(!failed(1, ErrorClass::SignIn).held(1000));
        let mut health = Health::default();
        for (class, stopped) in [
            (ErrorClass::Network, false),
            (ErrorClass::Network, false),
            (ErrorClass::SignIn, false),
            (ErrorClass::Cli, true),
            (ErrorClass::Limit, false),
        ] {
            health.failed(class, 1000);
            let failures = health.failures.unwrap();
            assert_eq!(failures.stopped, stopped);
            assert_eq!(failures.held(1000 + 24 * HOUR), stopped);
        }
        // The clock was set back.
        assert!(!failed(3, ErrorClass::Network).held(0));
    }

    #[test]
    fn reviews_that_did_not_see_their_target_are_told_once() {
        let mut health = Health::default();
        let mut tell = |level, now| {
            health.covered(level, now);
            let returns = Returns {
                budget: None,
                lines: None,
            };
            health.notify("a", now, &returns, |_| true).is_some()
        };
        assert!(!tell(Level::Partial, 1));
        assert!(!tell(Level::Unknown, 2));
        assert!(tell(Level::Partial, 3));
        assert!(!tell(Level::None, 4));
        assert!(!tell(Level::Full, 5));
        assert!(!tell(Level::None, 6));
        assert!(tell(Level::None, 5 + HOUR));
        assert_eq!(health.told_within_hour(6 + HOUR), 1);
    }

    #[test]
    fn stopping_is_told_after_failing() {
        let mut health = Health::default();
        let mut tell = |class| {
            health.failed(class, 1);
            health.tell("a", false, 2, |_| true)
        };
        assert!(tell(ErrorClass::Network).is_none());
        assert!(tell(ErrorClass::Network).unwrap().contains("keeps failing"));
        assert!(tell(ErrorClass::SignIn).is_none());
        assert!(tell(ErrorClass::SignIn).unwrap().contains("stopped after"));
        assert!(tell(ErrorClass::SignIn).is_none());
    }

    #[test]
    fn a_missing_sandbox_is_told_after_one_failure() {
        let mut health = Health::default();
        health.failed(ErrorClass::Sandbox, 1);
        assert_eq!(
            health.tell("a", false, 2, |_| true).unwrap(),
            "[seguimi] status, not a review item. Follower a cannot review (missing sandbox, which needs bubblewrap and socat on Linux). Tell the user."
        );
        assert!(health.tell("a", false, 3, |_| true).is_none());
    }

    #[test]
    fn a_condition_is_told_once_and_waits_an_hour_when_it_returns() {
        let mut health = Health::default();
        let id = "a";
        health.failed(ErrorClass::SignIn, 1);
        assert!(health.tell(id, false, 2, |_| true).is_none());
        health.failed(ErrorClass::SignIn, 3);
        assert!(health.tell(id, true, 4, |_| true).is_none());
        assert!(health.tell(id, false, 4, |_| false).is_none());
        assert_eq!(
            health.tell(id, false, 5, |_| true).unwrap(),
            "[seguimi] status, not a review item. Follower a stopped after failed reviews (sign-in). Tell the user."
        );
        assert!(health.tell(id, false, 6, |_| true).is_none());
        assert_eq!(health.told_within_hour(6), 1);

        health.clear_failures(10);
        health.failed(ErrorClass::Path, 11);
        health.failed(ErrorClass::Path, 12);
        assert!(health.tell(id, false, 10 + HOUR - 1, |_| true).is_none());
        assert!(
            health
                .tell(id, false, 10 + HOUR, |_| true)
                .unwrap()
                .contains("(unsafe path)")
        );

        health.task_ended();
        assert!(
            health
                .tell(id, true, 21, |_| true)
                .unwrap()
                .contains("ended unexpectedly")
        );
    }
}
