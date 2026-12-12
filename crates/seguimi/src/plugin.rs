//! `seguimi plugin install`: the database, the plugin package, and its
//! registration through Claude Code's own plugin commands.
//!
//! This is the installer of the previous build, cut down to what the first
//! phase needs: Claude Code only, and install only. Codex, `uninstall` and
//! `status` come back with the packaging epic.

use std::{
    env, fs,
    hash::{DefaultHasher, Hash, Hasher},
    path::{Path, PathBuf},
    process::{Command, Stdio},
};

use seguimi_core::db::{self, Access, Db};
use serde_json::{Value, json};

use crate::Result;

const MARKETPLACE: &str = "seguimi-local";
pub const PLUGIN: &str = "seguimi@seguimi-local";
const DESCRIPTION: &str = "Follow a coding session with an independent reviewer.";
/// The host events that seguimi handles.
const EVENTS: [&str; 4] = ["SessionStart", "UserPromptSubmit", "PostToolUse", "Stop"];
/// The most of a settings file that is read to look for a setup by hand.
const SETTINGS_LIMIT: u64 = 64 * 1024 * 1024;

#[derive(clap::Subcommand)]
pub enum PluginCommand {
    /// Create or migrate the database, then install the Claude Code plugin.
    Install {
        /// Write the database and the plugin package, and leave the host's
        /// plugin list alone.
        #[arg(long)]
        no_register: bool,
    },
}

pub fn run(command: &PluginCommand) -> Result<()> {
    let PluginCommand::Install { no_register } = command;
    let path = crate::state_dir()?.join(db::FILE_NAME);
    Db::open(&path, Access::Full)?;
    println!("database ready at {}", path.display());

    let home = absolute("HOME").ok_or("set HOME")?;
    if !no_register && let Some(found) = manual_setup(&home) {
        return Err(format!(
            "seguimi is already set up by hand in {}. Remove its hooks and MCP entry first, or both run twice.",
            found.display()
        )
        .into());
    }
    let root = absolute("XDG_DATA_HOME")
        .unwrap_or_else(|| home.join(".local/share"))
        .join("seguimi/plugin/claude");
    let (version, files) = package(&std::path::absolute(env::current_exe()?)?)?;
    for (name, content) in files {
        let path = root.join(name);
        fs::create_dir_all(path.parent().expect("package files are in a directory"))?;
        fs::write(path, content)?;
    }
    println!("plugin package {version} at {}", root.display());
    if *no_register {
        return Ok(());
    }
    let program = which::which("claude")
        .map_err(|_| "the claude CLI is not on PATH, so the plugin is not registered.")?;
    let root = root.to_str().ok_or("the data path is not UTF-8")?;
    claude(&program, &["marketplace", "add", root])?;
    claude(&program, &["install", PLUGIN])?;
    claude(&program, &["update", PLUGIN])?;
    println!("claude: installed. Restart open sessions to load it.");
    Ok(())
}

fn absolute(name: &str) -> Option<PathBuf> {
    env::var_os(name)
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
}

/// The package files, relative to the marketplace, and their version.
/// The version of the plugin package for `binary`. It changes with the
/// binary's path and version.
pub fn package_version(binary: &Path) -> Result<String> {
    Ok(package(binary)?.0)
}

fn package(binary: &Path) -> Result<(String, Vec<(&'static str, String)>)> {
    let binary = binary.to_str().ok_or("seguimi's path is not UTF-8")?;
    let command = format!(
        "exec '{}' hook --provider claude",
        binary.replace('\'', r"'\''")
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
    // Claude Code caches a package by version, so a change needs a new one.
    let mut hash = DefaultHasher::new();
    (hooks.to_string(), mcp.to_string()).hash(&mut hash);
    let version = format!("{}+{:016x}", env!("CARGO_PKG_VERSION"), hash.finish());
    let files = [
        (
            ".claude-plugin/marketplace.json",
            json!({
                "name": MARKETPLACE, "owner": {"name": "seguimi"}, "description": DESCRIPTION,
                "plugins": [{"name": "seguimi", "source": "./seguimi", "description": DESCRIPTION}]
            }),
        ),
        (
            "seguimi/.claude-plugin/plugin.json",
            json!({"name": "seguimi", "version": version, "description": DESCRIPTION}),
        ),
        ("seguimi/.mcp.json", mcp),
        ("seguimi/hooks/hooks.json", hooks),
    ];
    Ok((
        version,
        files
            .into_iter()
            .map(|(name, content)| (name, format!("{content:#}\n")))
            .collect(),
    ))
}

/// Runs `claude plugin` with `args` and fails with what it printed.
fn claude(program: &Path, args: &[&str]) -> Result<()> {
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
    Err(format!("claude plugin {} failed: {said}", args.join(" ")).into())
}

/// A user file that already starts seguimi, outside the plugin.
fn manual_setup(home: &Path) -> Option<PathBuf> {
    let config = absolute("CLAUDE_CONFIG_DIR").unwrap_or_else(|| home.join(".claude"));
    let read = |path: &Path| -> Option<Value> {
        let file = fs::metadata(path).ok()?;
        if file.len() > SETTINGS_LIMIT {
            return None;
        }
        serde_json::from_slice(&fs::read(path).ok()?).ok()
    };
    let settings = config.join("settings.json");
    if read(&settings).is_some_and(|value| has_hook(&value["hooks"])) {
        return Some(settings);
    }
    [config.join(".claude.json"), home.join(".claude.json")]
        .into_iter()
        .find(|path| read(path).is_some_and(|value| has_server(&value["mcpServers"])))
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

fn has_server(servers: &Value) -> bool {
    servers.as_object().is_some_and(|servers| {
        servers.iter().any(|(name, server)| {
            name == "seguimi"
                || server["command"]
                    .as_str()
                    .is_some_and(|command| command.ends_with("/seguimi"))
                    && server["args"][0] == "mcp"
        })
    })
}
