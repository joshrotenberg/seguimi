//! `seguimi plugin install`, with a fake `claude` and a temporary HOME.

mod common;

use std::{fs, path::Path};

use common::Machine;
use serde_json::Value;

fn with_claude() -> Machine {
    let machine = Machine::new();
    let fake = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fakes/claude");
    fs::copy(fake, machine.bin().join("claude")).unwrap();
    machine
}

fn package(machine: &Machine) -> std::path::PathBuf {
    machine
        .dir
        .path()
        .join(".local/share/seguimi/plugin/claude")
}

fn json(path: &Path) -> Value {
    serde_json::from_slice(&fs::read(path).unwrap()).unwrap()
}

#[test]
fn install_writes_the_package_and_registers_it() {
    let machine = with_claude();
    let output = machine.seguimi(&["plugin", "install"]);
    assert!(output.status.success(), "{output:?}");
    let said = String::from_utf8(output.stdout).unwrap();
    assert!(said.contains("database ready at"), "{said}");
    assert!(said.ends_with("claude: installed. Restart open sessions to load it.\n"));

    let root = package(&machine);
    let binary = env!("CARGO_BIN_EXE_seguimi");
    let hooks = json(&root.join("seguimi/hooks/hooks.json"));
    let events: Vec<&String> = hooks["hooks"].as_object().unwrap().keys().collect();
    assert_eq!(events, ["SessionStart", "UserPromptSubmit", "Stop"]);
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

    let calls = fs::read_to_string(machine.dir.path().join("claude-calls")).unwrap();
    assert_eq!(
        calls,
        format!(
            "plugin marketplace add {}\nplugin install seguimi@seguimi-local\nplugin update seguimi@seguimi-local\n",
            root.display()
        )
    );

    // A second install changes nothing but runs the same commands.
    assert!(machine.seguimi(&["plugin", "install"]).status.success());
    assert_eq!(
        json(&root.join("seguimi/.claude-plugin/plugin.json"))["version"],
        version
    );
}

#[test]
fn install_says_what_stopped_it() {
    // No claude on PATH: the database and the package are there, and the
    // command fails with one line.
    let machine = Machine::new();
    let output = machine.seguimi(&["plugin", "install"]);
    assert_eq!(output.status.code(), Some(1));
    assert_eq!(
        String::from_utf8(output.stderr).unwrap(),
        "seguimi: the claude CLI is not on PATH, so the plugin is not registered.\n"
    );
    assert!(package(&machine).join("seguimi/hooks/hooks.json").exists());
    assert!(!machine.dir.path().join("claude-calls").exists());

    // A host command that fails.
    let machine = with_claude();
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
        let machine = with_claude();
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
