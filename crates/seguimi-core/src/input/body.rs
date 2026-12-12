//! The body of a review prompt: five parts, each with a byte budget, under
//! one cap for all of them.
//!
//! Every part is redacted before it is cut, so no cut can leave a part of a
//! secret. A cut is marked in the text and recorded for the review.

use serde_json::{Value, json};

use super::{changes::Changes, redact::redact_str};
use crate::text::head;

/// Budgets in bytes.
#[derive(Clone, Copy, Debug)]
pub struct Limits {
    pub header: usize,
    pub items: usize,
    pub request: usize,
    pub activity: usize,
    pub changes: usize,
    /// The cap for the whole body.
    pub total: usize,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            header: 1024,
            items: 8 * 1024,
            request: 8 * 1024,
            activity: 24 * 1024,
            changes: 32 * 1024,
            total: 80 * 1024,
        }
    }
}

/// An open item of the workspace.
#[derive(Clone, Debug)]
pub struct Open {
    pub id: String,
    pub fingerprint: String,
    pub place: String,
    pub title: String,
    pub detail: String,
    pub quote: String,
    /// Raised by the follower that this review is for.
    pub own: bool,
    /// The agent says it fixed it; the reviewer is to confirm.
    pub claimed: bool,
}

/// An item that was closed lately.
#[derive(Clone, Debug)]
pub struct Closed {
    pub id: String,
    pub fingerprint: String,
    pub place: String,
    pub title: String,
    pub reason: String,
    pub closed_by: String,
    pub note: Option<String>,
}

/// A point closed as wrong, which the reviewer must not raise again.
#[derive(Clone, Debug)]
pub struct Suppressed {
    pub fingerprint: String,
    pub place: String,
    pub title: String,
    pub note: String,
}

pub struct Parts<'a> {
    /// Why the review runs, such as "a turn ended".
    pub trigger: &'a str,
    pub turn_running: bool,
    pub focus: &'a str,
    /// The workspace, such as "the Git repository at /repo".
    pub workspace: &'a str,
    /// What the review covers, such as "the whole workspace".
    pub scope: &'a str,
    /// More lines for the header, such as a transcript that was replaced.
    pub notes: &'a [String],
    /// The reviewer conversation is new, so open items come with their
    /// detail and quote.
    pub carry: bool,
    pub open: &'a [Open],
    /// Newest first.
    pub closed: &'a [Closed],
    /// Oldest first.
    pub suppressed: &'a [Suppressed],
    pub latest_request: Option<&'a str>,
    /// Oldest first.
    pub activity: &'a [String],
    pub changes: Option<&'a Changes>,
}

/// One cut, as `reviews.trimmed_json` records it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Cut {
    pub part: &'static str,
    pub what: String,
    /// Bytes that are not in the prompt.
    pub bytes: usize,
}

#[derive(Debug)]
pub struct Built {
    pub text: String,
    pub cuts: Vec<Cut>,
}

impl Built {
    /// The cuts as JSON, or `None` when nothing was cut.
    pub fn trimmed_json(&self) -> Option<String> {
        let cuts: Vec<Value> = self
            .cuts
            .iter()
            .map(|cut| json!({"part": cut.part, "cut": cut.what, "bytes": cut.bytes}))
            .collect();
        (!cuts.is_empty()).then(|| Value::Array(cuts).to_string())
    }
}

/// The latest request keeps at least this much, whatever the cap.
const MIN_REQUEST: usize = 2 * 1024;

/// A carried detail is cut at this many bytes.
const CARRIED_DETAIL: usize = 600;

/// The budgets that the cap can lower.
#[derive(Clone, Copy)]
struct Room {
    closed: usize,
    activity: usize,
    changes: usize,
    /// Open items of other followers.
    others: usize,
    /// Whether open items come with their detail and quote.
    carry: bool,
    /// This follower's open items.
    own: usize,
}

struct Rendered {
    text: String,
    cuts: Vec<Cut>,
    closed: usize,
    activity: usize,
    changes: usize,
    others: usize,
    own: usize,
}

fn start(part: &'static str, text: &str, limit: usize, cuts: &mut Vec<Cut>) -> String {
    if text.len() <= limit {
        return text.to_owned();
    }
    let kept = head(text, limit);
    let bytes = text.len() - kept.len();
    cuts.push(Cut {
        part,
        what: "the end".to_owned(),
        bytes,
    });
    format!("{kept}\n[cut here: {bytes} more bytes are not shown]\n")
}

