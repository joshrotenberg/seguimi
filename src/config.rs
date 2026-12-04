use std::{
    borrow::Cow,
    env, fs,
    io::{self, Read},
    path::{Path, PathBuf},
    sync::OnceLock,
    time::Duration,
};

use regex::Regex;
use schemars::{JsonSchema, Schema, SchemaGenerator};
use serde::{Deserialize, Deserializer, Serialize, de::DeserializeOwned};
use serde_json::Value;

use crate::{Result, session::Provider, storage::Unknown, text::line};

/// How much of a transcript is read at once, in bytes.
pub const HISTORY_LIMIT: usize = 512 * 1024;

/// The length of a follower's label, in characters.
const MAX_LABEL: usize = 40;

/// Seguimi's own lines start with `[seguimi]`.
const BRACKETS: [char; 2] = ['[', ']'];

/// Whether a character could end the quoted label in a pushed line early, or change
/// how the line is displayed. Format characters are invisible, and some reverse text.
fn ends_label(character: char) -> bool {
    static FORMAT: OnceLock<Regex> = OnceLock::new();
    let format = FORMAT.get_or_init(|| Regex::new(r"\p{Cf}").expect("format characters"));
    character == '"'
        || character.is_control()
        || !character.is_ascii() && format.is_match(character.encode_utf8(&mut [0; 4]))
}

/// Where a retired key was valid.
#[derive(Clone, Copy, Eq, PartialEq)]
enum Place {
    /// The top of the configuration file.
    Top,
    /// Every table of the configuration file.
    Tables,
    /// `[defaults]`, an environment variable, `follow` and `configure`.
    Setting,
}

/// Keys of older builds. They are ignored with a warning, and other unknown keys
/// are errors.
const RETIRED: [(&str, Place); 7] = [
    ("profiles", Place::Top),
    ("profile", Place::Tables),
    ("native_args", Place::Tables),
    ("delivery", Place::Setting),
    ("stop_block", Place::Setting),
    ("block_severity", Place::Setting),
    ("rechecks", Place::Setting),
];

fn retired_settings() -> impl Iterator<Item = &'static str> {
    RETIRED
        .into_iter()
        .filter(|(_, place)| *place == Place::Setting)
        .map(|(key, _)| key)
}

/// `tell_user` had a fourth value.
const VERBOSE: &str = "verbose";
const VERBOSE_WARNING: &str = "tell_user \"verbose\" is retired. It now means \"detailed\".";

/// The input of a tool that takes settings. An agent can have the tool definitions of
/// an older build, so retired settings are not errors.
pub struct WithSettings<T> {
    pub input: T,
    /// What was ignored.
    pub warnings: Vec<String>,
}

/// The schema of the input, which has no retired settings.
impl<T: JsonSchema> JsonSchema for WithSettings<T> {
    fn inline_schema() -> bool {
        T::inline_schema()
    }

    fn schema_name() -> Cow<'static, str> {
        T::schema_name()
    }

    fn schema_id() -> Cow<'static, str> {
        T::schema_id()
    }

    fn json_schema(generator: &mut SchemaGenerator) -> Schema {
        T::json_schema(generator)
    }
}

impl<'de, T: DeserializeOwned> Deserialize<'de> for WithSettings<T> {
    fn deserialize<D: Deserializer<'de>>(input: D) -> std::result::Result<Self, D::Error> {
        let mut input = serde_json::Map::deserialize(input)?;
        let mut warnings: Vec<_> = retired_settings()
            .filter(|key| input.remove(*key).is_some())
            .map(|key| format!("{key} is retired and has no effect."))
            .collect();
        if input.get("tell_user").and_then(Value::as_str) == Some(VERBOSE) {
            warnings.push(VERBOSE_WARNING.into());
        }
        Ok(Self {
            input: serde_json::from_value(input.into()).map_err(serde::de::Error::custom)?,
            warnings,
        })
    }
}

#[derive(
    Clone, Copy, Debug, Deserialize, Eq, JsonSchema, Ord, PartialEq, PartialOrd, Serialize,
)]
#[serde(rename_all = "lowercase")]
pub enum Severity {
    Low,
    Medium,
    High,
    Critical,
}

impl Severity {
    pub const ALL: [Self; 4] = [Self::Low, Self::Medium, Self::High, Self::Critical];

    pub fn label(self) -> &'static str {
        match self {
            Self::Low => "low",
            Self::Medium => "medium",
            Self::High => "high",
            Self::Critical => "critical",
        }
    }
}

