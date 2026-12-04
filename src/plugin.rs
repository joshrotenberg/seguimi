//! Sets up the MCP server and hooks through each host's own plugin commands.

use std::{
    env, fs,
    hash::{DefaultHasher, Hash, Hasher},
    path::{Path, PathBuf},
    process::{Command, Stdio},
};

use clap::Subcommand;
use serde_json::{Value, json};

use crate::{Result, config, hook::HostProvider, mcp::build_label, skills};

const MARKETPLACE: &str = "seguimi-local";
const PLUGIN: &str = "seguimi@seguimi-local";
const DESCRIPTION: &str = "Follow a coding session with an independent reviewer.";

#[derive(Subcommand)]
pub enum PluginCommand {
    /// Install or update the MCP server and hooks.
    Install {
        /// Set up one host. The default is every host whose CLI is on PATH.
        #[arg(long, value_enum)]
        host: Option<HostProvider>,
        /// Show the files and commands without changing anything.
        #[arg(long)]
        dry_run: bool,
    },
    /// Remove the MCP server and hooks.
    Uninstall {
        /// Remove seguimi from one host. The default is every host whose CLI is on PATH.
        #[arg(long, value_enum)]
        host: Option<HostProvider>,
        /// Show the files and commands without changing anything.
        #[arg(long)]
        dry_run: bool,
    },
    /// Show where seguimi is installed.
    Status {
        #[arg(long)]
        json: bool,
    },
}

pub fn run(command: PluginCommand) -> Result<()> {
    match command {
        PluginCommand::Install { host, dry_run } => {
            let hosts = Host::select(host)?;
            for host in &hosts {
                if let Some(path) = host.manual_setup().first() {
                    return Err(format!(
                        "seguimi is already set up by hand in {}. Remove its hooks and MCP entry first, or both run twice.",
                        path.display()
                    )
                    .into());
                }
            }
            for host in hosts {
                host.install(dry_run)?;
            }
        }
        PluginCommand::Uninstall { host, dry_run } => {
            for host in Host::select(host)? {
                host.uninstall(dry_run)?;
                for path in host.manual_setup() {
                    println!(
                        "{}: still set up by hand in {}. Remove seguimi's entries there.",
                        host.name,
                        path.display()
                    );
                }
            }
        }
        PluginCommand::Status { json: true } => {
            let hosts: Vec<_> = Host::select(None)?.iter().map(Host::report).collect();
            println!(
                "{:#}",
                json!({"binary": binary()?.to_string_lossy(), "build": build_label(), "hosts": hosts})
            );
        }
        PluginCommand::Status { json: false } => {
            println!("{} {}", binary()?.display(), build_label());
            for host in Host::select(None)? {
                let status = host.status().unwrap_or_else(|error| error.to_string());
                println!("{}: {status}", host.name);
            }
        }
    }
    Ok(())
}

fn binary() -> Result<PathBuf> {
    Ok(std::path::absolute(env::current_exe()?)?)
}

fn read_settings(path: &Path) -> Option<Value> {
    let text = fs::read_to_string(path).ok()?;
    if path.extension()? == "toml" {
        toml::from_str(&text).ok()
    } else {
        serde_json::from_str(&text).ok()
    }
}

/// Whether any command in a hooks setting runs `seguimi hook`.
fn has_hook(value: &Value) -> bool {
    match value {
        Value::String(text) => text.contains("seguimi") && text.contains(" hook"),
        Value::Array(values) => values.iter().any(has_hook),
        Value::Object(values) => values.values().any(has_hook),
        _ => false,
    }
}

struct Host {
    provider: HostProvider,
    name: &'static str,
    program: PathBuf,
    /// The local marketplace that holds this host's package.
    root: PathBuf,
}

impl Host {
    fn select(only: Option<HostProvider>) -> Result<Vec<Self>> {
        let data = config::data_dir()?.join("plugin");
        let hosts: Vec<_> = [HostProvider::Claude, HostProvider::Codex]
            .into_iter()
            .filter(|provider| only.is_none_or(|only| only == *provider))
            .filter_map(|provider| {
                let name = match provider {
                    HostProvider::Claude => "claude",
                    HostProvider::Codex => "codex",
                };
                Some(Self {
                    provider,
                    name,
                    program: which::which(name).ok()?,
                    root: data.join(name),
                })
            })
            .collect();
        if hosts.is_empty() {
            return Err("no host found: the claude or codex CLI must be on PATH".into());
        }
        Ok(hosts)
    }

