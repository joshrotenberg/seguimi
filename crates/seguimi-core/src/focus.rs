//! Focus: what a reviewer looks for. A follower's focus is a preset, or
//! custom text. An auto follower picks its preset again for every review,
//! from what the session edited.

use std::path::Path;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Preset {
    General,
    Writing,
    Design,
}

impl Preset {
    pub const ALL: [Self; 3] = [Self::General, Self::Writing, Self::Design];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::General => "general",
            Self::Writing => "writing",
            Self::Design => "design",
        }
    }

    pub fn parse(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|preset| preset.as_str() == name)
    }

    /// What a reviewer with this focus looks for.
    pub fn text(self) -> &'static str {
        match self {
            Self::General => {
                "Look for wrong results, requirements of the latest ask that were missed, \
                 broken callers, tests or docs, risks to data or security, and false claims \
                 about the work."
            }
            Self::Writing => {
                "The session wrote prose. Look for factual errors against the sources in the \
                 repository, contradictions inside the text, claims without support, parts \
                 that the latest ask required and that are missing, and broken links or \
                 references."
            }
            Self::Design => {
                "The session edited no files: it planned, specified or discussed. Look for \
                 contradictions between turns, claims without support, unstated assumptions \
                 that change the outcome, gaps against the latest ask, and decisions that cost \
                 the user something they have probably not noticed. Locate items by turn."
            }
        }
    }
}

/// The focus name of a follower with caller text and no preset.
pub const CUSTOM: &str = "custom";
/// The focus name that asks for automatic choice.
pub const AUTO: &str = "auto";
/// The longest caller text.
pub const MAX_TEXT_CHARS: usize = 1000;

/// Whether a path is prose: a text format, or a file under a docs directory.
pub fn is_prose(path: &str) -> bool {
    let path = Path::new(path);
    let prose_extension = path
        .extension()
        .and_then(|extension| extension.to_str())
        .is_some_and(|extension| {
            matches!(
                extension.to_ascii_lowercase().as_str(),
                "md" | "markdown" | "mdx" | "txt" | "rst" | "adoc" | "asciidoc" | "org"
            )
        });
    let in_docs = path.parent().is_some_and(|parent| {
        parent.components().any(|part| {
            matches!(
                part.as_os_str().to_str(),
                Some("docs" | "doc" | "documentation")
            )
        })
    });
    prose_extension || in_docs
}

/// The preset of an auto follower: `general` when code changed, `writing`
/// when only prose changed, `design` when no file changed.
pub fn detect<'a>(changed_files: impl IntoIterator<Item = &'a str>) -> Preset {
    let mut any = false;
    for file in changed_files {
        if !is_prose(file) {
            return Preset::General;
        }
        any = true;
    }
    if any { Preset::Writing } else { Preset::Design }
}

/// Checks a requested focus and caller text. Returns the focus to store
/// (`auto` stays `auto`) and the text.
pub fn validate(
    focus: Option<&str>,
    text: Option<&str>,
) -> Result<(String, Option<String>), String> {
    let text = text.map(str::trim).filter(|text| !text.is_empty());
    if let Some(text) = text
        && (text.chars().count() > MAX_TEXT_CHARS || text.contains('\0'))
    {
        return Err(format!(
            "focus text must be at most {MAX_TEXT_CHARS} characters"
        ));
    }
    let focus = focus.map(str::trim).filter(|focus| !focus.is_empty());
    let focus = match focus {
        None if text.is_some() => CUSTOM,
        None => AUTO,
        Some(focus) => focus,
    };
    if focus == CUSTOM && text.is_none() {
        return Err("a custom focus needs focus text".to_owned());
    }
    if focus != AUTO && focus != CUSTOM && Preset::parse(focus).is_none() {
        return Err(format!(
            "unknown focus {focus}: use auto, general, writing, design, or text"
        ));
    }
    Ok((focus.to_owned(), text.map(str::to_owned)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn auto_follows_what_changed() {
        assert_eq!(detect(["src/main.rs", "README.md"]), Preset::General);
        assert_eq!(
            detect(["README.md", "docs/guide/setup.html"]),
            Preset::Writing
        );
        assert_eq!(detect(["notes.TXT", "CHANGES.rst"]), Preset::Writing);
        assert_eq!(detect([]), Preset::Design);
        assert_eq!(detect(["Cargo.toml"]), Preset::General);
        assert_eq!(detect(["docs.rs"]), Preset::General);
    }

    #[test]
    fn requested_focus_is_checked() {
        assert_eq!(validate(None, None).unwrap(), ("auto".to_owned(), None));
        assert_eq!(
            validate(Some("writing"), Some(" tone ")).unwrap(),
            ("writing".to_owned(), Some("tone".to_owned()))
        );
        assert_eq!(
            validate(None, Some("the SQL")).unwrap(),
            ("custom".to_owned(), Some("the SQL".to_owned()))
        );
        assert!(validate(Some("custom"), None).is_err());
        assert!(validate(Some("security"), None).is_err());
        assert!(validate(None, Some(&"x".repeat(1001))).is_err());
    }
}
