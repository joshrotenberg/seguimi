//! Why a review failed, and what that does to its follower.
//!
//! The CLIs report most failures only as text. The text is matched against
//! one table. Text that matches nothing is `other`, which is retried after a
//! back-off, so a wrong guess costs a delay and never a stopped follower.

use serde_json::Value;

/// A failure class, as `reviews.failure_kind` stores it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    MissingCli,
    Signin,
    NoSandbox,
    Timeout,
    UsageLimit,
    Other,
}

impl Kind {
    pub fn as_str(self) -> &'static str {
        match self {
            Kind::MissingCli => "missing_cli",
            Kind::Signin => "signin",
            Kind::NoSandbox => "no_sandbox",
            Kind::Timeout => "timeout",
            Kind::UsageLimit => "usage_limit",
            Kind::Other => "other",
        }
    }

    pub fn parse(text: &str) -> Self {
        match text {
            "missing_cli" => Kind::MissingCli,
            "signin" => Kind::Signin,
            "no_sandbox" => Kind::NoSandbox,
            "timeout" => Kind::Timeout,
            "usage_limit" => Kind::UsageLimit,
            _ => Kind::Other,
        }
    }

    /// The next review fails the same way until someone changes something,
    /// so the follower is paused instead of retried.
    pub fn permanent(self) -> bool {
        matches!(self, Kind::MissingCli | Kind::Signin | Kind::NoSandbox)
    }

    /// For a line to the user.
    pub fn label(self) -> &'static str {
        match self {
            Kind::MissingCli => "the reviewer CLI is not installed",
            Kind::Signin => "the reviewer CLI is not signed in",
            Kind::NoSandbox => "the reviewer sandbox is not available",
            Kind::Timeout => "the review timed out",
            Kind::UsageLimit => "a rate or usage limit",
            Kind::Other => "an unrecognized error",
        }
    }
}

/// Signs of each class in error text, lowercase. Checked in this order.
const SIGNS: &[(Kind, &[&str])] = &[
    (
        Kind::MissingCli,
        &[
            "cannot find binary path",
            "binary not found in path",
            "command not found",
            "is not on path",
        ],
    ),
    (
        Kind::NoSandbox,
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
        Kind::Signin,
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
        Kind::UsageLimit,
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
];

/// The class of a failed launch. `missing_cli` and `timed_out` are what the
/// launcher knows without the text.
pub fn classify(error: &str, missing_cli: bool, timed_out: bool) -> Kind {
    if missing_cli {
        return Kind::MissingCli;
    }
    if timed_out {
        return Kind::Timeout;
    }
    let text = diagnostics(error).to_ascii_lowercase();
    SIGNS
        .iter()
        .find(|(_, signs)| signs.iter().any(|sign| text.contains(sign)))
        .map_or(Kind::Other, |(kind, _)| *kind)
}

/// The error lines of a failure. Events with what the reviewer read or wrote
/// are left out, so a file that mentions "/login" does not set the class.
fn diagnostics(error: &str) -> String {
    let mut text = String::new();
    for line in error.lines() {
        match serde_json::from_str::<Value>(line) {
            Ok(Value::Array(events)) => events
                .iter()
                .for_each(|event| event_error(event, &mut text)),
            Ok(event @ Value::Object(_)) => event_error(&event, &mut text),
            _ => {
                text.push_str(line);
                text.push('\n');
            }
        }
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
        event["detail"].as_str(),
    ]
    .into_iter()
    .chain(errors.into_iter().flatten().map(Value::as_str))
    .flatten()
    .for_each(|error| {
        text.push_str(error);
        text.push('\n');
    });
}

/// The wait after `failures` transient failures in a row: 5, 15, then 60
/// minutes.
pub fn backoff_ms(failures: i64) -> i64 {
    const MINUTE: i64 = 60 * 1000;
    match failures {
        ..=1 => 5 * MINUTE,
        2 => 15 * MINUTE,
        _ => 60 * MINUTE,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn error_text_of_each_cli_has_a_class() {
        for (error, kind) in [
            // claude-wrapper and codex-wrapper, when the binary is missing.
            ("cannot find binary path", Kind::MissingCli),
            ("claude is not on PATH.", Kind::MissingCli),
            (
                "The Claude reviewer sandbox requires Unix.",
                Kind::NoSandbox,
            ),
            (
                "claude exited with code 1\nError: sandbox is required but not available: bubblewrap not found",
                Kind::NoSandbox,
            ),
            ("Invalid API key · Please run /login", Kind::Signin),
            (
                "claude exited with code 1\n[{\"type\":\"result\",\"is_error\":true,\"result\":\"Not logged in · Please run /login\"}]",
                Kind::Signin,
            ),
            (
                "codex exited with code 1\n{\"type\":\"error\",\"message\":\"unexpected status 401 Unauthorized\"}",
                Kind::Signin,
            ),
            (
                "claude exited with code 1\n[{\"type\":\"result\",\"is_error\":true,\"result\":\"API Error: 429 rate_limit_error\"}]",
                Kind::UsageLimit,
            ),
            // Codex 0.176, recorded 2026-12-11.
            (
                "codex exited with code 1\n{\"type\":\"error\",\"message\":\"You've hit your usage limit. Upgrade to Pro (https://chatgpt.com/explore/pro), visit https://chatgpt.com/codex/settings/usage to purchase more credits or try again at Dec 14th, 2026 5:31 PM.\"}",
                Kind::UsageLimit,
            ),
            (
                "claude exited with code 1\n[{\"type\":\"result\",\"is_error\":true,\"result\":\"API Error: 529 overloaded_error\"}]",
                Kind::UsageLimit,
            ),
            (
                "codex exited with code 1\n{\"type\":\"turn.failed\",\"error\":{\"message\":\"stream disconnected before completion\"}}",
                Kind::Other,
            ),
            (
                "claude exited with code 1\nerror: unknown option '--no-chrome'",
                Kind::Other,
            ),
            ("Codex review failed.", Kind::Other),
        ] {
            assert_eq!(classify(error, false, false), kind, "{error}");
        }
        assert_eq!(classify("", true, false), Kind::MissingCli);
        assert_eq!(classify("usage limit", false, true), Kind::Timeout);
    }

    #[test]
    fn text_the_reviewer_read_does_not_set_the_class() {
        let error = concat!(
            "codex exited with code 1\n",
            r#"{"type":"item.completed","item":{"aggregated_output":"401 Unauthorized, run /login, usage limit"}}"#,
            "\n",
            r#"{"type":"result","is_error":false,"result":"sandbox is required"}"#,
        );
        assert_eq!(classify(error, false, false), Kind::Other);
    }

    #[test]
    fn classes_round_trip_and_only_three_pause() {
        for kind in [
            Kind::MissingCli,
            Kind::Signin,
            Kind::NoSandbox,
            Kind::Timeout,
            Kind::UsageLimit,
            Kind::Other,
        ] {
            assert_eq!(Kind::parse(kind.as_str()), kind);
            assert_eq!(
                kind.permanent(),
                matches!(kind, Kind::MissingCli | Kind::Signin | Kind::NoSandbox)
            );
        }
        assert_eq!(Kind::parse("from another build"), Kind::Other);
    }

    #[test]
    fn back_off_is_5_15_then_60_minutes() {
        let minutes: Vec<i64> = (1..=5).map(|n| backoff_ms(n) / 60_000).collect();
        assert_eq!(minutes, [5, 15, 60, 60, 60]);
    }
}