/// How much the session's agent tells the user about a follower's items.
#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, JsonSchema, PartialEq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum TellUser {
    Never,
    #[default]
    Mention,
    #[serde(alias = "verbose")]
    Detailed,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, JsonSchema, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Reviewer {
    #[default]
    Auto,
    Other,
    Claude,
    Codex,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(default)]
pub struct Settings {
    pub reviewer: Reviewer,
    pub model: Option<String>,
    pub effort: Option<Effort>,
    pub focus: String,
    /// Build 5debe7c keeps it as a field that it does not know.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub label: String,
    pub tell_user: TellUser,
    pub turn_end: bool,
    pub interval_seconds: u32,
    pub tool_calls: u32,
    pub min_tool_calls: u32,
    pub min_gap_seconds: u32,
    pub min_severity: Severity,
    pub reviews_per_hour: u32,
    // Stored under the old name, because build f96a420 shares the files.
    #[serde(rename = "notes_per_delivery", alias = "lines_per_delivery")]
    pub lines_per_delivery: usize,
    pub lines_per_hook: usize,
    pub lines_per_hour: usize,
    pub max_items: usize,
    pub timeout_seconds: Option<u32>,
    pub idle_seconds: u32,
    pub capture_diff: bool,
    pub initial_context_bytes: usize,
    pub max_reopens: u32,
    pub rotate_after_input_tokens: u64,
    #[serde(skip_serializing_if = "ReviewerDefaults::is_empty")]
    pub tool_reviewer: ReviewerDefaults,
    #[serde(flatten)]
    pub unknown: Unknown,
}

#[derive(Debug, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    pub auto_follow: bool,
    pub restore: bool,
    pub max_depth: u64,
    pub max_concurrent_reviews: usize,
    pub retention_days: u32,
    pub hooks: Hooks,
    #[serde(deserialize_with = "strict_settings")]
    pub defaults: Settings,
    reviewers: ProviderDefaults,
    #[serde(skip)]
    pub warnings: Vec<String>,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            auto_follow: false,
            restore: true,
            max_depth: 0,
            max_concurrent_reviews: 2,
            retention_days: 30,
            hooks: Hooks::default(),
            defaults: Settings::default(),
            reviewers: ProviderDefaults::default(),
            warnings: Vec::new(),
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Hooks {
    pub enabled: bool,
}

impl Default for Hooks {
    fn default() -> Self {
        Self { enabled: true }
    }
}

#[derive(Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct ProviderDefaults {
    #[serde(deserialize_with = "strict_reviewer_defaults")]
    claude: ReviewerDefaults,
    #[serde(deserialize_with = "strict_reviewer_defaults")]
    codex: ReviewerDefaults,
}

#[derive(Clone, Debug, Default, Deserialize, PartialEq, Eq, Serialize)]
#[serde(default)]
pub struct ReviewerDefaults {
    model: Option<String>,
    effort: Option<Effort>,
    timeout_seconds: Option<u32>,
}

fn strict_reviewer_defaults<'de, D: Deserializer<'de>>(
    input: D,
) -> std::result::Result<ReviewerDefaults, D::Error> {
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Table {
        model: Option<String>,
        effort: Option<Effort>,
        timeout_seconds: Option<u32>,
    }
    let Table {
        model,
        effort,
        timeout_seconds,
    } = Table::deserialize(input)?;
    Ok(ReviewerDefaults {
        model,
        effort,
        timeout_seconds,
    })
}

impl ReviewerDefaults {
    fn is_empty(&self) -> bool {
        *self == Self::default()
    }
}

#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ReviewerSource {
    #[default]
    #[serde(alias = "profile")]
    Legacy,
    Arguments,
    ProviderConfig,
    Defaults,
    ProviderDefault,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
pub struct ReviewerPlan {
    pub provider: Provider,
    #[serde(default)]
    pub selection: ReviewerSelection,
    pub model: Option<String>,
    pub effort: Option<Effort>,
    #[serde(default)]
    pub model_source: ReviewerSource,
    #[serde(default)]
    pub effort_source: ReviewerSource,
}

/// `explicit` is a provider that was named, `other_provider` is from `other`, and
/// `target_provider_fallback` is the session's own provider, from `auto`. `legacy`
/// is from a build that did not save it.
#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Eq, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ReviewerSelection {
    #[default]
    #[serde(alias = "profile")]
    Legacy,
    Explicit,
    OtherProvider,
    // The saved name stays, because older builds cannot read a new one.
    #[serde(rename = "target_provider_fallback")]
    TargetProvider,
}

