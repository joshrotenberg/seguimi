//! `seguimi plugin install`, with a fake `claude` and a temporary HOME.

mod common;

use std::{fs, path::Path};

use common::Machine;
use serde_json::Value;

fn with_claude() -> Machine {
    Machine::new().with_claude()
}

/// A machine with only the fake `claude` on PATH.
fn claude_only() -> Machine {
    let machine = with_claude();
    fs::remove_file(machine.bin().join("codex")).unwrap();
    machine
}

fn package(machine: &Machine) -> std::path::PathBuf {
    root(machine, "claude")
}

fn root(machine: &Machine, host: &str) -> std::path::PathBuf {
    machine
        .dir
        .path()
        .join(".local/share/seguimi/plugin")
        .join(host)
}

fn json(path: &Path) -> Value {
    serde_json::from_slice(&fs::read(path).unwrap()).unwrap()
}

fn calls(machine: &Machine, host: &str) -> String {
    fs::read_to_string(machine.dir.path().join(format!("{host}-calls"))).unwrap_or_default()
}

#[test]
fn install_writes_the_package_and_registers_it() {
    let machine = claude_only();
    let output = machine.seguimi(&["plugin", "install"]);
    assert!(output.status.success(), "{output:?}");
    let said = String::from_utf8(output.stdout).unwrap();
    assert!(said.contains("database ready at"), "{said}");
    assert!(said.ends_with("claude: installed. Restart open sessions to load it.\n"));

    let root = package(&machine);
    let binary = env!("CARGO_BIN_EXE_seguimi");
    let hooks = json(&root.join("seguimi/hooks/hooks.json"));
    let events: Vec<&String> = hooks["hooks"].as_object().unwrap().keys().collect();
    assert_eq!(
        events,
        ["SessionStart", "UserPromptSubmit", "PostToolUse", "Stop"]
    );
    for event in events {
        let hook = &hooks["hooks"][event][0]["hooks"][0];
        assert_eq!(hook["type"], "command");
        assert_eq!(
            hook["command"],
            format!("exec '{binary}' hook --provider claude")
        );
        assert_eq!(hook["timeout"], 3);
    }
    let mcp = json(&root.join("seguimi/.mcp.json"));
    assert_eq!(mcp["mcpServers"]["seguimi"]["command"], binary);
    assert_eq!(
        mcp["mcpServers"]["seguimi"]["args"],
        serde_json::json!(["mcp"])
    );
    let manifest = json(&root.join("seguimi/.claude-plugin/plugin.json"));
    assert_eq!(manifest["name"], "seguimi");
    let version = manifest["version"].as_str().unwrap();
    assert!(version.starts_with(concat!(env!("CARGO_PKG_VERSION"), "+")));
    let marketplace = json(&root.join(".claude-plugin/marketplace.json"));
    assert_eq!(marketplace["name"], "seguimi-local");
    assert_eq!(marketplace["plugins"][0]["source"], "./seguimi");
    let skill = fs::read_to_string(root.join("seguimi/skills/seguimi/SKILL.md")).unwrap();
    assert!(skill.starts_with("---\nname: seguimi\n"), "{skill}");

    assert_eq!(
        calls(&machine, "claude"),
        format!(
            "plugin marketplace add {}\nplugin install seguimi@seguimi-local\nplugin update seguimi@seguimi-local\n",
            root.display()
        )
    );
    assert_eq!(calls(&machine, "codex"), "");

    // A second install changes nothing but runs the same commands.
    assert!(machine.seguimi(&["plugin", "install"]).status.success());
    assert_eq!(
        json(&root.join("seguimi/.claude-plugin/plugin.json"))["version"],
        version
    );
}

