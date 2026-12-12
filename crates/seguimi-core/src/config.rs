//! Settings from three files: the user's, the workspace's shared file in the
//! repository, and the user's private file for the workspace.
//!
//! The private file wins over the shared file key by key, and both win over
//! the user's file for the keys of a workspace. The shared file can lower a
//! budget, never raise it above the user's. Nothing here reaches the reviewer
//! policy. An unknown key and an invalid value are warnings: the value falls
//! back to the next layer, or the default.

use std::path::{Path, PathBuf};

use sha2::{Digest, Sha256};
use toml::{Table, Value};

pub const USER_FILE: &str = "config.toml";
pub const SHARED_FILE: &str = ".seguimi.toml";

/// Where the user's files are: `SEGUIMI_CONFIG_DIR`, `$XDG_CONFIG_HOME/seguimi`
/// or `~/.config/seguimi`.
pub fn dir() -> Option<PathBuf> {
    let set = |name| std::env::var_os(name).filter(|value| !value.is_empty());
    if let Some(dir) = set("SEGUIMI_CONFIG_DIR") {
        return Some(PathBuf::from(dir));
    }
    if let Some(dir) = set("XDG_CONFIG_HOME") {
        return Some(PathBuf::from(dir).join("seguimi"));
    }
    std::env::home_dir()
        .filter(|home| home.is_absolute())
        .map(|home| home.join(".config/seguimi"))
}

/// The private file of the workspace with this key.
pub fn private_file(dir: &Path, workspace_key: &str) -> PathBuf {
    let hash: String = Sha256::digest(workspace_key.as_bytes())[..8]
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    dir.join("workspaces").join(format!("{hash}.toml"))
}

/// The reviewer settings a follower can have.
pub const REVIEWERS: [&str; 4] = ["opposite", "claude", "codex", "alternate"];

/// The longest follower label.
pub const MAX_LABEL_CHARS: usize = 24;

/// Checks a follower label: a short word.
pub fn valid_label(label: &str) -> bool {
    !label.is_empty()
        && label.chars().count() <= MAX_LABEL_CHARS
        && label
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
}

/// One `[[follower]]` table of a workspace file.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct FollowerSpec {
    /// As `focus::validate` returns it.
    pub focus: String,
    pub focus_text: Option<String>,
    /// `None` is `defaults.reviewer`.
    pub reviewer: Option<String>,
    pub label: Option<String>,
    /// `Some(None)` is off; `None` is `defaults.trigger_tools`.
    pub trigger_tools: Option<Option<i64>>,
    /// `None` is `defaults.gate`.
    pub gate: Option<bool>,
}

/// A `trigger_tools` argument: a count from 1 to 10000 (also as text, as the
/// CLI gives it), or `off`.
pub fn trigger_tools_arg(value: &serde_json::Value) -> Option<Option<i64>> {
    match value {
        serde_json::Value::String(off) if off == "off" => Some(None),
        serde_json::Value::String(text) => trigger_tools(&Value::Integer(text.parse().ok()?)),
        serde_json::Value::Number(number) => trigger_tools(&Value::Integer(number.as_i64()?)),
        _ => None,
    }
}

