//! Read model, effort and CLI version evidence from native provider output.

use serde_json::Value;

use crate::result::{
    CliProvenance, CliSource, ConfiguredSettings, ConfiguredSource, ReportedSettings,
};

/// Record the model and CLI version from Claude's root `system` `init` record.
/// Every root init replaces the version. The model updates when usable.
pub fn claude_init(configured: &mut ConfiguredSettings, cli: &mut CliProvenance, event: &Value) {
    if event.get("type").and_then(Value::as_str) != Some("system")
        || event.get("subtype").and_then(Value::as_str) != Some("init")
        || event
            .get("parent_tool_use_id")
            .is_some_and(|id| !id.is_null())
    {
        return;
    }
    let found = ConfiguredSettings::new(
        ConfiguredSource::ClaudeInit,
        event.get("model").and_then(Value::as_str),
        None,
    );
    if !found.is_empty() {
        *configured = found;
    }
    *cli = event
        .get("claude_code_version")
        .and_then(Value::as_str)
        .map(|version| CliProvenance::new(CliSource::ClaudeInit, version))
        .unwrap_or_default();
}

/// Parse the output of a successful one-shot Codex `--version` command.
#[cfg(feature = "oneshot")]
pub fn codex_version(stdout: &str) -> CliProvenance {
    let line = stdout
        .strip_suffix("\r\n")
        .or_else(|| stdout.strip_suffix('\n'))
        .unwrap_or(stdout);
    line.strip_prefix("codex-cli ")
        .map(|version| codex_cli(CliSource::CodexVersion, version))
        .unwrap_or_default()
}

/// Parse the first product's version in the Codex app-server user agent.
#[cfg(feature = "resident")]
pub fn codex_user_agent(user_agent: &str) -> CliProvenance {
    user_agent
        .split(' ')
        .next()
        .and_then(|product| product.split_once('/'))
        .filter(|(name, _)| !name.is_empty() && name.bytes().all(|byte| byte.is_ascii_graphic()))
        .map(|(_, version)| codex_cli(CliSource::CodexUserAgent, version))
        .unwrap_or_default()
}

#[cfg(any(feature = "oneshot", feature = "resident"))]
fn codex_cli(source: CliSource, version: &str) -> CliProvenance {
    let valid_suffix = |suffix: &str| {
        suffix.split('.').all(|part| {
            !part.is_empty()
                && part
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
        })
    };
    let (release, build) = version
        .split_once('+')
        .map_or((version, None), |(release, build)| (release, Some(build)));
    let (base, prerelease) = release
        .split_once('-')
        .map_or((release, None), |(base, prerelease)| {
            (base, Some(prerelease))
        });
    if version.len() <= 64
        && base.split('.').count() == 3
        && base
            .split('.')
            .all(|part| !part.is_empty() && part.bytes().all(|byte| byte.is_ascii_digit()))
        && prerelease.is_none_or(valid_suffix)
        && build.is_none_or(valid_suffix)
    {
        CliProvenance::new(source, version)
    } else {
        CliProvenance::default()
    }
}

/// Whether a Codex rollout record is a `turn_context` record.
pub fn is_codex_turn_context(record: &Value) -> bool {
    record.get("type").and_then(Value::as_str) == Some("turn_context")
}

/// The model and effort in a Codex rollout `turn_context` record. Empty when
/// the record is of another type or names neither.
pub fn codex_turn_context(record: &Value) -> ConfiguredSettings {
    if !is_codex_turn_context(record) {
        return ConfiguredSettings::default();
    }
    let payload = record.get("payload");
    let name = |key: &str| payload.and_then(|p| p.get(key)).and_then(Value::as_str);
    ConfiguredSettings::new(
        ConfiguredSource::CodexTurnContext,
        name("model"),
        name("effort"),
    )
}

/// The model and effort in a Codex `thread/start`, `thread/resume` or
/// `thread/fork` response. The effort of a `turn/start` Codex accepts replaces
/// the thread's later; see `session::EventSink::accepted_effort`.
pub fn codex_thread(response: &Value) -> ConfiguredSettings {
    ConfiguredSettings::new(
        ConfiguredSource::CodexThread,
        response.get("model").and_then(Value::as_str),
        response.get("reasoningEffort").and_then(Value::as_str),
    )
}

