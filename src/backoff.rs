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
