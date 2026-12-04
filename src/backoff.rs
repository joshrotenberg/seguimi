//! Slows a follower down after its reviews were rejected.

use std::collections::{BTreeMap, VecDeque};

use serde::{Deserialize, Serialize};

use crate::findings::{Record, Status};

/// Rejected reviews in a row that slow a follower down.
const ROW: u32 = 2;
/// The least time between the starts of two reviews from then on.
const PAUSE_MS: u64 = 30 * 60 * 1000;
/// How many reviews can wait for a decision about their items.
const UNDECIDED: usize = 10;
/// The transcript has the prompt that carried an item around the time of its push.
const SAME_PROMPT_MS: u64 = 5000;

#[derive(Debug, Default, Deserialize, Serialize)]
#[serde(default)]
pub struct Rejections {
    /// Rejected reviews in a row. Older builds save up to 7, and cannot read more.
    count: u32,
    /// The items of the last reviews that may still be rejected.
    undecided: VecDeque<Vec<usize>>,
    /// Rejected reviews that are not in the review log yet.
    pub unlogged: usize,
    /// The last two user prompts, newest first, in Unix milliseconds.
    pub prompts: [u64; 2],
}

impl Rejections {
    /// Adds a review that worked: how many items it returned, which of them are
    /// new or reopened, and how many were dropped as repeats.
    pub fn reviewed(&mut self, returned: usize, items: &[usize], repeats: usize) {
        if returned == 0 {
            if !self.is_active() {
                self.count = 0;
            }
        } else if !items.is_empty() {
            self.undecided.push_back(items.to_vec());
            if self.undecided.len() > UNDECIDED {
                self.undecided.pop_front();
            }
        } else if repeats == returned {
            self.reject();
        }
    }

    fn reject(&mut self) {
        self.count = (self.count + 1).min(ROW);
        self.unlogged += 1;
    }

    /// The session used an item, or the follower got a new task.
    pub fn clear(&mut self) {
        *self = Self {
            prompts: self.prompts,
            unlogged: self.unlogged,
            ..Self::default()
        };
    }

    pub fn is_active(&self) -> bool {
        self.count >= ROW
    }

    /// Whether an automatic review has to wait, when the last review started at `last`.
    pub fn holds(&self, last: Option<u64>, now: u64) -> bool {
        self.is_active()
            && last
                .and_then(|last| now.checked_sub(last))
                .is_some_and(|passed| passed < PAUSE_MS)
    }

    /// Decides which reviews were rejected. Returns whether anything changed.
    pub fn decide(&mut self, records: &BTreeMap<usize, Record>, prompts: [u64; 2]) -> bool {
        let before = (self.unlogged, self.undecided.len(), self.prompts);
        self.prompts = prompts;
        let reviews = std::mem::take(&mut self.undecided);
        for items in reviews {
            let verdicts = items
                .iter()
                .filter_map(|index| records.get(index))
                .map(|record| match record.status() {
                    Status::Dismissed => Verdict::Rejected,
                    Status::Acked | Status::Resolved => Verdict::Used,
                    _ if record
                        .untouched_since()
                        .is_some_and(|at| prompts[1] > at + SAME_PROMPT_MS) =>
                    {
                        Verdict::Rejected
                    }
                    _ => Verdict::Open,
                });
            match verdicts.max() {
                Some(Verdict::Rejected) => self.reject(),
                Some(Verdict::Open) => self.undecided.push_back(items),
                Some(Verdict::Used) | None => {}
            }
        }
        before != (self.unlogged, self.undecided.len(), self.prompts)
    }
}

#[derive(Eq, Ord, PartialEq, PartialOrd)]
enum Verdict {
    Rejected,
    Open,
    Used,
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    const PUSHED: u64 = 1_000_000;

    fn records(status: &str, kind: &str) -> BTreeMap<usize, Record> {
        (0..20)
            .map(|index| {
                let record = json!({
                    "kind":kind, "severity":"high", "title":"A title", "detail":"", "evidence":"",
                    "fingerprint":format!("point-{index}"), "offered":false, "status":status,
                    "pushed_at":PUSHED, "updated_at":PUSHED,
                });
                (index, serde_json::from_value(record).unwrap())
            })
            .collect()
    }

    #[test]
    fn two_rejected_reviews_in_a_row_hold_the_next_one_for_half_an_hour() {
        let records = records("dismissed", "finding");
        let mut rejections = Rejections::default();
        let last = Some(PUSHED);
        rejections.reviewed(1, &[0], 0);
        assert!(rejections.decide(&records, [0; 2]));
        assert!(!rejections.decide(&records, [0; 2]));
        // A review without items is not rejected.
        rejections.reviewed(0, &[], 0);
        rejections.reviewed(1, &[1], 0);
        rejections.decide(&records, [0; 2]);
        assert!(!rejections.holds(last, PUSHED));
        // One that only repeats closed points is.
        rejections.reviewed(2, &[], 2);
        assert!(rejections.holds(last, PUSHED + PAUSE_MS - 1));
        assert!(!rejections.holds(last, PUSHED + PAUSE_MS));
        assert!(!rejections.holds(None, PUSHED));

        // Only the session ends it.
        rejections.reviewed(0, &[], 0);
        assert!(rejections.is_active());
        rejections.clear();
        assert!(!rejections.holds(last, PUSHED));
        assert_eq!(rejections.unlogged, 3);
    }

    #[test]
    fn older_builds_and_this_one_read_the_same_state() {
        let saved =
            json!({"count":7, "skipped":3, "undecided":[[1]], "unlogged":1, "prompts":[2, 1]});
        let mut rejections: Rejections = serde_json::from_value(saved).unwrap();
        assert!(rejections.is_active());
        rejections.reviewed(1, &[], 1);
        // An older build doubles its pause with each count above 3.
        assert_eq!(json!(rejections)["count"], ROW);
    }

    #[test]
    fn only_a_finding_left_through_two_prompts_counts_as_rejected() {
        let later = PUSHED + SAME_PROMPT_MS;
        for (status, kind, prompts, rejected) in [
            ("delivered", "finding", [later + 2, later + 1], true),
            // The prompt that carried the item does not count.
            ("delivered", "finding", [later + 2, later], false),
            ("delivered", "note", [later + 2, later + 1], false),
            ("new", "finding", [later + 2, later + 1], false),
            ("acked", "finding", [later + 2, later + 1], false),
            ("resolved", "finding", [later + 2, later + 1], false),
        ] {
            let mut rejections = Rejections::default();
            for index in 0..2 {
                rejections.reviewed(1, &[index], 0);
            }
            rejections.decide(&records(status, kind), prompts);
            assert_eq!(rejections.is_active(), rejected, "{status} {kind}");
        }
    }

    #[test]
    fn one_used_item_keeps_a_review_from_being_rejected() {
        let mut records = records("dismissed", "finding");
        records.extend(records_of_one(5, "resolved"));
        let mut rejections = Rejections::default();
        for _ in 0..2 {
            rejections.reviewed(2, &[4, 5], 0);
        }
        rejections.decide(&records, [0; 2]);
        assert!(!rejections.is_active());
    }

    fn records_of_one(index: usize, status: &str) -> Option<(usize, Record)> {
        records(status, "finding").remove_entry(&index)
    }
}
