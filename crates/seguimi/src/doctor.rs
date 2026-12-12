//! `seguimi doctor`: what seguimi needs on this machine, and what is missing.
//!
//! It only reads: it runs the CLIs' version, help and sign-in status
//! commands, and reads the hosts' plugin and hook records. It changes nothing.

use std::{
    env, fs,
    io::Read,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    thread,
    time::{Duration, Instant},
};

use seguimi_core::{config, db};
use serde::Serialize;
use serde_json::{Value, json};

use crate::{Result, items::print};

#[derive(clap::Args)]
pub struct Args {
    /// Print JSON.
    #[arg(long)]
    json: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Level {
    Ok,
    Warn,
    Fail,
}

#[derive(Debug, Serialize)]
pub struct Check {
    pub name: &'static str,
    pub level: Level,
    pub detail: String,
}

impl Check {
    fn new(name: &'static str, level: Level, detail: impl Into<String>) -> Self {
        Self {
            name,
            level,
            detail: detail.into(),
        }
    }
}

/// The flags a Claude reviewer is started with.
const CLAUDE_FLAGS: [&str; 13] = [
    "--json-schema",
    "--output-format",
    "--resume",
    "--strict-mcp-config",
    "--mcp-config",
    "--setting-sources",
    "--settings",
    "--permission-mode",
    "--disable-slash-commands",
    "--no-chrome",
    "--tools",
    "--allowedTools",
    "--model",
];

/// The flags of `codex exec` that a Codex reviewer is started with.
const CODEX_FLAGS: [&str; 5] = [
    "--output-schema",
    "--output-last-message",
    "--sandbox",
    "--json",
    "resume",
];

/// What the hooks of the Claude Code plugin and the Codex plugin are for.
const CODEX_EVENTS: [&str; 4] = [
    "session_start",
    "user_prompt_submit",
    "post_tool_use",
    "stop",
];

const PROBE_TIMEOUT: Duration = Duration::from_secs(10);

/// Runs a command with no input for at most [`PROBE_TIMEOUT`]. Returns
/// whether it exited 0, and its standard output, or its standard error when
/// it printed nothing else.
fn probe(program: &Path, args: &[&str], envs: &[(&str, &Path)]) -> Option<(bool, String)> {
    let mut command = Command::new(program);
    command
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    for (name, value) in envs {
        command.env(name, value);
    }
    let mut child = command.spawn().ok()?;
    fn read_all(mut pipe: impl Read + Send + 'static) -> thread::JoinHandle<String> {
        thread::spawn(move || {
            let mut text = String::new();
            let _ = pipe.by_ref().take(1024 * 1024).read_to_string(&mut text);
            text
        })
    }
    let stdout = read_all(child.stdout.take()?);
    let stderr = read_all(child.stderr.take()?);
    let deadline = Instant::now() + PROBE_TIMEOUT;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if Instant::now() < deadline => thread::sleep(Duration::from_millis(20)),
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
        }
    };
    let out = stdout.join().unwrap_or_default();
    let err = stderr.join().unwrap_or_default();
    Some((
        status.success(),
        if out.trim().is_empty() { err } else { out },
    ))
}

fn first_line(text: &str) -> &str {
    text.lines().next().unwrap_or("").trim()
}

pub fn run(args: &Args) -> Result<()> {
    let checks = checks(&crate::state_dir()?);
    let text = checks
        .iter()
        .map(|check| {
            let level = match check.level {
                Level::Ok => "ok  ",
                Level::Warn => "warn",
                Level::Fail => "FAIL",
            };
            format!("{level} {}: {}", check.name, check.detail)
        })
        .collect::<Vec<_>>()
        .join("\n");
    print(args.json, json!({"checks": checks}), &text);
    if checks.iter().any(|check| check.level == Level::Fail) {
        return Err("some checks failed".into());
    }
    Ok(())
}

