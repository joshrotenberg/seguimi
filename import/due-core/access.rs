use std::{collections::BTreeMap, ffi::OsString, path::Path, process::Command};

use due_session::redact::redact_str;
use serde::Serialize;

#[cfg(feature = "oneshot")]
use crate::environment::WorkerDepth;
use crate::{
    Access, Provider,
    environment::{CLAUDE_EFFORT, WORKER_DEPTH, calling_session, platform_name},
    result::{CloudAuthHint, InvocationEnv, RunError},
    types::EnvMode,
};

pub(crate) const CLAUDE_PERMISSION_MODE: &str = "dontAsk";
pub(crate) const CODEX_APPROVAL_POLICY: &str = "never";

const CLAUDE_ENV_SET: &[(&str, &str)] = &[
    ("CLAUDE_CODE_DISABLE_BACKGROUND_TASKS", "1"),
    ("CLAUDE_CODE_DISABLE_AUTO_MEMORY", "1"),
    ("CLAUDE_CODE_DISABLE_CLAUDE_MDS", "1"),
];
const CLAUDE_MODEL_ENV: &[&str] = &["ANTHROPIC_MODEL", "CLAUDE_CODE_EFFORT_LEVEL", CLAUDE_EFFORT];
const TMUX_ENV: &[&str] = &["TMUX", "TMUX_PANE"];