/// A `trigger_tools` value: a count from 1 to 10000, or `off`.
pub fn trigger_tools(value: &Value) -> Option<Option<i64>> {
    match value {
        Value::String(off) if off == "off" => Some(None),
        _ => Some(Some(int(value, 1, 10_000)?)),
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Settings {
    /// Globs of workspace roots whose sessions are followed. User file only.
    pub auto: Vec<String>,
    /// Sessions of `claude -p` and `codex exec` are not followed by config.
    pub skip_headless: bool,
    /// The workspace's own answer to whether its sessions are followed.
    pub enabled: Option<bool>,
    /// One of [`REVIEWERS`].
    pub reviewer: String,
    /// Whether a follower whose reviewer is missing or signed out may fall
    /// back to the host's own provider.
    pub fallback_same: bool,
    /// The followers a session gets when config follows it. Empty is one
    /// follower with the defaults.
    pub followers: Vec<FollowerSpec>,
    pub focus: String,
    /// `None` is off.
    pub trigger_tools: Option<i64>,
    pub fresh_after: i64,
    /// A resumed conversation is kept while its input so far, plus one full
    /// review, stays under this many KiB.
    pub fresh_after_kib: i64,
    /// Open items per follower; the oldest beyond it age out as stale.
    pub max_open_items: i64,
    pub gate: bool,
    pub claude_model: Option<String>,
    pub codex_model: Option<String>,
    pub codex_effort: Option<String>,
    pub global_reviews_per_hour: i64,
    pub workspace_reviews_per_hour: i64,
    pub max_input_kib: i64,
    pub review_timeout_s: i64,
    pub worker_idle_timeout_s: i64,
    pub max_parallel_reviews: i64,
    pub max_lines_per_hour: i64,
    /// The detail that `item` prints; the rest is in `--json`.
    pub detail_max_bytes: i64,
    pub reminder_after_turns: i64,
    pub not_now_ttl_h: i64,
    pub slowdown_after_wrong: i64,
    pub slowdown_min_gap_min: i64,
    pub branch_only_auto: bool,
    /// Days a closed item is kept after it closed.
    pub retention_closed_items_days: i64,
    /// Days a finished request is kept.
    pub retention_requests_days: i64,
    pub retention_events_days: i64,
    /// Days the shadow copies of a workspace with no follower are kept.
    pub retention_shadows_days: i64,
    /// A followed session is asked to report problems of the review loop.
    /// User file only.
    pub feedback: bool,
    /// What was wrong in the files, one line each.
    pub warnings: Vec<String>,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            auto: Vec::new(),
            skip_headless: true,
            enabled: None,
            reviewer: "opposite".to_owned(),
            fallback_same: false,
            followers: Vec::new(),
            focus: "auto".to_owned(),
            trigger_tools: Some(15),
            fresh_after: 8,
            fresh_after_kib: 320,
            max_open_items: 30,
            gate: false,
            claude_model: None,
            codex_model: None,
            codex_effort: None,
            global_reviews_per_hour: 30,
            workspace_reviews_per_hour: 12,
            max_input_kib: 80,
            review_timeout_s: 300,
            worker_idle_timeout_s: 120,
            max_parallel_reviews: 1,
            max_lines_per_hour: 12,
            detail_max_bytes: 2048,
            reminder_after_turns: 3,
            not_now_ttl_h: 24,
            slowdown_after_wrong: 3,
            slowdown_min_gap_min: 20,
            branch_only_auto: false,
            retention_closed_items_days: 90,
            retention_requests_days: 7,
            retention_events_days: 30,
            retention_shadows_days: 30,
            feedback: false,
            warnings: Vec::new(),
        }
    }
}

/// Which files a key may come from.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Reach {
    /// The user's file only.
    User,
    /// Any file. From the shared file, a budget can only go down.
    Workspace,
    Budget,
    /// The workspace files only.
    WorkspaceOnly,
}