/// The newest lines that fit. `lines` are newest last.
fn newest(
    part: &'static str,
    what: &str,
    lines: &[String],
    limit: usize,
    cuts: &mut Vec<Cut>,
) -> String {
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
        cuts.push(Cut {
            part,
            what: format!("{first} {what}"),
            bytes: lines[..first].iter().map(|line| line.len() + 1).sum(),
        });
        text.push_str(&format!("[cut here: {first} {what} are not shown]\n"));
    }
    for line in &lines[first..] {
        text.push_str(line);
        text.push('\n');
    }
    text
}

fn changes(changes: &Changes, limit: usize, cuts: &mut Vec<Cut>) -> String {
    let mut fixed = String::new();
    if changes.branch_changed {
        fixed.push_str(
            "The last review was on another branch or history. The diff is from the commit that both share.\n",
        );
    }
    if !changes.commits.is_empty() {
        fixed.push_str(&format!(
            "Commits since the last review:\n{}\n",
            redact_str(&changes.commits)
        ));
    }
    if !changes.withheld.is_empty() {
        fixed.push_str(&format!(
            "Changed and not shown, because seguimi withholds these files: {}\n",
            redact_str(&changes.withheld.join(", "))
        ));
    }
    if !changes.stat.is_empty() {
        fixed.push_str(&format!("{}\n", redact_str(&changes.stat)));
    }
    // The list of files and their sizes stays. Hunks go, largest file first.
    let fixed = start("changes", &fixed, limit, cuts);
    let mut files: Vec<(&str, String, bool)> = changes
        .files
        .iter()
        .map(|file| {
            (
                file.name.as_str(),
                redact_str(&file.text).into_owned(),
                true,
            )
        })
        .collect();
    let size = |files: &[(&str, String, bool)]| -> usize {
        files
            .iter()
            .map(|(name, text, shown)| if *shown { text.len() } else { name.len() + 60 })
            .sum()
    };
    while fixed.len() + size(&files) > limit {
        let Some(largest) = files
            .iter_mut()
            .filter(|(_, _, shown)| *shown)
            .max_by_key(|(_, text, _)| text.len())
        else {
            break;
        };
        largest.2 = false;
        cuts.push(Cut {
            part: "changes",
            what: format!("the diff of {}", largest.0),
            bytes: largest.1.len(),
        });
    }
    let mut out = fixed;
    for (name, text, shown) in &files {
        if *shown {
            out.push_str(text);
        } else {
            out.push_str(&format!(
                "[cut here: the diff of {name} is not shown, {} bytes]\n",
                text.len()
            ));
        }
    }
    out
}

