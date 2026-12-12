//! `seguimi plugin`: the database, the plugin packages of Claude Code and
//! Codex, and their registration through each host's own plugin commands.
//! Host config files are read to find a setup made by hand, and never
//! written.

use std::{
    env, fs,
    hash::{DefaultHasher, Hash, Hasher},
    path::{Path, PathBuf},
    process::{Command, Stdio},
};

use seguimi_core::db::{self, Access, Db};
use serde_json::{Value, json};

use crate::{
    Result,
    doctor::{self, Level},
    items::print,
};

const MARKETPLACE: &str = "seguimi-local";
pub const PLUGIN: &str = "seguimi@seguimi-local";
const DESCRIPTION: &str = "Follow a coding session with an independent reviewer.";
/// The host events that seguimi handles.
const EVENTS: [&str; 4] = ["SessionStart", "UserPromptSubmit", "PostToolUse", "Stop"];
/// The most of a settings file that is read to look for a setup by hand.
const SETTINGS_LIMIT: u64 = 64 * 1024 * 1024;
/// The skill both packages carry.
const SKILL: &str = include_str!("../../../skills/seguimi.md");

#[derive(clap::Subcommand)]
pub enum PluginCommand {
    /// Create or migrate the database, then install the plugin in Claude Code
    /// and Codex: each host whose CLI is on PATH, or the one named.
    Install {
        #[arg(long, value_enum)]
        host: Option<Host>,
        /// Write the database and the plugin packages, and leave the hosts'
        /// plugin lists alone.
        #[arg(long)]
        no_register: bool,
    },
    /// Remove the plugin from each host whose CLI is on PATH, or the one
    /// named. The database and settings stay.
    Uninstall {
        #[arg(long, value_enum)]
        host: Option<Host>,
    },
    /// Show whether each host has the plugin of this binary.
    Status {
        #[arg(long)]
        json: bool,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, clap::ValueEnum)]
pub enum Host {
    Claude,
    Codex,
}

impl Host {
    const ALL: [Self; 2] = [Self::Claude, Self::Codex];

    pub fn name(self) -> &'static str {
        match self {
            Self::Claude => "claude",
            Self::Codex => "codex",
        }
    }

    /// The local marketplace that holds this host's package.
    fn root(self) -> Result<PathBuf> {
        let home = absolute("HOME").ok_or("set HOME")?;
        Ok(absolute("XDG_DATA_HOME")
            .unwrap_or_else(|| home.join(".local/share"))
            .join("seguimi/plugin")
            .join(self.name()))
    }

    /// The hosts a command acts on: the one named, or each whose CLI is on
    /// PATH.
    fn select(only: Option<Self>) -> Vec<Self> {
        match only {
            Some(host) => vec![host],
            None => Self::ALL
                .into_iter()
                .filter(|host| which::which(host.name()).is_ok())
                .collect(),
        }
    }
}

pub fn run(command: &PluginCommand) -> Result<()> {
    match command {
        PluginCommand::Install { host, no_register } => install(*host, *no_register),
        PluginCommand::Uninstall { host } => uninstall(*host),
        PluginCommand::Status { json } => {
            status(*json);
            Ok(())
        }
    }
}

fn install(only: Option<Host>, no_register: bool) -> Result<()> {
    let path = crate::state_dir()?.join(db::FILE_NAME);
    Db::open(&path, Access::Full)?;
    println!("database ready at {}", path.display());

    let mut hosts = Host::select(only);
    if hosts.is_empty() {
        if !no_register {
            return Err(
                "neither the claude nor the codex CLI is on PATH, so no plugin is registered."
                    .into(),
            );
        }
        hosts = Host::ALL.to_vec();
    }
    if !no_register {
        let home = absolute("HOME").ok_or("set HOME")?;
        for host in &hosts {
            if let Some(found) = manual_setup(*host, &home) {
                return Err(format!(
                    "seguimi is already set up by hand in {}. Remove its hooks and MCP entry first, or both run twice.",
                    found.display()
                )
                .into());
            }
        }
    }
    let binary = std::path::absolute(env::current_exe()?)?;
    for host in hosts {
        let root = host.root()?;
        let (version, files) = package(host, &binary)?;
        for (name, content) in files {
            let path = root.join(name);
            fs::create_dir_all(path.parent().expect("package files are in a directory"))?;
            fs::write(path, content)?;
        }
        println!(
            "{} plugin package {version} at {}",
            host.name(),
            root.display()
        );
        if no_register {
            continue;
        }
        let program = which::which(host.name()).map_err(|_| {
            format!(
                "the {} CLI is not on PATH, so the plugin is not registered.",
                host.name()
            )
        })?;
        let root = root.to_str().ok_or("the data path is not UTF-8")?;
        plugin(host, &program, &["marketplace", "add", root])?;
        match host {
            Host::Claude => {
                plugin(host, &program, &["install", PLUGIN])?;
                plugin(host, &program, &["update", PLUGIN])?;
                println!("claude: installed. Restart open sessions to load it.");
            }
            Host::Codex => {
                plugin(host, &program, &["add", PLUGIN])?;
                println!(
                    "codex: installed. Accept its hooks when Codex asks, then restart open sessions. seguimi doctor checks them."
                );
            }
        }
    }
    Ok(())
}

