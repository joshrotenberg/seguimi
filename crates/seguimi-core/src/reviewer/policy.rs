//! The fixed reviewer policy: what a reviewer may not read, and the
//! environment it gets. Moved from the previous build unchanged. Nothing in
//! config, arguments or project files can loosen it.

use std::{
    collections::{BTreeMap, BTreeSet},
    path::{Path, PathBuf},
};

use serde_json::json;
use uuid::Uuid;

use crate::{Result, input::redact, session::Provider, text};

struct PrivatePaths {
    // Read by the Claude launch, which is not compiled yet.
    #[allow(dead_code)]
    claude_home: PathBuf,
    paths: Vec<(PathBuf, bool)>,
}

fn private_paths(
    reviewer: &str,
    cwd: &Path,
    state_dir: &Path,
    config_path: Option<&Path>,
    claude_config_dir: Option<PathBuf>,
) -> Result<PrivatePaths> {
    let home = std::env::home_dir()
        .filter(|path| path.is_absolute())
        .ok_or_else(|| format!("{reviewer} reviewer requires an absolute home directory."))?;
    let claude_home = claude_config_dir
        .filter(|path| !path.as_os_str().is_empty())
        .unwrap_or_else(|| home.join(".claude"));
    let codex_home = std::env::var_os("CODEX_HOME")
        .filter(|path| !path.is_empty())
        .map_or_else(|| home.join(".codex"), PathBuf::from);
    let mut paths = PRIVATE_PATHS
        .iter()
        .map(|(path, directory)| (home.join(path), *directory))
        .collect::<Vec<_>>();
    // Protect native data even when a provider's home is overridden.
    let claude_home = cwd.join(claude_home);
    let codex_home = cwd.join(codex_home);
    paths.extend([
        (claude_home.join(".credentials.json"), false),
        (claude_home.join(".claude.json"), false),
        (claude_home.join("projects"), true),
        (claude_home.join("history.jsonl"), false),
        (claude_home.join("file-history"), true),
        (codex_home.join("auth.json"), false),
        (codex_home.join("sessions"), true),
        (codex_home.join("history.jsonl"), false),
        (codex_home.join("archived_sessions"), true),
        (state_dir.to_owned(), true),
    ]);
    if let Some(path) = config_path {
        paths.push((path.to_owned(), false));
    }
    // Shell history is often linked to /dev/null. Denying that breaks Git.
    paths.retain(|(path, _)| {
        !path
            .canonicalize()
            .is_ok_and(|path| path == Path::new("/dev/null"))
    });
    Ok(PrivatePaths { claude_home, paths })
}