pub fn checks(state_dir: &Path) -> Vec<Check> {
    let mut checks = Vec::new();
    let claude = which::which("claude").ok();
    let codex = which::which("codex").ok();
    if claude.is_none() && codex.is_none() {
        checks.push(Check::new(
            "clis",
            Level::Fail,
            "neither claude nor codex is on PATH: no reviewer can run",
        ));
    }
    match &claude {
        Some(program) => claude_checks(program, &mut checks),
        None => checks.push(Check::new(
            "claude",
            Level::Warn,
            "not on PATH: no Claude reviewer, and no Claude Code host",
        )),
    }
    match &codex {
        Some(program) => codex_checks(program, state_dir, &mut checks),
        None => checks.push(Check::new(
            "codex",
            Level::Warn,
            "not on PATH: no Codex reviewer, and no Codex host",
        )),
    }
    checks.push(sandbox());
    checks.push(database(state_dir));
    checks.push(claude_plugin());
    checks.extend(codex_plugin());
    let settings = config::user(config::dir().as_deref());
    checks.push(if settings.warnings.is_empty() {
        Check::new("config", Level::Ok, "no warnings")
    } else {
        Check::new("config", Level::Warn, settings.warnings.join("; "))
    });
    let old: Vec<String> = ["journal.db", "followers"]
        .iter()
        .map(|name| state_dir.join(name))
        .filter(|path| path.exists())
        .map(|path| path.display().to_string())
        .collect();
    if !old.is_empty() {
        checks.push(Check::new(
            "old state",
            Level::Warn,
            format!(
                "left by the build before 0.1 and not read: {}. Delete when you no longer need it.",
                old.join(", ")
            ),
        ));
    }
    checks
}

fn claude_checks(program: &Path, checks: &mut Vec<Check>) {
    match probe(program, &["--version"], &[]) {
        Some((true, out)) => checks.push(Check::new(
            "claude",
            Level::Ok,
            format!("{} at {}", first_line(&out), program.display()),
        )),
        _ => checks.push(Check::new(
            "claude",
            Level::Fail,
            format!("{} --version did not answer", program.display()),
        )),
    }
    if let Some((_, help)) = probe(program, &["--help"], &[]) {
        let missing: Vec<&str> = CLAUDE_FLAGS
            .into_iter()
            .filter(|flag| !help.contains(flag))
            .collect();
        checks.push(if missing.is_empty() {
            Check::new("claude flags", Level::Ok, "all a reviewer needs")
        } else {
            Check::new(
                "claude flags",
                Level::Fail,
                format!(
                    "missing {}: update Claude Code for Claude reviewers",
                    missing.join(", ")
                ),
            )
        });
    }
    let status = probe(program, &["auth", "status", "--json"], &[]);
    let parsed: Option<Value> = status
        .as_ref()
        .and_then(|(_, out)| serde_json::from_str(out).ok());
    checks.push(match parsed {
        Some(value) if value["loggedIn"] == true => {
            let method = value["authMethod"].as_str().unwrap_or("unknown method");
            Check::new("claude sign-in", Level::Ok, format!("signed in ({method})"))
        }
        Some(_) => Check::new(
            "claude sign-in",
            Level::Fail,
            "not signed in: run claude, then /login",
        ),
        None => Check::new(
            "claude sign-in",
            Level::Warn,
            "claude auth status gave no answer",
        ),
    });
}

fn codex_checks(program: &Path, state_dir: &Path, checks: &mut Vec<Check>) {
    match probe(program, &["--version"], &[]) {
        Some((true, out)) => checks.push(Check::new(
            "codex",
            Level::Ok,
            format!("{} at {}", first_line(&out), program.display()),
        )),
        _ => checks.push(Check::new(
            "codex",
            Level::Fail,
            format!("{} --version did not answer", program.display()),
        )),
    }
    if let Some((_, help)) = probe(program, &["exec", "--help"], &[]) {
        let missing: Vec<&str> = CODEX_FLAGS
            .into_iter()
            .filter(|flag| !help.contains(flag))
            .collect();
        checks.push(if missing.is_empty() {
            Check::new("codex flags", Level::Ok, "all a reviewer needs")
        } else {
            Check::new(
                "codex flags",
                Level::Fail,
                format!(
                    "codex exec lacks {}: update Codex for Codex reviewers",
                    missing.join(", ")
                ),
            )
        });
    }
    // The reviewer's own home, once a review made it, links to the user's
    // sign-in.
    let reviewer_home = state_dir.join("codex-home");
    let link = reviewer_home.join("auth.json");
    if fs::symlink_metadata(&link).is_ok() && !link.exists() {
        checks.push(Check::new(
            "codex sign-in",
            Level::Fail,
            format!(
                "the reviewer's sign-in links to {}, which is gone: run codex login",
                fs::read_link(&link)
                    .map(|target| target.display().to_string())
                    .unwrap_or_default()
            ),
        ));
        return;
    }
    let home: Option<PathBuf> = reviewer_home.is_dir().then_some(reviewer_home);
    let envs: Vec<(&str, &Path)> = home
        .as_deref()
        .map(|home| vec![("CODEX_HOME", home)])
        .unwrap_or_default();
    checks.push(match probe(program, &["login", "status"], &envs) {
        Some((true, out)) => Check::new("codex sign-in", Level::Ok, first_line(&out)),
        Some((false, _)) => Check::new(
            "codex sign-in",
            Level::Fail,
            "not signed in: run codex login",
        ),
        None => Check::new(
            "codex sign-in",
            Level::Warn,
            "codex login status gave no answer",
        ),
    });
}

