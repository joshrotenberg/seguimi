//! Sets up the MCP server and hooks through each host's own plugin commands.

use std::{
    env, fmt, fs,
    hash::{DefaultHasher, Hash, Hasher},
    path::{Path, PathBuf},
    process::{Command, Stdio},
};

use clap::Subcommand;
use serde_json::{Value, json};

use crate::{Result, config, hook::HostProvider, mcp::build_label, skills};

const MARKETPLACE: &str = "seguimi-local";
const PLUGIN: &str = "seguimi@seguimi-local";
/// What `status` says about a package that this binary would install unchanged.
const CURRENT: &str = "current";
/// The file in a package folder that lists the host profiles that installed it.
const PROFILES: &str = "profiles";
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
            let hosts: Vec<_> = Host::select(host)?
                .into_iter()
                .map(|host| {
                    let found = host.manual_setup();
                    (host, found)
                })
                .collect();
            for (_, found) in &hosts {
                let own: Vec<_> = found.iter().filter(|manual| !manual.shared).collect();
                if !own.is_empty() {
                    return Err(format!(
                        "seguimi is already set up by hand in {}. Remove its hooks and MCP entry first, or both run twice.",
                        list(&own)
                    )
                    .into());
                }
            }
            for (host, found) in hosts {
                host.install(dry_run)?;
                let shared: Vec<_> = found.iter().filter(|manual| manual.shared).collect();
                if !shared.is_empty() {
                    println!(
                        "{}: also set up in {}. Sessions in those projects run seguimi twice.",
                        host.name,
                        list(&shared)
                    );
                }
            }
        }
        PluginCommand::Uninstall { host, dry_run } => {
            for host in Host::select(host)? {
                host.uninstall(dry_run)?;
                let found = host.manual_setup();
                if !found.is_empty() {
                    println!(
                        "{}: still set up by hand in {}. Remove seguimi's entries there.",
                        host.name,
                        list(&found.iter().collect::<Vec<_>>())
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

/// The most setups that a message or a report names.
const LISTED: usize = 5;

/// Names the first few setups, and how many more there are.
fn list(found: &[&Manual]) -> String {
    let mut text = found
        .iter()
        .take(LISTED)
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join(", ");
    if found.len() > LISTED {
        text.push_str(&format!(" and {} more", found.len() - LISTED));
    }
    text
}

fn binary() -> Result<PathBuf> {
    Ok(std::path::absolute(env::current_exe()?)?)
}

/// The most that a settings file of the user may hold. `.claude.json` keeps a history of every
/// project, so it can be large.
const USER_FILE: u64 = 64 * 1024 * 1024;
/// The most that a settings file in a repository may hold.
const PROJECT_FILE: u64 = 1024 * 1024;

/// Reads a settings file of at most `limit` bytes. A file in a cloned repository can be a FIFO,
/// so it is read without blocking.
fn read_settings(path: &Path, limit: u64) -> Option<Value> {
    let text = config::read_bounded(path, limit).ok()?;
    if path.extension()? == "toml" {
        toml::from_str(&text).ok()
    } else {
        serde_json::from_str(&text).ok()
    }
}

/// Whether any command in a host's hooks setting runs `seguimi hook`.
fn has_hooks(hooks: &Value) -> bool {
    match hooks {
        // Codex records trusted hooks in `[hooks.state]`, keyed by names like
        // `seguimi@seguimi-local:hooks/hooks.json:stop:0:0`. They are not hooks.
        Value::Object(events) => events
            .iter()
            .any(|(event, groups)| event != "state" && has_hook(groups)),
        _ => has_hook(hooks),
    }
}

fn has_hook(value: &Value) -> bool {
    match value {
        Value::String(text) => text.contains("seguimi") && text.contains(" hook"),
        Value::Array(values) => values.iter().any(has_hook),
        Value::Object(values) => values.values().any(has_hook),
        _ => false,
    }
}

/// Whether a table of MCP servers has one for seguimi, by its name or its command.
fn has_server(servers: &Value) -> bool {
    servers.as_object().is_some_and(|servers| {
        servers.iter().any(|(name, server)| {
            (name == "seguimi" && server.is_object())
                || server["command"].as_str().is_some_and(|command| {
                    Path::new(command).file_name() == Some("seguimi".as_ref())
                })
        })
    })
}

/// Whether a settings file has seguimi's hooks.
fn hooks_in(path: &Path, limit: u64) -> bool {
    read_settings(path, limit).is_some_and(|settings| has_hooks(&settings["hooks"]))
}

/// The current directory and its parents up to the Git root, starting with the current one.
fn current_project() -> Vec<PathBuf> {
    let Ok(cwd) = env::current_dir() else {
        return Vec::new();
    };
    match cwd.ancestors().find(|dir| dir.join(".git").exists()) {
        Some(root) => cwd
            .ancestors()
            .take_while(|dir| *dir != root)
            .chain([root])
            .map(Path::to_path_buf)
            .collect(),
        None => vec![cwd],
    }
}

/// The folders in a host's record of projects, without the ones that are gone.
fn recorded(projects: &Value, include: impl Fn(&Value) -> bool) -> Vec<PathBuf> {
    projects
        .as_object()
        .into_iter()
        .flatten()
        .filter(|(dir, project)| include(project) && Path::new(dir).is_dir())
        .map(|(dir, _)| PathBuf::from(dir))
        .collect()
}

/// A setup of seguimi made by hand, outside the plugin.
struct Manual {
    path: PathBuf,
    /// The project that an entry in a user file applies to.
    project: Option<String>,
    /// Whether the file belongs to a repository, which others may share, rather than to this user.
    shared: bool,
}

impl fmt::Display for Manual {
    fn fmt(&self, formatter: &mut fmt::Formatter) -> fmt::Result {
        write!(formatter, "{}", self.path.display())?;
        if let Some(project) = &self.project {
            write!(formatter, " (project {project})")?;
        }
        Ok(())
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
        let _lock = if dry_run { None } else { Some(self.lock()?) };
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
            // After the host's commands, which can create the profile's folder.
            let mut profiles = self.profiles();
            if let Some(profile) = self.profile()
                && !profiles.contains(&profile)
            {
                profiles.push(profile);
            }
            self.save_profiles(&profiles)?;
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
        let _lock = if dry_run { None } else { Some(self.lock()?) };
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
        // Other profiles of the host can use the same package folder.
        let profile = self.profile();
        let others: Vec<_> = self
            .profiles()
            .into_iter()
            .filter(|other| Some(other) != profile.as_ref())
            .collect();
        if !others.is_empty() {
            let kept = format!(
                "{} stays for {} other profile(s) of {}",
                self.root.display(),
                others.len(),
                self.name
            );
            if dry_run {
                println!("keep {kept}");
            } else {
                self.save_profiles(&others)?;
                println!("{}: removed. {kept}.", self.name);
            }
            return Ok(());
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

    /// The host profile that its commands act on: the config folder they read.
    fn profile(&self) -> Option<String> {
        let (variable, fallback) = match self.provider {
            HostProvider::Claude => ("CLAUDE_CONFIG_DIR", ".claude"),
            HostProvider::Codex => ("CODEX_HOME", ".codex"),
        };
        let path = config::home_dir(variable, fallback)?;
        // The host may create the folder later, so a missing one has only its parent resolved,
        // as /tmp on macOS.
        let path = fs::canonicalize(&path)
            .ok()
            .or_else(|| {
                Some(
                    fs::canonicalize(path.parent()?)
                        .ok()?
                        .join(path.file_name()?),
                )
            })
            .unwrap_or(path);
        path.to_str().map(str::to_owned)
    }

    /// Serializes installs and uninstalls of this host's package. The lock file sits next to
    /// the package folder, so that removing the folder does not remove it.
    fn lock(&self) -> Result<fs::File> {
        let path = self.root.with_extension("lock");
        fs::create_dir_all(path.parent().expect("the package folder has a parent"))?;
        let file = fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(path)?;
        match file.try_lock() {
            Ok(()) => Ok(file),
            Err(fs::TryLockError::WouldBlock) => Err(format!(
                "another install or uninstall of the {} plugin is running. Try again when it ends.",
                self.name
            )
            .into()),
            Err(fs::TryLockError::Error(error)) => Err(error.into()),
        }
    }

    /// The profiles that installed the package in this folder and still exist. Installs by
    /// older builds are not recorded.
    fn profiles(&self) -> Vec<String> {
        config::read_bounded(&self.root.join(PROFILES), PROJECT_FILE)
            .unwrap_or_default()
            .lines()
            .filter(|line| !line.is_empty() && Path::new(line).is_dir())
            .map(str::to_owned)
            .collect()
    }

    fn save_profiles(&self, profiles: &[String]) -> Result<()> {
        let mut text = profiles.join("\n");
        text.push('\n');
        let path = self.root.join(PROFILES);
        let new = path.with_extension("new");
        fs::write(&new, text)?;
        fs::rename(new, path)?;
        Ok(())
    }

    fn status(&self) -> Result<String> {
        let found = self.manual_setup();
        let (shared, own): (Vec<_>, Vec<_>) = found.iter().partition(|manual| manual.shared);
        if !own.is_empty() {
            return Ok(format!("set up by hand in {}", list(&own)));
        }
        let mut status = self.plugin_status()?;
        if !shared.is_empty() {
            status.push_str(&format!(
                "\n  Also set up in {}. Sessions in those projects run seguimi twice.",
                list(&shared)
            ));
        }
        Ok(status)
    }

    fn plugin_status(&self) -> Result<String> {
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
        let enabled = plugin["enabled"] != false;
        let disabled = if enabled { "" } else { ", disabled" };
        let state = self.freshness(version)?;
        // Codex skips new or changed hooks until they are trusted, and the install looks fine.
        let hint = if self.provider == HostProvider::Codex && enabled && state == CURRENT {
            ". If sessions do not register, check that its hooks are trusted in /hooks."
        } else {
            ""
        };
        Ok(format!("installed {version}{disabled}, {state}{hint}"))
    }

    /// Whether this binary would install the same package.
    fn freshness(&self, version: &str) -> Result<&'static str> {
        Ok(if version == self.package()?.0 {
            CURRENT
        } else {
            "outdated. Run seguimi plugin install to update it."
        })
    }

    /// The version of the package that the last install wrote.
    fn version_on_disk(&self) -> Option<String> {
        let manifest = format!("seguimi/.{}-plugin/plugin.json", self.name);
        let manifest = read_settings(&self.root.join(manifest), PROJECT_FILE)?;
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
        let found = self.manual_setup();
        let (shared, own): (Vec<_>, Vec<_>) = found.iter().partition(|manual| manual.shared);
        if let Some(manual) = own.first() {
            report["manual_setup"] = json!(manual.path.to_string_lossy());
            if let Some(project) = &manual.project {
                report["manual_setup_project"] = json!(project);
            }
            if own.len() > 1 {
                report["manual_setup_more"] = json!(own.len() - 1);
            }
        }
        if !shared.is_empty() {
            let names: Vec<_> = shared
                .iter()
                .take(LISTED)
                .map(ToString::to_string)
                .collect();
            report["project_setup"] = json!(names);
            if shared.len() > LISTED {
                report["project_setup_more"] = json!(shared.len() - LISTED);
            }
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

    /// The host's settings that have seguimi's hooks or MCP entry without the plugin: the user's
    /// own files, and the project files of the projects that the host loads them from.
    fn manual_setup(&self) -> Vec<Manual> {
        let mut found = Vec::new();
        let mut add = |path: &Path, project: Option<&str>, shared| {
            found.push(Manual {
                path: path.to_owned(),
                project: project.map(str::to_owned),
                shared,
            });
        };
        let mut projects = Vec::new();
        match self.provider {
            HostProvider::Claude => {
                let settings = config::home_dir("CLAUDE_CONFIG_DIR", ".claude")
                    .map(|home| home.join("settings.json"));
                if let Some(path) = settings.as_deref().filter(|path| hooks_in(path, USER_FILE)) {
                    add(path, None, false);
                }
                let state =
                    config::home_dir("CLAUDE_CONFIG_DIR", "").map(|home| home.join(".claude.json"));
                if let Some(path) = &state
                    && let Some(state) = read_settings(path, USER_FILE)
                {
                    if has_server(&state["mcpServers"]) {
                        add(path, None, false);
                    }
                    // Entries added with `claude mcp add --scope local`. Claude Code keeps the
                    // entries of projects that were deleted.
                    let local = |project: &Value| has_server(&project["mcpServers"]);
                    for dir in recorded(&state["projects"], local) {
                        add(path, dir.to_str(), false);
                    }
                    projects = recorded(&state["projects"], |_| true);
                }
                projects.extend(current_project());
                projects.sort();
                projects.dedup();
                for dir in projects {
                    let local = dir.join(".claude/settings.local.json");
                    if hooks_in(&local, PROJECT_FILE) {
                        add(&local, None, false);
                    }
                    let shared = dir.join(".claude/settings.json");
                    if Some(&shared) != settings.as_ref() && hooks_in(&shared, PROJECT_FILE) {
                        add(&shared, None, true);
                    }
                    let servers = dir.join(".mcp.json");
                    if read_settings(&servers, PROJECT_FILE)
                        .is_some_and(|servers| has_server(&servers["mcpServers"]))
                    {
                        add(&servers, None, true);
                    }
                }
            }
            HostProvider::Codex => {
                let home = config::home_dir("CODEX_HOME", ".codex");
                // Codex reads hooks from hooks.json and from a [hooks] table in config.toml.
                let has_setup = |settings: &Value| {
                    has_server(&settings["mcp_servers"]) || has_hooks(&settings["hooks"])
                };
                if let Some(home) = &home {
                    let hooks = home.join("hooks.json");
                    if hooks_in(&hooks, USER_FILE) {
                        add(&hooks, None, false);
                    }
                    let config = home.join("config.toml");
                    if let Some(settings) = read_settings(&config, USER_FILE) {
                        if has_setup(&settings) {
                            add(&config, None, false);
                        }
                        let trusted = |project: &Value| project["trust_level"] == "trusted";
                        projects = recorded(&settings["projects"], trusted);
                    }
                }
                // Codex loads the .codex folders from a trusted project's root down to the
                // current directory, and none from an untrusted project.
                let current = current_project();
                if let Some(top) = current.iter().rposition(|dir| projects.contains(dir)) {
                    projects.extend_from_slice(&current[..top]);
                }
                projects.sort();
                projects.dedup();
                for dir in projects {
                    let dir = dir.join(".codex");
                    if Some(&dir) == home.as_ref() {
                        continue;
                    }
                    let hooks = dir.join("hooks.json");
                    if hooks_in(&hooks, PROJECT_FILE) {
                        add(&hooks, None, true);
                    }
                    let config = dir.join("config.toml");
                    if read_settings(&config, PROJECT_FILE)
                        .is_some_and(|settings| has_setup(&settings))
                    {
                        add(&config, None, true);
                    }
                }
            }
        }
        found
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