#[test]
fn install_sets_up_codex_too() {
    let machine = with_claude();
    let output = machine.seguimi(&["plugin", "install"]);
    assert!(output.status.success(), "{output:?}");
    let said = String::from_utf8(output.stdout).unwrap();
    assert!(said.contains("claude: installed."), "{said}");
    assert!(
        said.ends_with(
            "codex: installed. Accept its hooks when Codex asks, then restart open sessions. seguimi doctor checks them.\n"
        ),
        "{said}"
    );
    // Install leaves Codex's config.toml alone: a table there with only the
    // approval mode makes Codex reject the file.
    assert!(!machine.dir.path().join(".codex/config.toml").exists());
    let codex = root(&machine, "codex");
    let binary = env!("CARGO_BIN_EXE_seguimi");
    let hooks = json(&codex.join("seguimi/hooks/hooks.json"));
    assert_eq!(
        hooks["hooks"]["Stop"][0]["hooks"][0]["command"],
        format!("exec '{binary}' hook --provider codex")
    );
    let mcp = json(&codex.join("seguimi/.mcp.json"));
    assert_eq!(
        mcp["mcpServers"]["seguimi"]["default_tools_approval_mode"],
        "approve"
    );
    let claude_mcp = json(&package(&machine).join("seguimi/.mcp.json"));
    assert!(
        claude_mcp["mcpServers"]["seguimi"]
            .get("default_tools_approval_mode")
            .is_none()
    );
    let manifest = json(&codex.join("seguimi/.codex-plugin/plugin.json"));
    assert_eq!(manifest["hooks"], "./hooks/hooks.json");
    assert_eq!(manifest["mcpServers"], "./.mcp.json");
    assert_eq!(manifest["skills"], "./skills/");
    let marketplace = json(&codex.join(".agents/plugins/marketplace.json"));
    assert_eq!(marketplace["plugins"][0]["source"]["path"], "./seguimi");
    assert!(codex.join("seguimi/skills/seguimi/SKILL.md").exists());
    assert_eq!(
        calls(&machine, "codex"),
        format!(
            "plugin marketplace add {}\nplugin add seguimi@seguimi-local\n",
            codex.display()
        )
    );
    // The two packages differ, so their versions do too.
    assert_ne!(
        json(&package(&machine).join("seguimi/.claude-plugin/plugin.json"))["version"],
        manifest["version"]
    );

    // One host only.
    let machine = with_claude();
    let output = machine.seguimi(&["plugin", "install", "--host", "codex"]);
    assert!(output.status.success(), "{output:?}");
    assert_eq!(calls(&machine, "claude"), "");
    assert!(!package(&machine).exists());
}

#[test]
fn uninstall_and_status() {
    let machine = with_claude();
    assert!(machine.seguimi(&["plugin", "install"]).status.success());
    // What the hosts record when they install it.
    let home = machine.dir.path();
    fs::create_dir_all(home.join(".claude/plugins")).unwrap();
    let version =
        json(&package(&machine).join("seguimi/.claude-plugin/plugin.json"))["version"].clone();
    fs::write(
        home.join(".claude/plugins/installed_plugins.json"),
        serde_json::json!({"plugins": {"seguimi@seguimi-local": [{"version": version}]}})
            .to_string(),
    )
    .unwrap();
    fs::create_dir_all(home.join(".codex")).unwrap();
    fs::write(
        home.join(".codex/config.toml"),
        "[plugins.\"seguimi@seguimi-local\"]\nenabled = true\n",
    )
    .unwrap();
    let output = machine.seguimi(&["plugin", "status"]);
    assert!(output.status.success(), "{output:?}");
    let said = String::from_utf8(output.stdout).unwrap();
    let lines: Vec<&str> = said.lines().collect();
    assert_eq!(lines[0], env!("CARGO_BIN_EXE_seguimi"));
    assert_eq!(
        lines[1],
        format!(
            "ok   claude plugin: {}, this build",
            version.as_str().unwrap()
        )
    );
    assert!(
        lines[2].starts_with("ok   codex plugin: enabled, package "),
        "{said}"
    );
    assert!(
        lines[3].starts_with("warn codex hooks: not trusted: "),
        "{said}"
    );
    let status: Value =
        serde_json::from_slice(&machine.seguimi(&["plugin", "status", "--json"]).stdout).unwrap();
    assert_eq!(status["checks"][0]["level"], "ok");

    let output = machine.seguimi(&["plugin", "uninstall"]);
    assert!(output.status.success(), "{output:?}");
    assert_eq!(
        String::from_utf8(output.stdout).unwrap(),
        "claude: removed. The database and settings stay.\ncodex: removed. The database and settings stay.\n"
    );
    assert!(calls(&machine, "claude").ends_with(
        "plugin uninstall seguimi@seguimi-local\nplugin marketplace remove seguimi-local\n"
    ));
    assert!(calls(&machine, "codex").ends_with(
        "plugin remove seguimi@seguimi-local\nplugin marketplace remove seguimi-local\n"
    ));
    assert!(!package(&machine).exists());
    assert!(!root(&machine, "codex").exists());
    assert_eq!(
        fs::read_to_string(home.join(".codex/config.toml")).unwrap(),
        "[plugins.\"seguimi@seguimi-local\"]\nenabled = true\n"
    );
}