/// Every key: its table, its name and which files may set it.
const KEYS: &[(&str, &str, Reach)] = &[
    ("follow", "auto", Reach::User),
    ("follow", "skip_headless", Reach::User),
    ("follow", "enabled", Reach::WorkspaceOnly),
    ("defaults", "reviewer", Reach::Workspace),
    ("defaults", "fallback", Reach::User),
    ("defaults", "focus", Reach::Workspace),
    ("defaults", "trigger_tools", Reach::Workspace),
    ("defaults", "fresh_after", Reach::Workspace),
    ("defaults", "fresh_after_kib", Reach::Workspace),
    ("defaults", "max_open_items", Reach::Workspace),
    ("defaults", "gate", Reach::Workspace),
    ("reviewer.claude", "model", Reach::Workspace),
    ("reviewer.codex", "model", Reach::Workspace),
    ("reviewer.codex", "effort", Reach::Workspace),
    ("budget", "global_reviews_per_hour", Reach::User),
    ("budget", "workspace_reviews_per_hour", Reach::Budget),
    ("budget", "max_input_kib", Reach::Budget),
    ("budget", "review_timeout_s", Reach::User),
    ("budget", "worker_idle_timeout_s", Reach::User),
    ("budget", "max_parallel_reviews", Reach::User),
    ("delivery", "max_lines_per_hour", Reach::Budget),
    ("delivery", "detail_max_bytes", Reach::Budget),
    ("delivery", "reminder_after_turns", Reach::Workspace),
    ("items", "not_now_ttl_h", Reach::Workspace),
    ("items", "slowdown_after_wrong", Reach::Workspace),
    ("items", "slowdown_min_gap_min", Reach::Workspace),
    ("scope", "branch_only_auto", Reach::Workspace),
    ("retention", "closed_items_days", Reach::User),
    ("retention", "requests_days", Reach::User),
    ("retention", "events_days", Reach::User),
    ("retention", "shadows_days", Reach::User),
    ("feedback", "enabled", Reach::User),
];

/// One file, read. A file that is missing is empty; one that is not TOML is a
/// warning and empty.
struct Layer {
    name: String,
    table: Table,
}

fn read(path: &Path, name: &str, warnings: &mut Vec<String>) -> Layer {
    let table = match std::fs::read_to_string(path) {
        Ok(text) => text.parse::<Table>().unwrap_or_else(|error| {
            let first = error.to_string();
            let first = first.lines().next().unwrap_or_default().to_owned();
            warnings.push(format!("{name}: not valid TOML, ignored: {first}"));
            Table::new()
        }),
        Err(_) => Table::new(),
    };
    Layer {
        name: name.to_owned(),
        table,
    }
}

fn lookup<'a>(table: &'a Table, section: &str, key: &str) -> Option<&'a Value> {
    let mut current = table;
    for part in section.split('.') {
        current = current.get(part)?.as_table()?;
    }
    current.get(key)
}

/// The keys of a file that seguimi does not know, as `section.key`.
fn unknown(layer: &Layer, warnings: &mut Vec<String>) {
    fn walk(table: &Table, prefix: &str, out: &mut Vec<String>) {
        for (name, value) in table {
            let path = if prefix.is_empty() {
                name.clone()
            } else {
                format!("{prefix}.{name}")
            };
            let section = KEYS.iter().any(|(section, _, _)| {
                *section == path || section.starts_with(&format!("{path}."))
            });
            let known = KEYS
                .iter()
                .any(|(section, key, _)| format!("{section}.{key}") == path);
            match value {
                Value::Table(inner) if section => walk(inner, &path, out),
                _ if known || path == "follower" => {}
                _ => out.push(path),
            }
        }
    }
    let mut found = Vec::new();
    walk(&layer.table, "", &mut found);
    for path in found {
        warnings.push(format!("{}: unknown key {path}", layer.name));
    }
}

fn int(value: &Value, min: i64, max: i64) -> Option<i64> {
    value
        .as_integer()
        .filter(|value| (min..=max).contains(value))
}

fn text(value: &Value) -> Option<Option<String>> {
    let text = value.as_str()?.trim();
    Some((!text.is_empty()).then(|| text.to_owned()))
}