fn uninstall(only: Option<Host>) -> Result<()> {
    let hosts = Host::select(only);
    if hosts.is_empty() {
        return Err("neither the claude nor the codex CLI is on PATH.".into());
    }
    for host in hosts {
        let program = which::which(host.name())
            .map_err(|_| format!("the {} CLI is not on PATH.", host.name()))?;
        let remove = match host {
            Host::Claude => "uninstall",
            Host::Codex => "remove",
        };
        plugin(host, &program, &[remove, PLUGIN])?;
        plugin(host, &program, &["marketplace", "remove", MARKETPLACE])?;
        let root = host.root()?;
        if root.exists() {
            fs::remove_dir_all(&root)?;
        }
        println!("{}: removed. The database and settings stay.", host.name());
    }
    Ok(())
}

/// The plugin checks of `doctor`, for both hosts.
fn status(json: bool) {
    let mut checks = vec![doctor::claude_plugin()];
    checks.extend(doctor::codex_plugin());
    let binary = env::current_exe()
        .map(|path| path.display().to_string())
        .unwrap_or_default();
    let text = std::iter::once(binary.clone())
        .chain(checks.iter().map(|check| {
            let level = match check.level {
                Level::Ok => "ok  ",
                Level::Warn => "warn",
                Level::Fail => "FAIL",
            };
            format!("{level} {}: {}", check.name, check.detail)
        }))
        .collect::<Vec<_>>()
        .join("\n");
    print(json, json!({"binary": binary, "checks": checks}), &text);
}

fn absolute(name: &str) -> Option<PathBuf> {
    env::var_os(name)
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
}

/// The version of `host`'s plugin package for `binary`. It changes with the
/// binary's path and version and with the skill.
pub fn package_version(host: Host, binary: &Path) -> Result<String> {
    Ok(package(host, binary)?.0)
}

/// The version of the package that the last install wrote for `host`.
pub fn version_on_disk(host: Host) -> Option<String> {
    let manifest = host
        .root()
        .ok()?
        .join(format!("seguimi/.{}-plugin/plugin.json", host.name()));
    let manifest: Value = serde_json::from_slice(&fs::read(manifest).ok()?).ok()?;
    Some(manifest["version"].as_str()?.to_owned())
}

