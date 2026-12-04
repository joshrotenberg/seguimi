//! Whether a reviewer saw what its review is about.

use std::path::{Path, PathBuf};

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::{changes::private_name, health::Level, text::shortened};

#[derive(Clone, Debug, Deserialize, Eq, JsonSchema, PartialEq, Serialize)]
pub struct Coverage {
    pub level: Level,
    /// What the reviewer did not see.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

impl Coverage {
    pub const UNKNOWN: Self = Self {
        level: Level::Unknown,
        reason: None,
    };

    /// Reads what the reviewer said. One whose commands could not run checked only
    /// a part, also when it read every file.
    pub fn parse(value: &Value) -> Option<Self> {
        let level = value["level"].as_str().or(value.as_str())?;
        let mut level = serde_json::from_value(level.trim().to_ascii_lowercase().into()).ok()?;
        let no_commands = value["commands"] == "none_could_run";
        if no_commands && matches!(level, Level::Full | Level::Unknown) {
            level = Level::Partial;
        }
        let reason = value["reason"]
            .as_str()
            .map(|reason| reason.split_whitespace().collect::<Vec<_>>().join(" "))
            .filter(|reason| !reason.is_empty())
            .map(|reason| shortened(&reason, 300));
        let said = Self { level, reason };
        Some(if no_commands {
            said.with_note("The reviewer's commands could not run.")
        } else {
            said
        })
    }

    /// Lowers it to what seguimi knows. A review that had nothing to look at
    /// saw nothing. One that was denied a file it needed saw a part.
    pub fn checked(self, empty: bool, denied: Option<&str>) -> Self {
        if empty {
            return Self {
                level: Level::None,
                reason: Some("There was no activity and no diff to review.".into()),
            };
        }
        match (self.level, denied) {
            (Level::Full | Level::Unknown, Some(path)) => Self {
                level: Level::Partial,
                reason: Some(shortened(&format!("A read of {path} was denied."), 300)),
            },
            _ => self,
        }
    }

    /// Puts what seguimi knows before what the reviewer said.
    pub fn with_note(mut self, note: &str) -> Self {
        let said = self.reason.unwrap_or_default();
        self.reason = Some(shortened(format!("{note} {said}").trim_end(), 300));
        self
    }
}

/// The first denied path that the review needed: a changed file, or one that the
/// focus names.
pub fn needed<'a>(
    denied: &'a [PathBuf],
    cwd: &Path,
    focus: &str,
    diffs: &[&str],
) -> Option<&'a Path> {
    let changed: Vec<_> = diffs
        .iter()
        .flat_map(|diff| changed_files(diff))
        .filter(|file| !file.is_empty())
        .collect();
    denied.iter().map(PathBuf::as_path).find(|path| {
        let path = cwd.join(path);
        let relative = path.strip_prefix(cwd).unwrap_or(&path);
        let named = relative
            .to_str()
            .is_some_and(|name| !name.is_empty() && focus.contains(name));
        named && path.exists()
            || changed.iter().any(|file| {
                // The names start at the top of the working tree.
                path.ends_with(file)
                    && path
                        .ancestors()
                        .nth(Path::new(file).components().count())
                        .is_some_and(|top| cwd.starts_with(top))
            })
    })
}

/// The files that a captured diff names, tracked and untracked, without those
/// that no reviewer gets to see because of their names.
fn changed_files(diff: &str) -> impl Iterator<Item = &str> {
    let files = diff.lines().filter_map(|line| {
        if let Some(names) = line.strip_prefix("diff --git ") {
            names.rsplit_once(" b/").map(|(_, name)| name)
        } else {
            let name = line.strip_prefix('"')?;
            name.split_once('"').map(|(name, _)| name)
        }
    });
    files.filter(|file| !private_name(file.rsplit('/').next().unwrap_or_default()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_denied_file_counts_when_the_review_needed_it() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path().join("crate");
        std::fs::create_dir_all(cwd.join("docs")).unwrap();
        std::fs::write(cwd.join("docs/plan.md"), "").unwrap();
        let diff = "diff --git a/crate/src/a.rs b/crate/src/a.rs\n+x\n\nUntracked paths\n\"crate/new.rs\"\n";
        let needed =
            |path: &str, focus: &str| needed(&[path.into()], &cwd, focus, &[diff]).is_some();
        let absolute = |path: &str| cwd.join(path).to_str().unwrap().to_owned();
        assert!(needed(&absolute("src/a.rs"), ""));
        assert!(needed(&absolute("new.rs"), ""));
        assert!(needed("src/a.rs", ""));
        assert!(!needed(&absolute("src/b.rs"), ""));
        assert!(!needed("/other/crate/src/a.rs", ""));
        assert!(needed(
            &absolute("docs/plan.md"),
            "Compare with docs/plan.md."
        ));
        assert!(!needed(&absolute("docs/plan.md"), "Compare with the plan."));
        assert!(!needed(
            &absolute("docs/gone.md"),
            "Compare with docs/gone.md."
        ));
        assert!(!needed(&absolute(""), "Everything"));
    }

    #[test]
    fn a_private_file_counts_only_when_the_focus_names_it() {
        const WITHHELD: &str = "[contents withheld]";
        let dir = tempfile::tempdir().unwrap();
        let diff = format!(
            "diff --git a/id.pem b/id.pem\n{WITHHELD}\ndiff --git a/a.rs b/a.rs\n{WITHHELD}\n\nUntracked paths\n\".env\" {WITHHELD}\n"
        );
        std::fs::write(dir.path().join(".env"), "").unwrap();
        for (path, focus, expected) in [
            ("id.pem", "", false),
            (".env", "", false),
            (".env", "Check .env", true),
            // A deny rule of the user withholds this one.
            ("a.rs", "", true),
        ] {
            let path = [path.into()];
            let needed = needed(&path, dir.path(), focus, &[&diff]);
            assert_eq!(needed.is_some(), expected);
        }
    }

    #[test]
    fn a_review_without_working_commands_is_partial() {
        for (level, commands, expected) in [
            ("full", "ran", Level::Full),
            ("full", "none_tried", Level::Full),
            ("full", "none_could_run", Level::Partial),
            ("none", "none_could_run", Level::None),
        ] {
            let value = serde_json::json!({
                "level":level, "reason":"Read all files.", "commands":commands
            });
            let coverage = Coverage::parse(&value).unwrap();
            assert_eq!(coverage.level, expected);
            let reason = match commands {
                "none_could_run" => "The reviewer's commands could not run. Read all files.",
                _ => "Read all files.",
            };
            assert_eq!(coverage.reason.as_deref(), Some(reason));
        }
    }

    #[test]
    fn seguimi_only_lowers_coverage() {
        let said = |level| Coverage {
            level,
            reason: Some("said".into()),
        };
        for (level, denied, expected) in [
            (Level::Full, None, Level::Full),
            (Level::Full, Some("a.rs"), Level::Partial),
            (Level::Unknown, Some("a.rs"), Level::Partial),
            (Level::None, Some("a.rs"), Level::None),
        ] {
            assert_eq!(said(level).checked(false, denied).level, expected);
        }
        assert_eq!(said(Level::Full).checked(true, None).level, Level::None);
        let kept = said(Level::Partial).checked(false, Some("a.rs"));
        assert_eq!(kept.reason.as_deref(), Some("said"));
    }
}