    /// The package files, relative to the marketplace, and their version.
    fn package(&self) -> Result<(String, Vec<(&'static str, String)>)> {
        let binary = binary()?;
        let binary = binary.to_str().ok_or("seguimi's path is not UTF-8")?;
        let command = format!(
            "exec '{}' hook --provider {}",
            binary.replace('\'', r"'\''"),
            self.name
        );
        let hooks: serde_json::Map<_, _> = [
            "SessionStart",
            "UserPromptSubmit",
            "PostToolUse",
            "Stop",
            "SessionEnd",
        ]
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
        (hooks.to_string(), mcp.to_string(), skills::OVERVIEW).hash(&mut hash);
        let version = format!("{}+{:016x}", env!("CARGO_PKG_VERSION"), hash.finish());
        let mut manifest = json!({
            "name": "seguimi", "version": version, "description": DESCRIPTION
        });
        let (marketplace, manifest) = match self.provider {
            HostProvider::Claude => (
                (
                    ".claude-plugin/marketplace.json",
                    json!({
                        "name": MARKETPLACE, "owner": {"name": "seguimi"}, "description": DESCRIPTION,
                        "plugins": [{"name": "seguimi", "source": "./seguimi", "description": DESCRIPTION}]
                    }),
                ),
                ("seguimi/.claude-plugin/plugin.json", manifest),
            ),
            HostProvider::Codex => {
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
        let mut files = vec![(
            "seguimi/skills/seguimi/SKILL.md",
            skills::OVERVIEW.to_owned(),
        )];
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

    fn install(&self, dry_run: bool) -> Result<()> {
        let (version, files) = self.package()?;
        for (name, content) in files {
            let path = self.root.join(name);
            if dry_run {
                println!("write {}", path.display());
                continue;
            }
            fs::create_dir_all(path.parent().expect("package files are in a directory"))?;
            fs::write(path, content)?;
        }
        let root = self.root.to_str().ok_or("the data path is not UTF-8")?;
        self.change(&["marketplace", "add", root], dry_run)?;
        match self.provider {
            HostProvider::Claude => {
                self.change(&["install", PLUGIN], dry_run)?;
                self.change(&["update", PLUGIN], dry_run)?;
            }
            HostProvider::Codex => self.change(&["add", PLUGIN], dry_run)?,
        }
        if !dry_run {
            let next = match self.provider {
                HostProvider::Claude => "Restart open sessions to load it.",
                HostProvider::Codex => {
                    "Trust its hooks with /hooks in Codex, then restart open sessions."
                }
            };
            println!("{}: installed {version}. {next}", self.name);
        }
        Ok(())
    }

    fn uninstall(&self, dry_run: bool) -> Result<()> {
        // Codex cannot list anything once a package folder is gone, but can still remove it.
        let installed = self.installed().map_or(true, |plugin| plugin.is_some());
        let registered = self.plugin(&["marketplace", "list"]).map_or(true, |list| {
            String::from_utf8_lossy(&list).contains(MARKETPLACE)
        });
        if !installed && !registered && !self.root.exists() {
            println!("{}: the plugin is not installed", self.name);
            return Ok(());
        }
        if installed {
            let remove = match self.provider {
                HostProvider::Claude => "uninstall",
                HostProvider::Codex => "remove",
            };
            self.change(&[remove, PLUGIN], dry_run)?;
        }
        if registered {
            self.change(&["marketplace", "remove", MARKETPLACE], dry_run)?;
        }
        if dry_run {
            println!("remove {}", self.root.display());
            return Ok(());
        }
        if self.root.exists() {
            fs::remove_dir_all(&self.root)?;
        }
        println!("{}: removed", self.name);
        Ok(())
    }

    fn status(&self) -> Result<String> {
        if let Some(path) = self.manual_setup().first() {
            return Ok(format!("set up by hand in {}", path.display()));
        }
        let plugin = match self.installed() {
            Ok(Some(plugin)) => plugin,
            Ok(None) => return Ok("not installed".into()),
            Err(error) => {
                let version = self.version_on_disk().ok_or_else(|| error.to_string())?;
                let state = self.freshness(&version)?;
                return Ok(format!(
                    "unknown, its CLI failed. The package on disk is {version}, {state}\n{error}"
                ));
            }
        };
        let version = plugin["version"].as_str().unwrap_or("unknown version");
        let disabled = if plugin["enabled"] == false {
            ", disabled"
        } else {
            ""
        };
        let state = self.freshness(version)?;
        Ok(format!("installed {version}{disabled}, {state}"))
    }

    /// Whether this binary would install the same package.
    fn freshness(&self, version: &str) -> Result<&'static str> {
        Ok(if version == self.package()?.0 {
            "current"
        } else {
            "outdated. Run seguimi plugin install to update it."
        })
    }

    /// The version of the package that the last install wrote.
    fn version_on_disk(&self) -> Option<String> {
        let manifest = format!("seguimi/.{}-plugin/plugin.json", self.name);
        let manifest = read_settings(&self.root.join(manifest))?;
        Some(manifest["version"].as_str()?.to_owned())
    }

    fn report(&self) -> Value {
        let mut report = match self.installed() {
            Ok(plugin) => json!({
                "host": self.name,
                "installed": plugin.is_some(),
                "enabled": plugin.as_ref().is_some_and(|plugin| plugin["enabled"] != false),
                "version": plugin.map(|plugin| plugin["version"].clone()),
            }),
            Err(error) => json!({
                "host": self.name,
                "error": error.to_string(),
                "version_on_disk": self.version_on_disk(),
            }),
        };
        let version = ["version", "version_on_disk"]
            .iter()
            .find_map(|key| report[key].as_str());
        if let (Some(version), Ok((current, _))) = (version, self.package()) {
            report["current"] = json!(version == current);
        }
        if let Some(path) = self.manual_setup().first() {
            report["manual_setup"] = json!(path.to_string_lossy());
        }
        report
    }

    /// The host's record of the installed plugin.
    fn installed(&self) -> Result<Option<Value>> {
        let args: &[&str] = match self.provider {
            HostProvider::Claude => &["list", "--json"],
            // Without a marketplace, Codex also loads its remote catalog, which can take minutes.
            HostProvider::Codex => &["list", "--json", "--marketplace", MARKETPLACE],
        };
        let list: Value = serde_json::from_slice(&self.plugin(args)?)?;
        let (rows, id) = match self.provider {
            HostProvider::Claude => (&list, "id"),
            HostProvider::Codex => (&list["installed"], "pluginId"),
        };
        Ok(rows
            .as_array()
            .ok_or_else(|| format!("{} returned an unknown plugin list", self.name))?
            .iter()
            .find(|row| row[id] == PLUGIN)
            .cloned())
    }

    /// The host's settings files that have seguimi's hooks or MCP entry without the plugin.
    fn manual_setup(&self) -> Vec<PathBuf> {
        let file = |key, dir, name| config::home_dir(key, dir).map(|home| home.join(name));
        let (hooks, mcp, servers) = match self.provider {
            HostProvider::Claude => (
                file("CLAUDE_CONFIG_DIR", ".claude", "settings.json"),
                file("CLAUDE_CONFIG_DIR", "", ".claude.json"),
                "mcpServers",
            ),
            HostProvider::Codex => (
                file("CODEX_HOME", ".codex", "hooks.json"),
                file("CODEX_HOME", ".codex", "config.toml"),
                "mcp_servers",
            ),
        };
        let hooks = hooks.filter(|path| {
            read_settings(path).is_some_and(|settings| has_hook(&settings["hooks"]))
        });
        let mcp = mcp.filter(|path| {
            read_settings(path).is_some_and(|settings| settings[servers]["seguimi"].is_object())
        });
        hooks.into_iter().chain(mcp).collect()
    }

    fn change(&self, args: &[&str], dry_run: bool) -> Result<()> {
        println!("run {} plugin {}", self.name, args.join(" "));
        if dry_run {
            return Ok(());
        }
        self.plugin(args).map(drop)
    }

    fn plugin(&self, args: &[&str]) -> Result<Vec<u8>> {
        let output = Command::new(&self.program)
            .arg("plugin")
            .args(args)
            .stdin(Stdio::null())
            .output()?;
        if output.status.success() {
            return Ok(output.stdout);
        }
        Err(format!(
            "{} plugin {} failed: {}{}",
            self.name,
            args.join(" "),
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr).trim_end(),
        )
        .into())
    }
}