fn render(parts: &Parts<'_>, limits: &Limits, room: Room) -> Rendered {
    let mut cuts = Vec::new();

    let mut header = format!(
        "Trigger: {}. The turn {}. Focus: {}. Workspace: {}. Scope: {}.\n",
        parts.trigger,
        if parts.turn_running {
            "is still running"
        } else {
            "has ended"
        },
        parts.focus,
        parts.workspace,
        parts.scope,
    );
    for note in parts.notes {
        header.push_str(note);
        header.push('\n');
    }
    let header = start("header", &redact_str(&header), limits.header, &mut cuts);

    // Open items go last of all: other followers' first, then the detail,
    // then this follower's oldest.
    let mut items = String::new();
    let (mut own_size, mut others_size) = (0, 0);
    for (own, heading) in [(true, "Yours:\n"), (false, "Open from other reviewers:\n")] {
        let group: Vec<&Open> = parts.open.iter().filter(|item| item.own == own).collect();
        if group.is_empty() {
            continue;
        }
        let mut lines = Vec::new();
        for item in group {
            let claimed = if item.claimed {
                " (the agent says it fixed this: fixed with evidence, or still_open)"
            } else {
                ""
            };
            let mut line = format!(
                "- {} [{}] {} {}{claimed}",
                item.id, item.fingerprint, item.place, item.title
            );
            if parts.carry && room.carry {
                let detail = item.detail.replace('\n', " ");
                let kept = head(&detail, CARRIED_DETAIL);
                let more = if kept.len() < detail.len() {
                    " [cut]"
                } else {
                    ""
                };
                line.push_str(&format!(
                    "\n  Detail: {kept}{more}\n  Quote: {}",
                    item.quote.replace('\n', " ")
                ));
            }
            lines.push(redact_str(&line).into_owned());
        }
        let (what, limit) = if own {
            ("older open items of yours", room.own)
        } else {
            ("older open items of other reviewers", room.others)
        };
        let text = newest("items", what, &lines, limit, &mut cuts);
        if own {
            own_size = text.len();
        } else {
            others_size = text.len();
        }
        items.push_str(heading);
        items.push_str(&text);
    }
    // Before closed items, so that the cap cuts those first.
    let suppressed: Vec<String> = parts
        .suppressed
        .iter()
        .map(|point| {
            redact_str(&format!(
                "- [{}] {} {} Note: {}",
                point.fingerprint,
                point.place,
                point.title,
                point.note.replace('\n', " ")
            ))
            .into_owned()
        })
        .collect();
    if !suppressed.is_empty() {
        let text = newest(
            "items",
            "older suppressions",
            &suppressed,
            limits.items.saturating_sub(items.len()),
            &mut cuts,
        );
        items.push_str("Closed as wrong; do not raise these again:\n");
        items.push_str(&text);
    }
    let closed: Vec<String> = parts
        .closed
        .iter()
        .rev()
        .map(|item| {
            let note = item
                .note
                .as_deref()
                .map(|note| format!(": {}", note.replace('\n', " ")))
                .unwrap_or_default();
            redact_str(&format!(
                "- {} [{}] {} {} Closed as {} by the {}{note}",
                item.id, item.fingerprint, item.place, item.title, item.reason, item.closed_by,
            ))
            .into_owned()
        })
        .collect();
    let mut closed_size = 0;
    if !closed.is_empty() {
        let text = newest(
            "items",
            "older closed items",
            &closed,
            room.closed.min(limits.items.saturating_sub(items.len())),
            &mut cuts,
        );
        closed_size = text.len();
        items.push_str("Closed in the last 7 days:\n");
        items.push_str(&text);
    }
    if items.is_empty() {
        items.push_str("Nothing is open.\n");
    }

    let request = parts.latest_request.map_or_else(
        || "(not in the part of the session that this review has)".to_owned(),
        |request| {
            let request = redact_str(request);
            let kept = head(&request, limits.request.max(MIN_REQUEST));
            if kept.len() < request.len() {
                let bytes = request.len() - kept.len();
                cuts.push(Cut {
                    part: "request",
                    what: "the end".to_owned(),
                    bytes,
                });
                format!("{kept}\n[cut here: {bytes} more bytes are not shown]")
            } else {
                kept.to_owned()
            }
        },
    );

    let lines: Vec<String> = parts
        .activity
        .iter()
        .map(|line| redact_str(line).into_owned())
        .collect();
    let activity = if lines.is_empty() {
        "(none)\n".to_owned()
    } else {
        newest(
            "activity",
            "older entries",
            &lines,
            room.activity,
            &mut cuts,
        )
    };

    let changed = parts.changes.map_or_else(
        || "(none)\n".to_owned(),
        |changed| changes(changed, room.changes, &mut cuts),
    );

    Rendered {
        text: format!(
            "## Review\n{header}\n\
             ## Already raised\n{items}\n\
             ## Latest user request\n{request}\n\n\
             ## Activity since the last review\n{activity}\n\
             ## Changes since the last review\n{changed}"
        ),
        cuts,
        closed: closed_size,
        activity: activity.len(),
        changes: changed.len(),
        others: others_size,
        own: own_size,
    }
}

/// Builds the body. Over the cap, the oldest activity goes first, then the
/// diffs of the largest files, then the oldest closed items, then the open
/// items of other followers, then the detail of open items, then this
/// follower's oldest open items. The first 2 KiB of the latest request
/// always stay.
pub fn build(parts: &Parts<'_>, limits: &Limits) -> Built {
    // Room for the mark of a cut.
    const MARK: usize = 128;
    let mut room = Room {
        closed: limits.items,
        activity: limits.activity,
        changes: limits.changes,
        others: usize::MAX,
        carry: true,
        own: usize::MAX,
    };
    let mut rendered = render(parts, limits, room);
    for step in 0..6 {
        let Some(excess) = rendered
            .text
            .len()
            .checked_sub(limits.total)
            .filter(|excess| *excess > 0)
        else {
            break;
        };
        let lower = |size: usize| size.saturating_sub(excess + MARK);
        match step {
            0 => room.activity = lower(rendered.activity),
            1 => room.changes = lower(rendered.changes),
            2 => room.closed = lower(rendered.closed),
            3 => room.others = lower(rendered.others),
            4 => room.carry = false,
            _ => room.own = lower(rendered.own),
        }
        rendered = render(parts, limits, room);
    }
    Built {
        text: rendered.text,
        cuts: rendered.cuts,
    }
}

