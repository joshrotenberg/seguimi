//! The bundled guides. The plugin, `seguimi skills` and MCP resources share them.

use clap::Subcommand;

use crate::Result;

/// The overview that the plugin installs. It points to the guides.
pub const OVERVIEW: &str = include_str!("../skills/seguimi.md");

pub const GUIDES: [(&str, &str); 3] = [
    ("setup", include_str!("../skills/setup.md")),
    ("patterns", include_str!("../skills/patterns.md")),
    ("items", include_str!("../skills/items.md")),
];

#[derive(Subcommand)]
pub enum SkillsCommand {
    /// List the guides.
    List,
    /// Print one guide.
    Show { name: String },
}

pub fn description(text: &str) -> &str {
    text.lines()
        .find_map(|line| line.strip_prefix("description: "))
        .unwrap_or_default()
}

pub fn run(command: SkillsCommand) -> Result<()> {
    match command {
        SkillsCommand::List => {
            for (name, text) in GUIDES {
                println!("{name}\t{}", description(text));
            }
        }
        SkillsCommand::Show { name } => {
            let (_, text) = GUIDES
                .iter()
                .find(|(guide, _)| *guide == name || (*guide == "items" && name == "findings"))
                .ok_or_else(|| format!("unknown guide {name}. Run seguimi skills list."))?;
            print!("{text}");
        }
    }
    Ok(())
}
