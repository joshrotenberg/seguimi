//! Fixed times and limits of reviews and their items.

#[cfg_attr(
    debug_assertions,
    derive(serde::Deserialize),
    serde(default, deny_unknown_fields)
)]
pub struct Limits {
    /// Review when a turn ends.
    pub turn_end: bool,
    /// Review at this interval during activity.
    pub interval_seconds: u64,
    /// How long after activity the interval still applies.
    pub idle_seconds: u64,
    /// Review after this many tool calls.
    pub tool_calls: u32,
    /// No automatic review before this many tool calls, unless files changed.
    pub min_tool_calls: u32,
    /// No automatic review this soon after the last one.
    pub min_gap_seconds: u64,
    /// The least time between the starts of two reviews while a follower backs off.
    pub back_off_seconds: u64,
    /// For one review.
    pub timeout_seconds: u64,
    /// Reviews that one server runs at the same time.
    pub concurrent_reviews: usize,
    /// How much of the session the first review reads.
    pub initial_context_bytes: usize,
    /// A larger reviewer conversation is replaced.
    pub rotate_after_input_tokens: u64,
    /// Items kept from one review.
    pub max_items: usize,
    /// How often an item can reopen by itself.
    pub max_reopens: u32,
    /// Item lines that a hook sends for one follower.
    pub lines_per_delivery: usize,
    /// Item lines that a hook sends for all followers.
    pub lines_per_hook: usize,
    /// Item lines sent for one follower in an hour.
    pub lines_per_hour: usize,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            turn_end: true,
            interval_seconds: 300,
            idle_seconds: 300,
            tool_calls: 15,
            min_tool_calls: 3,
            min_gap_seconds: 300,
            back_off_seconds: 1800,
            timeout_seconds: 120,
            concurrent_reviews: 2,
            initial_context_bytes: 65_536,
            rotate_after_input_tokens: 200_000,
            max_items: 3,
            max_reopens: 2,
            lines_per_delivery: 3,
            lines_per_hook: 5,
            lines_per_hour: 12,
        }
    }
}

/// Tests put shorter times and smaller limits in a JSON file. Release builds do not
/// have the variable.
#[cfg(debug_assertions)]
pub fn limits() -> Limits {
    std::env::var_os("SEGUIMI_TEST_LIMITS").map_or_else(Limits::default, |path| {
        let text = std::fs::read(path).expect("test limits are readable");
        serde_json::from_slice(&text).expect("test limits are valid")
    })
}

#[cfg(not(debug_assertions))]
pub fn limits() -> Limits {
    Limits::default()
}
