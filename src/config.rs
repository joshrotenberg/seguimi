use std::{
    borrow::Cow,
    collections::BTreeSet,
    env, fs,
    io::{self, Read},
    path::{Path, PathBuf},
    sync::OnceLock,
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
    /// The same, and an environment variable.
    TopAndEnv,
    /// Every table of the configuration file.
    Tables,
    /// `[reviewers.claude]` and `[reviewers.codex]`.
    Reviewers,
    /// `[defaults]`, an environment variable, `follow`, `configure` and saved
    /// followers. With the value that is now fixed, as JSON.
    Setting(&'static str),
}

/// Keys of older builds. They are ignored with a warning, and other unknown keys
/// are errors.
const RETIRED: [(&str, Place); 26] = [
    ("profiles", Place::Top),
    ("profile", Place::Tables),
    ("native_args", Place::Tables),
    ("restore", Place::TopAndEnv),
    ("max_depth", Place::TopAndEnv),
    ("max_concurrent_reviews", Place::TopAndEnv),
    ("timeout_seconds", Place::Reviewers),
    ("delivery", Place::Setting("\"push\"")),
    ("stop_block", Place::Setting("false")),
    ("block_severity", Place::Setting("\"high\"")),
    ("rechecks", Place::Setting("false")),
    ("turn_end", Place::Setting("true")),
    ("interval_seconds", Place::Setting("300")),
    ("tool_calls", Place::Setting("15")),
    ("min_tool_calls", Place::Setting("3")),
    ("min_gap_seconds", Place::Setting("300")),
    ("idle_seconds", Place::Setting("300")),
    ("lines_per_delivery", Place::Setting("3")),
    // The name of `lines_per_delivery` in saved followers.
    ("notes_per_delivery", Place::Setting("3")),
    ("lines_per_hook", Place::Setting("5")),
    ("lines_per_hour", Place::Setting("12")),
    ("max_items", Place::Setting("3")),
    ("max_reopens", Place::Setting("2")),
    ("initial_context_bytes", Place::Setting("65536")),
    ("rotate_after_input_tokens", Place::Setting("200000")),
    ("timeout_seconds", Place::Setting("null")),
];

fn retired_settings() -> impl Iterator<Item = (&'static str, &'static str)> {
    RETIRED.into_iter().filter_map(|(key, place)| match place {
        Place::Setting(fixed) => Some((key, fixed)),
        _ => None,
    })
}

/// The settings that `automatic` replaced. A follower with all of them off had no
/// automatic reviews.
pub const TRIGGERS: [&str; 3] = ["turn_end", "interval_seconds", "tool_calls"];

/// What to use in place of retired settings.
fn replacement<'a>(retired: impl IntoIterator<Item = &'a str>) -> Option<String> {
    let replaced = retired.into_iter().any(|key| TRIGGERS.contains(&key));
    replaced.then(|| {
        "automatic replaces turn_end, interval_seconds and tool_calls. Set it to false for reviews only with review_now.".into()
    })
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
        let retired: Vec<_> = retired_settings()
            .map(|(key, _)| key)
            .filter(|key| input.remove(*key).is_some())
            .collect();
        let mut warnings: Vec<_> = retired
            .iter()
            .map(|key| format!("{key} is retired and has no effect."))
            .collect();
        warnings.extend(replacement(retired));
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
    /// Whether reviews start by themselves.
    pub automatic: bool,
    pub min_severity: Severity,
    pub reviews_per_hour: u32,
    pub capture_diff: bool,
    #[serde(skip_serializing_if = "ReviewerDefaults::is_empty")]
    pub tool_reviewer: ReviewerDefaults,
    #[serde(flatten)]
    pub unknown: Unknown,
}

#[derive(Debug, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    pub auto_follow: bool,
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
    #[serde(flatten)]
    unknown: Unknown,
}

