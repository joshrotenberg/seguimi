//! Redacted and shortened text.

use crate::session::redact;

pub fn bounded_redaction(text: &str, limit: usize) -> String {
    head(&redact::redact_str(text), limit).replace('\u{2014}', "-")
}

pub const CUT: &str = " (cut)";

/// Redacted text in at most `limit` bytes, with a mark when some is missing.
pub fn shortened(text: &str, limit: usize) -> String {
    let mut text = bounded_redaction(text, usize::MAX);
    if text.len() > limit {
        text.truncate(head(&text, limit.saturating_sub(CUT.len())).len());
        text.push_str(CUT);
    }
    text
}

pub fn head(text: &str, limit: usize) -> &str {
    let mut end = limit.min(text.len());
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}
