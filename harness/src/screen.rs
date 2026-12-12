//! What the Claude Code screen shows. The screen guards input only: dialogs,
//! busy and idle. Turn ends and answers come from hook events.
//!
//! The strings are those of Claude Code 2.1.339. Re-capture them after an
//! upgrade.

/// One screen row: all of its text, and the text that is not dim. Ghost text
/// and placeholders are dim.
#[derive(Debug)]
pub struct Row {
    pub text: String,
    pub bright: String,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Screen {
    /// A dialog, named: trust, permission, onboarding or choice.
    Dialog(&'static str),
    Busy,
    /// The composer with no dialog and no sign of work. `draft` is the text
    /// in it that is not dim.
    Idle {
        draft: String,
    },
    Unknown,
}

const SPINNERS: [char; 7] = ['✳', '✻', '✶', '✢', '✽', '·', '*'];

pub fn classify(capture: &str) -> Screen {
    let rows = rows(capture);
    let rows: Vec<&Row> = rows
        .iter()
        .filter(|row| !row.text.trim().is_empty())
        .collect();
    let rows = &rows[rows.len().saturating_sub(20)..];
    let plain: Vec<String> = rows.iter().map(|row| unboxed(&row.text)).collect();

    if plain
        .iter()
        .any(|row| row.contains("Quick safety check") || row.contains("Yes, I trust this folder"))
    {
        return Screen::Dialog("trust");
    }
    if plain.iter().any(|row| row.starts_with("Do you want to"))
        && plain.iter().any(|row| unmarked(row).starts_with("1. Yes"))
    {
        return Screen::Dialog("permission");
    }
    if plain.iter().any(|row| {
        row.starts_with("Press Enter to continue") || row.contains("Choose the text style")
    }) {
        return Screen::Dialog("onboarding");
    }
    let composer = composer(rows);
    if choice(&plain, composer).is_some() {
        return Screen::Dialog("choice");
    }
    if plain.iter().any(|row| busy(row)) {
        return Screen::Busy;
    }
    match composer {
        Some(index) => {
            let draft = rows[index].bright.trim_start();
            let draft = draft.strip_prefix('❯').unwrap_or(draft).trim();
            Screen::Idle {
                draft: draft.to_owned(),
            }
        }
        None => Screen::Unknown,
    }
}

/// The composer row: `❯` in the first column, under a `─` rule.
fn composer(rows: &[&Row]) -> Option<usize> {
    (1..rows.len()).rev().find(|&index| {
        rows[index].text.starts_with('❯') && rows[index - 1].text.trim_start().starts_with('─')
    })
}

/// The last row with a selection marker and an option number, when another
/// numbered row is near: a choice list.
fn choice(plain: &[String], composer: Option<usize>) -> Option<usize> {
    let index = (0..plain.len()).rev().find(|&index| {
        Some(index) != composer
            && plain[index]
                .strip_prefix('❯')
                .is_some_and(|rest| numbered(rest.trim_start()))
    })?;
    let near = plain
        .iter()
        .enumerate()
        .any(|(other, row)| other != index && other.abs_diff(index) <= 5 && numbered(row));
    near.then_some(index)
}

fn numbered(row: &str) -> bool {
    let digits = row.chars().take_while(char::is_ascii_digit).count();
    digits > 0 && row[digits..].starts_with(". ")
}

fn unmarked(row: &str) -> &str {
    row.strip_prefix('❯').map_or(row, str::trim_start)
}

fn busy(row: &str) -> bool {
    let anchored = row.starts_with("esc to interrupt")
        || row.contains("· esc to interrupt")
        || row.contains("(esc to interrupt");
    let spinner = row.chars().next().is_some_and(|c| SPINNERS.contains(&c))
        && row.chars().nth(1) == Some(' ')
        && (row.contains('…') || row.ends_with("still running"));
    anchored || spinner
}

/// The row without box borders, trimmed.
fn unboxed(text: &str) -> String {
    text.trim_matches(|c: char| c.is_whitespace() || "│┃║".contains(c))
        .to_owned()
}

/// Splits a `capture-pane -e` capture into rows, tracking SGR dim.
pub fn rows(capture: &str) -> Vec<Row> {
    capture.lines().map(row).collect()
}

fn row(line: &str) -> Row {
    let mut text = String::new();
    let mut bright = String::new();
    let mut dim = false;
    let mut chars = line.chars().peekable();
    while let Some(c) = chars.next() {
        if c != '\u{1b}' {
            text.push(c);
            if !dim {
                bright.push(c);
            }
            continue;
        }
        match chars.next() {
            Some('[') => {
                let mut params = String::new();
                let mut end = None;
                for c in chars.by_ref() {
                    if ('\u{40}'..='\u{7e}').contains(&c) {
                        end = Some(c);
                        break;
                    }
                    params.push(c);
                }
                if end == Some('m') {
                    for code in params.split(';') {
                        match code {
                            "" | "0" | "22" => dim = false,
                            "2" => dim = true,
                            _ => {}
                        }
                    }
                }
            }
            Some(']') => {
                // OSC: up to BEL or ESC \.
                while let Some(c) = chars.next() {
                    if c == '\u{7}' {
                        break;
                    }
                    if c == '\u{1b}' && chars.peek() == Some(&'\\') {
                        chars.next();
                        break;
                    }
                }
            }
            _ => {}
        }
    }
    Row { text, bright }
}

#[cfg(test)]
mod tests {
    use super::*;

    const TRUST: &str = "\
────────────────────────────────────────
 Accessing workspace:
 /x/ws
 Quick safety check: Is this a project you created or one you trust? (Like your own code, a well-known open source project, or work from your team). If not, take a moment to review what's in this
 folder first.
 Claude Code'll be able to read, edit, and execute files here.
 Security guide
 ❯ No, exit
   Yes, I trust this folder
 Enter to confirm · Esc to cancel
";

    #[test]
    fn the_trust_dialog_is_a_dialog() {
        assert_eq!(classify(TRUST), Screen::Dialog("trust"));
    }

    #[test]
    fn an_empty_composer_with_ghost_text_is_idle_without_a_draft() {
        let screen = "● Done.\n\n────────\n❯ \u{1b}[2mTry \"fix lint errors\"\u{1b}[22m\n────────\n  ⏵⏵ accept edits on (shift+tab to cycle)\n";
        assert_eq!(
            classify(screen),
            Screen::Idle {
                draft: String::new()
            }
        );
        let screen = "────────\n❯ Rename it\n────────\n";
        assert_eq!(
            classify(screen),
            Screen::Idle {
                draft: "Rename it".into()
            }
        );
    }

    #[test]
    fn a_spinner_or_the_interrupt_footer_is_busy() {
        let spinner =
            "✻ Zigzagging… (5s · ↓ 138 tokens · thought for 1s)\n────────\n❯ \n────────\n";
        assert_eq!(classify(spinner), Screen::Busy);
        let footer = "────────\n❯ \n────────\n  ⏸ manual mode on · esc to interrupt\n";
        assert_eq!(classify(footer), Screen::Busy);
        let done = "✻ Brewed for 6s · done 7:03 AM\n────────\n❯ \n────────\n";
        assert_eq!(
            classify(done),
            Screen::Idle {
                draft: String::new()
            }
        );
    }

    #[test]
    fn a_permission_prompt_and_a_choice_list_are_dialogs() {
        let permission = " Bash command\n   rm -rf x\n Do you want to proceed?\n ❯ 1. Yes\n   2. No\n Esc to cancel\n";
        assert_eq!(classify(permission), Screen::Dialog("permission"));
        let choice = "❯ 1. Switch model\n  2. Keep\n";
        assert_eq!(classify(choice), Screen::Dialog("choice"));
    }

    #[test]
    fn nothing_known_is_unknown() {
        assert_eq!(classify("loading\n"), Screen::Unknown);
    }
}