#[cfg(test)]
mod tests {
    use super::super::changes::FileChange;
    use super::*;

    const SECRET: &str = "ghp_0123456789abcdefghijklmnopqrstuvwxyzAB";

    fn open(id: &str) -> Open {
        Open {
            id: id.to_owned(),
            fingerprint: "general:stale-price-cache".to_owned(),
            place: "src/cache.rs:42".to_owned(),
            title: "Old prices are served.".to_owned(),
            detail: "The cache is not cleared\non a price change.".to_owned(),
            quote: "cache.get(id)".to_owned(),
            own: true,
            claimed: false,
        }
    }

    fn closed(id: &str) -> Closed {
        Closed {
            id: id.to_owned(),
            fingerprint: "general:missing-limit".to_owned(),
            place: "src/cache.rs:7".to_owned(),
            title: "The cache has no size limit.".to_owned(),
            reason: "wrong".to_owned(),
            closed_by: "agent".to_owned(),
            note: Some("The limit is in config.rs.".to_owned()),
        }
    }

    fn parts<'a>() -> Parts<'a> {
        Parts {
            trigger: "a turn ended",
            turn_running: false,
            focus: "general",
            workspace: "the Git repository at /repo",
            scope: "the whole workspace",
            notes: &[],
            carry: false,
            open: &[],
            closed: &[],
            suppressed: &[],
            latest_request: Some("add a cache"),
            activity: &[],
            changes: None,
        }
    }

    #[test]
    fn the_parts_are_in_order() {
        let open = [
            open("s-7k2q"),
            Open {
                own: false,
                claimed: false,
                ..open("s-0000")
            },
        ];
        let closed = [closed("s-1111")];
        let activity = [
            "user: add a cache".to_owned(),
            "assistant: Done.".to_owned(),
        ];
        let changes = Changes {
            stat: " a.rs | 1 +\n".to_owned(),
            files: vec![FileChange {
                name: "a.rs".to_owned(),
                text: "diff --git a/a.rs b/a.rs\n+x\n".to_owned(),
            }],
            withheld: vec![".env".to_owned()],
            ..Changes::default()
        };
        let notes = ["The transcript was replaced.".to_owned()];
        let built = build(
            &Parts {
                notes: &notes,
                open: &open,
                closed: &closed,
                suppressed: &[],
                activity: &activity,
                changes: Some(&changes),
                ..parts()
            },
            &Limits::default(),
        );
        assert_eq!(
            built.text,
            "## Review\n\
             Trigger: a turn ended. The turn has ended. Focus: general. Workspace: the Git repository at /repo. Scope: the whole workspace.\n\
             The transcript was replaced.\n\n\
             ## Already raised\n\
             Yours:\n\
             - s-7k2q [general:stale-price-cache] src/cache.rs:42 Old prices are served.\n\
             Open from other reviewers:\n\
             - s-0000 [general:stale-price-cache] src/cache.rs:42 Old prices are served.\n\
             Closed in the last 7 days:\n\
             - s-1111 [general:missing-limit] src/cache.rs:7 The cache has no size limit. Closed as wrong by the agent: The limit is in config.rs.\n\n\
             ## Latest user request\nadd a cache\n\n\
             ## Activity since the last review\nuser: add a cache\nassistant: Done.\n\n\
             ## Changes since the last review\n\
             Changed and not shown, because seguimi withholds these files: .env\n a.rs | 1 +\n\n\
             diff --git a/a.rs b/a.rs\n+x\n"
        );
        assert!(built.cuts.is_empty());
        assert_eq!(built.trimmed_json(), None);
        assert!(!built.text.contains('\u{2014}'));
    }

    #[test]
    fn a_new_conversation_gets_the_open_items_in_full() {
        let open = [open("s-7k2q")];
        let built = build(
            &Parts {
                carry: true,
                open: &open,
                ..parts()
            },
            &Limits::default(),
        );
        assert!(built.text.contains(
            "- s-7k2q [general:stale-price-cache] src/cache.rs:42 Old prices are served.\n  \
             Detail: The cache is not cleared on a price change.\n  Quote: cache.get(id)\n"
        ));
    }

