//! IDs and the clock.

use std::{
    sync::OnceLock,
    time::{SystemTime, UNIX_EPOCH},
};

/// A new ULID as text. It sorts by creation time.
pub fn new_id() -> String {
    ulid::Ulid::new().to_string()
}

/// Now, in Unix milliseconds. `SEGUIMI_CLOCK_OFFSET_MS` shifts it, so tests
/// can step over budgets and back-off. Reviewer processes ignore it.
pub fn now_ms() -> i64 {
    static OFFSET: OnceLock<i64> = OnceLock::new();
    let offset = *OFFSET.get_or_init(|| {
        let reviewer = std::env::var("SEGUIMI_REVIEWER_DEPTH")
            .ok()
            .and_then(|depth| depth.parse::<u32>().ok())
            .is_some_and(|depth| depth > 0);
        if reviewer {
            return 0;
        }
        std::env::var("SEGUIMI_CLOCK_OFFSET_MS")
            .ok()
            .and_then(|offset| offset.parse().ok())
            .unwrap_or(0)
    });
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| since.as_millis() as i64)
        + offset
}
