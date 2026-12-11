//! Changes in a Git workspace since a follower's checkpoint.

use std::{fs, path::Path};

use sha2::{Digest, Sha256};

use crate::git;

/// Files that are never shown to a reviewer, by name. The reviewer's own
/// rules keep it from reading them too.
const WITHHELD: [&str; 11] = [
    "**/.env",
    "**/.env.*",
    "**/.envrc",
    "**/*key*.pem",
    "**/*.key",
    "**/*.p12",
    "**/*.pfx",
    "**/*.kdbx",
    "**/id_rsa*",
    "**/id_ecdsa*",
    "**/id_ed25519*",
];

const MAX_NEW_FILES: usize = 20;
const MAX_NEW_FILE_BYTES: u64 = 64 * 1024;

fn pathspec() -> Vec<String> {
    let mut spec = vec!["--".to_owned(), ".".to_owned()];
    spec.extend(WITHHELD.map(|pattern| format!(":(exclude,glob){pattern}")));
    spec
}

fn run(root: &Path, args: &[&str]) -> Option<Vec<u8>> {
    let spec = pathspec();
    let args: Vec<&str> = args
        .iter()
        .copied()
        .chain(spec.iter().map(String::as_str))
        .collect();
    git::run(root, &args)
}

fn untracked(root: &Path) -> Vec<String> {
    run(root, &["ls-files", "--others", "--exclude-standard", "-z"])
        .unwrap_or_default()
        .split(|byte| *byte == 0)
        .filter(|name| !name.is_empty())
        .filter_map(|name| String::from_utf8(name.to_vec()).ok())
        .collect()
}

/// Where a workspace stands: its commit, and a hash that changes when the
/// working tree does.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct State {
    pub head: Option<String>,
    pub dirty_hash: String,
}

pub fn state(root: &Path) -> State {
    let head = git::head(root);
    let mut hash = Sha256::new();
    if head.is_some() {
        hash.update(
            run(root, &["diff", "--no-ext-diff", "--no-textconv", "HEAD"]).unwrap_or_default(),
        );
    }
    for name in untracked(root) {
        // Content is not read here. Size and time change when it does.
        let (size, modified) = fs::metadata(root.join(&name))
            .map(|file| (file.len(), file.modified().ok()))
            .unwrap_or_default();
        hash.update(format!("\0{name}\0{size}\0{modified:?}"));
    }
    let dirty_hash = hash.finalize()[..16]
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    State { head, dirty_hash }
}

fn commit(text: &str) -> bool {
    (7..=64).contains(&text.len()) && text.bytes().all(|byte| byte.is_ascii_hexdigit())
}

fn text(bytes: Option<Vec<u8>>) -> String {
    String::from_utf8_lossy(&bytes.unwrap_or_default()).into_owned()
}

/// Commits after `checkpoint`, the diff from it to the working tree, and new
/// files. `None` when there is nothing to show.
pub fn since(root: &Path, checkpoint: Option<&str>) -> Option<String> {
    let head = git::head(root);
    // A checkpoint that is gone, after a rewrite of history, falls back to HEAD.
    let base = checkpoint
        .filter(|base| commit(base))
        .filter(|base| git::run(root, &["cat-file", "-e", &format!("{base}^{{commit}}")]).is_some())
        .or(head.as_deref());
    let mut out = String::new();
    if let Some(base) = base {
        if head.as_deref() != Some(base) {
            let log = text(git::run(
                root,
                &[
                    "log",
                    "--oneline",
                    "--no-decorate",
                    "-n",
                    "20",
                    &format!("{base}..HEAD"),
                ],
            ));
            if !log.is_empty() {
                out.push_str(&format!("Commits since the last review:\n{log}\n"));
            }
        }
        let stat = text(run(
            root,
            &["diff", "--stat=120", "--no-ext-diff", "--no-textconv", base],
        ));
        let diff = text(run(
            root,
            &["diff", "--no-color", "--no-ext-diff", "--no-textconv", base],
        ));
        if !diff.is_empty() {
            out.push_str(&format!("{stat}\n{diff}\n"));
        }
    }
    let new = untracked(root);
    for (index, name) in new.iter().enumerate() {
        let path = root.join(name);
        let content = (index < MAX_NEW_FILES)
            .then(|| fs::metadata(&path).ok())
            .flatten()
            .filter(|file| file.is_file() && file.len() <= MAX_NEW_FILE_BYTES)
            .and_then(|_| fs::read_to_string(&path).ok())
            .filter(|content| !content.contains('\0'));
        match content {
            Some(content) => out.push_str(&format!("New file {name}:\n{content}\n")),
            None => out.push_str(&format!("New file {name} (content not shown)\n")),
        }
    }
    (!out.is_empty()).then_some(out)
}