fn caller_service(name: &str) -> bool {
    TMUX_ENV.contains(&name) || name == "SSH_AUTH_SOCK"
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

pub(super) struct ChildEnv {
    pub vars: BTreeMap<String, String>,
    pub changes: InvocationEnv,
}

fn secret_name(name: &str) -> bool {
    const PARTS: &[&str] = &[
        "SECRET",
        "PASSWORD",
        "PASSWD",
        "PASSPHRASE",
        "CREDENTIAL",
        "COOKIE",
        "AUTH_CONFIG",
        "WEBHOOK",
        "API_KEY",
        "APIKEY",
        "ACCESS_KEY",
        "PRIVATE_KEY",
    ];
    const SUFFIXES: &[&str] = &["_KEY", "_PASS", "_PWD", "_AUTH", "_PAT", "_DSN", "_SESSION"];
    const SAFE_SUFFIXES: &[&str] = &["_FILE", "_PATH", "_DIR", "_TTL_MS"];
    const SAFE_NAMES: &[&str] = &["PWD", "OLDPWD", "GOOGLE_APPLICATION_CREDENTIALS"];
    const SAFE_TOKEN_ENDINGS: &[&str] = &["S", "IZER"];

    let name = name.to_ascii_uppercase();
    if SAFE_NAMES.contains(&name.as_str())
        || SAFE_SUFFIXES.iter().any(|suffix| name.ends_with(suffix))
    {
        return false;
    }
    name == "ANTHROPIC_CUSTOM_HEADERS"
        || name.starts_with("OP_SESSION_")
        || SUFFIXES.iter().any(|suffix| name.ends_with(suffix))
        || PARTS.iter().any(|part| name.contains(part))
        || name.match_indices("TOKEN").any(|(index, part)| {
            let rest = &name[index + part.len()..];
            !SAFE_TOKEN_ENDINGS
                .iter()
                .any(|ending| rest.starts_with(ending))
        })
}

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

fn provider_env(name: &str) -> Option<Provider> {
    match name {
        // Claude wrapper auth detection and the native CLI's gateway configuration.
        "ANTHROPIC_API_KEY"
        | "ANTHROPIC_AUTH_TOKEN"
        | "ANTHROPIC_BASE_URL"
        | "CLAUDE_CODE_OAUTH_TOKEN" => Some(Provider::Claude),
        "OPENAI_BASE_URL" => Some(Provider::Codex),
        name if codex_wrapper::auth::AUTH_ENV_VARS.contains(&name) => Some(Provider::Codex),
        _ => None,
    }
}

/// Validate the names in a request to pass caller variables through the access policy.
#[cfg(feature = "oneshot")]
pub fn validate_env_names(names: &[String]) -> Result<(), RunError> {
    for name in names {
        if name.is_empty() || name.contains(['=', '\0']) {
            return Err(RunError::invalid(
                "expected a nonempty variable name without '=' or NUL",
            ));
        }
        let name = platform_name(name);
        if CLAUDE_MODEL_ENV.contains(&name.as_ref()) {
            return Err(RunError::invalid(format!(
                "{name:?} could override the selected Claude model or effort"
            )));
        }
        if calling_session(&name) {
            return Err(RunError::invalid(format!(
                "{name:?} is a calling-session marker"
            )));
        }
        if name == WORKER_DEPTH || CLAUDE_ENV_SET.iter().any(|(key, _)| *key == name) {
            return Err(RunError::invalid(format!(
                "{name:?} is managed by Due for the child"
            )));
        }
    }
    Ok(())
}

#[cfg(feature = "oneshot")]
pub(super) fn validate_net_env_names(names: &[String]) -> Result<(), RunError> {
    if let Some(name) = names
        .iter()
        .find(|name| caller_service(&platform_name(name)))
    {
        return Err(RunError::invalid(format!(
            "{name:?} points to the caller's tmux session or SSH agent and cannot be passed with --net"
        )));
    }
    Ok(())
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum ChildEnvMode {
    Run(EnvMode),
    #[cfg(feature = "oneshot")]
    RunWithNet(EnvMode),
    Pilot,
}

pub(super) fn inherited_env(
    parent: impl IntoIterator<Item = (OsString, OsString)>,
    child_depth: u64,
) -> InvocationEnv {
    InvocationEnv {
        set: BTreeMap::from([(WORKER_DEPTH.into(), child_depth.to_string())]),
        removed: crate::environment::session_markers(parent),
        ..Default::default()
    }
}

pub(super) fn child_env(
    provider: Provider,
    parent: impl IntoIterator<Item = (OsString, OsString)>,
    names: &[String],
    launch: ChildEnvMode,
    child_depth: u64,
) -> ChildEnv {
    let interactive = launch == ChildEnvMode::Pilot;
    let (mode, net) = match launch {
        ChildEnvMode::Run(mode) => (mode, false),
        #[cfg(feature = "oneshot")]
        ChildEnvMode::RunWithNet(mode) => (mode, true),
        ChildEnvMode::Pilot => (EnvMode::Filter, false),
    };
    let mut changes = InvocationEnv::default();
    changes
        .set
        .insert(WORKER_DEPTH.into(), child_depth.to_string());
    if provider == Provider::Claude {
        changes.set.extend(
            CLAUDE_ENV_SET
                .iter()
                .map(|&(name, value)| (name.to_owned(), value.to_owned())),
        );
    }
    let mut vars = BTreeMap::new();
    let mut cloud_switches = Vec::new();
    let mut not_set: BTreeMap<_, _> = names
        .iter()
        .map(|name| (platform_name(name), name))
        .collect();
    for (key, value) in parent {
        let Ok(key) = key.into_string() else { continue };
        let name = platform_name(&key);
        let requested = not_set.remove(name.as_ref()).is_some();
        if changes.set.contains_key(name.as_ref()) {
            continue;
        }
        let Ok(value) = value.into_string() else {
            changes.removed.push(key);
            continue;
        };
        if provider == Provider::Claude
            && let Some(&(switch, credentials)) =
                CLOUD_AUTH.iter().find(|(switch, _)| *switch == name)
            && matches!(
                value.trim().to_ascii_lowercase().as_str(),
                "1" | "true" | "yes" | "on"
            )
        {
            cloud_switches.push((switch, credentials));
        }
        if calling_session(&name)
            || ((provider == Provider::Claude || interactive)
                && CLAUDE_MODEL_ENV.contains(&name.as_ref()))
            || (interactive && TMUX_ENV.contains(&name.as_ref()))
            || (net && caller_service(&name))
            || (!requested && filtered(provider, &name, &value, mode))
        {
            changes.removed.push(key);
            continue;
        }
        if requested {
            changes.passed.push(key.clone());
        }
        vars.insert(key, value);
    }
    changes.removed.sort_unstable();
    changes.passed.sort_unstable();
    changes.not_set = not_set.into_values().cloned().collect();
    changes.not_set.sort_unstable();
    cloud_switches.sort_unstable_by_key(|(switch, _)| *switch);
    changes.cloud_auth = cloud_switches
        .into_iter()
        .filter_map(|(switch, credentials)| {
            let pass: Vec<_> = changes
                .removed
                .iter()
                .filter(|name| credentials.contains(&platform_name(name).as_ref()))
                .cloned()
                .collect();
            (!pass.is_empty()).then_some(CloudAuthHint { switch, pass })
        })
        .collect();
    vars.extend(changes.set.clone());
    ChildEnv { vars, changes }
}

fn filtered(provider: Provider, name: &str, value: &str, mode: EnvMode) -> bool {
    if let Some(owner) = provider_env(name) {
        return owner != provider || (mode == EnvMode::Allowlist && url_has_password(value));
    }
    let remove_name = match mode {
        EnvMode::Filter => secret_name(name),
        EnvMode::Allowlist => !allowlisted(provider, name),
    };
    remove_name || url_has_password(value) || redact_str(value) != value
}

fn allowlisted(provider: Provider, name: &str) -> bool {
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
    BASELINE.contains(&name)
        || match provider {
            Provider::Claude => {
                matches!(
                    name,
                    "CLAUDE_CONFIG_DIR"
                        | "AWS_REGION"
                        | "AWS_DEFAULT_REGION"
                        | "AWS_PROFILE"
                        | "AWS_CONFIG_FILE"
                        | "CLOUD_ML_REGION"
                        | "ANTHROPIC_VERTEX_PROJECT_ID"
                ) || CLOUD_AUTH.iter().any(|(switch, _)| *switch == name)
            }
            Provider::Codex => matches!(name, "CODEX_HOME" | "CODEX_CA_CERTIFICATE"),
        }
}

pub(super) fn claude_directory_pattern(path: &str) -> Result<String, RunError> {
    if path.contains(['*', '?', '[', ']', '{', '}', '\\', '(', ')']) {
        return Err(RunError::invalid(format!(
            "--access cannot protect {path} because it contains Claude pattern or rule characters"
        )));
    }
    Ok(format!("/{path}/**"))
}

fn git_deny_patterns(cwd: &Path, output: Option<Vec<u8>>) -> Result<Vec<String>, RunError> {
    let mut patterns = vec![format!("/{}/**", cwd.join(".git").display())];
    if let Some(output) = output {
        let paths = std::str::from_utf8(&output)
            .map_err(|_| RunError::invalid("Git directory paths must contain valid UTF-8"))?;
        for path in paths.lines() {
            let pattern = claude_directory_pattern(path)?;
            if !patterns.contains(&pattern) {
                patterns.push(pattern);
            }
        }
    }
    Ok(patterns)
}

#[cfg(target_os = "macos")]
fn user_temp_dir() -> Option<String> {
    // SAFETY: A null pointer with size zero queries the required buffer size.
    let size = unsafe { libc::confstr(libc::_CS_DARWIN_USER_TEMP_DIR, std::ptr::null_mut(), 0) };
    if size == 0 {
        return None;
    }
    let mut buf = vec![0; size];
    // SAFETY: buf is writable for size bytes. confstr counts the trailing NUL.
    let len = unsafe {
        libc::confstr(
            libc::_CS_DARWIN_USER_TEMP_DIR,
            buf.as_mut_ptr().cast(),
            size,
        )
    };
    if len == 0 || len > size {
        return None;
    }
    buf.truncate(len - 1);
    String::from_utf8(buf).ok()
}

#[cfg(not(target_os = "macos"))]
fn user_temp_dir() -> Option<String> {
    None
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Settings<'a> {
    #[serde(skip_serializing_if = "Option::is_none")]
    permissions: Option<Permissions<'a>>,
    disable_all_hooks: bool,
    cross_session_inbound: &'static str,
    sandbox: Sandbox,
}

#[derive(Serialize)]
struct Permissions<'a> {
    deny: &'a [String],
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Sandbox {
    enabled: bool,
    fail_if_unavailable: bool,
    allow_unsandboxed_commands: bool,
    auto_allow_bash_if_sandboxed: bool,
    filesystem: Filesystem,
    #[serde(skip_serializing_if = "Option::is_none")]
    network: Option<Network>,
    #[serde(skip_serializing_if = "Option::is_none")]
    enable_weaker_network_isolation: Option<bool>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Network {
    allowed_domains: [&'static str; 1],
    #[serde(skip_serializing_if = "Option::is_none")]
    allow_unix_sockets: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    allow_local_binding: Option<bool>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Filesystem {
    deny_write: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    allow_write: Option<[String; 2]>,
}

#[cfg(unix)]
pub(super) fn user_id() -> Result<u32, RunError> {
    // SAFETY: getuid takes no arguments and cannot fail.
    Ok(unsafe { libc::getuid() })
}

#[cfg(not(unix))]
pub(super) fn user_id() -> Result<u32, RunError> {
    Err(RunError::new(
        crate::result::ErrorKind::Unsupported,
        "Claude --access requires a Unix user ID",
    ))
}

type GitProbe<'a> = &'a dyn Fn(&Path, &[&str]) -> Option<Vec<u8>>;

const GIT_DIRS: &[&str] = &[
    "rev-parse",
    "--path-format=absolute",
    "--git-dir",
    "--git-common-dir",
];

#[cfg(feature = "oneshot")]
pub(super) fn claude_args(
    mode: Access,
    cwd: &Path,
    net: bool,
    deny: &[String],
) -> Result<Vec<String>, RunError> {
    claude_policy(
        mode,
        cwd,
        CLAUDE_PERMISSION_MODE,
        true,
        net,
        &git_output,
        deny,
    )
    .map(|(args, _)| args)
}

#[cfg(feature = "resident")]
pub(crate) fn resident_claude_args(
    mode: Access,
    cwd: &Path,
    deny: &[String],
) -> Result<(Vec<String>, bool), RunError> {
    // Duplex already supplies its stdio permission handler.
    claude_policy(
        mode,
        cwd,
        CLAUDE_PERMISSION_MODE,
        false,
        false,
        &git_output,
        deny,
    )
}

fn git_output(cwd: &Path, args: &[&str]) -> Option<Vec<u8>> {
    let output = Command::new("git")
        .current_dir(cwd)
        .args(args)
        .output()
        .ok()?;
    output.status.success().then_some(output.stdout)
}

/// Claude access policy for a TUI. `git` probes for linked Git directories
/// and returns stdout on success.
#[cfg(feature = "oneshot")]
pub fn interactive_claude_args(
    mode: Access,
    cwd: &Path,
    manual: bool,
    net: bool,
    git: GitProbe<'_>,
) -> Result<Vec<String>, RunError> {
    #[cfg(unix)]
    let config = super::deny::config_dir(&std::env::vars_os().collect::<Vec<_>>())?;
    #[cfg(not(unix))]
    let config = cwd;
    interactive_claude_args_with_settings(
        mode,
        cwd,
        manual,
        net,
        git,
        config.as_ref(),
        super::deny::managed_settings_path().as_deref(),
    )
    .map(|(args, _)| args)
}

/// Build interactive policy with host-selected settings locations and return its source report.
#[cfg(feature = "oneshot")]
pub fn interactive_claude_args_with_settings(
    mode: Access,
    cwd: &Path,
    manual: bool,
    net: bool,
    git: GitProbe<'_>,
    config: &Path,
    managed: Option<&Path>,
) -> Result<(Vec<String>, Vec<crate::result::DenyFile>), RunError> {
    #[cfg(unix)]
    let denies = super::deny::DenyRules::load(cwd, config, managed, user_id()?)?;
    #[cfg(not(unix))]
    let denies = {
        let _ = (config, managed);
        super::deny::DenyRules::default()
    };
    let permission = if manual {
        "manual"
    } else {
        CLAUDE_PERMISSION_MODE
    };
    let (args, _) = claude_policy(mode, cwd, permission, false, net, git, &denies.rules)?;
    Ok((args, denies.files))
}

pub(super) const MAX_SETTINGS_BYTES: usize = 128 * 1024 - 1;

fn claude_policy(
    mode: Access,
    cwd: &Path,
    permission: &str,
    headless: bool,
    net: bool,
    git: GitProbe<'_>,
    deny: &[String],
) -> Result<(Vec<String>, bool), RunError> {
    let uid = user_id()?;
    let scope = claude_directory_pattern(&cwd.to_string_lossy())?;
    let git = git_deny_patterns(cwd, git(cwd, GIT_DIRS))?;
    let mut deny_write = vec![
        format!("//tmp/claude-{uid}/-*"),
        format!("//private/tmp/claude-{uid}/-*"),
    ];
    deny_write.extend(git.iter().cloned());
    let mut edit_temp = None;
    let allow_write = match mode {
        Access::Read => {
            deny_write.push(scope.clone());
            None
        }
        Access::Edit => {
            edit_temp = user_temp_dir().filter(|tmp| tmp.starts_with("/var/folders/"));
            edit_temp
                .as_ref()
                .map(|tmp| [format!("/{tmp}"), format!("//private{tmp}")])
        }
    };
    let settings = Settings {
        permissions: (!deny.is_empty()).then_some(Permissions { deny }),
        disable_all_hooks: true,
        cross_session_inbound: "refuse",
        sandbox: Sandbox {
            enabled: true,
            fail_if_unavailable: true,
            allow_unsandboxed_commands: false,
            auto_allow_bash_if_sandboxed: true,
            filesystem: Filesystem {
                deny_write,
                allow_write,
            },
            network: net.then(|| Network {
                allowed_domains: ["*"],
                allow_unix_sockets: headless.then(|| {
                    let mut paths = vec![
                        cwd.to_string_lossy().into_owned(),
                        format!("/tmp/claude-{uid}"),
                    ];
                    if let Some(tmp) = edit_temp {
                        paths.push(tmp);
                    }
                    paths
                }),
                allow_local_binding: headless.then_some(true),
            }),
            enable_weaker_network_isolation: net.then_some(true),
        },
    };
    let sandbox_enabled = settings.sandbox.enabled;
    let settings = serde_json::to_string(&settings).expect("settings contain only JSON values");
    // Keep the serialized argument, including its NUL, within the Linux
    // per-argument limit on a system with 4 KiB pages.
    if settings.len() > MAX_SETTINGS_BYTES {
        return Err(RunError::invalid(
            "generated Claude --settings exceed the 128 KiB argument limit",
        ));
    }
    let name = format!(
        "due-child:{}",
        cwd.file_name().unwrap_or_default().to_string_lossy()
    );
    let tools = match mode {
        Access::Read => "Read,Glob,Grep,Bash",
        Access::Edit => "Read,Glob,Grep,Edit,Write,Bash",
    };
    let mut args = vec!["--permission-mode".to_owned(), permission.to_owned()];
    if headless {
        args.extend(["--permission-prompts".to_owned(), "none".to_owned()]);
    }
    args.extend(
        [
            "--strict-mcp-config",
            "--mcp-config",
            r#"{"mcpServers":{}}"#,
            "--setting-sources",
            "",
            "--settings",
            &settings,
            "--disable-slash-commands",
            "--no-chrome",
            "--name",
            &name,
            "--tools",
            tools,
            "--allowedTools",
            "Bash",
            "Read",
        ]
        .into_iter()
        .map(str::to_owned),
    );
    if mode == Access::Edit {
        args.push(format!("Edit({scope})"));
        args.push("--disallowedTools".into());
        args.extend(git.iter().map(|path| format!("Edit({path})")));
    }
    Ok((args, sandbox_enabled))
}

#[cfg(feature = "oneshot")]
const CODEX_READ_NET: &[&str] = &[
    "-c",
    r#"default_permissions="pilot-net""#,
    "-c",
    r#"permissions.pilot-net={extends=":read-only",network={enabled=true}}"#,
];

#[cfg(feature = "oneshot")]
pub(super) fn codex_args(
    mode: Option<Access>,
    net: bool,
    native: &[String],
) -> impl Iterator<Item = String> {
    let policy = mode.into_iter().flat_map(move |mode| {
        let sandbox = if net && mode == Access::Read {
            CODEX_READ_NET.iter().map(|arg| (*arg).to_owned()).collect()
        } else {
            codex_sandbox_args(mode)
        };
        codex_policy(mode, net, sandbox).chain(
            [
                "--ignore-user-config",
                "--ignore-rules",
                "--skip-git-repo-check",
            ]
            .map(str::to_owned),
        )
    });
    policy.chain(
        native
            .iter()
            .map(String::as_str)
            .filter(move |arg| mode.is_none() || *arg != "--skip-git-repo-check")
            .map(str::to_owned),
    )
}

pub(crate) fn codex_sandbox(mode: Access) -> &'static str {
    match mode {
        Access::Read => "read-only",
        Access::Edit => "workspace-write",
    }
}

fn codex_sandbox_args(mode: Access) -> Vec<String> {
    vec![
        "-c".into(),
        format!("sandbox_mode=\"{}\"", codex_sandbox(mode)),
    ]
}

fn codex_policy(mode: Access, net: bool, sandbox: Vec<String>) -> impl Iterator<Item = String> {
    let network = if net && mode == Access::Edit {
        "sandbox_workspace_write.network_access=true"
    } else {
        "sandbox_workspace_write.network_access=false"
    };
    [
        "--disable",
        "plugins",
        "--disable",
        "apps",
        "--disable",
        "hooks",
        "--disable",
        "multi_agent",
        "-c",
        "agents.enabled=false",
        "-c",
    ]
    .into_iter()
    .map(str::to_owned)
    .chain(std::iter::once(format!(
        "approval_policy=\"{CODEX_APPROVAL_POLICY}\""
    )))
    .chain(sandbox)
    .chain(
        [
            "-c",
            network,
            "-c",
            "sandbox_workspace_write.exclude_slash_tmp=true",
            "-c",
            "allow_login_shell=false",
            "-c",
            "project_doc_max_bytes=0",
        ]
        .map(str::to_owned),
    )
}

/// Resolve the Codex home as seen by a child launched in `cwd`.
pub(crate) fn codex_home(
    lookup: impl Fn(&str) -> Option<OsString>,
    cwd: &Path,
) -> Option<std::path::PathBuf> {
    let set = |name| lookup(name).filter(|value| !value.is_empty());
    set("CODEX_HOME")
        .map(|home| cwd.join(home))
        .or_else(|| set("HOME").map(|home| std::path::PathBuf::from(home).join(".codex")))
}

#[cfg(feature = "resident")]
pub(crate) fn disable_codex_mcp(args: &mut Vec<String>, home: &Path) -> usize {
    use std::{fs::OpenOptions, io::Read};
    const MAX_CONFIG: usize = 1024 * 1024;
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NONBLOCK);
    }
    let Ok(file) = options.open(home.join("config.toml")) else {
        return 0;
    };
    if !file
        .metadata()
        .is_ok_and(|metadata| metadata.is_file() && metadata.len() <= MAX_CONFIG as u64)
    {
        return 0;
    }
    let mut config = String::new();
    if file
        .take(MAX_CONFIG as u64 + 1)
        .read_to_string(&mut config)
        .is_err()
        || config.len() > MAX_CONFIG
    {
        return 0;
    }
    let Ok(config) = config.parse::<toml::Table>() else {
        return 0;
    };
    let Some(servers) = config.get("mcp_servers").and_then(toml::Value::as_table) else {
        return 0;
    };
    let mut disabled = 0;
    for (name, value) in servers {
        if !value.is_table() {
            continue;
        }
        if name.is_empty()
            || !name
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b"_-".contains(&byte))
        {
            eprintln!("due: skipped Codex MCP server with unsupported name {name:?}");
            continue;
        }
        args.extend(["-c".into(), format!("mcp_servers.{name}.enabled=false")]);
        disabled += 1;
    }
    disabled
}

#[cfg(feature = "resident")]
pub(crate) fn resident_codex_args(mode: Access) -> Vec<String> {
    codex_policy(mode, false, codex_sandbox_args(mode)).collect()
}

/// Codex access policy for a TUI. The interactive CLI has no flags to
/// ignore user configuration or allow rules. A matching allow rule can run
/// a command outside the sandbox.
#[cfg(feature = "oneshot")]
pub fn interactive_codex_args(mode: Access, net: bool) -> Vec<String> {
    let (sandbox, profile) = if net && mode == Access::Read {
        // Codex rejects a legacy sandbox selector alongside default_permissions.
        (Vec::new(), CODEX_READ_NET)
    } else {
        (codex_sandbox_args(mode), &[][..])
    };
    codex_policy(mode, net, sandbox)
        .chain(profile.iter().map(|arg| (*arg).to_owned()))
        .collect()
}

#[cfg(feature = "oneshot")]
pub(super) fn net_note(provider: Provider, mode: Access) -> Option<&'static str> {
    match (provider, mode) {
        (Provider::Claude, _) => Some(
            "Claude uses its sandbox proxy. Its macOS settings request scoped Unix sockets and access to any localhost service. Native settings indicate that Linux and WSL2 ignore the Unix socket path list and keep local ports in the sandbox network namespace. These capabilities have no live sandbox verification.",
        ),
        (Provider::Codex, Access::Read) => Some(
            "Codex read networking is unverified. The profile uses network.enabled=true. Due could not confirm that it enables outbound access, scoped Unix sockets, or local port binding.",
        ),
        (Provider::Codex, Access::Edit) => None,
    }
}

