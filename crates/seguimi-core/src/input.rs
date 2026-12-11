//! What a reviewer gets: the changes and the activity since the last review.
//! Every part is redacted first and cut second, and a cut is marked.

pub mod changes;
pub mod redact;
pub mod transcript;

use crate::text::head;

/// Keeps the start of `text`. The mark tells the reviewer not to report
/// anything as missing from the part.
pub fn keep_start(text: &str, limit: usize) -> String {
    if text.len() <= limit {
        return text.to_owned();
    }
    let kept = head(text, limit);
    format!(
        "{kept}\n[cut here: {} more bytes are not shown]\n",
        text.len() - kept.len()
    )
}

/// Keeps the newest lines that fit in `limit` bytes.
pub fn keep_newest(lines: &[String], limit: usize) -> String {
    let mut size = 0;
    let mut first = lines.len();
    for (index, line) in lines.iter().enumerate().rev() {
        size += line.len() + 1;
        if size > limit {
            break;
        }
        first = index;
    }
    let mut text = String::new();
    if first > 0 {
        text.push_str(&format!(
            "[cut here: {first} older entries are not shown]\n"
        ));
    }
    for line in &lines[first..] {
        text.push_str(line);
        text.push('\n');
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cuts_are_marked() {
        assert_eq!(keep_start("short", 10), "short");
        assert_eq!(
            keep_start("0123456789", 4),
            "0123\n[cut here: 6 more bytes are not shown]\n"
        );
        let lines: Vec<String> = ["one", "two", "three"].map(str::to_owned).into();
        assert_eq!(keep_newest(&lines, 100), "one\ntwo\nthree\n");
        assert_eq!(
            keep_newest(&lines, 10),
            "[cut here: 1 older entries are not shown]\ntwo\nthree\n"
        );
    }
}
