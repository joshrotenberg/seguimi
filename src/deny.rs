//! The Claude deny rules that a reviewer takes over, and the files they block.

use std::{borrow::Cow, collections::HashSet, io::Read, path::Path};

use serde_json::Value;

use crate::{
    Result,
    reviewer::{claude_path_pattern, literal_and_canonical},
};

const RULE_LIMIT: usize = 1024;

pub struct ImportedRules {
    pub rules: Vec<String>,
    pub warnings: Vec<String>,
}

impl ImportedRules {
    /// Reads the rules of the user and of both directories. A session that moved
    /// to `cwd` is still bound by the rules of the directory it started in.
    pub fn read(cwd: &Path, started_in: &Path, claude_home: &Path) -> Result<Self> {
        let mut rules = Vec::new();
        let mut warnings = Vec::new();
        // Bytes after rewriting, bytes in the source and rules, for the first
        // directory and for the one a session moved to. Preserve source limits and
        // fail if rewriting makes accepted rules too large.
        let mut limits = [(64 * 1024_usize, 64 * 1024_usize, 500); 2];
        let mut sources = vec![(
            "user settings.json",
            claude_home.join("settings.json"),
            claude_home,
            false,
        )];
        let moved = cwd != started_in;
        let resolved_cwd = cwd.canonicalize().unwrap_or_else(|_| cwd.to_owned());
        let projects = [Some((started_in, false)), moved.then_some((cwd, true))];
        for (root, new) in projects.into_iter().flatten() {
            for (label, name) in [
                ("project settings.json", ".claude/settings.json"),
                ("project settings.local.json", ".claude/settings.local.json"),
            ] {
                sources.push((label, root.join(name), root, new));
            }
        }
        for (label, path, root, new) in sources {
            let (budget, source_budget, remaining) = &mut limits[usize::from(new)];
            let settings = match read_settings(&path) {
                Ok(settings) => settings.unwrap_or_default(),
                Err(reason) => {
                    warnings.push(format!("Claude {label}: {reason}"));
                    continue;
                }
            };
            let mut invalid = false;
            let mut limited = false;
            let entries = settings
                .pointer("/permissions/deny")
                .and_then(Value::as_array);
            for entry in entries.into_iter().flatten() {
                let rule = match entry.as_str() {
                    Some(rule) => import(rule, root)?,
                    None => None,
                };
                let Some(rule) = rule else {
                    invalid = true;
                    continue;
                };
                let source_bytes = entry.to_string().len() + 1;
                if limited || *remaining == 0 || source_bytes > *source_budget {
                    limited = true;
                    continue;
                }
                let mut copies = Vec::new();
                // For the sandbox, which goes by resolved paths.
                copies.extend(absolute_copies(&rule, &resolved_cwd, false)?);
                if moved && !new {
                    for directory in literal_and_canonical(started_in) {
                        copies.extend(absolute_copies(&rule, &directory, true)?);
                    }
                }
                if copies
                    .iter()
                    .map(String::len)
                    .chain([rule.len()])
                    .any(|length| length > RULE_LIMIT)
                {
                    return Err(format!("Claude reviewer cannot run here. A deny rule from {label} exceeds {RULE_LIMIT} bytes after rewriting.").into());
                }
                let bytes = serde_json::to_string(&rule)?.len() + 1;
                *budget = budget.checked_sub(bytes).ok_or(
                    "Claude reviewer cannot run here. Imported deny rules exceed 64 KiB after rewriting.",
                )?;
                for rule in copies.into_iter().chain([rule.into_owned()]) {
                    if !rules.contains(&rule) {
                        rules.push(rule);
                    }
                }
                *remaining -= 1;
                *source_budget -= source_bytes;
            }
            let warning = match (invalid, limited) {
                (true, true) => {
                    "Invalid deny entries were ignored and deny rules exceeded the launch limit."
                }
                (true, false) => "Invalid deny entries were ignored.",
                (false, true) => "Deny rules exceeded the launch limit.",
                (false, false) => continue,
            };
            warnings.push(format!("Claude {label}: {warning}"));
        }
        Ok(Self { rules, warnings })
    }
}

/// The files that a reviewer may not read.
#[derive(Clone, Default)]
pub struct DeniedFiles {
    /// Absolute patterns, split into lowercase names.
    patterns: HashSet<Vec<String>>,
}

impl DeniedFiles {
    /// Used when the rules cannot be read.
    pub fn all() -> Self {
        Self {
            patterns: HashSet::from([Vec::new()]),
        }
    }

