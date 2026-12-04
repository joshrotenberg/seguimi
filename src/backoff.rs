//! How often a follower's reviews were rejected in a row, which slows it down.

use std::collections::{BTreeMap, VecDeque};

use serde::{Deserialize, Serialize};

use crate::findings::{Record, Status};

const LIMIT: u32 = 7;
/// Rejected reviews in a row before a trigger is skipped.
const START: u32 = 3;
/// The transcript has the prompt that carried an item around the time of its push.
const SAME_PROMPT_MS: u64 = 5000;

#[derive(Debug, Default, Deserialize, Serialize)]
#[serde(default)]
pub struct Rejections {
    /// Rejected reviews in a row, up to `LIMIT`.
    count: u32,
    /// Triggers skipped since the last review.
    skipped: u32,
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
        self.skipped = 0;
        if returned == 0 {
            self.count = self.count.saturating_sub(1);
        } else if !items.is_empty() {
            self.undecided.push_back(items.to_vec());
            if self.undecided.len() > LIMIT as usize {
                self.undecided.pop_front();
            }
        } else if repeats == returned {
            self.reject();
        }
    }

    fn reject(&mut self) {
        self.count = (self.count + 1).min(LIMIT);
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

    /// After a restart, the trigger that was skipped last comes again.
    pub fn restarted(&mut self) {
        self.skipped = self.skipped.saturating_sub(1);
    }

    pub fn is_active(&self) -> bool {
        self.count >= START
    }

    /// Whether to skip a trigger. `None` when nothing changed.
    pub fn skip(&mut self, records: &BTreeMap<usize, Record>, prompts: [u64; 2]) -> Option<bool> {
        let before = (self.count, self.undecided.len(), self.prompts);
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
        let skips = if self.is_active() {
            1 << (self.count - START)
        } else {
            0
        };
        let skip = self.skipped < skips;
        self.skipped += u32::from(skip);
        (skip || before != (self.count, self.undecided.len(), self.prompts)).then_some(skip)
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

    /// How many triggers are skipped before the next review.
    fn skipped(rejections: &mut Rejections, records: &BTreeMap<usize, Record>) -> usize {
        std::iter::from_fn(|| {
            let skip = rejections.skip(records, rejections.prompts);
            skip.filter(|skip| *skip)
        })
        .count()
    }

    #[test]
    fn rejected_reviews_skip_more_triggers_each_time_and_recover() {
        let records = records("dismissed", "finding");
        let mut rejections = Rejections::default();
        let skips: Vec<_> = (0..9)
            .map(|index| {
                rejections.reviewed(1, &[index], 0);
                skipped(&mut rejections, &records)
            })
            .collect();
        assert_eq!(skips, [0, 0, 1, 2, 4, 8, 16, 16, 16]);
        rejections.reviewed(0, &[], 0);
        assert_eq!(skipped(&mut rejections, &records), 8);
        // A review that only repeats closed points is rejected at once.
        rejections.reviewed(2, &[], 2);
        assert_eq!(skipped(&mut rejections, &records), 16);
        rejections.clear();
        assert_eq!(skipped(&mut rejections, &records), 0);
        assert_eq!(rejections.unlogged, 10);

        for index in 10..13 {
            rejections.reviewed(1, &[index], 0);
        }
        // The turn that was skipped comes again after a restart.
        assert_eq!(rejections.skip(&records, [0; 2]), Some(true));
        rejections.restarted();
        assert_eq!(skipped(&mut rejections, &records), 1);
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
            for index in 0..3 {
                rejections.reviewed(1, &[index], 0);
            }
            rejections.skip(&records(status, kind), prompts);
            assert_eq!(rejections.is_active(), rejected, "{status} {kind}");
        }
    }

    #[test]
    fn one_used_item_keeps_a_review_from_being_rejected() {
        let mut records = records("dismissed", "finding");
        records.extend(records_of_one(5, "resolved"));
        let mut rejections = Rejections::default();
        for _ in 0..3 {
            rejections.reviewed(2, &[4, 5], 0);
        }
        rejections.skip(&records, [0; 2]);
        assert!(!rejections.is_active());
    }

    fn records_of_one(index: usize, status: &str) -> Option<(usize, Record)> {
        records(status, "finding").remove_entry(&index)
    }
}