/// A Claude reviewer runs its commands in Claude Code's sandbox.
fn sandbox() -> Check {
    if cfg!(target_os = "macos") {
        return if Path::new("/usr/bin/sandbox-exec").exists() {
            Check::new("sandbox", Level::Ok, "sandbox-exec")
        } else {
            Check::new(
                "sandbox",
                Level::Fail,
                "no /usr/bin/sandbox-exec: Claude reviewers cannot run commands",
            )
        };
    }
    let missing: Vec<&str> = ["bwrap", "socat"]
        .into_iter()
        .filter(|name| which::which(name).is_err())
        .collect();
    if missing.is_empty() {
        Check::new("sandbox", Level::Ok, "bubblewrap and socat")
    } else {
        Check::new(
            "sandbox",
            Level::Fail,
            format!(
                "{} not on PATH: Claude reviewers cannot run commands",
                missing.join(" and ")
            ),
        )
    }
}

fn database(state_dir: &Path) -> Check {
    let path = state_dir.join(db::FILE_NAME);
    match db::Db::open(&path, db::Access::Cli) {
        Ok(db) => {
            let followers: i64 = db
                .conn()
                .query_row(
                    "SELECT count(*) FROM followers WHERE state != 'stopped'",
                    [],
                    |row| row.get(0),
                )
                .unwrap_or(0);
            Check::new(
                "database",
                Level::Ok,
                format!(
                    "schema {} at {}, {followers} followers active or paused",
                    db::SCHEMA_VERSION,
                    path.display()
                ),
            )
        }
        Err(error) => Check::new("database", Level::Fail, error.to_string()),
    }
}

fn home() -> Option<PathBuf> {
    env::home_dir().filter(|path| path.is_absolute())
}

/// The Claude Code plugin: registered, and the package of this binary.
pub fn claude_plugin() -> Check {
    let config = env::var_os("CLAUDE_CONFIG_DIR")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .or_else(|| home().map(|home| home.join(".claude")));
    let installed: Option<Value> = config
        .map(|dir| dir.join("plugins/installed_plugins.json"))
        .and_then(|path| fs::read_to_string(path).ok())
        .and_then(|text| serde_json::from_str(&text).ok());
    let version = installed
        .as_ref()
        .and_then(|list| list["plugins"][crate::plugin::PLUGIN][0]["version"].as_str())
        .map(str::to_owned);
    let Some(version) = version else {
        return Check::new(
            "claude plugin",
            Level::Warn,
            "not registered in Claude Code: run seguimi plugin install",
        );
    };
    let ours = env::current_exe()
        .ok()
        .and_then(|exe| std::path::absolute(exe).ok())
        .and_then(|exe| crate::plugin::package_version(crate::plugin::Host::Claude, &exe).ok());
    match ours {
        Some(ours) if ours == version => {
            Check::new("claude plugin", Level::Ok, format!("{version}, this build"))
        }
        Some(ours) => Check::new(
            "claude plugin",
            Level::Warn,
            format!(
                "{version} is registered, this binary's is {ours}: run seguimi plugin install from the binary hosts should use"
            ),
        ),
        None => Check::new("claude plugin", Level::Ok, version),
    }
}