    #[test]
    fn each_part_is_cut_to_its_budget_and_the_cut_is_marked_and_recorded() {
        let activity: Vec<String> = (0..2000)
            .map(|n| format!("assistant: step {n:04}"))
            .collect();
        let big = "+line\n".repeat(6000);
        let changes = Changes {
            stat: " big.rs | 6000 +\n small.rs | 1 +\n".to_owned(),
            files: vec![
                FileChange {
                    name: "big.rs".to_owned(),
                    text: big.clone(),
                },
                FileChange {
                    name: "small.rs".to_owned(),
                    text: "diff --git a/small.rs b/small.rs\n+small\n".to_owned(),
                },
            ],
            ..Changes::default()
        };
        let request = "r".repeat(10_000);
        let closed: Vec<Closed> = (0..200).map(|n| closed(&format!("s-{n:04}"))).collect();
        let built = build(
            &Parts {
                closed: &closed,
                suppressed: &[],
                latest_request: Some(&request),
                activity: &activity,
                changes: Some(&changes),
                ..parts()
            },
            &Limits::default(),
        );
        assert!(built.text.len() <= 80 * 1024, "{}", built.text.len());
        // The newest activity stays, the file list stays, the large diff goes.
        assert!(built.text.contains("assistant: step 1999\n"));
        assert!(!built.text.contains("assistant: step 0000\n"));
        assert!(built.text.contains(" big.rs | 6000 +"));
        assert!(
            built
                .text
                .contains("[cut here: the diff of big.rs is not shown, 36000 bytes]")
        );
        assert!(built.text.contains("+small\n"));
        // The newest closed items stay.
        assert!(built.text.contains("- s-0000 "));
        assert!(!built.text.contains("- s-0199 "));
        let cut: Vec<(&str, &str)> = built
            .cuts
            .iter()
            .map(|cut| (cut.part, cut.what.as_str()))
            .collect();
        assert_eq!(cut.len(), 4, "{cut:?}");
        assert_eq!(cut[0].0, "items");
        assert!(cut[0].1.ends_with("older closed items"));
        assert_eq!(cut[1], ("request", "the end"));
        assert_eq!(cut[2].0, "activity");
        assert_eq!(cut[3], ("changes", "the diff of big.rs"));
        assert_eq!(built.cuts[3].bytes, 36_000);
        for mark in [
            "older closed items are not shown]",
            "[cut here: 1808 more bytes are not shown]",
            "older entries are not shown]",
        ] {
            assert!(built.text.contains(mark), "{mark}");
        }
        let json: Value = serde_json::from_str(&built.trimmed_json().unwrap()).unwrap();
        assert_eq!(json[3]["part"], "changes");
        assert_eq!(json[3]["bytes"], 36_000);
    }