    pub fn new(rules: &[String], cwd: &Path) -> Result<Self> {
        let mut denied = Self::default();
        for rule in rules {
            if rule == "Read" {
                return Ok(Self::all());
            }
            let Some(("Read", pattern)) = file_rule(rule) else {
                continue;
            };
            if let Some(absolute) = pattern.strip_prefix('/') {
                denied.add(absolute);
            } else if let Some(path) = pattern.strip_prefix('~') {
                let home = std::env::home_dir().unwrap_or_default();
                denied.add(&format!("{}{path}", home.display()));
            } else {
                for copy in absolute_copies(rule, cwd, true)? {
                    if let Some((_, pattern)) = file_rule(&copy) {
                        denied.add(&pattern[1..]);
                    }
                }
            }
        }
        Ok(denied)
    }

    /// Adds an absolute pattern, also with the symbolic links before its first
    /// wildcard resolved, because Git names files by their resolved path.
    fn add(&mut self, pattern: &str) {
        for pattern in expand_braces(pattern) {
            self.add_expanded(&pattern);
        }
    }

    fn add_expanded(&mut self, pattern: &str) {
        let literal = pattern.find(['*', '?', '[', '\\']).unwrap_or(pattern.len());
        let literal = &pattern[..pattern[..literal].rfind('/').unwrap_or(0)];
        let resolved = Path::new(literal).ancestors().find_map(|known| {
            let rest = Path::new(literal).strip_prefix(known).ok()?;
            Some(known.canonicalize().ok()?.join(rest))
        });
        let resolved = resolved
            .filter(|resolved| resolved != Path::new(literal))
            .map(|resolved| format!("{}{}", resolved.display(), &pattern[literal.len()..]));
        for pattern in resolved.as_deref().into_iter().chain([pattern]) {
            let mut names: Vec<_> = names(pattern).map(str::to_lowercase).collect();
            while names.pop_if(|name| name == "**").is_some() {}
            self.patterns.insert(names);
        }
    }

    pub fn and(mut self, other: Self) -> Self {
        self.patterns.extend(other.patterns);
        self
    }

    pub fn is_empty(&self) -> bool {
        self.patterns.is_empty()
    }

    /// Whether a rule blocks `path` or a directory it is in. Case is ignored.
    pub fn contains(&self, path: &Path) -> bool {
        let path = path.to_string_lossy().to_lowercase();
        let path: Vec<_> = names(&path).collect();
        let mut reached = Vec::new();
        self.patterns.iter().any(|pattern| {
            start(&mut reached, path.len());
            for name in pattern {
                if name == "**" {
                    skip_any(&mut reached);
                } else {
                    take_one(&mut reached, |index| name_matches(name, path[index]));
                }
            }
            reached.contains(&true)
        })
    }
}

fn names(path: &str) -> impl Iterator<Item = &str> {
    path.split('/').filter(|name| !name.is_empty())
}

/// The pattern as it is and with every choice of `{a,b}`. A pattern with too
/// many choices covers the whole directory they are in.
fn expand_braces(pattern: &str) -> Vec<String> {
    const LIMIT: usize = 64;
    let mut patterns = vec![pattern.to_owned()];
    let mut pending = patterns.clone();
    while let Some(pattern) = pending.pop() {
        let Some((before, choices, after)) = first_braces(&pattern) else {
            patterns.push(pattern);
            continue;
        };
        if patterns.len() + pending.len() + choices.len() > LIMIT {
            patterns.push(before[..before.rfind('/').unwrap_or(0)].to_owned());
        } else {
            pending.extend(
                choices
                    .iter()
                    .map(|choice| [before, choice, after].concat()),
            );
        }
    }
    patterns
}

fn first_braces(pattern: &str) -> Option<(&str, Vec<&str>, &str)> {
    let mut choices = Vec::new();
    let (mut open, mut start, mut depth) = (0, 0, 0);
    let mut characters = pattern.char_indices();
    while let Some((index, next)) = characters.next() {
        match next {
            '\\' => drop(characters.next()),
            '{' => {
                depth += 1;
                if depth == 1 {
                    (open, start) = (index, index + 1);
                }
            }
            ',' if depth == 1 => {
                choices.push(&pattern[start..index]);
                start = index + 1;
            }
            '}' if depth == 1 => {
                choices.push(&pattern[start..index]);
                return Some((&pattern[..open], choices, &pattern[index + 1..]));
            }
            '}' if depth > 1 => depth -= 1,
            _ => {}
        }
    }
    None
}

/// Character classes match any character, so they can block too much.
fn name_matches(pattern: &str, name: &str) -> bool {
    if !pattern.contains(['*', '?', '[', '\\']) {
        return pattern == name;
    }
    let name: Vec<_> = name.chars().collect();
    let mut reached = Vec::new();
    start(&mut reached, name.len());
    let mut pattern = pattern.chars();
    while let Some(next) = pattern.next() {
        match next {
            '*' => skip_any(&mut reached),
            '?' => take_one(&mut reached, |_| true),
            '[' => {
                // A closing bracket that comes first is a member of the class.
                let members = pattern.as_str().trim_start_matches(['!', '^']);
                let end = members.char_indices().skip(1).find(|(_, c)| *c == ']');
                if let Some((end, _)) = end {
                    pattern = members[end + 1..].chars();
                    take_one(&mut reached, |_| true);
                } else {
                    take_one(&mut reached, |index| name[index] == '[');
                }
            }
            '\\' => {
                let escaped = pattern.next().unwrap_or('\\');
                take_one(&mut reached, |index| name[index] == escaped);
            }
            literal => take_one(&mut reached, |index| name[index] == literal),
        }
    }
    reached.last() == Some(&true)
}

