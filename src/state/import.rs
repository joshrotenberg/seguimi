//! Moves follower files of older builds into the journal.

use super::*;

const SERVER_START_MS: u64 = 30_000;

impl Store {
    /// Imports every follower file that no server uses, until the store is
    /// busy. The rest stay readable as files until a later server start or a
    /// lease imports them.
    pub fn import_followers(&self) -> Result<()> {
        let journal = self.journal()?;
        for id in ids(&self.followers())? {
            let imported = self.open_lease(id).and_then(|lease| match lease {
                Some(_lease) => self.import(journal, id),
                None => Ok(()),
            });
            if let Err(error) = imported {
                eprintln!(
                    "seguimi: could not import follower {id} yet: {}",
                    bounded_redaction(&error.to_string(), 256)
                );
                if is_busy(&error) {
                    break;
                }
            }
        }
        self.prune_reviewers_logged();
        Ok(())
    }

    /// The caller holds the lease. A file that is still there wins over the
    /// journal: either an import was interrupted, or the user went back to an
    /// older build that continued with the file.
    pub(super) fn import(&self, journal: &Journal, id: Uuid) -> Result<()> {
        let path = self.path(id);
        if !path.try_exists()? {
            return Ok(());
        }
        // An older server changes an inactive follower under this lock alone.
        let _lock = lock(&self.lock_path(id), true)?;
        let Some(doc) = read(&path)? else {
            return Ok(());
        };
        let mut definition = Definition::from_doc(doc)?;
        definition.cap_updates();
        let written = modified_ms(&path).unwrap_or_else(now_ms);
        for record in definition.findings.values_mut() {
            record.upgrade(written);
        }
        definition.reviewer_indexed |= self.index_reviewer(&definition);
        let imported = self.followers().join("imported");
        fs::create_dir_all(&imported)?;
        journal.import(id, &definition.to_rows()?, written)?;
        fs::rename(&path, imported.join(format!("{id}.json")))?;
        let target = &definition.target.key;
        if SessionKey::valid_id(&target.id) {
            // An obsolete entry is harmless because its file is gone.
            let index = self.followers().join("by-session");
            let session = index.join(target.provider.name()).join(&target.id);
            let _ = remove_file(&session.join(format!("{id}.json")));
        }
        Ok(())
    }

    /// Hooks stop asking a session to reload once its server has the journal.
    pub fn session_reloaded(&self, key: &SessionKey) -> Result<()> {
        self.journal()?.session_seen(key.provider.name(), &key.id)
    }

    /// Whether an older server still runs followers of this session, at most
    /// once an hour. A server marks the sessions of its host within seconds, so a
    /// session that just started or was resumed is not asked yet.
    pub fn should_reload(&self, key: &SessionKey) -> Result<bool> {
        let dir = self.root.join("reload-told");
        let told = dir.join(format!("{}-{}", key.provider, key.id));
        let hour = 60 * 60 * 1000;
        if modified_ms(&told).is_some_and(|at| now_ms().saturating_sub(at) < hour) {
            return Ok(false);
        }
        #[derive(Deserialize)]
        struct Owned {
            owner: Option<Owner>,
        }
        let owner = Owner::Session(key.clone());
        let runs_file = ids(&self.followers())?.into_iter().any(|id| {
            self.is_leased(id).unwrap_or(false)
                && read_logged::<Owned>(&self.path(id))
                    .is_some_and(|follower| follower.owner.as_ref() == Some(&owner))
        });
        let outdated = runs_file
            || match self.journal() {
                Ok(journal) => {
                    !journal.is_session_seen(key.provider.name(), &key.id)?
                        && self
                            .registered_at(key)?
                            .is_none_or(|at| now_ms().saturating_sub(at) >= SERVER_START_MS)
                }
                Err(_) => false,
            };
        if outdated {
            fs::create_dir_all(&dir)?;
            write(&told, &now_ms())?;
        }
        Ok(outdated)
    }
}