/// Applies one value. `None` when the value is not valid for the key.
fn apply(
    settings: &mut Settings,
    section: &str,
    key: &str,
    value: &Value,
    cap: bool,
) -> Option<()> {
    // From the shared file a budget may only go down.
    let lower = |current: i64, new: i64| if cap { current.min(new) } else { new };
    match (section, key) {
        ("follow", "auto") => {
            settings.auto = value
                .as_array()?
                .iter()
                .map(|glob| glob.as_str().map(str::to_owned))
                .collect::<Option<_>>()?;
        }
        ("follow", "skip_headless") => settings.skip_headless = value.as_bool()?,
        ("follow", "enabled") => settings.enabled = Some(value.as_bool()?),
        ("defaults", "reviewer") => {
            let reviewer = value.as_str()?;
            if !REVIEWERS.contains(&reviewer) {
                return None;
            }
            settings.reviewer = reviewer.to_owned();
        }
        ("defaults", "fallback") => {
            settings.fallback_same = match value.as_str()? {
                "same" => true,
                "none" => false,
                _ => return None,
            }
        }
        ("defaults", "focus") => {
            let focus = value.as_str()?;
            if !matches!(focus, "auto" | "general" | "writing" | "design") {
                return None;
            }
            settings.focus = focus.to_owned();
        }
        ("defaults", "trigger_tools") => settings.trigger_tools = trigger_tools(value)?,
        ("defaults", "fresh_after") => settings.fresh_after = int(value, 1, 1000)?,
        ("defaults", "fresh_after_kib") => settings.fresh_after_kib = int(value, 16, 16 * 1024)?,
        ("defaults", "max_open_items") => settings.max_open_items = int(value, 5, 500)?,
        ("defaults", "gate") => settings.gate = value.as_bool()?,
        ("reviewer.claude", "model") => settings.claude_model = text(value)?,
        ("reviewer.codex", "model") => settings.codex_model = text(value)?,
        ("reviewer.codex", "effort") => {
            let effort = text(value)?;
            if effort
                .as_deref()
                .is_some_and(|effort| !matches!(effort, "low" | "medium" | "high"))
            {
                return None;
            }
            settings.codex_effort = effort;
        }
        ("budget", "global_reviews_per_hour") => {
            settings.global_reviews_per_hour = int(value, 1, 1000)?;
        }
        ("budget", "workspace_reviews_per_hour") => {
            settings.workspace_reviews_per_hour =
                lower(settings.workspace_reviews_per_hour, int(value, 1, 1000)?);
        }
        ("budget", "max_input_kib") => {
            settings.max_input_kib = lower(settings.max_input_kib, int(value, 8, 1024)?);
        }
        ("budget", "review_timeout_s") => settings.review_timeout_s = int(value, 10, 3600)?,
        ("budget", "worker_idle_timeout_s") => {
            settings.worker_idle_timeout_s = int(value, 0, 3600)?;
        }
        ("budget", "max_parallel_reviews") => settings.max_parallel_reviews = int(value, 1, 16)?,
        ("delivery", "max_lines_per_hour") => {
            settings.max_lines_per_hour = lower(settings.max_lines_per_hour, int(value, 0, 1000)?);
        }
        ("delivery", "detail_max_bytes") => {
            settings.detail_max_bytes =
                lower(settings.detail_max_bytes, int(value, 256, 64 * 1024)?);
        }
        ("delivery", "reminder_after_turns") => {
            settings.reminder_after_turns = int(value, 0, 1000)?;
        }
        ("items", "not_now_ttl_h") => settings.not_now_ttl_h = int(value, 0, 24 * 365)?,
        ("items", "slowdown_after_wrong") => settings.slowdown_after_wrong = int(value, 1, 100)?,
        ("items", "slowdown_min_gap_min") => {
            settings.slowdown_min_gap_min = int(value, 0, 24 * 60)?;
        }
        ("scope", "branch_only_auto") => settings.branch_only_auto = value.as_bool()?,
        ("retention", "closed_items_days") => {
            settings.retention_closed_items_days = int(value, 1, 3650)?;
        }
        ("retention", "requests_days") => settings.retention_requests_days = int(value, 1, 3650)?,
        ("retention", "events_days") => settings.retention_events_days = int(value, 1, 3650)?,
        ("retention", "shadows_days") => settings.retention_shadows_days = int(value, 1, 3650)?,
        ("feedback", "enabled") => settings.feedback = value.as_bool()?,
        _ => return None,
    }
    Some(())
}