pub fn claude_message(reported: &mut ReportedSettings, event: &Value) {
    // Include native child messages observed during this turn, without claiming
    // that any one ID is the selected root model. Reject malformed envelopes.
    // Init describes configuration; modelUsage can describe session accounting.
    if event
        .get("parent_tool_use_id")
        .is_some_and(|id| !id.is_null() && id.as_str().is_none_or(str::is_empty))
    {
        return;
    }
    let message = match event.get("type").and_then(Value::as_str) {
        Some("assistant") => event.get("message"),
        Some("stream_event")
            if event.pointer("/event/type").and_then(Value::as_str) == Some("message_start") =>
        {
            event.pointer("/event/message")
        }
        _ => None,
    };
    if let Some(message) = message
        && message.get("role").and_then(Value::as_str) == Some("assistant")
        && let Some(model) = message.get("model").and_then(Value::as_str)
        // Reserved placeholder observed in saved native assistant envelopes,
        // not evidence that a model served the message.
        && model != "<synthetic>"
    {
        reported.model(model);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn provenance_accepts_only_native_message_models() {
        let mut reported = ReportedSettings::default();
        for event in [
            json!({"type":"system","subtype":"init","model":"configured"}),
            json!({"type":"result","is_error":false,"modelUsage":{"previous":{}}}),
            json!({"type":"future","model":"unknown"}),
            json!({"type":"assistant","message":{"role":"user","model":"wrong-role"}}),
            json!({"type":"assistant","message":{"role":"assistant","model":42}}),
            json!({"type":"assistant","message":{"role":"assistant","model":""}}),
            json!({"type":"assistant","message":{"role":"assistant","model":"\n"}}),
            json!({"type":"assistant","message":{"role":"assistant","model":"<synthetic>"}}),
            json!({"type":"stream_event","event":{"type":"message_start","message":{"role":"assistant","model":"<synthetic>"}}}),
            json!({"type":"assistant","parent_tool_use_id":false,"message":{"role":"assistant","model":"malformed"}}),
            json!({"type":"assistant","message":{"role":"assistant","content":"model: claimed, effort: high","effort":"high"}}),
        ] {
            claude_message(&mut reported, &event);
        }
        assert_eq!(
            serde_json::to_value(&reported).unwrap(),
            json!({
                "models":[], "effort":null, "truncated":false
            })
        );
        for event in [
            json!({"type":"stream_event","event":{"type":"message_start","message":{"role":"assistant","model":"native-a","future":true}}}),
            json!({"type":"assistant","message":{"role":"assistant","model":"native-b"}}),
            json!({"type":"assistant","message":{"role":"assistant","model":"native-a"}}),
            json!({"type":"assistant","parent_tool_use_id":"child","message":{"role":"assistant","model":"child-model"}}),
        ] {
            claude_message(&mut reported, &event);
        }
        assert_eq!(reported.models, ["native-a", "native-b", "child-model"]);
        assert!(reported.effort.is_none());
    }

    #[test]
    fn provenance_bounds_unique_ids_without_shortening_them() {
        let mut reported = ReportedSettings::default();
        reported.model(&"é".repeat(128));
        reported.model(&"é".repeat(129));
        for index in 0..20 {
            reported.model(&format!("native-{index}"));
        }
        assert_eq!(reported.models.len(), 16);
        assert_eq!(reported.models[0], "é".repeat(128));
        assert_eq!(reported.models[15], "native-14");
        assert!(reported.truncated);
        let mut merged = ReportedSettings::default();
        merged.merge(reported);
        merged.model("native-14");
        assert_eq!(merged.models.len(), 16);
        assert!(merged.truncated);
    }

    fn encoded(configured: &ConfiguredSettings) -> Value {
        serde_json::to_value(configured).unwrap()
    }

    #[test]
    fn claude_init_configures_the_model_and_never_an_effort() {
        let mut configured = ConfiguredSettings::default();
        let mut cli = CliProvenance::default();
        assert_eq!(
            encoded(&configured),
            json!({"model":null,"effort":null,"source":null})
        );
        for event in [
            json!({"type":"assistant","message":{"role":"assistant","model":"native-a"}}),
            json!({"type":"system","subtype":"status","model":"not-init"}),
            json!({"type":"system","subtype":"init"}),
            json!({"type":"system","subtype":"init","model":42}),
            json!({"type":"system","subtype":"init","model":" "}),
            json!({"type":"system","subtype":"init","model":"bad\u{7}name"}),
            json!({"type":"system","subtype":"init","model":"x".repeat(257)}),
            json!({"type":"system","subtype":"init","parent_tool_use_id":"child","model":"child-model"}),
        ] {
            claude_init(&mut configured, &mut cli, &event);
        }
        assert!(configured.is_empty());
        claude_init(
            &mut configured,
            &mut cli,
            &json!({"type":"system","subtype":"init","model":"configured","effort":"high"}),
        );
        assert_eq!(
            encoded(&configured),
            json!({"model":"configured","effort":null,"source":"claude_init"})
        );
        // A later malformed init keeps the earlier configuration.
        claude_init(
            &mut configured,
            &mut cli,
            &json!({"type":"system","subtype":"init","model":""}),
        );
        assert_eq!(configured.model.as_deref(), Some("configured"));
        claude_init(
            &mut configured,
            &mut cli,
            &json!({"type":"system","subtype":"init","model":"x".repeat(256)}),
        );
        assert_eq!(configured.model.as_deref().map(str::len), Some(256));
    }

    #[test]
    fn claude_cli_version_requires_a_root_init_and_bounded_printable_ascii() {
        let mut configured = ConfiguredSettings::default();
        let mut cli = CliProvenance::default();
        let mut event = json!({"type":"system","subtype":"init"});
        for value in [
            json!(42),
            json!(""),
            json!(" "),
            json!("2.1.é"),
            json!("2.1.0\n"),
            json!("x".repeat(65)),
        ] {
            event["claude_code_version"] = value;
            claude_init(&mut configured, &mut cli, &event);
            assert_eq!(cli, CliProvenance::default());
        }
        event["claude_code_version"] = json!("x".repeat(64));
        event["parent_tool_use_id"] = json!("child");
        claude_init(&mut configured, &mut cli, &event);
        assert_eq!(cli, CliProvenance::default());
        event["parent_tool_use_id"] = Value::Null;
        claude_init(&mut configured, &mut cli, &event);
        assert_eq!(cli.version.as_deref().map(str::len), Some(64));
        assert_eq!(cli.source, Some(CliSource::ClaudeInit));
        assert!(configured.is_empty());
    }

    #[cfg(feature = "oneshot")]
    #[test]
    fn codex_version_requires_a_single_version_line() {
        let cli = codex_version("codex-cli 0.172.0-alpha.1+build\r\n");
        assert_eq!(cli.version.as_deref(), Some("0.172.0-alpha.1+build"));
        assert_eq!(cli.source, Some(CliSource::CodexVersion));
        let version = format!("0.172.0-{}", "x".repeat(56));
        assert_eq!(version.len(), 64);
        assert_eq!(
            codex_version(&format!("codex-cli {version}\n")).version,
            Some(version.clone())
        );
        assert_eq!(
            codex_version(&format!("codex-cli {version}x\n")),
            CliProvenance::default()
        );
        for stdout in [
            "0.172.0",
            "other-cli 0.172.0",
            "codex-cli pending",
            "codex-cli 0.172.0-",
            "codex-cli 0.172.0\t",
            "codex-cli 0.172.0\nextra",
        ] {
            assert_eq!(
                codex_version(stdout),
                CliProvenance::default(),
                "{stdout:?}"
            );
        }
    }

    #[cfg(feature = "resident")]
    #[test]
    fn codex_user_agent_uses_only_the_leading_product() {
        let cli = codex_user_agent("due/0.172.0 (Mac OS 15.0; arm64) (due; 0.2.1)");
        assert_eq!(cli.version.as_deref(), Some("0.172.0"));
        assert_eq!(cli.source, Some(CliSource::CodexUserAgent));
        for user_agent in ["", "due/unknown (due; 0.2.1)", "fixture due/0.2.1"] {
            assert_eq!(codex_user_agent(user_agent), CliProvenance::default());
        }
    }

    #[test]
    fn codex_turn_context_reads_model_and_effort_from_the_payload() {
        let record = json!({"timestamp":"2026-12-01T00:00:00Z","type":"turn_context","payload":{
            "turn_id":"turn-1","model":"gpt-6.2-astra","effort":"high",
            "sandbox_policy":{"type":"read-only"},"approval_policy":"never","cwd":"/work"}});
        assert_eq!(
            encoded(&codex_turn_context(&record)),
            json!({"model":"gpt-6.2-astra","effort":"high","source":"codex_turn_context"})
        );
        let model_only = json!({"type":"turn_context","payload":{"model":"m","effort":null}});
        assert_eq!(
            encoded(&codex_turn_context(&model_only)),
            json!({"model":"m","effort":null,"source":"codex_turn_context"})
        );
        for record in [
            json!({"type":"session_meta","payload":{"model":"m","effort":"high"}}),
            json!({"type":"turn_context"}),
            json!({"type":"turn_context","payload":"m"}),
            json!({"type":"turn_context","payload":{"model":7,"effort":["high"]}}),
            json!({"type":"turn_context","payload":{"model":"a\nb","effort":""}}),
            json!({"type":"turn_context","model":"top-level","effort":"high"}),
        ] {
            assert!(codex_turn_context(&record).is_empty(), "{record}");
        }
    }

    #[test]
    fn codex_thread_reads_the_thread_model_and_effort() {
        let response = json!({"thread":{"id":"t"},"model":"gpt-6.2-astra",
            "modelProvider":"openai","reasoningEffort":"medium"});
        assert_eq!(
            encoded(&codex_thread(&response)),
            json!({"model":"gpt-6.2-astra","effort":"medium","source":"codex_thread"})
        );
        let effort_only = json!({"thread":{"id":"t"},"reasoningEffort":"low"});
        assert_eq!(
            encoded(&codex_thread(&effort_only)),
            json!({"model":null,"effort":"low","source":"codex_thread"})
        );
        assert!(codex_thread(&json!({"thread":{"id":"t"}})).is_empty());
        let malformed = json!({"model":null,"reasoningEffort":{"level":"high"}});
        assert!(codex_thread(&malformed).is_empty());
    }
}
