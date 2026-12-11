//! IDs and the clock.

use std::time::{SystemTime, UNIX_EPOCH};

/// A new ULID as text. It sorts by creation time.
pub fn new_id() -> String {
    ulid::Ulid::new().to_string()
}

/// Now, in Unix milliseconds.
pub fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| since.as_millis() as i64)
}