/// The package files, relative to the marketplace, and their version.
fn package(host: Host, binary: &Path) -> Result<(String, Vec<(&'static str, String)>)> {
    let binary = binary.to_str().ok_or("seguimi's path is not UTF-8")?;
    let command = format!(
        "exec '{}' hook --provider {}",
        binary.replace('\'', r"'\''"),
        host.name()
    );
    let hooks: serde_json::Map<_, _> = EVENTS
        .into_iter()
        .map(|event| {
            let hook = json!({"type": "command", "command": command, "timeout": 3});
            (event.to_owned(), json!([{"hooks": [hook]}]))
        })
        .collect();
    let hooks = json!({"hooks": hooks});
    let mut server = json!({"type": "stdio", "command": binary, "args": ["mcp"]});
    if host == Host::Codex {
        // codex exec asks before each tool call of a server without it. A
        // table in config.toml that sets only this is rejected by Codex.
        server["default_tools_approval_mode"] = json!("approve");
    }
    let mcp = json!({"mcpServers": {"seguimi": server}});
    // Hosts cache a package by version, so a change needs a new one.
    let mut hash = DefaultHasher::new();
    (hooks.to_string(), mcp.to_string(), SKILL).hash(&mut hash);
    let version = format!("{}+{:016x}", env!("CARGO_PKG_VERSION"), hash.finish());
    let mut manifest = json!({"name": "seguimi", "version": version, "description": DESCRIPTION});
    let (marketplace, manifest) = match host {
        Host::Claude => (
            (
                ".claude-plugin/marketplace.json",
                json!({
                    "name": MARKETPLACE, "owner": {"name": "seguimi"}, "description": DESCRIPTION,
                    "plugins": [{"name": "seguimi", "source": "./seguimi", "description": DESCRIPTION}]
                }),
            ),
            ("seguimi/.claude-plugin/plugin.json", manifest),
        ),
        Host::Codex => {
            manifest["hooks"] = json!("./hooks/hooks.json");
            manifest["mcpServers"] = json!("./.mcp.json");
            manifest["skills"] = json!("./skills/");
            (
                (
                    ".agents/plugins/marketplace.json",
                    json!({
                        "name": MARKETPLACE, "interface": {"displayName": "seguimi"},
                        "plugins": [{
                            "name": "seguimi",
                            "source": {"source": "local", "path": "./seguimi"},
                            "policy": {"installation": "AVAILABLE", "authentication": "ON_INSTALL"},
                            "category": "Developer Tools"
                        }]
                    }),
                ),
                ("seguimi/.codex-plugin/plugin.json", manifest),
            )
        }
    };
    let mut files = vec![("seguimi/skills/seguimi/SKILL.md", SKILL.to_owned())];
    for (name, content) in [
        marketplace,
        manifest,
        ("seguimi/.mcp.json", mcp),
        ("seguimi/hooks/hooks.json", hooks),
    ] {
        files.push((name, format!("{content:#}\n")));
    }
    Ok((version, files))
}

/// Runs `<host> plugin` with `args` and fails with the first line it printed
/// that is not a warning.
fn plugin(host: Host, program: &Path, args: &[&str]) -> Result<()> {
    let output = Command::new(program)
        .arg("plugin")
        .args(args)
        .stdin(Stdio::null())
        .output()?;
    if output.status.success() {
        return Ok(());
    }
    let said = String::from_utf8_lossy(&output.stderr);
    // Codex prints warnings before the error.
    let mut lines = said.lines().map(str::trim).filter(|line| !line.is_empty());
    let said = lines
        .clone()
        .find(|line| !line.starts_with("WARNING"))
        .or_else(|| lines.next())
        .unwrap_or_default();
    Err(format!("{} plugin {} failed: {said}", host.name(), args.join(" ")).into())
}

fn read_json(path: &Path) -> Option<Value> {
    let file = fs::metadata(path).ok()?;
    if file.len() > SETTINGS_LIMIT {
        return None;
    }
    serde_json::from_slice(&fs::read(path).ok()?).ok()
}

fn read_toml(path: &Path) -> Option<Value> {
    let file = fs::metadata(path).ok()?;
    if file.len() > SETTINGS_LIMIT {
        return None;
    }
    let table: toml::Table = fs::read_to_string(path).ok()?.parse().ok()?;
    serde_json::to_value(table).ok()
}

/// A user file of `host` that already starts seguimi, outside the plugin.
fn manual_setup(host: Host, home: &Path) -> Option<PathBuf> {
    match host {
        Host::Claude => {
            let config = absolute("CLAUDE_CONFIG_DIR").unwrap_or_else(|| home.join(".claude"));
            let settings = config.join("settings.json");
            if read_json(&settings).is_some_and(|value| has_hook(&value["hooks"])) {
                return Some(settings);
            }
            [config.join(".claude.json"), home.join(".claude.json")]
                .into_iter()
                .find(|path| read_json(path).is_some_and(|value| has_server(&value["mcpServers"])))
        }
        Host::Codex => {
            let config = absolute("CODEX_HOME").unwrap_or_else(|| home.join(".codex"));
            let hooks = config.join("hooks.json");
            if read_json(&hooks).is_some_and(|value| has_hook(&value["hooks"])) {
                return Some(hooks);
            }
            // Codex also reads hooks from a [hooks] table in config.toml. A
            // server entry without a command is not a setup; Codex rejects
            // it, and doctor says so.
            let settings = config.join("config.toml");
            read_toml(&settings)
                .filter(|value| has_hook(&value["hooks"]) || has_server(&value["mcp_servers"]))
                .map(|_| settings)
        }
    }
}

/// Whether any command in a `hooks` table runs seguimi's hook.
fn has_hook(value: &Value) -> bool {
    match value {
        Value::Object(map) => map.iter().any(|(key, value)| match value {
            Value::String(command) if key == "command" => {
                command.contains("seguimi") && command.contains("hook --provider")
            }
            other => has_hook(other),
        }),
        Value::Array(values) => values.iter().any(has_hook),
        _ => false,
    }
}

/// Whether a table of MCP servers starts seguimi's server.
fn has_server(servers: &Value) -> bool {
    servers.as_object().is_some_and(|servers| {
        servers.values().any(|server| {
            server["command"]
                .as_str()
                .is_some_and(|command| command == "seguimi" || command.ends_with("/seguimi"))
                && server["args"][0] == "mcp"
        })
    })
}