pub(super) fn codex_permissions(
    cwd: &Path,
    state_dir: &Path,
    config_path: Option<&Path>,
) -> Result<(String, String)> {
    let private = private_paths(
        "Codex",
        cwd,
        state_dir,
        config_path,
        std::env::var_os("CLAUDE_CONFIG_DIR").map(PathBuf::from),
    )?;
    let mut deny = BTreeSet::new();
    for (path, _) in private.paths {
        for path in literal_and_canonical(&path) {
            deny.insert(codex_deny_path(&path)?.to_owned());
        }
    }
    deny.extend(PRIVATE_PATTERNS.map(|pattern| format!("/{pattern}")));
    let profile = format!("seguimi_{}", Uuid::new_v4().simple());
    let mut permissions =
        format!(r#"permissions.{profile}={{network={{enabled=false}},filesystem={{":root"="read""#);
    for path in deny {
        permissions.push_str(&format!(r#",{}="deny""#, json!(path)));
    }
    permissions.push_str("}}");
    Ok((permissions, format!(r#"default_permissions="{profile}""#)))
}

pub fn literal_and_canonical(path: &Path) -> impl Iterator<Item = PathBuf> + use<> {
    let canonical = path.canonicalize().ok().filter(|resolved| resolved != path);
    std::iter::once(path.to_owned()).chain(canonical)
}

fn path_error(reviewer: &str, path: &Path, reason: &str) -> String {
    let path = text::bounded_redaction(&path.to_string_lossy(), 512);
    format!("{reviewer} reviewer cannot run here. {reason} ({path:?}).")
}

fn codex_deny_path(path: &Path) -> Result<&str> {
    let absolute = path
        .to_str()
        .filter(|_| path.is_absolute())
        .ok_or_else(|| path_error("Codex", path, "Path must be absolute and valid UTF-8"))?;
    if let Some(character) = absolute
        .chars()
        .find(|character| GLOB_CHARACTERS.contains(character) || character.is_control())
    {
        return Err(path_error(
            "Codex",
            path,
            &format!("Path contains unsupported character {character:?}"),
        )
        .into());
    }
    Ok(absolute)
}

const GLOB_CHARACTERS: [char; 7] = ['*', '?', '[', ']', '{', '}', '\\'];
/// Files that can be anywhere. `.npmrc` and certificates are not among them, because
/// commands that a review needs read them.
const PRIVATE_PATTERNS: [&str; 11] = [
    "**/.env",
    "**/.env.*",
    "**/.envrc",
    "**/*key*.pem",
    "**/*.key",
    "**/*.p12",
    "**/*.pfx",
    "**/*.kdbx",
    "**/id_rsa*",
    "**/id_ecdsa*",
    "**/id_ed25519*",
];
const PRIVATE_PATHS: &[(&str, bool)] = &[
    (".ssh", true),
    (".aws", true),
    (".gnupg", true),
    (".netrc", false),
    (".git-credentials", false),
    (".config/gh", true),
    (".config/gcloud", true),
    (".azure", true),
    (".kube", true),
    (".docker/config.json", false),
    (".npmrc", false),
    (".pypirc", false),
    (".cargo/credentials.toml", false),
    (".cargo/credentials", false),
    (".codex/auth.json", false),
    (".claude/.credentials.json", false),
    (".claude/projects", true),
    (".codex/sessions", true),
    (".zsh_history", false),
    (".bash_history", false),
    (".claude.json", false),
    (".claude/history.jsonl", false),
    (".claude/file-history", true),
    (".codex/history.jsonl", false),
    (".codex/archived_sessions", true),
    (".pgpass", false),
    (".vault-token", false),
    // Without it, a command can read a keychain secret through any program but `security`.
    ("Library/Keychains", true),
];

pub(super) type Environment = BTreeMap<String, String>;

/// What the CLI signs in with, and its endpoints. The commands of a reviewer get
/// none of it.
pub(super) fn sign_in_variables(provider: Provider) -> Vec<&'static str> {
    match provider {
        Provider::Claude => {
            let cloud = CLOUD_AUTH.iter().flat_map(|(_, names)| names.iter());
            CLAUDE_AUTH.iter().chain(cloud).copied().collect()
        }
        Provider::Codex => {
            let names = codex_wrapper::auth::AUTH_ENV_VARS.into_iter();
            names.chain(["OPENAI_BASE_URL"]).collect()
        }
    }
}

pub(super) fn child_env(provider: Provider, depth: u64) -> Environment {
    let cloud_auth: Vec<_> = CLOUD_AUTH
        .iter()
        .filter(|(switch, _)| {
            provider == Provider::Claude
                && std::env::var(switch).is_ok_and(|value| {
                    matches!(
                        value.trim().to_ascii_lowercase().as_str(),
                        "1" | "true" | "yes" | "on"
                    )
                })
        })
        .flat_map(|(_, names)| names.iter().copied())
        .collect();
    let mut vars: Environment = std::env::vars_os()
        .filter_map(|(key, value)| {
            let key = key.into_string().ok()?;
            let value = value.into_string().ok()?;
            let auth = match provider {
                Provider::Claude => {
                    CLAUDE_AUTH.contains(&key.as_str()) || cloud_auth.contains(&key.as_str())
                }
                Provider::Codex => sign_in_variables(provider).contains(&key.as_str()),
            };
            let allowed = auth
                || BASELINE.contains(&key.as_str())
                || match provider {
                    Provider::Claude => CLAUDE_ROUTING.contains(&key.as_str()),
                    Provider::Codex => {
                        matches!(key.as_str(), "CODEX_HOME" | "CODEX_CA_CERTIFICATE")
                    }
                };
            (allowed && !url_has_password(&value) && (auth || redact::redact_str(&value) == value))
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
    "ANTHROPIC_BEDROCK_BASE_URL",
    "ANTHROPIC_VERTEX_BASE_URL",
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
