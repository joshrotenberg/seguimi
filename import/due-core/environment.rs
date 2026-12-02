use std::{
    borrow::Cow,
    ffi::{OsStr, OsString},
};

use crate::result::{ErrorKind, RunError};

pub(crate) const WORKER_DEPTH: &str = "DUE_WORKER_DEPTH";
const MAX_WORKER_DEPTH: &str = "DUE_MAX_WORKER_DEPTH";
const DEFAULT_MAX_DEPTH: u64 = 2;

fn number(value: Option<&OsStr>) -> Option<u64> {
    value?.to_str()?.parse().ok()
}

/// Depth of the calling Due worker, or zero outside a worker.
pub fn worker_depth() -> u64 {
    number(std::env::var_os(WORKER_DEPTH).as_deref()).unwrap_or(0)
}

/// Effective maximum caller depth for launching a Due worker.
pub fn max_worker_depth() -> u64 {
    number(std::env::var_os(MAX_WORKER_DEPTH).as_deref()).unwrap_or(DEFAULT_MAX_DEPTH)
}

pub(crate) struct WorkerDepth {
    caller: u64,
    maximum: u64,
}

impl WorkerDepth {
    #[cfg(feature = "resident")]
    pub(crate) fn from_lookup(get: impl Fn(&str) -> Option<OsString>) -> Self {
        Self {
            caller: number(get(WORKER_DEPTH).as_deref()).unwrap_or(0),
            maximum: number(get(MAX_WORKER_DEPTH).as_deref()).unwrap_or(DEFAULT_MAX_DEPTH),
        }
    }

    #[cfg(feature = "oneshot")]
    pub(crate) fn from_parent(parent: &[(OsString, OsString)]) -> Self {
        let get = |name| {
            parent.iter().find_map(|(key, value)| {
                (platform_name(key.to_str()?) == name).then_some(value.as_os_str())
            })
        };
        Self {
            caller: number(get(WORKER_DEPTH)).unwrap_or(0),
            maximum: number(get(MAX_WORKER_DEPTH)).unwrap_or(DEFAULT_MAX_DEPTH),
        }
    }

    pub(crate) fn child(&self) -> u64 {
        self.caller.saturating_add(1)
    }

    pub(crate) fn check(&self) -> Result<(), RunError> {
        if self.caller >= self.maximum {
            return Err(RunError::new(
                ErrorKind::WorkerDepthLimit,
                format!(
                    "cannot start another worker with {WORKER_DEPTH}={} and {MAX_WORKER_DEPTH}={}",
                    self.caller, self.maximum
                ),
            ));
        }
        Ok(())
    }
}

pub(crate) fn platform_name(name: &str) -> Cow<'_, str> {
    if cfg!(windows) {
        Cow::Owned(name.to_ascii_uppercase())
    } else {
        Cow::Borrowed(name)
    }
}

pub(crate) const CLAUDE_EFFORT: &str = "CLAUDE_EFFORT";

// Observed on Claude Code 2.1.332 and Codex 0.172.0.
// Recheck the session markers and host integration names when either version changes.
pub(crate) fn calling_session(name: &str) -> bool {
    matches!(
        name,
        "AI_AGENT"
            | "CLAUDECODE"
            | "CLAUDE_AGENT_SDK_MCP_NO_PREFIX"
            | "CLAUDE_AGENT_SDK_VERSION"
            | "CLAUDE_CODE_CHILD_NOTES_DIR"
            | "CLAUDE_CODE_CHILD_SESSION"
            | "CLAUDE_CODE_DESKTOP_APP_VERSION"
            | "CLAUDE_CODE_EMIT_STARTUP_TIMING"
            | "CLAUDE_CODE_EMIT_TOOL_USE_SUMMARIES"
            | "CLAUDE_CODE_ENABLE_ASK_USER_QUESTION_TOOL"
            | "CLAUDE_CODE_ENABLE_SDK_FILE_CHECKPOINTING"
            | "CLAUDE_CODE_ENTRYPOINT"
            | "CLAUDE_CODE_EXECPATH"
            | "CLAUDE_CODE_HOST_SESSION_ID"
            | "CLAUDE_CODE_HOST_SHORT_TEMP_DIRS"
            | "CLAUDE_CODE_MESSAGING_SOCKET"
            | "CLAUDE_CODE_MESSAGING_TOKEN"
            | "CLAUDE_CODE_REPORT_FINDINGS"
            | "CLAUDE_CODE_SDK_HAS_HOST_AUTH_REFRESH"
            | "CLAUDE_CODE_SESSION_ATTENDED"
            | "CLAUDE_CODE_SESSION_ID"
            | "CLAUDE_CODE_STARTUP_FAILURE_RESULTS"
            | "CLAUDE_CODE_TERMINAL_MCP_TOOLS"
            | CLAUDE_EFFORT
            | "CLAUDE_PID"
            | "CODEX_CI"
            | "CODEX_INTERNAL_ORIGINATOR_OVERRIDE"
            | "CODEX_SANDBOX"
            | "CODEX_SANDBOX_NETWORK_DISABLED"
            | "CODEX_SESSION_ID"
            | "CODEX_THREAD_ID"
            | "CODEX_TOOL_CALL_ID"
            | "CODEX_VERSION"
    ) || (name.starts_with("CLAUDE_CODE_")
        && (["SESSION", "MESSAGING", "BRIDGE"]
            .iter()
            .any(|part| name.contains(part))
            || name.split('_').any(|part| part == "SSE")
            || ["_PORT", "_SOCKET", "_PID"]
                .iter()
                .any(|suffix| name.ends_with(suffix))))
}

pub(crate) fn session_markers(
    parent: impl IntoIterator<Item = (OsString, OsString)>,
) -> Vec<String> {
    let mut names: Vec<_> = parent
        .into_iter()
        .filter_map(|(key, _)| {
            let key = key.into_string().ok()?;
            calling_session(&platform_name(&key)).then_some(key)
        })
        .collect();
    names.sort_unstable();
    names
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn distinguishes_host_names_from_user_settings() {
        for name in [
            "CLAUDE_CODE_CUSTOM_BRIDGE_URL",
            "CLAUDE_AGENT_SDK_MCP_NO_PREFIX",
            "CODEX_INTERNAL_ORIGINATOR_OVERRIDE",
        ] {
            assert!(calling_session(name), "{name}");
        }
        for name in [
            "CLAUDE_CODE_DISABLE_AUTO_MEMORY",
            "CLAUDE_CODE_ACCOUNT_UUID",
            "CLAUDE_CODE_ORGANIZATION_UUID",
            "CLAUDE_CODE_USER_EMAIL",
            "CLAUDE_AGENT_SDK_VERSION_OVERRIDE",
        ] {
            assert!(!calling_session(name), "{name}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn non_utf8_names_are_not_markers() {
        use std::os::unix::ffi::OsStringExt;

        let name = OsString::from_vec(b"CLAUDE_CODE_\xff_SOCKET".to_vec());
        assert!(session_markers([(name, "fixture".into())]).is_empty());
    }
}