fn strict_settings<'de, D: Deserializer<'de>>(input: D) -> std::result::Result<Settings, D::Error> {
    let patch = Patch::deserialize(input)?;
    if patch.label.is_some() {
        return Err(serde::de::Error::custom(
            "label names one follower. Set it with follow or configure.",
        ));
    }
    Settings::default()
        .patched(patch)
        .map_err(serde::de::Error::custom)
}

// Preserve explicit null for settings that can be cleared.
fn nullable<'de, D, T>(input: D) -> std::result::Result<Option<Option<T>>, D::Error>
where
    D: Deserializer<'de>,
    T: Deserialize<'de>,
{
    Option::deserialize(input).map(Some)
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Patch {
    /// `auto` is the session's own provider, `other` the one it does not use.
    pub reviewer: Option<Reviewer>,
    /// The reviewer's model. Null uses the configured one.
    #[serde(default, deserialize_with = "nullable")]
    pub model: Option<Option<String>>,
    /// The reviewer's effort. Null uses the configured one.
    #[serde(default, deserialize_with = "nullable")]
    pub effort: Option<Option<Effort>>,
    /// What the reviewer should look for.
    pub focus: Option<String>,
    /// A short name for this follower, shown with its items. Empty removes it.
    pub label: Option<String>,
    /// How much the agent tells the user about items.
    pub tell_user: Option<TellUser>,
    /// Review when a turn ends.
    pub turn_end: Option<bool>,
    /// Review at this interval during activity. 0 turns it off.
    pub interval_seconds: Option<u32>,
    /// Review after this many tool calls. 0 turns it off.
    pub tool_calls: Option<u32>,
    /// No automatic review before this many tool calls, unless files changed.
    pub min_tool_calls: Option<u32>,
    /// No automatic review this soon after the last one.
    pub min_gap_seconds: Option<u32>,
    /// Lowest severity sent to the agent.
    pub min_severity: Option<Severity>,
    /// Limit for this follower. 0 turns off reviews.
    pub reviews_per_hour: Option<u32>,
    /// Item lines sent at once, from 1 to 20.
    #[serde(alias = "notes_per_delivery")]
    pub lines_per_delivery: Option<usize>,
    /// No item line in a hook that has this many from all followers, 1 to 20.
    pub lines_per_hook: Option<usize>,
    /// Item lines sent in an hour, from 1 to 1000.
    pub lines_per_hour: Option<usize>,
    /// Items kept from one review, from 1 to 32.
    pub max_items: Option<usize>,
    /// Time limit for one review. Null uses the configured one.
    #[serde(default, deserialize_with = "nullable")]
    pub timeout_seconds: Option<Option<u32>>,
    /// How long after activity the interval still applies.
    pub idle_seconds: Option<u32>,
    /// Include uncommitted and new committed changes.
    pub capture_diff: Option<bool>,
    /// How much of the session the first review reads.
    pub initial_context_bytes: Option<usize>,
    /// How often an item can reopen by itself. 0 sets no limit.
    pub max_reopens: Option<u32>,
    /// Start a new reviewer conversation above this size. 0 turns it off.
    pub rotate_after_input_tokens: Option<u64>,
}

impl Patch {
    pub fn changes_reviewer(&self) -> bool {
        self.reviewer.is_some()
            || self.model.is_some()
            || self.effort.is_some()
            || self.timeout_seconds.is_some()
    }
}

#[derive(Clone, Copy, Debug, Deserialize, JsonSchema, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Effort {
    Low,
    Medium,
    High,
}

impl Effort {
    pub fn name(self) -> &'static str {
        match self {
            Self::Low => "low",
            Self::Medium => "medium",
            Self::High => "high",
        }
    }
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            reviewer: Reviewer::Auto,
            model: None,
            effort: None,
            focus: String::new(),
            label: String::new(),
            tell_user: TellUser::default(),
            turn_end: true,
            interval_seconds: 300,
            tool_calls: 15,
            min_tool_calls: 3,
            min_gap_seconds: 300,
            min_severity: Severity::Medium,
            reviews_per_hour: 12,
            lines_per_delivery: 3,
            lines_per_hook: 5,
            lines_per_hour: 12,
            max_items: 3,
            timeout_seconds: None,
            idle_seconds: 300,
            capture_diff: true,
            initial_context_bytes: 65_536,
            max_reopens: 2,
            rotate_after_input_tokens: 200_000,
            tool_reviewer: ReviewerDefaults::default(),
            unknown: Unknown::default(),
        }
    }
}

