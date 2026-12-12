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
                approval(true)?;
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
        if host == Host::Codex {
            approval(false)?;
        }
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
    let mcp = json!({"mcpServers": {
        "seguimi": {"type": "stdio", "command": binary, "args": ["mcp"]}
    }});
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

/// Runs `<host> plugin` with `args` and fails with the first line it printed.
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
    let said = said.lines().next().unwrap_or_default();
    Err(format!("{} plugin {} failed: {said}", host.name(), args.join(" ")).into())
}

fn read_json(path: &Path) -> Option<Value> {
    let file = fs::metadata(path).ok()?;
    if file.len() > SETTINGS_LIMIT {
        return None;
    }
    serde_json::from_slice(&fs::read(path).ok()?).ok()
}

/// The key that lets `codex exec` call seguimi's tools without asking.
const APPROVAL: &str = "default_tools_approval_mode";

/// Sets (`set`) or removes the approval mode of seguimi's server in Codex's
/// config.toml. The file is edited line by line, so its comments and layout
/// stay. When the edit would change anything else, or the file does not
/// parse, nothing is written and the line to add or remove is printed.
fn approval(set: bool) -> Result<()> {
    let home = absolute("HOME").ok_or("set HOME")?;
    let path = absolute("CODEX_HOME")
        .unwrap_or_else(|| home.join(".codex"))
        .join("config.toml");
    let text = match fs::read_to_string(&path) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(error) => return Err(error.into()),
    };
    let line = format!("[mcp_servers.seguimi] {APPROVAL} = \"approve\"");
    let Some(new) = with_approval(&text, set) else {
        let verb = if set { "add" } else { "remove" };
        println!(
            "codex: {verb} {line} in {} by hand. seguimi did not edit the file.",
            path.display()
        );
        return Ok(());
    };
    if new == text {
        return Ok(());
    }
    fs::create_dir_all(path.parent().expect("config.toml is in a directory"))?;
    let temporary = path.with_extension("toml.seguimi");
    fs::write(&temporary, &new)?;
    if let Ok(old) = fs::metadata(&path) {
        fs::set_permissions(&temporary, old.permissions())?;
    }
    fs::rename(&temporary, &path)?;
    let verb = if set { "set" } else { "removed" };
    println!("codex: {verb} {line} in {}.", path.display());
    Ok(())
}

/// `text` with seguimi's approval mode set or removed. `None` when `text`
/// does not parse, or the edit would change more than that key.
fn with_approval(text: &str, set: bool) -> Option<String> {
    let before: toml::Table = text.parse().ok()?;
    let mut lines: Vec<String> = text.lines().map(str::to_owned).collect();
    let is_header = |line: &str| line.trim_start().starts_with('[');
    let ours =
        |line: &str| line.split('#').next().unwrap_or_default().trim() == "[mcp_servers.seguimi]";
    let is_key = |line: &str| {
        line.trim_start()
            .strip_prefix(APPROVAL)
            .is_some_and(|rest| rest.trim_start().starts_with('='))
    };
    let wanted = format!("{APPROVAL} = \"approve\"");
    let header = lines.iter().position(|line| ours(line));
    match (header, set) {
        (None, true) => {
            if lines.last().is_some_and(|line| !line.trim().is_empty()) {
                lines.push(String::new());
            }
            lines.push("[mcp_servers.seguimi]".to_owned());
            lines.push(wanted);
        }
        (None, false) => return Some(text.to_owned()),
        (Some(header), _) => {
            let end = lines[header + 1..]
                .iter()
                .position(|line| is_header(line))
                .map_or(lines.len(), |at| header + 1 + at);
            let key = (header + 1..end).find(|&at| is_key(&lines[at]));
            match (key, set) {
                (Some(key), true) => lines[key] = wanted,
                (None, true) => lines.insert(header + 1, wanted),
                (Some(key), false) => {
                    lines.remove(key);
                    let rest = &lines[header + 1..end - 1];
                    if rest.iter().all(|line| line.trim().is_empty()) {
                        lines.drain(header..end - 1);
                        while lines.last().is_some_and(|line| line.trim().is_empty()) {
                            lines.pop();
                        }
                    }
                }
                (None, false) => return Some(text.to_owned()),
            }
        }
    }
    let mut new = lines.join("\n");
    if !new.is_empty() {
        new.push('\n');
    }
    // The parsed file must differ by the key alone.
    let mut after: toml::Table = new.parse().ok()?;
    let mut expected = before;
    let servers = expected
        .entry("mcp_servers")
        .or_insert_with(|| toml::Table::new().into());
    let server = servers
        .as_table_mut()?
        .entry("seguimi")
        .or_insert_with(|| toml::Table::new().into())
        .as_table_mut()?;
    if set {
        server.insert(APPROVAL.to_owned(), "approve".into());
    } else {
        server.remove(APPROVAL);
    }
    for table in [&mut expected, &mut after] {
        prune(table);
    }
    (after == expected).then_some(new)
}

