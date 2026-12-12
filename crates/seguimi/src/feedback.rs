//! The feedback setting: with `feedback.enabled` on, a followed session is
//! asked to report problems of the review loop itself.

use seguimi_core::config;

/// Where an issue goes.
pub const REPO: &str = "joshrotenberg/seguimi";

/// The version and build of this binary, as `seguimi --version` prints it.
pub const BUILD: &str = concat!(
    env!("CARGO_PKG_VERSION"),
    " (",
    env!("SEGUIMI_BUILD_LABEL"),
    ")"
);

/// The line a followed session gets at its start and when it follows, or
/// `None` while the setting is off.
pub fn line() -> Option<String> {
    config::user(config::dir().as_deref()).feedback.then(text)
}

fn text() -> String {
    format!(
        "[seguimi] feedback on: when the review loop goes wrong (an item that is wrong or \
         late, a review that did not run, a line you cannot act on, a setting that did not \
         apply), tell the user and suggest an issue in {REPO} with the item id, the follower \
         id from seguimi status and build {BUILD}. Do not file it yourself."
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_line_names_the_repository_and_the_build() {
        let text = text();
        assert!(text.starts_with("[seguimi] feedback on: "));
        assert!(text.contains(&format!("an issue in {REPO} ")));
        assert!(text.contains(&format!("build {BUILD}.")));
        assert!(!text.contains('\n'));
    }
}
