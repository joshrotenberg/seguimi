//! Hook events of the driven session, as the run's recorder hook appended
//! them: one JSON object a line.

use std::{
    fs::OpenOptions,
    io::{Read, Write},
    path::Path,
};

use serde_json::Value;

use crate::Result;

/// Reads a hook payload from stdin and appends it to `file` as one line.
/// Prints nothing, so the host adds nothing to the session.
pub fn record(file: &Path) -> Result<()> {
    let mut payload = String::new();
    std::io::stdin().read_to_string(&mut payload)?;
    let line = match serde_json::from_str::<Value>(&payload) {
        Ok(value) => value.to_string(),
        Err(_) => serde_json::json!({ "unparsed": payload }).to_string(),
    };
    let mut out = OpenOptions::new().create(true).append(true).open(file)?;
    out.write_all(format!("{line}\n").as_bytes())?;
    Ok(())
}

pub fn read(file: &Path) -> Vec<Value> {
    std::fs::read_to_string(file)
        .unwrap_or_default()
        .lines()
        .filter_map(|line| serde_json::from_str(line).ok())
        .collect()
}

/// How many events of `name` (such as `Stop`) are in the file.
pub fn count(file: &Path, name: &str) -> usize {
    read(file)
        .iter()
        .filter(|event| event["hook_event_name"] == name)
        .count()
}

#[cfg(test)]
mod tests {
    #[test]
    fn counts_events_by_name() {
        let dir = std::env::temp_dir().join(format!("sgh-events-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("events.jsonl");
        std::fs::write(
            &file,
            "{\"hook_event_name\":\"Stop\"}\nnot json\n{\"hook_event_name\":\"UserPromptSubmit\"}\n{\"hook_event_name\":\"Stop\"}\n",
        )
        .unwrap();
        assert_eq!(super::count(&file, "Stop"), 2);
        assert_eq!(super::count(&file, "SessionStart"), 0);
        std::fs::remove_dir_all(dir).unwrap();
    }
}
