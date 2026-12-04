//! The limits on what one hook adds to a session and shows the user.

/// What a hook adds to the session's context.
pub const MAX_CONTEXT_BYTES: usize = 8 * 1024;
/// What a hook shows the user.
pub const MAX_USER_BYTES: usize = 8 * 1024;
/// Status lines of all of a session's followers.
pub const STATUS_LINES_PER_HOUR: usize = 4;

/// Adds a note on its own line if it fits, and returns whether it did.
pub fn append_note(notes: &mut String, note: &str, limit: usize) -> bool {
    if notes.len() + usize::from(!notes.is_empty()) + note.len() > limit {
        return false;
    }
    if !notes.is_empty() {
        notes.push('\n');
    }
    notes.push_str(note);
    true
}
