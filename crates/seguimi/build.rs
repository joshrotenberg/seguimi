//! Records the source revision reported by `seguimi --version`, the
//! `followers` tool and the MCP server information.
//!
//! The script reruns on every Cargo invocation that builds this package, so
//! the revision and tree state are never cached from an earlier build. A build
//! without Git metadata still succeeds and reports an unknown revision.

#[path = "build/git_identity.rs"]
#[allow(dead_code)]
mod git_identity;

use std::{env, ffi::OsStr, path::PathBuf};

fn hex(value: &str) -> bool {
    (7..=64).contains(&value.len()) && value.bytes().all(|byte| byte.is_ascii_hexdigit())
}

fn main() {
    let manifest_dir =
        PathBuf::from(env::var_os("CARGO_MANIFEST_DIR").expect("Cargo sets CARGO_MANIFEST_DIR"));
    let out_dir = PathBuf::from(env::var_os("OUT_DIR").expect("Cargo sets OUT_DIR"));
    // A path that is never created counts as changed, so the script always reruns.
    if let Some(path) = out_dir.join("seguimi-build-never-created").to_str() {
        println!("cargo::rerun-if-changed={path}");
    }
    for name in ["SEGUIMI_BUILD_COMMIT", "GITHUB_SHA"] {
        println!("cargo::rerun-if-env-changed={name}");
    }

    // An explicit revision from the environment wins, for builds from an archive.
    let supplied = ["SEGUIMI_BUILD_COMMIT", "GITHUB_SHA"]
        .into_iter()
        .filter_map(|name| env::var(name).ok())
        .find(|value| hex(value));
    let (commit, tree) = match supplied {
        Some(commit) => (commit, "unknown"),
        None => {
            // The package is two levels below the root of the repository.
            let root = manifest_dir.join("../..");
            let identity = git_identity::probe(&root, OsStr::new("git"));
            match identity.revision.filter(|revision| hex(revision)) {
                Some(revision) => (revision, identity.tree.as_str()),
                None => (String::new(), "unknown"),
            }
        }
    };
    let short: String = commit.chars().take(12).collect();
    let label = if short.is_empty() {
        "unknown".to_owned()
    } else {
        format!("{short}, {tree}")
    };
    println!("cargo::rustc-env=SEGUIMI_BUILD_COMMIT={short}");
    println!("cargo::rustc-env=SEGUIMI_BUILD_TREE={tree}");
    println!("cargo::rustc-env=SEGUIMI_BUILD_LABEL={label}");
}
