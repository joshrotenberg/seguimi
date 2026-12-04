//! The follower operations of a store that keeps followers in the journal.

use super::*;
use crate::journal::{Event, Follower, Rows, Wanted};
use crate::log::Entry;

/// A fresh reviewer conversation is told about these reviews.
pub(super) const KEPT_REVIEWS: u32 = 10;

impl Definition {
    pub(super) fn to_rows(&self) -> Result<Follower> {
        let Value::Object(mut doc) = serde_json::to_value(self)? else {
            unreachable!("a definition is an object");
        };
        let items = match doc.remove("findings") {
            Some(Value::Object(items)) => items,
            _ => unreachable!("findings are an object"),
        };
        let mut added = self.added.clone();
        for (index, record) in &self.findings {
            let events = record.events.iter().cloned();
            added
                .item_events
                .extend(events.map(|(actor, event)| (*index, actor, event)));
        }
        Ok(Follower {
            added,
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
        let mut definition: Self = serde_json::from_value(doc.into())?;
        definition.added = follower.added;
        Ok(definition)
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
            let path = self.journal_path();
            let opened = if self.hook {
                Journal::open_for_hook(path)?
            } else {
                Journal::open(path)?
            };
            let _ = journal.set(opened);
        }
        Ok(journal.get())
    }

    pub(super) fn journal_path(&self) -> PathBuf {
        self.root.join("journal.db")
    }

    /// What the user has to know about the journal.
    pub fn warning(&self) -> Option<String> {
        let checked = self.journal().and_then(|journal| match journal {
            Some(journal) => journal.check_version(),
            None => Ok(()),
        });
        checked.err().map(|error| error.to_string())
    }

    /// Runs a hook's changes. With the journal, followers have only the items that
    /// `needs` names, because they can have thousands, and `work` first runs on
    /// what is saved, so that a hook with nothing to say does not write. It runs
    /// again inside the transaction that saves its changes. `None` means that
    /// the store was busy.
    pub fn batch<T>(
        &self,
        event: &str,
        needs: impl Fn(&Definition) -> Wanted,
        work: impl Fn(&mut Batch) -> Result<T>,
    ) -> Result<Option<T>> {
        let Some(journal) = self.journal()? else {
            return work(&mut Batch::new(self, event, &needs, None)).map(Some);
        };
        let run = |rows: &Rows| {
            let mut batch = Batch::new(self, event, &needs, Some(rows));
            let result = work(&mut batch)?;
            Ok((result, batch.changed, batch.entries))
        };
        let (result, changed, entries) = journal.view(run)?;
        if changed.is_empty() && entries.is_empty() {
            return Ok(Some(result));
        }
        journal.batch(|rows| {
            let (result, changed, entries) = run(rows)?;
            for (id, follower) in &changed {
                rows.put(*id, follower)?;
            }
            for entry in entries {
                rows.add_io(entry.at, &serde_json::to_string(&entry)?)?;
            }
            Ok(result)
        })
    }

    /// Records what came into a session, or a change of settings. It is for the
    /// report only, so a failure is printed and ignored.
    pub fn record(&self, entry: Entry) {
        let saved = self.journal().and_then(|journal| match journal {
            None => {
                self.log().write(&entry);
                Ok(())
            }
            // The history of the follower has it.
            Some(_) if matches!(entry.event, log::Event::Configure { .. }) => Ok(()),
            Some(journal) => journal.add_io(entry.at, &serde_json::to_string(&entry)?),
        });
        if let Err(error) = saved {
            eprintln!(
                "seguimi: could not record session input: {}",
                bounded_redaction(&error.to_string(), 256)
            );
        }
    }

    /// Records a review that ended after its follower was removed.
    pub fn record_removed(&self, entry: &Entry) -> Result<()> {
        if let Some(journal) = self.journal()?
            && let Some(id) = entry.follower
        {
            journal.add_review(id, entry.at, &serde_json::to_string(entry)?)?;
        }
        Ok(())
    }

    /// Reviews and session input since `after`, oldest first. The review log has
    /// those of servers without the journal.
    pub fn entries(&self, after: u64) -> Result<Vec<Entry>> {
        let mut entries = self.log().read(after)?;
        if let Some(journal) = self.journal()? {
            let recorded = journal.entries(after)?;
            // Other builds can write entries that this one does not know.
            entries.extend(
                recorded
                    .iter()
                    .filter_map(|it| serde_json::from_str(it).ok()),
            );
            entries.sort_by_key(|entry| entry.at);
        }
        Ok(entries)
    }

    /// The last ten reviews that were not cancelled, oldest first.
    pub fn recent_reviews(&self, id: Uuid) -> Result<Vec<Review>> {
        let Some(journal) = self.journal()? else {
            return Ok(Vec::new());
        };
        let reviews = journal.reviews(id, KEPT_REVIEWS)?.into_iter();
        Ok(reviews
            .map(serde_json::from_value)
            .collect::<std::result::Result<_, _>>()?)
    }

    pub(super) fn lease_journaled(&self, journal: &Journal, id: Uuid) -> Result<Option<Lease>> {
        let Some(lease) = self.open_lease(id)? else {
            return Ok(None);
        };
        self.import(journal, id)?;
        if !journal.seen(id)? {
            remove_file(&self.lease_path(id))?;
            return Ok(None);
        }
        Ok(Some(lease))
    }

    pub(super) fn create_journaled(
        &self,
        journal: &Journal,
        definition: &Definition,
    ) -> Result<Lease> {
        check_target(definition)?;
        let mut rows = definition.to_rows()?;
        let (at, name) = (now_ms(), "created");
        rows.added.events.push(Event {
            at,
            name,
            text: None,
        });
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
        if self.path(id).try_exists()? {
            if !blocking {
                return Ok(None);
            }
            match self.open_lease(id)? {
                Some(_lease) => self.import(journal, id)?,
                None => {
                    return Err(
                        "An older server still runs this follower. Reload its session first."
                            .into(),
                    );
                }
            }
        }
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
            definition.cap_updates();
            let added = definition.next_finding > next_finding;
            Ok(Some((definition.to_rows()?, (result, added))))
        });
        let updated = match updated {
            Err(error) if !blocking && !readable => {
                log_unreadable(&self.saved_at(id), &error);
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

/// The followers of one hook, and its changes to them.
pub struct Batch<'a> {
    store: &'a Store,
    /// The hook event.
    event: &'a str,
    needs: &'a dyn Fn(&Definition) -> Wanted,
    /// Set with the journal. The file store saves each change at once.
    rows: Option<&'a Rows<'a>>,
    read: BTreeMap<Uuid, Definition>,
    changed: BTreeMap<Uuid, Follower>,
    entries: Vec<Entry>,
}

impl<'a> Batch<'a> {
    fn new(
        store: &'a Store,
        event: &'a str,
        needs: &'a dyn Fn(&Definition) -> Wanted,
        rows: Option<&'a Rows<'a>>,
    ) -> Self {
        Self {
            store,
            event,
            needs,
            rows,
            read: BTreeMap::new(),
            changed: BTreeMap::new(),
            entries: Vec::new(),
        }
    }

    /// Records what the hook adds to the session.
    pub fn record(&mut self, entry: Entry) {
        match self.rows {
            Some(_) => self.entries.push(entry),
            None => self.store.record(entry),
        }
    }

    /// Leaves out followers that are missing or unreadable.
    pub fn read(&mut self, ids: &[Uuid]) -> &BTreeMap<Uuid, Definition> {
        for id in ids {
            if !self.read.contains_key(id)
                && let Some(definition) = self.take(*id)
            {
                self.read.insert(*id, definition);
            }
        }
        &self.read
    }

    fn take(&mut self, id: Uuid) -> Option<Definition> {
        let Some(rows) = self.rows else {
            return self.store.get_readable(id);
        };
        let read = self.read.remove(&id);
        read.or_else(|| {
            self.load(rows, id).unwrap_or_else(|error| {
                log_unreadable(&self.store.saved_at(id), &error);
                None
            })
        })
    }

    fn load(&self, rows: &Rows, id: Uuid) -> Result<Option<Definition>> {
        if let Some(follower) = self.changed.get(&id) {
            return Definition::from_rows(follower.clone()).map(Some);
        }
        let Some(follower) = rows.get(id)? else {
            return Ok(None);
        };
        let mut definition = Definition::from_rows(follower)?;
        for (index, item) in rows.items(id, &(self.needs)(&definition))? {
            let record = serde_json::from_str(&item)?;
            definition.findings.insert(index, record);
        }
        Ok(Some(definition))
    }

    /// Skips a follower that is missing, unreadable or busy.
    pub fn update<T>(
        &mut self,
        id: Uuid,
        change: impl FnOnce(&mut Definition) -> Result<Option<T>>,
    ) -> Result<Option<T>> {
        if self.rows.is_none() {
            return self.store.update(id, false, change);
        }
        let Some(mut definition) = self.take(id) else {
            return Ok(None);
        };
        let result = change(&mut definition)?;
        if result.is_some() {
            for record in definition.findings.values_mut() {
                for (_, event) in &mut record.events {
                    event.text = Some(self.event.to_owned());
                }
            }
            self.changed.insert(id, definition.to_rows()?);
        }
        Ok(result)
    }
}

fn check_target(definition: &Definition) -> Result<()> {
    if !SessionKey::valid_id(&definition.target.key.id) {
        return Err("invalid target session ID".into());
    }
    Ok(())
}