/// The `[[follower]]` tables of one file. They replace those of earlier
/// files as a whole.
fn follower_specs(value: &Value) -> Result<Vec<FollowerSpec>, String> {
    let tables = value.as_array().ok_or("not a list of tables")?;
    tables
        .iter()
        .map(|table| {
            let table = table.as_table().ok_or("not a table")?;
            let text = |key: &str| -> Result<Option<String>, String> {
                match table.get(key) {
                    None => Ok(None),
                    Some(value) => value
                        .as_str()
                        .map(|text| Some(text.to_owned()))
                        .ok_or(format!("{key} is not text")),
                }
            };
            for key in table.keys() {
                if !matches!(
                    key.as_str(),
                    "focus" | "focus_text" | "reviewer" | "label" | "trigger_tools" | "gate"
                ) {
                    return Err(format!("unknown key {key}"));
                }
            }
            let (focus, focus_text) =
                crate::focus::validate(text("focus")?.as_deref(), text("focus_text")?.as_deref())?;
            let reviewer = text("reviewer")?;
            if reviewer
                .as_deref()
                .is_some_and(|reviewer| !REVIEWERS.contains(&reviewer))
            {
                return Err("reviewer must be opposite, claude, codex or alternate".to_owned());
            }
            let label = text("label")?;
            if label.as_deref().is_some_and(|label| !valid_label(label)) {
                return Err(format!(
                    "label must be a word of at most {MAX_LABEL_CHARS} characters"
                ));
            }
            let trigger = match table.get("trigger_tools") {
                None => None,
                Some(value) => {
                    Some(trigger_tools(value).ok_or("trigger_tools must be a count or off")?)
                }
            };
            let gate = match table.get("gate") {
                None => None,
                Some(value) => Some(value.as_bool().ok_or("gate must be true or false")?),
            };
            Ok(FollowerSpec {
                focus,
                focus_text,
                reviewer,
                label,
                trigger_tools: trigger,
                gate,
            })
        })
        .collect()
}

/// Layers the files in order, each over the one before.
fn layered(layers: &[(Layer, bool)], mut warnings: Vec<String>) -> Settings {
    let mut settings = Settings::default();
    for (layer, workspace) in layers {
        unknown(layer, &mut warnings);
        if let Some(tables) = layer.table.get("follower") {
            match follower_specs(tables) {
                Ok(specs) => settings.followers = specs,
                Err(error) => warnings.push(format!("{}: follower: {error}, ignored", layer.name)),
            }
        }
        let shared = layer.name.ends_with(SHARED_FILE);
        for (section, key, reach) in KEYS {
            let Some(value) = lookup(&layer.table, section, key) else {
                continue;
            };
            let allowed = match reach {
                Reach::User => !workspace,
                Reach::WorkspaceOnly => *workspace,
                Reach::Workspace | Reach::Budget => true,
            };
            if !allowed {
                warnings.push(format!(
                    "{}: {section}.{key} cannot be set in this file, ignored",
                    layer.name
                ));
                continue;
            }
            let cap = shared && *reach == Reach::Budget;
            if apply(&mut settings, section, key, value, cap).is_none() {
                warnings.push(format!(
                    "{}: invalid value for {section}.{key}, ignored",
                    layer.name
                ));
            }
        }
    }
    settings.warnings = warnings;
    settings
}

/// The user's settings, for what has no workspace.
pub fn user(dir: Option<&Path>) -> Settings {
    let mut warnings = Vec::new();
    let mut layers = Vec::new();
    if let Some(dir) = dir {
        layers.push((read(&dir.join(USER_FILE), USER_FILE, &mut warnings), false));
    }
    layered(&layers, warnings)
}

