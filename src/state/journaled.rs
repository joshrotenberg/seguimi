//! The follower operations of a store that keeps followers in the journal.

use super::*;
use crate::journal::Follower;

impl Definition {
    fn to_rows(&self) -> Result<Follower> {
        let Value::Object(mut doc) = serde_json::to_value(self)? else {
            unreachable!("a definition is an object");
        };
        let items = match doc.remove("findings") {
            Some(Value::Object(items)) => items,
            _ => unreachable!("findings are an object"),
        };
        Ok(Follower {
            last_review: doc.remove("last_review").filter(|review| !review.is_null()),
            items: items
                .into_iter()
                .map(|(index, item)| Ok((index.parse()?, item)))
                .collect::<Result<_>>()?,
            doc,
        })
    }

    pub(super) fn from_rows(follower: Follower) -> Result<Self> {
        let mut doc = follower.doc;
        let items = follower.items.into_iter();
        doc.insert(
            "findings".into(),
            items
                .map(|(index, item)| (index.to_string(), item))
                .collect(),
        );
        doc.insert("last_review".into(), follower.last_review.into());
        Ok(serde_json::from_value(doc.into())?)
    }
}

impl Store {
    /// Opens the journal on first use, so a process that never reads followers
    /// does not touch it.
    pub(super) fn journal(&self) -> Result<Option<&Journal>> {
        let Some(journal) = &self.journal else {
            return Ok(None);
        };
        if journal.get().is_none() {
            let opened = Journal::open(self.root.join("journal.db"))?;
            let _ = journal.set(opened);
        }
        Ok(journal.get())
    }

    pub(super) fn lease_journaled(&self, journal: &Journal, id: Uuid) -> Result<Option<Lease>> {
        let lease = self.open_lease(id)?;
        if lease.is_some() && !journal.exists(id)? {
            remove_file(&self.lease_path(id))?;
            return Ok(None);
        }
        Ok(lease)
    }

    pub(super) fn create_journaled(
        &self,
        journal: &Journal,
        definition: &Definition,
    ) -> Result<Lease> {
        check_target(definition)?;
        let rows = definition.to_rows()?;
        let lease = self
            .open_lease(definition.id)?
            .ok_or("new follower lease is already held")?;
        if let Err(error) = journal.create(definition.id, &rows) {
            let _ = remove_file(&self.lease_path(definition.id));
            return Err(error);
        }
        Ok(lease)
    }

    pub(super) fn update_journaled<T>(
        &self,
        journal: &Journal,
        id: Uuid,
        blocking: bool,
        change: impl FnOnce(&mut Definition) -> Result<Option<T>>,
    ) -> Result<Option<T>> {
        let mut readable = false;
        let updated = journal.update(id, blocking, |follower| {
            let mut definition = Definition::from_rows(follower)?;
            readable = true;
            let target = definition.target.key.clone();
            let next_finding = definition.next_finding;
            let Some(result) = change(&mut definition)? else {
                return Ok(None);
            };
            if definition.target.key != target {
                check_target(&definition)?;
            }
            definition.cap_history();
            let added = definition.next_finding > next_finding;
            Ok(Some((definition.to_rows()?, (result, added))))
        });
        let updated = match updated {
            Err(error) if !blocking && !readable => {
                log_unreadable(&self.path(id), &error);
                None
            }
            updated => updated?,
        };
        Ok(updated.map(|(result, added)| {
            self.changed.notify_one();
            if added {
                self.list_changed.notify_one();
            }
            result
        }))
    }

    pub(super) fn remove_journaled(&self, journal: &Journal, id: Uuid) -> Result<()> {
        journal.remove(id)?;
        let _ = remove_file(&self.lease_path(id));
        self.prune_reviewers_logged();
        Ok(())
    }
}

fn check_target(definition: &Definition) -> Result<()> {
    if !SessionKey::valid_id(&definition.target.key.id) {
        return Err("invalid target session ID".into());
    }
    Ok(())
}