/// Environment for a new TUI and its tmux server.
#[cfg(feature = "oneshot")]
pub fn interactive_env(
    provider: Provider,
    parent: impl IntoIterator<Item = (OsString, OsString)>,
) -> BTreeMap<String, String> {
    pilot_env(provider, parent, &[]).vars
}

#[cfg(feature = "oneshot")]
fn pilot_env(
    provider: Provider,
    parent: impl IntoIterator<Item = (OsString, OsString)>,
    names: &[String],
) -> ChildEnv {
    let parent: Vec<_> = parent.into_iter().collect();
    let depth = WorkerDepth::from_parent(&parent);
    child_env(provider, parent, names, ChildEnvMode::Pilot, depth.child())
}

/// Environment and names-only policy report for a new TUI with explicit pass-through names.
#[cfg(feature = "oneshot")]
pub fn interactive_env_with(
    provider: Provider,
    parent: impl IntoIterator<Item = (OsString, OsString)>,
    names: &[String],
) -> Result<(BTreeMap<String, String>, InvocationEnv), RunError> {
    validate_env_names(names)?;
    if let Some(name) = names
        .iter()
        .find(|name| TMUX_ENV.contains(&platform_name(name).as_ref()))
    {
        return Err(RunError::invalid(format!(
            "{name:?} identifies the caller's tmux session"
        )));
    }
    let ChildEnv { vars, changes } = pilot_env(provider, parent, names);
    Ok((vars, changes))
}

#[cfg(all(test, feature = "oneshot"))]
#[path = "access/tests.rs"]
mod tests;
