//! The two CLIs. Everything that is true of one and not of the other is
//! decided by a match on this type.

use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Serialize};

/// The CLI a session belongs to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Provider {
    /// Claude Code.
    Claude,
    /// Codex.
    Codex,
}

impl Provider {
    /// Providers whose local session files can be read.
    pub const ALL: [Provider; 2] = [Provider::Claude, Provider::Codex];

    /// Return the provider's lowercase CLI name.
    pub fn name(self) -> &'static str {
        match self {
            Provider::Claude => "claude",
            Provider::Codex => "codex",
        }
    }
}

/// A name that is neither `claude` nor `codex`.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct UnknownProvider(
    /// Input that did not match a provider name.
    pub String,
);

impl fmt::Display for UnknownProvider {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:?} is not a provider: claude or codex", self.0)
    }
}

impl std::error::Error for UnknownProvider {}

impl FromStr for Provider {
    type Err = UnknownProvider;

    fn from_str(value: &str) -> Result<Self, UnknownProvider> {
        Provider::ALL
            .into_iter()
            .find(|provider| provider.name() == value)
            .ok_or_else(|| UnknownProvider(value.to_owned()))
    }
}

impl fmt::Display for Provider {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.name())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_name_parses_back_to_its_provider() {
        for provider in Provider::ALL {
            assert_eq!(provider.name().parse::<Provider>(), Ok(provider));
            assert_eq!(provider.to_string(), provider.name());
        }
    }

    #[test]
    fn another_name_is_refused() {
        assert_eq!(
            "gemini".parse::<Provider>(),
            Err(UnknownProvider("gemini".to_owned()))
        );
    }
}