fn strict_reviewer_defaults<'de, D: Deserializer<'de>>(
    input: D,
) -> std::result::Result<ReviewerDefaults, D::Error> {
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Table {
        model: Option<String>,
        effort: Option<Effort>,
    }
    let Table { model, effort } = Table::deserialize(input)?;
    Ok(ReviewerDefaults {
        model,
        effort,
        unknown: Unknown::default(),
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
    /// Review on its own. When off, only review_now starts a review.
    pub automatic: Option<bool>,
    /// Lowest severity sent to the agent.
    pub min_severity: Option<Severity>,
    /// Limit for this follower. 0 turns off reviews.
    pub reviews_per_hour: Option<u32>,
    /// Include uncommitted and new committed changes.
    pub capture_diff: Option<bool>,
}

impl Patch {
    pub fn changes_reviewer(&self) -> bool {
        self.reviewer.is_some() || self.model.is_some() || self.effort.is_some()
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
            automatic: true,
            min_severity: Severity::Medium,
            reviews_per_hour: 12,
            capture_diff: true,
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
            automatic,
            min_severity,
            reviews_per_hour,
            capture_diff,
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
        apply!(model, effort);
        self.patched(patch)
    }

    /// The settings as tools show them.
    pub fn public(&self) -> Value {
        serde_json::json!(Self {
            label: self.shown_label().unwrap_or_default(),
            unknown: Unknown::default(),
            tool_reviewer: ReviewerDefaults {
                unknown: Unknown::default(),
                ..self.tool_reviewer.clone()
            },
            ..self.clone()
        })
    }

    /// The retired settings of a saved follower that differ from what is now fixed.
    pub fn retired(&self) -> BTreeSet<&'static str> {
        let changed = |(key, fixed): &(&str, &str)| {
            let saved = self.unknown.get(*key);
            saved.is_some() && saved != serde_json::from_str(fixed).ok().as_ref()
        };
        retired_settings()
            .filter(changed)
            .map(|(key, _)| match key {
                "notes_per_delivery" => "lines_per_delivery",
                key => key,
            })
            .collect()
    }

    /// An older build could save a blank model name. A change of the reviewer uses the
    /// configured model in its place.
    pub fn without_blank_model(mut self) -> Self {
        for model in [&mut self.model, &mut self.tool_reviewer.model] {
            model.take_if(|name| name.trim().is_empty());
        }
        self
    }

    fn validate(&self) -> Result<()> {
        if self.reviews_per_hour > 3600 {
            return Err(format!(
                "invalid settings: reviews_per_hour is {} and must be 0 to 3600",
                self.reviews_per_hour
            )
            .into());
        }
        if self.focus.len() > 4096 {
            return Err(format!(
                "invalid settings: focus has {} bytes and must have at most 4096",
                self.focus.len()
            )
            .into());
        }
        Ok(())
    }
}

impl Config {
    pub fn load() -> Result<Self> {
        let path = config_path();
        let mut config: Self = match path.as_deref().map(read_text).transpose() {
            Ok(Some(contents)) => Self::parse(&contents)?,
            Ok(None) => Self::default(),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Self::default(),
            Err(error) => return Err(error.into()),
        };
        config.retention_days = env_json("RETENTION_DAYS")?.unwrap_or(config.retention_days);
        if config.retention_days == 0 {
            return Err("retention_days must be positive".into());
        }
        config.auto_follow = env_json("AUTO_FOLLOW")?.unwrap_or(config.auto_follow);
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
            let Some(raw) = env::var_os(variable) else {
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
        let name = |key: &str| format!("SEGUIMI_{}", key.to_ascii_uppercase());
        let retired: Vec<_> = RETIRED
            .into_iter()
            .filter(|(_, place)| matches!(place, Place::TopAndEnv | Place::Setting(_)))
            .map(|(key, _)| key)
            .filter(|key| env::var_os(name(key)).is_some())
            .collect();
        let ignored = |key: &&str| format!("Ignored retired environment variable {}.", name(key));
        self.warnings.extend(retired.iter().map(ignored));
        if let Some(replacement) = replacement(retired)
            && !self.warnings.contains(&replacement)
        {
            self.warnings.push(replacement);
        }
        if env::var_os("SEGUIMI_TELL_USER").is_some_and(|value| value == VERBOSE)
            && !self.warnings.iter().any(|it| it == VERBOSE_WARNING)
        {
            self.warnings.push(VERBOSE_WARNING.into());
        }
    }

    fn parse(contents: &str) -> Result<Self> {
        let mut table: toml::Table = toml::from_str(contents)?;
        let mut retired = BTreeSet::new();
        for (key, place) in RETIRED {
            let tables: &[&[&str]] = match place {
                Place::Top | Place::TopAndEnv => &[&[]],
                Place::Tables => &[
                    &[],
                    &["defaults"],
                    &["reviewers", "claude"],
                    &["reviewers", "codex"],
                ],
                Place::Reviewers => &[&["reviewers", "claude"], &["reviewers", "codex"]],
                Place::Setting(_) => &[&["defaults"]],
            };
            let mut found = false;
            for path in tables {
                let table = path.iter().try_fold(&mut table, |table, name| {
                    table.get_mut(*name).and_then(toml::Value::as_table_mut)
                });
                found |= table.is_some_and(|table| table.remove(key).is_some());
            }
            if found {
                retired.insert(key);
            }
        }
        let mut warnings: Vec<_> = retired
            .iter()
            .map(|key| format!("Ignored retired config key {key}."))
            .collect();
        warnings.extend(replacement(retired));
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

    pub fn reviewer(&self, settings: &Settings, target: Provider) -> Result<ReviewerPlan> {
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

    /// The model and effort for a provider that is already chosen.
    pub fn reviewer_on(
        &self,
        provider: Provider,
        selection: ReviewerSelection,
        settings: &Settings,
    ) -> Result<ReviewerPlan> {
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
        // A follower saved with such a model still starts.
        validate_model(model.as_deref().map(str::trim))?;
        Ok(ReviewerPlan {
            provider,
            selection,
            model,
            effort,
            model_source,
            effort_source,
        })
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