    #[test]
    fn over_the_cap_activity_goes_first_then_diffs_then_closed_items() {
        let open: Vec<Open> = (0..40).map(|n| open(&format!("s-o{n:03}"))).collect();
        let closed: Vec<Closed> = (0..20).map(|n| closed(&format!("s-c{n:03}"))).collect();
        let activity: Vec<String> = (0..100)
            .map(|n| format!("assistant: step {n:04}"))
            .collect();
        let changes = Changes {
            stat: " a.rs | 100 +\n".to_owned(),
            files: vec![FileChange {
                name: "a.rs".to_owned(),
                text: "+line\n".repeat(100),
            }],
            ..Changes::default()
        };
        let request = "r".repeat(3000);
        let all = Parts {
            open: &open,
            closed: &closed,
            suppressed: &[],
            latest_request: Some(&request),
            activity: &activity,
            changes: Some(&changes),
            ..parts()
        };
        let whole = build(&all, &Limits::default());
        assert!(whole.cuts.is_empty());
        let size = whole.text.len();
        let capped = |total| {
            build(
                &all,
                &Limits {
                    total,
                    ..Limits::default()
                },
            )
        };
        let parts_cut = |built: &Built| -> Vec<&'static str> {
            let mut parts: Vec<_> = built.cuts.iter().map(|cut| cut.part).collect();
            parts.dedup();
            parts
        };
        // A little over: only activity is cut.
        let first = capped(size - 500);
        assert_eq!(parts_cut(&first), ["activity"]);
        assert!(first.text.len() <= size - 500);
        assert!(first.text.contains("assistant: step 0099"));
        // More: the diff goes too, and its file stays in the list.
        let second = capped(size - 2300);
        assert_eq!(parts_cut(&second), ["activity", "changes"]);
        assert!(second.text.contains(" a.rs | 100 +"));
        assert!(second.text.contains("- s-c019 "));
        // Still more: closed items go last.
        let third = capped(size - 4000);
        assert_eq!(parts_cut(&third), ["items", "activity", "changes"]);
        // Under any cap the request stays, and the cut of open items is marked.
        let least = capped(10);
        assert!(
            least
                .text
                .contains("[cut here: 40 older open items of yours are not shown]")
        );
        assert!(least.text.contains(&request));
        assert!(!least.text.contains("- s-c"));
    }

    #[test]
    fn over_the_cap_open_items_go_last_others_then_detail_then_the_oldest() {
        let mut open: Vec<Open> = (0..30).map(|n| open(&format!("s-o{n:03}"))).collect();
        for (n, item) in open.iter_mut().enumerate() {
            item.own = n < 15;
            item.detail = "d".repeat(2000);
        }
        let all = Parts {
            carry: true,
            open: &open,
            ..parts()
        };
        let whole = build(&all, &Limits::default());
        // A carried detail is cut at 600 bytes.
        assert!(
            whole
                .text
                .contains(&format!("  Detail: {} [cut]\n", "d".repeat(600)))
        );
        let size = whole.text.len();
        let capped = |total| {
            let built = build(
                &all,
                &Limits {
                    total,
                    ..Limits::default()
                },
            );
            assert!(built.text.len() <= total, "{}", built.text.len());
            built.text
        };
        // Other followers' items go first, newest kept.
        let text = capped(size - 2000);
        assert!(text.contains("older open items of other reviewers are not shown]"));
        assert!(text.contains("- s-o029 "));
        assert!(text.contains("- s-o000 "));
        assert!(text.contains("  Detail: "));
        // Then the detail of all.
        let text = capped(size - 18_000);
        assert!(!text.contains("  Detail: "));
        assert!(text.contains("- s-o000 "));
        // Then this follower's oldest.
        let text = capped(1200);
        assert!(text.contains("older open items of yours are not shown]"));
        assert!(text.contains("- s-o014 "));
        assert!(!text.contains("- s-o000 "));
    }

    #[test]
    fn a_secret_is_removed_before_the_cut_in_every_part() {
        // Each secret is placed across the place where its part is cut.
        let pad = |bytes: usize| "x".repeat(bytes);
        let request = format!("{} {SECRET}", pad(2048 - 20));
        let activity = [
            format!("assistant: token {SECRET}"),
            format!("assistant: {}", pad(60)),
        ];
        let changes = Changes {
            commits: format!("abc1234 add {SECRET}\n"),
            stat: format!(" {}.rs | 1 +\n", pad(200)),
            files: vec![FileChange {
                name: "a.rs".to_owned(),
                text: format!("+token = \"{SECRET}\"\n"),
            }],
            withheld: vec![],
            branch_changed: false,
        };
        let notes = [format!("{} {SECRET}", pad(80))];
        let mut item = open("s-7k2q");
        item.detail = format!("It prints {SECRET}.");
        let open = [item];
        let mut done = closed("s-1111");
        done.note = Some(format!("See {SECRET}."));
        let closed = [done];
        let limits = Limits {
            header: 230,
            items: 8 * 1024,
            request: 2048,
            activity: 100,
            changes: 120,
            total: 80 * 1024,
        };
        let built = build(
            &Parts {
                notes: &notes,
                carry: true,
                open: &open,
                closed: &closed,
                suppressed: &[],
                latest_request: Some(&request),
                activity: &activity,
                changes: Some(&changes),
                ..parts()
            },
            &limits,
        );
        assert!(built.cuts.len() >= 3, "{:?}", built.cuts);
        // No part of the token is left, before or after a cut.
        for length in [8, 16, SECRET.len()] {
            assert!(!built.text.contains(&SECRET[..length]), "{}", built.text);
            assert!(!built.text.contains(&SECRET[SECRET.len() - length..]));
        }
        assert!(built.text.contains("[redacted"), "{}", built.text);
    }
}