impl Settings {
    pub fn patched(mut self, patch: Patch) -> Result<Self> {
        macro_rules! apply {
            ($($field:ident),+ $(,)?) => {$(
                if let Some(value) = patch.$field {
                    self.$field = value;
                }
            )+};
        }
        apply!(
            reviewer,
            model,
            effort,
            focus,
            tell_user,
            turn_end,
            interval_seconds,
            tool_calls,
            min_tool_calls,
            min_gap_seconds,
            min_severity,
            reviews_per_hour,
            lines_per_delivery,
            lines_per_hook,
            lines_per_hour,
            max_items,
            timeout_seconds,
            idle_seconds,
            capture_diff,
            initial_context_bytes,
            max_reopens,
            rotate_after_input_tokens,
        );
        if let Some(label) = patch.label {
            let label = label.trim();
            if label.contains(ends_label)
                || label.contains(BRACKETS)
                || label.chars().count() > MAX_LABEL
            {
                return Err(format!("label must be one line of at most {MAX_LABEL} characters, without double quotes, square brackets, control characters or invisible format characters").into());
            }
            self.label = label.to_owned();
        }
        self.validate()?;
        Ok(self)
    }

    /// The label as hooks and tools show it.
    pub fn shown_label(&self) -> Option<String> {
        // The redaction of a secret adds brackets of its own.
        let label = line(&self.label.replace(BRACKETS, ""), MAX_LABEL).replace(ends_label, "");
        Some(label.trim().to_owned()).filter(|label| !label.is_empty())
    }

    pub fn tool_patched(mut self, mut patch: Patch) -> Result<Self> {
        macro_rules! apply {
            ($($field:ident),+) => {$(if let Some(value) = patch.$field.take() {
                self.tool_reviewer.$field = value;
            })+};
        }
        apply!(model, effort, timeout_seconds);
        self.patched(patch)
    }

    /// The settings as tools show them.
    pub fn public(&self) -> Value {
        let mut settings = serde_json::json!(Self {
            label: self.shown_label().unwrap_or_default(),
            unknown: Unknown::default(),
            ..self.clone()
        });
        if let Some(lines) = settings
            .as_object_mut()
            .and_then(|settings| settings.remove("notes_per_delivery"))
        {
            settings["lines_per_delivery"] = lines;
        }
        settings
    }

    fn validate(&self) -> Result<()> {
        let timeouts = [self.timeout_seconds, self.tool_reviewer.timeout_seconds];
        let mut invalid: Vec<_> = [
            ("lines_per_delivery", self.lines_per_delivery, 1, 20),
            ("lines_per_hook", self.lines_per_hook, 1, 20),
            ("lines_per_hour", self.lines_per_hour, 1, 1000),
            ("max_items", self.max_items, 1, 32),
            (
                "idle_seconds",
                self.idle_seconds as usize,
                1,
                u32::MAX as usize,
            ),
            ("reviews_per_hour", self.reviews_per_hour as usize, 0, 3600),
            (
                "initial_context_bytes",
                self.initial_context_bytes,
                0,
                HISTORY_LIMIT,
            ),
        ]
        .into_iter()
        .chain(
            timeouts
                .into_iter()
                .flatten()
                .map(|seconds| ("timeout_seconds", seconds as usize, 1, 3600)),
        )
        .filter(|(_, value, lowest, highest)| !(lowest..=highest).contains(&value))
        .map(|(key, value, lowest, highest)| {
            format!("{key} is {value} and must be {lowest} to {highest}")
        })
        .collect();
        if self.focus.len() > 4096 {
            invalid.push(format!(
                "focus has {} bytes and must have at most 4096",
                self.focus.len()
            ));
        }
        if invalid.is_empty() {
            return Ok(());
        }
        Err(format!("invalid settings: {}", invalid.join(", ")).into())
    }
}

impl Config {
    pub fn load() -> Result<Self> {
        Self::load_at(config_path().as_deref(), true)
    }