#[test]
fn install_says_what_stopped_it() {
    // No host CLI on PATH: the database is there, and the command fails with
    // one line.
    let machine = Machine::new();
    fs::remove_file(machine.bin().join("codex")).unwrap();
    let output = machine.seguimi(&["plugin", "install"]);
    assert_eq!(output.status.code(), Some(1));
    assert_eq!(
        String::from_utf8(output.stderr).unwrap(),
        "seguimi: neither the claude nor the codex CLI is on PATH, so no plugin is registered.\n"
    );
    // A host that is named and missing: its package is written.
    let output = machine.seguimi(&["plugin", "install", "--host", "claude"]);
    assert_eq!(output.status.code(), Some(1));
    assert_eq!(
        String::from_utf8(output.stderr).unwrap(),
        "seguimi: the claude CLI is not on PATH, so the plugin is not registered.\n"
    );
    assert!(package(&machine).join("seguimi/hooks/hooks.json").exists());
    // Without registration, both packages are written.
    assert!(
        machine
            .seguimi(&["plugin", "install", "--no-register"])
            .status
            .success()
    );
    assert!(root(&machine, "codex").join("seguimi/.mcp.json").exists());

    // A host command that fails.
    let machine = claude_only();
    fs::write(
        machine.dir.path().join("claude-fail"),
        "Marketplace is broken\nmore\n",
    )
    .unwrap();
    let output = machine.seguimi(&["plugin", "install"]);
    assert_eq!(output.status.code(), Some(1));
    let error = String::from_utf8(output.stderr).unwrap();
    assert!(
        error.starts_with("seguimi: claude plugin marketplace add "),
        "{error}"
    );
    assert!(
        error.ends_with(" failed: Marketplace is broken\n"),
        "{error}"
    );

    // Codex prints warnings before its error.
    let machine = with_claude();
    fs::write(
        machine.dir.path().join("codex-fail"),
        "WARNING: proceeding\nError: failed to resolve CODEX_HOME\n",
    )
    .unwrap();
    let output = machine.seguimi(&["plugin", "install", "--host", "codex"]);
    assert_eq!(output.status.code(), Some(1));
    let error = String::from_utf8(output.stderr).unwrap();
    assert!(
        error.ends_with(" failed: Error: failed to resolve CODEX_HOME\n"),
        "{error}"
    );
}

#[test]
fn install_refuses_a_setup_made_by_hand() {
    for (file, content) in [
        (
            ".claude/settings.json",
            r#"{"hooks":{"Stop":[{"hooks":[{"type":"command","command":"exec '/opt/seguimi' hook --provider claude"}]}]}}"#,
        ),
        (
            ".claude.json",
            r#"{"mcpServers":{"seguimi":{"command":"/opt/bin/seguimi","args":["mcp"]}}}"#,
        ),
    ] {
        let machine = claude_only();
        let path = machine.dir.path().join(file);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, content).unwrap();
        let output = machine.seguimi(&["plugin", "install"]);
        assert_eq!(output.status.code(), Some(1), "{file}");
        let error = String::from_utf8(output.stderr).unwrap();
        assert!(error.contains("already set up by hand in"), "{error}");
        assert!(error.contains(file), "{error}");
        assert!(!machine.dir.path().join("claude-calls").exists());
        // Without registration there is nothing to run twice.
        assert!(
            machine
                .seguimi(&["plugin", "install", "--no-register"])
                .status
                .success()
        );
        assert!(package(&machine).join("seguimi/.mcp.json").exists());
    }

    // Other hooks and servers are not seguimi's.
    let machine = with_claude();
    fs::create_dir_all(machine.dir.path().join(".claude")).unwrap();
    fs::write(
        machine.dir.path().join(".claude/settings.json"),
        r#"{"hooks":{"Stop":[{"hooks":[{"type":"command","command":"say done"}]}]}}"#,
    )
    .unwrap();
    fs::write(
        machine.dir.path().join(".claude.json"),
        r#"{"mcpServers":{"other":{"command":"/opt/bin/other","args":["mcp"]}}}"#,
    )
    .unwrap();
    assert!(machine.seguimi(&["plugin", "install"]).status.success());
}

#[test]
fn install_refuses_a_codex_setup_made_by_hand() {
    for (file, content) in [
        (
            ".codex/hooks.json",
            r#"{"hooks":{"Stop":[{"hooks":[{"type":"command","command":"/opt/bin/seguimi hook --provider codex"}]}]}}"#,
        ),
        (
            ".codex/config.toml",
            "[mcp_servers.seguimi]\ncommand = \"/opt/bin/seguimi\"\nargs = [\"mcp\"]\n",
        ),
    ] {
        let machine = with_claude();
        let path = machine.dir.path().join(file);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, content).unwrap();
        let output = machine.seguimi(&["plugin", "install"]);
        assert_eq!(output.status.code(), Some(1), "{file}");
        let error = String::from_utf8(output.stderr).unwrap();
        assert!(error.contains("already set up by hand in"), "{error}");
        assert!(error.contains(file), "{error}");
        assert_eq!(calls(&machine, "codex"), "");
    }
    // An entry that only sets the approval mode of the plugin's server is
    // not a setup.
    let machine = with_claude();
    fs::create_dir_all(machine.dir.path().join(".codex")).unwrap();
    fs::write(
        machine.dir.path().join(".codex/config.toml"),
        "[mcp_servers.seguimi]\ndefault_tools_approval_mode = \"approve\"\n",
    )
    .unwrap();
    assert!(machine.seguimi(&["plugin", "install"]).status.success());
    // Codex rejects that table, and status says so.
    let said = String::from_utf8(machine.seguimi(&["plugin", "status"]).stdout).unwrap();
    assert!(
        said.contains("FAIL codex tools: config.toml has [mcp_servers.seguimi] without a command"),
        "{said}"
    );
}