/// `reached[n]` says whether the pattern so far can match the first `n` items.
fn start(reached: &mut Vec<bool>, length: usize) {
    reached.clear();
    reached.resize(length + 1, false);
    reached[0] = true;
}

fn take_one(reached: &mut [bool], matches: impl Fn(usize) -> bool) {
    for index in (1..reached.len()).rev() {
        reached[index] = reached[index - 1] && matches(index - 1);
    }
    reached[0] = false;
}

fn skip_any(reached: &mut [bool]) {
    for index in 1..reached.len() {
        reached[index] |= reached[index - 1];
    }
}

/// The tool and the pattern of a rule about reading files.
fn file_rule(rule: &str) -> Option<(&str, &str)> {
    let (name, pattern) = rule.strip_suffix(')')?.split_once('(')?;
    let pattern = pattern.trim_start_matches(|c: char| c.is_whitespace() || c == '\u{feff}');
    matches!(name, "Read" | "Glob" | "Grep").then_some((name, pattern))
}

/// Copies of a relative rule that protect the same paths in `root`. Claude
/// resolves a relative pattern in the reviewer's working directory, and its
/// sandbox applies a name on its own only at the top level there. `direct` adds
/// the copy that is not needed in the working directory.
fn absolute_copies(rule: &str, root: &Path, direct: bool) -> Result<Vec<String>> {
    let Some((name, mut pattern)) = file_rule(rule) else {
        return Ok(Vec::new());
    };
    if pattern.starts_with(['/', '~']) {
        return Ok(Vec::new());
    }
    let mut base = root;
    loop {
        if let Some(rest) = pattern.strip_prefix("./") {
            pattern = rest;
        } else if let Some(rest) = pattern.strip_prefix("../") {
            pattern = rest;
            base = base.parent().unwrap_or(base);
        } else {
            break;
        }
    }
    let path = claude_path_pattern(base)?;
    let path = path.trim_end_matches('/');
    let path = if path.is_empty() { "/" } else { path };
    let mut rules = Vec::new();
    if direct {
        rules.push(format!("{name}({path}/{pattern})"));
    }
    // A name on its own matches at any depth, and so do files in a directory of
    // that name.
    let file = pattern.trim_end_matches('/');
    if base == root && !file.is_empty() && !file.contains('/') {
        rules.push(format!("{name}({path}/**/{file})"));
        rules.push(format!("{name}({path}/**/{file}/**)"));
    }
    Ok(rules)
}

fn import<'a>(rule: &'a str, root: &Path) -> Result<Option<Cow<'a, str>>> {
    if !valid(rule) {
        return Ok(None);
    }
    if let Some((name, pattern)) = rule.split_once('(')
        && matches!(
            name,
            "Read" | "Edit" | "Glob" | "Grep" | "Write" | "NotebookEdit" | "MultiEdit"
        )
        && let Some(pattern) = pattern.strip_suffix(')')
    {
        let pattern = pattern.trim_start_matches(|c: char| c.is_whitespace() || c == '\u{feff}');
        // Claude also reads `./!path` as a negation.
        if pattern.trim_start_matches("./").starts_with('!') {
            return Ok(None);
        }
        if let Some(relative) = pattern
            .strip_prefix('/')
            .filter(|path| !path.starts_with('/'))
        {
            let root = claude_path_pattern(root)?;
            let separator = if root == "//" { "" } else { "/" };
            return Ok(Some(Cow::Owned(format!(
                "{name}({root}{separator}{relative})"
            ))));
        }
    }
    Ok(Some(Cow::Borrowed(rule)))
}

fn valid(rule: &str) -> bool {
    if rule.len() > RULE_LIMIT || rule.chars().any(char::is_control) {
        return false;
    }
    let (name, pattern) = match rule.split_once('(') {
        Some((name, pattern)) => (name, Some(pattern)),
        None => (rule, None),
    };
    let valid_name = if let Some(name) = name.strip_prefix("mcp__") {
        !name.is_empty()
            && name
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b"_.-*".contains(&byte))
    } else {
        name.as_bytes().first().is_some_and(u8::is_ascii_alphabetic)
            && name
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
    };
    if !valid_name {
        return false;
    }
    let Some(pattern) = pattern else { return true };
    let mut depth = 1;
    for (index, byte) in pattern.bytes().enumerate() {
        match byte {
            b'(' => depth += 1,
            b')' => {
                depth -= 1;
                if depth == 0 {
                    return index + 1 == pattern.len();
                }
            }
            _ => {}
        }
    }
    false
}

