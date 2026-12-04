//! Removes old history from the journal.

use super::{journaled::KEPT_REVIEWS, *};

impl Definition {
    /// Closes the items that nobody dealt with since `before`, and removes the
    /// ones that were closed before then. Returns whether there were any.
    fn expire(&mut self, before: u64) -> bool {
        let old: Vec<_> = self
            .findings
            .iter()
            // Items of early builds have no time.
            .filter(|(_, record)| (1..before).contains(&record.updated_at()))
            .map(|(index, record)| {
                (
                    *index,
                    record.is_open() || record.status() == Status::Disputed,
                )
            })
            .collect();
        for (index, waits) in &old {
            if !waits {
                self.remove_item(*index);
            } else if let Some(record) = self.findings.get_mut(index) {
                record.set_status(Status::Expired, now_ms());
            }
        }
        !old.is_empty()
    }
}

impl Store {
    /// Removes what is older than `days`, one follower at a time, until the
    /// store is busy. The next server start continues.
    pub fn remove_old_history(&self, days: u32) {
        let before = now_ms().saturating_sub(u64::from(days) * 24 * 60 * 60 * 1000);
        if let Err(error) = self.remove_before(before) {
            eprintln!(
                "seguimi: could not remove old history yet: {}",
                bounded_redaction(&error.to_string(), 256)
            );
        }
    }

    pub(super) fn remove_before(&self, before: u64) -> Result<()> {
        let Some(journal) = self.journal()? else {
            return Ok(());
        };
        for id in journal.idle(before)? {
            // A server can run a follower whose session is idle.
            if let Some(_lease) = self.open_lease(id)?
                && !self.path(id).try_exists()?
            {
                journal.delete(id, before)?;
                remove_file(&self.lease_path(id))?;
            }
        }
        self.prune_reviewers_logged();
        for id in journal.ids()? {
            journal.remove_history(id, before, KEPT_REVIEWS, |follower| {
                let mut definition = Definition::from_rows(follower)?;
                if !definition.expire(before) {
                    return Ok(None);
                }
                definition.to_rows().map(Some)
            })?;
        }
        Ok(())
    }
}