/// The settings of a workspace: the user's file, then the shared file at
/// `root`, then the private file of `workspace_key`.
pub fn workspace(dir: Option<&Path>, root: &Path, workspace_key: &str) -> Settings {
    let mut warnings = Vec::new();
    let mut layers = Vec::new();
    if let Some(dir) = dir {
        layers.push((read(&dir.join(USER_FILE), USER_FILE, &mut warnings), false));
    }
    layers.push((
        read(&root.join(SHARED_FILE), SHARED_FILE, &mut warnings),
        true,
    ));
    if let Some(dir) = dir {
        let private = private_file(dir, workspace_key);
        let name = format!(
            "workspaces/{}",
            private.file_name().unwrap_or_default().to_string_lossy()
        );
        layers.push((read(&private, &name, &mut warnings), true));
    }
    layered(&layers, warnings)
}

/// Whether `path` matches a glob of `follow.auto`. `~/` is the home
/// directory, `*` is any part of one path component, and `**` is any number
/// of components.
pub fn glob_matches(glob: &str, path: &Path) -> bool {
    let glob = match (glob.strip_prefix("~/"), std::env::home_dir()) {
        (Some(rest), Some(home)) => format!("{}/{rest}", home.to_string_lossy()),
        _ => glob.to_owned(),
    };
    let glob: Vec<&str> = glob.trim_end_matches('/').split('/').collect();
    let path = path.to_string_lossy();
    let path: Vec<&str> = path.trim_end_matches('/').split('/').collect();
    fn parts(glob: &[&str], path: &[&str]) -> bool {
        match (glob.first(), path.first()) {
            (None, None) => true,
            (Some(&"**"), _) => {
                parts(&glob[1..], path) || (!path.is_empty() && parts(glob, &path[1..]))
            }
            (Some(pattern), Some(part)) => {
                component(pattern, part) && parts(&glob[1..], &path[1..])
            }
            _ => false,
        }
    }
    fn component(pattern: &str, text: &str) -> bool {
        match pattern.split_once('*') {
            None => pattern == text,
            Some((before, after)) => {
                let Some(rest) = text.strip_prefix(before) else {
                    return false;
                };
                (0..=rest.len())
                    .filter(|at| rest.is_char_boundary(*at))
                    .any(|at| component(after, &rest[at..]))
            }
        }
    }
    parts(&glob, &path)
}