fn read_settings(path: &Path) -> std::result::Result<Option<Value>, &'static str> {
    const LIMIT: u64 = 1024 * 1024;
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NONBLOCK);
    }
    let Ok(file) = options.open(path) else {
        return Ok(None);
    };
    if !file.metadata().is_ok_and(|meta| meta.is_file()) {
        return Ok(None);
    }
    let mut bytes = Vec::new();
    if file.take(LIMIT + 1).read_to_end(&mut bytes).is_err() {
        return Ok(None);
    }
    if bytes.len() as u64 > LIMIT {
        return Err("exceeds 1 MiB. Deny rules ignored.");
    }
    serde_json::from_slice(&bytes)
        .map(Some)
        .map_err(|_| "invalid JSON. Deny rules ignored.")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn denied_files_follow_the_patterns_of_the_rules() {
        let cwd = Path::new("/nowhere/repo");
        let denied = |rule: &str, path: &str| {
            DeniedFiles::new(&[rule.to_owned()], cwd)
                .unwrap()
                .contains(Path::new(path))
        };
        for (rule, path) in [
            ("Read", "/anything"),
            ("Read(**)", "/nowhere/repo/a"),
            ("Read(notes.txt)", "/nowhere/repo/notes.txt"),
            ("Read(notes.txt)", "/nowhere/repo/a/b/Notes.TXT"),
            ("Read(private)", "/nowhere/repo/a/private/b/c"),
            ("Read(private/)", "/nowhere/repo/a/private/b"),
            ("Read(./a/**)", "/nowhere/repo/a/b/c"),
            ("Read(a/**/z.md)", "/nowhere/repo/a/z.md"),
            ("Read(a/**/z.md)", "/nowhere/repo/a/b/c/z.md"),
            ("Read(*.{pem,key})", "/nowhere/repo/a/b.key"),
            ("Read(./{a,b{c,d}}/**)", "/nowhere/repo/bd/x"),
            ("Read(a[{]b)", "/nowhere/repo/a{b"),
            ("Read(./a/{b/c,d}/x)", "/nowhere/repo/a/d/x"),
            ("Read(*.[mt][!a]?)", "/nowhere/repo/x.txt"),
            ("Read(a[]]b)", "/nowhere/repo/a]b"),
            ("Read(a\\*b)", "/nowhere/repo/a*b"),
            ("Read(../shared/**)", "/nowhere/shared/a"),
            ("Read(//nowhere/**/é?.txt)", "/nowhere/x/ÉÉ.txt"),
        ] {
            assert!(denied(rule, path), "{rule} {path}");
        }
        // Too many choices widen the rule instead of being dropped.
        let many = format!("Read(./a/{})", "{b,c}".repeat(7));
        assert!(denied(&many, "/nowhere/repo/a/bcbcbcb"));
        assert!(!denied(&many, "/nowhere/repo/b"));
        for (rule, path) in [
            ("Edit(notes.txt)", "/nowhere/repo/notes.txt"),
            ("Bash(cat:*)", "/nowhere/repo/notes.txt"),
            ("Read(notes.txt)", "/nowhere/repo/my-notes.txt"),
            ("Read(notes.txt)", "/nowhere/notes.txt"),
            ("Read(./a/**)", "/nowhere/repo/b/a/c"),
            ("Read(a/*.md)", "/nowhere/repo/a/b/c.md"),
            ("Read(*.{pem,key})", "/nowhere/repo/main.rs"),
            ("Read(./{a,b{c,d}}/**)", "/nowhere/repo/b/x"),
            ("Read(./a/{b/c,d}/x)", "/nowhere/repo/e/x"),
            ("Read(a\\*b)", "/nowhere/repo/axb"),
        ] {
            assert!(!denied(rule, path), "{rule} {path}");
        }
    }

    #[test]
    fn unquotable_deny_rule_root_fails_with_a_bounded_redacted_path() {
        let secret = "ghp_abcdefghijklmnopqrstuvwxyz123456";
        for character in ['(', ')', '[', ']', '{', '}', '*', '?', '\\', '\n'] {
            let root = format!("/project/{secret}/{character}/{}", "x".repeat(1024));
            let error = import("Read(/secrets/**)", Path::new(&root))
                .unwrap_err()
                .to_string();
            assert!(error.contains("Claude reviewer cannot run here"), "{error}");
            assert!(error.contains(&format!("{character:?}")), "{error}");
            assert!(error.contains("/project/[redacted:github]"), "{error}");
            assert!(!error.contains(secret));
            assert!(error.len() < 640);
        }
    }
}