/// Removes `mcp_servers.seguimi` and then `mcp_servers` when they are empty.
fn prune(table: &mut toml::Table) {
    let Some(servers) = table
        .get_mut("mcp_servers")
        .and_then(toml::Value::as_table_mut)
    else {
        return;
    };
    if servers
        .get("seguimi")
        .and_then(toml::Value::as_table)
        .is_some_and(toml::Table::is_empty)
    {
        servers.remove("seguimi");
    }
    if servers.is_empty() {
        table.remove("mcp_servers");
    }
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
            // Codex also reads hooks from a [hooks] table in config.toml. An
            // entry for the plugin's server that only sets its approval mode
            // is not a setup.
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

#[cfg(test)]
mod tests {
    use super::with_approval;

    #[test]
    fn the_approval_mode_is_set_and_removed_in_place() {
        let text = "# mine\nmodel = \"x\"\n\n[mcp_servers.other]\ncommand = \"other\"\n";
        let set = with_approval(text, true).unwrap();
        assert_eq!(
            set,
            format!("{text}\n[mcp_servers.seguimi]\ndefault_tools_approval_mode = \"approve\"\n")
        );
        assert_eq!(with_approval(&set, true).unwrap(), set);
        assert_eq!(with_approval(&set, false).unwrap(), text);
        assert_eq!(with_approval(text, false).unwrap(), text);

        // An existing value is replaced, and other keys of the table stay.
        let text = "[mcp_servers.seguimi] # ours\ndefault_tools_approval_mode = \"prompt\"\nstartup_timeout_sec = 5\n\n[tui]\nx = 1\n";
        let set = with_approval(text, true).unwrap();
        assert_eq!(set, text.replace("\"prompt\"", "\"approve\""));
        assert_eq!(
            with_approval(&set, false).unwrap(),
            "[mcp_servers.seguimi] # ours\nstartup_timeout_sec = 5\n\n[tui]\nx = 1\n"
        );
        // A table with only the key goes away with it.
        let text = "a = 1\n\n[mcp_servers.seguimi]\ndefault_tools_approval_mode = \"approve\"\n\n[tui]\nx = 1\n";
        assert_eq!(
            with_approval(text, false).unwrap(),
            "a = 1\n\n[tui]\nx = 1\n"
        );
        assert_eq!(
            with_approval("", true).unwrap(),
            "[mcp_servers.seguimi]\ndefault_tools_approval_mode = \"approve\"\n"
        );
    }

    #[test]
    fn an_edit_that_would_change_more_is_refused() {
        // Not TOML.
        assert_eq!(with_approval("a = ", true), None);
        // The server set as an inline table: a second header would break it.
        assert_eq!(
            with_approval("[mcp_servers]\nseguimi = { command = \"s\" }\n", true),
            None
        );
        // A dotted key in another table.
        assert_eq!(
            with_approval(
                "mcp_servers.seguimi.default_tools_approval_mode = \"prompt\"\n",
                true
            ),
            None
        );
    }
}