/// Whether the sessions of a workspace are followed by config: the
/// workspace files decide when they say, and the user's globs otherwise.
pub fn follows(settings: &Settings, root: &Path) -> bool {
    settings.enabled.unwrap_or_else(|| {
        let roots = [root.to_path_buf(), root.canonicalize().unwrap_or_default()];
        settings
            .auto
            .iter()
            .any(|glob| roots.iter().any(|root| glob_matches(glob, root)))
    })
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;

    struct Files {
        dir: tempfile::TempDir,
    }

    impl Files {
        fn new() -> Self {
            let files = Self {
                dir: tempfile::tempdir().unwrap(),
            };
            fs::create_dir_all(files.config()).unwrap();
            fs::create_dir_all(files.root()).unwrap();
            files
        }
        fn config(&self) -> PathBuf {
            self.dir.path().join("config")
        }
        fn root(&self) -> PathBuf {
            self.dir.path().join("repo")
        }
        fn user(&self, text: &str) {
            fs::write(self.config().join(USER_FILE), text).unwrap();
        }
        fn shared(&self, text: &str) {
            fs::write(self.root().join(SHARED_FILE), text).unwrap();
        }
        fn private(&self, text: &str) {
            let path = private_file(&self.config(), "/repo/.git");
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, text).unwrap();
        }
        fn settings(&self) -> Settings {
            workspace(Some(&self.config()), &self.root(), "/repo/.git")
        }
    }

    #[test]
    fn no_files_is_the_defaults_and_off() {
        let files = Files::new();
        let settings = files.settings();
        assert_eq!(settings, Settings::default());
        assert!(!follows(&settings, &files.root()));
    }

    #[test]
    fn a_user_glob_follows_the_workspaces_it_matches() {
        let files = Files::new();
        let pattern = format!("{}/*", files.dir.path().display());
        files.user(&format!("[follow]\nauto = [{pattern:?}]\n"));
        let settings = files.settings();
        assert!(follows(&settings, &files.root()));
        assert!(!follows(&settings, Path::new("/elsewhere/repo")));
    }

    #[test]
    fn the_shared_file_beats_the_user_glob_and_the_private_file_beats_both() {
        let files = Files::new();
        let pattern = format!("{}/*", files.dir.path().display());
        files.user(&format!("[follow]\nauto = [{pattern:?}]\n"));
        files.shared("[follow]\nenabled = false\n");
        assert!(!follows(&files.settings(), &files.root()));
        files.private("[follow]\nenabled = true\n");
        assert!(follows(&files.settings(), &files.root()));

        // Without the glob, the shared file alone turns it on, and the
        // private file alone turns it off.
        files.user("");
        files.shared("[follow]\nenabled = true\n");
        files.private("");
        assert!(follows(&files.settings(), &files.root()));
        files.private("[follow]\nenabled = false\n");
        assert!(!follows(&files.settings(), &files.root()));
    }

    #[test]
    fn workspace_files_win_key_by_key() {
        let files = Files::new();
        files.user("[defaults]\nfresh_after = 4\nreviewer = \"claude\"\n[reviewer.codex]\nmodel = \"gpt-a\"\n");
        files.shared("[defaults]\nfresh_after = 6\n[reviewer.codex]\neffort = \"high\"\n");
        files.private("[defaults]\nreviewer = \"codex\"\n");
        let settings = files.settings();
        assert_eq!(settings.fresh_after, 6);
        assert_eq!(settings.reviewer, "codex");
        assert_eq!(settings.codex_model.as_deref(), Some("gpt-a"));
        assert_eq!(settings.codex_effort.as_deref(), Some("high"));
        assert!(settings.warnings.is_empty(), "{:?}", settings.warnings);
    }

    #[test]
    fn the_shared_file_lowers_budgets_and_never_raises_them() {
        let files = Files::new();
        files.user("[budget]\nworkspace_reviews_per_hour = 6\nmax_input_kib = 64\n");
        files.shared(
            "[budget]\nworkspace_reviews_per_hour = 50\nmax_input_kib = 32\nglobal_reviews_per_hour = 500\nreview_timeout_s = 3000\n",
        );
        let settings = files.settings();
        assert_eq!(settings.workspace_reviews_per_hour, 6);
        assert_eq!(settings.max_input_kib, 32);
        assert_eq!(settings.global_reviews_per_hour, 30);
        assert_eq!(settings.review_timeout_s, 300);
        assert_eq!(
            settings.warnings,
            [
                ".seguimi.toml: budget.global_reviews_per_hour cannot be set in this file, ignored",
                ".seguimi.toml: budget.review_timeout_s cannot be set in this file, ignored",
            ]
        );
        // The user's private file is the user's own, and may raise them.
        files.private("[budget]\nworkspace_reviews_per_hour = 20\n");
        assert_eq!(files.settings().workspace_reviews_per_hour, 20);
    }

    #[test]
    fn user_only_and_workspace_only_keys_stay_in_their_files() {
        let files = Files::new();
        files.user("[follow]\nenabled = true\n");
        files.shared("[follow]\nauto = [\"/x/*\"]\nskip_headless = false\n");
        let settings = files.settings();
        assert_eq!(settings.enabled, None);
        assert!(settings.auto.is_empty());
        assert!(settings.skip_headless);
        assert_eq!(settings.warnings.len(), 3, "{:?}", settings.warnings);
    }

    #[test]
    fn unknown_keys_and_invalid_values_are_warnings_and_fall_back() {
        let files = Files::new();
        files.user(
            "colour = \"blue\"\n[defaults]\nreviewer = \"gemini\"\nfresh_after = 0\ntrigger_tools = \"off\"\nmystery = 1\n[budget]\nmax_input_kib = \"lots\"\n",
        );
        files.shared("[defaults]\nfresh_after = 5\n[[follower]]\nfocus = \"writing\"\n");
        files.private("not toml at all [");
        let settings = files.settings();
        assert_eq!(settings.reviewer, "opposite");
        assert_eq!(settings.fresh_after, 5);
        assert_eq!(settings.trigger_tools, None);
        assert_eq!(settings.max_input_kib, 80);
        let warnings = settings.warnings.join("\n");
        for warning in [
            "config.toml: unknown key colour",
            "config.toml: unknown key defaults.mystery",
            "config.toml: invalid value for defaults.reviewer, ignored",
            "config.toml: invalid value for defaults.fresh_after, ignored",
            "config.toml: invalid value for budget.max_input_kib, ignored",
            ": not valid TOML, ignored",
        ] {
            assert!(
                warnings.contains(warning),
                "missing {warning:?} in\n{warnings}"
            );
        }
        assert!(!warnings.contains("follower"));
    }

    #[test]
    fn follower_tables_replace_earlier_ones_as_a_whole() {
        let files = Files::new();
        files.shared(
            "[[follower]]\nfocus = \"auto\"\n\n[[follower]]\nfocus = \"writing\"\nreviewer = \"claude\"\nlabel = \"docs\"\ntrigger_tools = \"off\"\n",
        );
        let settings = files.settings();
        assert_eq!(
            settings.followers,
            [
                FollowerSpec {
                    focus: "auto".to_owned(),
                    ..FollowerSpec::default()
                },
                FollowerSpec {
                    focus: "writing".to_owned(),
                    reviewer: Some("claude".to_owned()),
                    label: Some("docs".to_owned()),
                    trigger_tools: Some(None),
                    ..FollowerSpec::default()
                },
            ]
        );
        assert!(settings.warnings.is_empty(), "{:?}", settings.warnings);
        files.private("[[follower]]\nfocus = \"design\"\n");
        assert_eq!(files.settings().followers.len(), 1);
        files.private("[[follower]]\nreviewer = \"gemini\"\n");
        let settings = files.settings();
        assert_eq!(settings.followers.len(), 2);
        assert_eq!(settings.warnings.len(), 1, "{:?}", settings.warnings);
        assert!(valid_label("docs-2"));
        assert!(!valid_label("two words"));
    }

    #[test]
    fn globs() {
        let path = Path::new("/home/u/Code/github.com/me/repo");
        assert!(glob_matches("/home/u/Code/github.com/me/*", path));
        assert!(glob_matches("/home/u/Code/**", path));
        assert!(glob_matches("/home/u/Code/**/repo", path));
        assert!(glob_matches("/home/u/Code/github.com/*/re*", path));
        assert!(!glob_matches("/home/u/Code/*", path));
        assert!(!glob_matches("/home/u/Code/github.com/me/other", path));
        assert!(glob_matches("/home/u/Code/github.com/me/repo/", path));
        let home = std::env::home_dir().unwrap();
        assert!(glob_matches("~/*", &home.join("x")));
    }

    #[test]
    fn a_private_file_is_named_by_the_workspace_key() {
        let one = private_file(Path::new("/c"), "/repo/.git");
        assert_eq!(one.parent().unwrap(), Path::new("/c/workspaces"));
        assert_eq!(
            one.file_name().unwrap().len(),
            "0123456789abcdef.toml".len()
        );
        assert_ne!(one, private_file(Path::new("/c"), "/other/.git"));
    }
}