/// The Codex plugin, and whether Codex trusts its hooks.
pub fn codex_plugin() -> Vec<Check> {
    let home = env::var_os("CODEX_HOME")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .or_else(|| home().map(|home| home.join(".codex")));
    let config: Option<toml::Table> = home
        .map(|home| home.join("config.toml"))
        .and_then(|path| fs::read_to_string(path).ok())
        .and_then(|text| text.parse().ok());
    let Some(config) = config else {
        return vec![Check::new(
            "codex plugin",
            Level::Warn,
            "no Codex config.toml: seguimi is not set up for Codex hosts",
        )];
    };
    // Codex rejects the whole file over a server table without a transport,
    // such as one that sets only the approval mode.
    if config
        .get("mcp_servers")
        .and_then(|servers| servers.get("seguimi"))
        .is_some_and(|server| server.get("command").is_none() && server.get("url").is_none())
    {
        return vec![Check::new(
            "codex tools",
            Level::Fail,
            "config.toml has [mcp_servers.seguimi] without a command, and Codex rejects the file (invalid transport): remove the table. The plugin sets the approval mode itself.",
        )];
    }
    let enabled = config
        .get("plugins")
        .and_then(|plugins| plugins.get(crate::plugin::PLUGIN))
        .and_then(|plugin| plugin.get("enabled"))
        .and_then(toml::Value::as_bool);
    let ours = env::current_exe()
        .ok()
        .and_then(|exe| std::path::absolute(exe).ok())
        .and_then(|exe| crate::plugin::package_version(crate::plugin::Host::Codex, &exe).ok());
    let written = crate::plugin::version_on_disk(crate::plugin::Host::Codex);
    let mut checks = vec![match enabled {
        Some(true) => match (written, ours) {
            (Some(written), Some(ours)) if written != ours => Check::new(
                "codex plugin",
                Level::Warn,
                format!(
                    "enabled with package {written}, this binary's is {ours}: run seguimi plugin install from the binary hosts should use"
                ),
            ),
            (Some(written), _) => Check::new(
                "codex plugin",
                Level::Ok,
                format!("enabled, package {written}"),
            ),
            (None, _) => Check::new("codex plugin", Level::Ok, "enabled"),
        },
        Some(false) => Check::new("codex plugin", Level::Warn, "installed but disabled"),
        None => {
            return vec![Check::new(
                "codex plugin",
                Level::Warn,
                "not installed: seguimi is not set up for Codex hosts",
            )];
        }
    }];
    let prefix = format!("{}:", crate::plugin::PLUGIN);
    let trusted: Vec<&str> = config
        .get("hooks")
        .and_then(|hooks| hooks.get("state"))
        .and_then(toml::Value::as_table)
        .map(|state| {
            state
                .iter()
                .filter(|(key, value)| {
                    key.starts_with(&prefix) && value.get("trusted_hash").is_some()
                })
                .map(|(key, _)| key.as_str())
                .collect()
        })
        .unwrap_or_default();
    let untrusted: Vec<&str> = CODEX_EVENTS
        .into_iter()
        .filter(|event| {
            !trusted
                .iter()
                .any(|key| key.contains(&format!(":{event}:")))
        })
        .collect();
    checks.push(if untrusted.is_empty() {
        Check::new("codex hooks", Level::Ok, "trusted")
    } else {
        Check::new(
            "codex hooks",
            Level::Warn,
            format!(
                "not trusted: {}. Codex does not run them until you accept them when it starts.",
                untrusted.join(", ")
            ),
        )
    });
    if let Some(server) = config
        .get("mcp_servers")
        .and_then(|servers| servers.get("seguimi"))
    {
        let mode = server
            .get("default_tools_approval_mode")
            .and_then(toml::Value::as_str);
        checks.push(if mode == Some("approve") {
            Check::new("codex tools", Level::Ok, "approved without asking")
        } else {
            Check::new(
                "codex tools",
                Level::Warn,
                "mcp_servers.seguimi has no default_tools_approval_mode = \"approve\": codex exec cannot call seguimi's tools",
            )
        });
    }
    checks
}