    pub fn load_at(path: Option<&Path>, use_env: bool) -> Result<Self> {
        let mut config: Self = match path.map(read_text).transpose() {
            Ok(Some(contents)) => Self::parse(&contents)?,
            Ok(None) => Self::default(),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Self::default(),
            Err(error) => return Err(error.into()),
        };
        if use_env {
            config.max_concurrent_reviews =
                env_json("MAX_CONCURRENT_REVIEWS")?.unwrap_or(config.max_concurrent_reviews);
            config.retention_days = env_json("RETENTION_DAYS")?.unwrap_or(config.retention_days);
        }
        if !(1..=tokio::sync::Semaphore::MAX_PERMITS).contains(&config.max_concurrent_reviews) {
            return Err("max_concurrent_reviews must be a positive semaphore capacity".into());
        }
        if config.retention_days == 0 {
            return Err("retention_days must be positive".into());
        }
        if !use_env {
            return Ok(config);
        }
        config.auto_follow = env_json("AUTO_FOLLOW")?.unwrap_or(config.auto_follow);
        config.restore = env_json("RESTORE")?.unwrap_or(config.restore);
        config.max_depth = env_json("MAX_DEPTH")?.unwrap_or(config.max_depth);
        config.hooks.enabled = env_json("HOOKS_ENABLED")?.unwrap_or(config.hooks.enabled);
        let Value::Object(mut settings) = serde_json::to_value(config.defaults)? else {
            unreachable!("settings serialize as an object");
        };
        for (key, value) in &mut settings {
            if key == "tool_reviewer" {
                continue;
            }
            let variable = if key == "reviewer" {
                "SEGUIMI_REVIEWER_PROVIDER".to_owned()
            } else {
                format!("SEGUIMI_{}", key.to_ascii_uppercase())
            };
            let renamed = (key == "notes_per_delivery")
                .then(|| env::var_os("SEGUIMI_LINES_PER_DELIVERY"))
                .flatten();
            let Some(raw) = renamed.or_else(|| env::var_os(variable)) else {
                continue;
            };
            let raw = raw
                .into_string()
                .map_err(|_| "config override is not UTF-8")?;
            *value = match key.as_str() {
                "reviewer" | "tell_user" | "focus" | "model" | "effort" | "min_severity" => {
                    Value::String(raw)
                }
                _ => serde_json::from_str(&raw)?,
            };
        }
        config.defaults = serde_json::from_value(Value::Object(settings))?;
        config.defaults.validate()?;
        config.warn_about_env();
        Ok(config)
    }

    fn warn_about_env(&mut self) {
        let variables = retired_settings()
            .map(|key| format!("SEGUIMI_{}", key.to_ascii_uppercase()))
            .filter(|name| env::var_os(name).is_some())
            .map(|name| format!("Ignored retired environment variable {name}."));
        self.warnings.extend(variables);
        if env::var_os("SEGUIMI_TELL_USER").is_some_and(|value| value == VERBOSE)
            && !self.warnings.iter().any(|it| it == VERBOSE_WARNING)
        {
            self.warnings.push(VERBOSE_WARNING.into());
        }
    }

    fn parse(contents: &str) -> Result<Self> {
        let mut table: toml::Table = toml::from_str(contents)?;
        let mut warnings = Vec::new();
        for (key, place) in RETIRED {
            let tables: &[&[&str]] = match place {
                Place::Top => &[&[]],
                Place::Tables => &[
                    &[],
                    &["defaults"],
                    &["reviewers", "claude"],
                    &["reviewers", "codex"],
                ],
                Place::Setting => &[&["defaults"]],
            };
            let mut found = false;
            for path in tables {
                let table = path.iter().try_fold(&mut table, |table, name| {
                    table.get_mut(*name).and_then(toml::Value::as_table_mut)
                });
                found |= table.is_some_and(|table| table.remove(key).is_some());
            }
            if found {
                warnings.push(format!("Ignored retired config key {key}."));
            }
        }
        let told = table
            .get("defaults")
            .and_then(|defaults| defaults.get("tell_user"));
        if told.and_then(toml::Value::as_str) == Some(VERBOSE) {
            warnings.push(VERBOSE_WARNING.into());
        }
        let mut config: Self = toml::Value::Table(table).try_into()?;
        config.warnings = warnings;
        Ok(config)
    }

    pub fn reviewer(
        &self,
        settings: &Settings,
        target: Provider,
    ) -> Result<(ReviewerPlan, Duration)> {
        let other = |provider| match provider {
            Provider::Claude => Provider::Codex,
            Provider::Codex => Provider::Claude,
        };
        let (provider, selection) = match settings.reviewer {
            Reviewer::Claude => {
                return self.reviewer_on(Provider::Claude, ReviewerSelection::Explicit, settings);
            }
            Reviewer::Codex => {
                return self.reviewer_on(Provider::Codex, ReviewerSelection::Explicit, settings);
            }
            Reviewer::Auto => (target, ReviewerSelection::TargetProvider),
            Reviewer::Other => (other(target), ReviewerSelection::OtherProvider),
        };
        let name = provider.name();
        if which::which(name).is_err() {
            return Err(format!(
                "The reviewer needs the {name} CLI, which is not on PATH. Install it, or set reviewer to \"{}\".",
                other(provider).name()
            )
            .into());
        }
        self.reviewer_on(provider, selection, settings)
    }

