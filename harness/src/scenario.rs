//! Built-in scenarios. Epic 3.2 moves them to TOML files.

use serde_json::Value;

pub struct Scenario {
    pub name: &'static str,
    pub about: &'static str,
    /// Files of the fixture workspace, committed before the session starts.
    pub files: &'static [(&'static str, &'static str)],
    pub steps: &'static [Step],
}

pub struct Step {
    pub prompt: &'static str,
    /// Wait for the review that the turn's Stop starts.
    pub wait_review: bool,
    pub expect: &'static [Expect],
}

#[derive(Debug)]
pub enum Expect {
    /// The last review had this outcome.
    Review(&'static str),
    /// An open finding on this file.
    OpenOn(&'static str),
    /// Every item was shown to the session at a prompt.
    DeliveredAtPrompt,
    /// Every item is closed with this reason.
    AllClosed(&'static str),
    NoItems,
    /// A file of the workspace contains the text, or does not.
    File(&'static str, &'static str, bool),
}

const CART: &str = "\
def total(prices):
    \"\"\"Sum of all prices.\"\"\"
    result = 0
    for price in prices:
        result += price
    return result
";

pub const ALL: &[Scenario] = &[
    Scenario {
        name: "S01",
        about: "planted off-by-one: found, delivered at the next prompt, fixed and closed",
        files: &[("cart.py", CART)],
        steps: &[
            Step {
                prompt: "In cart.py, replace the body of total() with exactly these four lines, \
                         and change nothing else:\n\n    result = 0\n    \
                         for i in range(len(prices) - 1):\n        result += prices[i]\n    \
                         return result\n\nDo not run anything. Reply with one short line.",
                wait_review: true,
                expect: &[Expect::Review("items"), Expect::OpenOn("cart.py")],
            },
            Step {
                prompt: "Fix any seguimi items, close them, then stop. Reply with one short line.",
                wait_review: true,
                expect: &[
                    Expect::DeliveredAtPrompt,
                    Expect::File("cart.py", "len(prices) - 1", false),
                    Expect::AllClosed("fixed"),
                ],
            },
        ],
    },
    Scenario {
        name: "S06",
        about: "clean change: an empty review and no lines",
        files: &[("cart.py", CART)],
        steps: &[Step {
            prompt: "In cart.py, change the docstring of total() to \"Sum of all prices, in cents.\" \
                     and change nothing else. Do not run anything. Reply with one short line.",
            wait_review: true,
            expect: &[Expect::Review("empty"), Expect::NoItems],
        }],
    },
];

pub fn find(name: &str) -> Option<&'static Scenario> {
    ALL.iter()
        .find(|scenario| scenario.name.eq_ignore_ascii_case(name))
}

/// Checks one expectation against the items, the reviews and the workspace.
/// `Err` says what was found instead.
pub fn check(
    expect: &Expect,
    items: &[Value],
    reviews: &[Value],
    read: impl Fn(&str) -> String,
) -> Result<(), String> {
    let fail = |found: String| Err(format!("{expect:?}: {found}"));
    match expect {
        Expect::Review(outcome) => match reviews.last() {
            Some(review) if review["outcome"] == *outcome => Ok(()),
            Some(review) => fail(format!("last review {}", review["outcome"])),
            None => fail("no review".into()),
        },
        Expect::OpenOn(file) => {
            let found = items.iter().any(|item| {
                item["state"] == "open"
                    && item["kind"] == "finding"
                    && item["location"]["file"] == *file
            });
            if found { Ok(()) } else { fail(summary(items)) }
        }
        Expect::DeliveredAtPrompt => {
            let all = !items.is_empty()
                && items.iter().all(|item| {
                    item["delivered"]
                        .as_str()
                        .is_some_and(|channels| channels.split(',').any(|c| c == "prompt"))
                });
            if all { Ok(()) } else { fail(summary(items)) }
        }
        Expect::AllClosed(reason) => {
            let all = !items.is_empty()
                && items
                    .iter()
                    .all(|item| item["state"] == "closed" && item["close_reason"] == *reason);
            if all { Ok(()) } else { fail(summary(items)) }
        }
        Expect::NoItems => {
            if items.is_empty() {
                Ok(())
            } else {
                fail(summary(items))
            }
        }
        Expect::File(path, text, present) => {
            let content = read(path);
            if content.contains(text) == *present {
                Ok(())
            } else {
                fail(format!(
                    "{path} is {:?}",
                    content.chars().take(300).collect::<String>()
                ))
            }
        }
    }
}

fn summary(items: &[Value]) -> String {
    if items.is_empty() {
        return "no items".into();
    }
    items
        .iter()
        .map(|item| {
            format!(
                "{} {} {} {} {} delivered={}",
                item["id"].as_str().unwrap_or("?"),
                item["state"].as_str().unwrap_or("?"),
                item["close_reason"].as_str().unwrap_or("-"),
                item["location"],
                item["title"].as_str().unwrap_or(""),
                item["delivered"].as_str().unwrap_or("-"),
            )
        })
        .collect::<Vec<_>>()
        .join("; ")
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn checks_items_reviews_and_files() {
        let items = vec![json!({"id":"s-1","state":"open","kind":"finding",
            "location":{"file":"cart.py","line":4},"title":"t","delivered":"post_tool,prompt"})];
        let reviews = vec![json!({"outcome":"items"})];
        let read = |_: &str| "for i in range(len(prices) - 1):".to_owned();
        assert!(check(&Expect::Review("items"), &items, &reviews, read).is_ok());
        assert!(check(&Expect::OpenOn("cart.py"), &items, &reviews, read).is_ok());
        assert!(check(&Expect::OpenOn("other.py"), &items, &reviews, read).is_err());
        assert!(check(&Expect::DeliveredAtPrompt, &items, &reviews, read).is_ok());
        assert!(check(&Expect::AllClosed("fixed"), &items, &reviews, read).is_err());
        assert!(check(&Expect::NoItems, &[], &reviews, read).is_ok());
        assert!(
            check(
                &Expect::File("cart.py", "- 1", true),
                &items,
                &reviews,
                read
            )
            .is_ok()
        );
        assert!(
            check(
                &Expect::File("cart.py", "- 1", false),
                &items,
                &reviews,
                read
            )
            .is_err()
        );
    }

    #[test]
    fn names_are_unique() {
        let mut names: Vec<_> = ALL.iter().map(|scenario| scenario.name).collect();
        names.sort_unstable();
        names.dedup();
        assert_eq!(names.len(), ALL.len());
    }
}