    /// The model, effort and timeout for a provider that is already chosen.
    pub fn reviewer_on(
        &self,
        provider: Provider,
        selection: ReviewerSelection,
        settings: &Settings,
    ) -> Result<(ReviewerPlan, Duration)> {
        let arguments = &settings.tool_reviewer;
        let table = match provider {
            Provider::Claude => &self.reviewers.claude,
            Provider::Codex => &self.reviewers.codex,
        };
        let (model, model_source) = reviewer_value([
            arguments.model.clone(),
            table.model.clone(),
            settings.model.clone(),
        ]);
        let (effort, effort_source) =
            reviewer_value([arguments.effort, table.effort, settings.effort]);
        let seconds = arguments
            .timeout_seconds
            .or(table.timeout_seconds)
            .or(settings.timeout_seconds)
            .unwrap_or(120);
        if !(1..=3600).contains(&seconds) {
            return Err("timeout_seconds must be 1 to 3600".into());
        }
        // A follower saved with such a model still starts.
        validate_model(model.as_deref().map(str::trim))?;
        Ok((
            ReviewerPlan {
                provider,
                selection,
                model,
                effort,
                model_source,
                effort_source,
            },
            Duration::from_secs(u64::from(seconds)),
        ))
    }
}

pub fn validate_model(model: Option<&str>) -> Result<()> {
    if model.is_some_and(|name| name.is_empty() || name.starts_with('-') || name.contains('\0')) {
        return Err("model must be a nonempty name and cannot start with '-'".into());
    }
    Ok(())
}

fn reviewer_value<T>(values: [Option<T>; 3]) -> (Option<T>, ReviewerSource) {
    use ReviewerSource::{Arguments, Defaults, ProviderConfig, ProviderDefault};
    values
        .into_iter()
        .zip([Arguments, ProviderConfig, Defaults])
        .find(|(value, _)| value.is_some())
        .unwrap_or((None, ProviderDefault))
}

fn read_text(path: &Path) -> io::Result<String> {
    const LIMIT: u64 = 1024 * 1024;
    let mut options = fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NONBLOCK);
    }
    let file = options.open(path)?;
    if !file.metadata()?.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "expected a regular config file",
        ));
    }
    let mut text = String::new();
    file.take(LIMIT + 1).read_to_string(&mut text)?;
    if text.len() as u64 > LIMIT {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "config file exceeds 1 MiB",
        ));
    }
    Ok(text)
}

fn env_json<T: DeserializeOwned>(name: &str) -> Result<Option<T>> {
    env::var_os(format!("SEGUIMI_{name}"))
        .map(|value| {
            let value = value
                .into_string()
                .map_err(|_| "config override is not UTF-8")?;
            Ok(serde_json::from_str(&value)?)
        })
        .transpose()
}

fn env_path(name: &str) -> Option<PathBuf> {
    env::var_os(name)
        .filter(|path| !path.is_empty())
        .map(PathBuf::from)
}

pub fn home_dir(variable: &str, fallback: &str) -> Option<PathBuf> {
    env_path(variable).or_else(|| env_path("HOME").map(|home| home.join(fallback)))
}

pub fn state_dir() -> Result<PathBuf> {
    env_path("SEGUIMI_STATE_DIR")
        .or_else(|| home_dir("XDG_STATE_HOME", ".local/state").map(|dir| dir.join("seguimi")))
        .ok_or_else(|| "set SEGUIMI_STATE_DIR, XDG_STATE_HOME or HOME".into())
}

pub fn data_dir() -> Result<PathBuf> {
    home_dir("XDG_DATA_HOME", ".local/share")
        .map(|dir| dir.join("seguimi"))
        .ok_or_else(|| "set XDG_DATA_HOME or HOME".into())
}

pub fn config_path() -> Option<PathBuf> {
    env_path("SEGUIMI_CONFIG").or_else(|| {
        home_dir("XDG_CONFIG_HOME", ".config").map(|dir| dir.join("seguimi/config.toml"))
    })
}
