#[path = "resources.rs"]
mod resources;

use std::{
    cmp::Reverse,
    collections::{BTreeSet, HashMap, HashSet},
    path::PathBuf,
    sync::{Arc, Mutex},
    time::Duration,
};

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use tokio::time::{Instant, sleep_until, timeout_at};
use tower_mcp::{
    CallToolResult, McpRouter, ProtocolSupport, StdioTransport, ToolBuilder,
    extract::{Json, State},
    transport::StdioPipes,
};
use uuid::Uuid;

use crate::{
    Result,
    config::{self, Config, HISTORY_LIMIT, Patch, Reviewer, Settings},
    documents::{
        self, ChangedItem, ChangedItems, Confirmation, Counts, FollowerDetail, FollowerDocument,
        FollowerTarget, FollowersPage, LastReview, PublicReview, ReviewNowConfirmation,
        ReviewSummary, Summary, Update, UpdatesPage, View,
    },
    findings::{Id, Status},
    follower::{self, History},
    health::Health,
    log::{self, Size},
    process,
    reviewer::Launcher,
    session::redact::redact_str,
    state::{Definition, Lease, Owner, Registration, SessionKey, Store, Target, UpdateEvent},
    text::bounded_redaction,
    turns::{Budget, Control, Live, ReviewNow},
};

const STARTUP_WAIT: Duration = Duration::from_secs(30);
const HARD_RESTORE_TIMES: [Duration; 3] = [
    Duration::from_secs(1),
    Duration::from_secs(5),
    Duration::from_secs(15),
];
const LEASE_WAIT_LIMIT: Duration = Duration::from_secs(60);
const STDIO_DRAIN_LIMIT: Duration = Duration::from_secs(5);
const MAX_FOLLOWERS: usize = 16;

struct App {
    launcher: Arc<Launcher>,
    depth: u64,
    config: Config,
    store: Store,
    host: Option<process::Identity>,
    live: Mutex<LiveFollowers>,
    resources: resources::Subscriptions,
    /// The Codex session that last named itself in a tool call.
    caller: Mutex<Option<SessionKey>>,
    startup_lock: tokio::sync::Mutex<StartupAttempts>,
    /// The last one that was logged, until a pass succeeds.
    startup_error: Mutex<Option<String>>,
}

#[derive(Default)]
struct LiveFollowers {
    closed: bool,
    followers: HashMap<Uuid, Live>,
    provisional: HashSet<Uuid>,
}

impl LiveFollowers {
    fn admit(&self) -> Result<()> {
        if self.closed {
            return Err("server is shutting down".into());
        }
        if self
            .followers
            .values()
            .filter(|follower| follower.active())
            .count()
            >= MAX_FOLLOWERS
        {
            return Err("Follower limit reached. Unfollow a session first.".into());
        }
        Ok(())
    }
}

#[derive(Default)]
struct StartupAttempts {
    session: Option<SessionKey>,
    complete: bool,
    followers: HashMap<Uuid, StartupAttempt>,
    auto_follow: StartupAttempt,
}

#[derive(Default)]
struct StartupAttempt {
    hard_since: Option<Instant>,
    failures: usize,
    lease_since: Option<Instant>,
    lease_polls: u32,
    next: Option<Instant>,
}

impl StartupAttempt {
    fn exhausted(&self) -> bool {
        self.failures >= HARD_RESTORE_TIMES.len()
    }

    fn waiting(&self) -> bool {
        self.next.is_some_and(|next| Instant::now() < next)
    }

    fn hard_failure(&mut self) -> bool {
        let now = Instant::now();
        self.lease_since = None;
        self.lease_polls = 0;
        // A healthy follower restores immediately. Once a hard failure is
        // observed, confirm it with at most three scheduled attempts.
        let since = if let Some(since) = self.hard_since {
            self.failures += 1;
            since
        } else {
            self.hard_since = Some(now);
            now
        };
        self.next = HARD_RESTORE_TIMES
            .get(self.failures)
            .map(|delay| since + *delay);
        !self.exhausted()
    }

    fn busy_lease(&mut self) -> bool {
        let now = Instant::now();
        let since = *self.lease_since.get_or_insert(now);
        let deadline = since + LEASE_WAIT_LIMIT;
        let next = if now >= deadline {
            now + Duration::from_secs(30)
        } else {
            let delay = Duration::from_millis(250) * 2_u32.pow(self.lease_polls.min(3));
            self.lease_polls = self.lease_polls.saturating_add(1);
            (now + delay).min(deadline)
        };
        self.next = Some(next);
        now >= deadline
    }
}

#[cfg(test)]
#[test]
fn held_leases_keep_polling_after_the_fast_restore_window() {
    let mut attempt = StartupAttempt {
        lease_since: Some(Instant::now() - LEASE_WAIT_LIMIT),
        ..Default::default()
    };
    assert!(attempt.busy_lease());
    assert!(!attempt.exhausted());
    assert!(attempt.next.unwrap() > Instant::now() + Duration::from_secs(29));
}

#[derive(PartialEq, Eq)]
enum RestoreOutcome {
    Restored,
    Busy,
    Skipped,
}

enum StartupProgress {
    WaitingForRegistration,
    WaitingForFollowers,
    Complete,
}

/// Inactive followers that one `followers` result lists.
const INACTIVE_FOLLOWERS: usize = 10;
/// Inactive followers that the hint of one `follow` result names.
const HINTED_FOLLOWERS: usize = 3;
/// Items that one `item` call can change.
const MAX_CHANGED_ITEMS: usize = 50;

#[derive(Clone, Copy)]
enum AccessFollower {
    LiveOnly,
    Restore,
    Resume,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct FollowInput {
    /// Target session ID or unique prefix. Omit to follow the host session.
    session: Option<String>,
    /// Provider of the target session, either claude or codex.
    provider: Option<String>,
    /// Adopt an inactive follower instead of creating a new one.
    adopt: Option<String>,
    #[serde(flatten)]
    patch: Patch,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct FollowerId {
    /// The follower ID returned by follow.
    id: String,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct ReviewNowInput {
    /// The follower ID returned by follow.
    id: String,
    /// Wait this long for the review to end, from 1 to 300 seconds. Keep it
    /// below the host's limit for a tool call.
    wait_seconds: Option<u64>,
}

#[derive(Default, Deserialize, JsonSchema)]
#[serde(default, deny_unknown_fields)]
struct FollowersInput {
    /// Include stored followers outside the current working directory.
    all: bool,
    /// Include configuration, provenance and the full review record.
    detail: bool,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct Updates {
    id: String,
    /// Read after this cursor. Omit to continue from the shared read cursor.
    after: Option<usize>,
    /// Maximum updates to return, from 1 to 100. Defaults to 10.
    limit: Option<usize>,
    /// Include detail and evidence with each update.
    #[serde(default)]
    detail: bool,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct ItemInput {
    /// The ID or URI of an item.
    id: Option<String>,
    /// Several items, in place of id, for ack, dismiss and resolve.
    ids: Option<Vec<String>>,
    action: ItemAction,
    /// The comment, or the reason for ack, dismiss or resolve.
    text: Option<String>,
    /// Top-level fields to select on get. ID and status are always included.
    fields: Option<Vec<String>>,
    /// Maximum characters per long text field on get.
    max_chars: Option<usize>,
    /// Latest comments to include on get. Defaults to five; zero omits all.
    #[serde(alias = "notes_limit")]
    comments_limit: Option<usize>,
    /// Rechecks to include on get. Defaults to five; zero omits all.
    rechecks_limit: Option<usize>,
}

#[derive(Clone, Copy, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
enum ItemAction {
    Get,
    Ack,
    Dismiss,
    Resolve,
    Reopen,
    #[serde(alias = "note")]
    Comment,
}

impl ItemAction {
    /// The name of the action when a text gives its reason.
    fn reason(self) -> Option<&'static str> {
        match self {
            Self::Ack => Some("ack"),
            Self::Dismiss => Some("dismiss"),
            Self::Resolve => Some("resolve"),
            Self::Get | Self::Reopen | Self::Comment => None,
        }
    }

    fn closes(self) -> bool {
        self.reason().is_some()
    }
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct Configure {
    id: String,
    #[serde(flatten)]
    patch: Patch,
}

#[derive(Debug)]
struct AmbiguousSession(Vec<Value>);

impl std::fmt::Display for AmbiguousSession {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            formatter,
            "Several sessions share the nearest host. Pass the session ID in 'session'. Candidates: {}",
            json!(self.0)
        )
    }
}

impl std::error::Error for AmbiguousSession {}

impl App {
    fn host_registrations(&self) -> Result<Vec<Registration>> {
        self.host
            .filter(|host| process::live(*host))
            .map_or_else(|| Ok(Vec::new()), |host| self.store.registered(host))
    }

    fn registrations(&self) -> Result<Vec<Registration>> {
        let mut registrations = self.ordinary_registrations()?;
        if let Some(caller) = &*self.caller.lock().unwrap() {
            registrations.retain(|registration| registration.target.key == *caller);
        }
        Ok(registrations)
    }

    fn ordinary_registrations(&self) -> Result<Vec<Registration>> {
        // A descendant server's host belongs to the reviewer launch tree,
        // even before seguimi observes the reviewer's native ID.
        if self.depth > 0 {
            return Ok(Vec::new());
        }
        let mut ordinary = Vec::new();
        for registration in self.host_registrations()? {
            if !self.reviewer_target(&registration.target)? {
                ordinary.push(registration);
            }
        }
        Ok(ordinary)
    }

    fn reviewer_target(&self, target: &Target) -> Result<bool> {
        Ok(self.store.reviewer_depth(&target.key)?.is_some())
    }

    fn target_depth(&self, target: &Target, previous: u64) -> Result<u64> {
        let depth = self
            .depth
            .max(previous)
            .max(self.store.reviewer_depth(&target.key)?.unwrap_or(0))
            .max(u64::from(target.has_reviewer_prompt()));
        if depth > self.config.max_depth {
            return Err(format!(
                "Follower depth {depth} exceeds max_depth {}. Raise max_depth or SEGUIMI_MAX_DEPTH to allow it.",
                self.config.max_depth
            ).into());
        }
        Ok(depth)
    }

    fn current(registrations: &[Registration]) -> Result<Option<&Target>> {
        match registrations {
            [] => Ok(None),
            [registration] => Ok(Some(&registration.target)),
            _ => {
                let candidates = registrations
                    .iter()
                    .map(|registration| {
                        json!({
                            "id": registration.target.key.id,
                            "provider": registration.target.key.provider,
                            "cwd": registration.target.cwd.as_ref().map(|path| bounded_redaction(&path.to_string_lossy(), 4096)),
                            "started_at": registration.started_at,
                        })
                    })
                    .collect::<Vec<_>>();
                Err(AmbiguousSession(candidates).into())
            }
        }
    }

    /// Codex names the calling session in each tool call. One daemon can host
    /// several sessions, and the caller may not have registered yet.
    pub fn note_caller(&self, meta: &Map<String, Value>) {
        let id = |key| meta.get(key).and_then(Value::as_str);
        let Some(session) = id("sessionId").or_else(|| id("threadId")) else {
            return;
        };
        // A subagent's thread differs from its session.
        if id("threadId").is_some_and(|thread| thread != session) {
            return;
        }
        *self.caller.lock().unwrap() = Some(SessionKey {
            provider: crate::session::Provider::Codex,
            id: session.to_owned(),
        });
    }

    async fn follow(&self, input: FollowInput) -> Result<Value> {
        let registrations = self.registrations()?;
        let provider = input
            .provider
            .as_deref()
            .map(str::parse::<crate::session::Provider>)
            .transpose()?;
        if let Some(id) = input.adopt.as_deref() {
            return self
                .adopt(
                    id,
                    input.session.as_deref(),
                    provider,
                    input.patch,
                    &registrations,
                )
                .await;
        }
        let target = self
            .target(
                &registrations,
                input.session.as_deref(),
                provider,
                input
                    .patch
                    .initial_context_bytes
                    .unwrap_or(self.config.defaults.initial_context_bytes),
            )
            .await?;
        let owner = self.owner_for(&registrations, &target);
        let settings = self.config.defaults.clone().tool_patched(input.patch)?;
        let hint = if input.session.is_none() {
            self.adoption_hint(&target)?
        } else {
            None
        };
        let id = self
            .start(owner, target, settings, false)
            .await?
            .expect("explicit follow creates a follower");
        let mut result = self.with_reviewer(id, confirmation(id, "idle"));
        if let Some(hint) = hint {
            result["hint"] = hint;
        }
        Ok(result)
    }

    fn adoption_hint(&self, target: &Target) -> Result<Option<Value>> {
        let Some(cwd) = &target.cwd else {
            return Ok(None);
        };
        let mut candidates = Vec::new();
        for id in self.store.ids()? {
            if let Some(definition) = self.store.get_readable(id)
                && definition.target.cwd.as_ref() == Some(cwd)
                && !self.reviewer_target(&definition.target)?
                && !self.store.is_leased(id)?
            {
                candidates.push((self.store.last_active(&definition), definition));
            }
        }
        candidates.sort_unstable_by_key(|(at, item)| Reverse((*at, item.id)));
        let more = candidates.len().saturating_sub(HINTED_FOLLOWERS);
        let followers: Vec<_> = candidates
            .iter()
            .take(HINTED_FOLLOWERS)
            .map(|(_, item)| {
                json!({
                    "id": item.id,
                    "owner": item.owner,
                    "items": item_counts(item),
                })
            })
            .collect();
        Ok((!followers.is_empty()).then(|| json!({
            "message": "Inactive followers share this working directory. Use follow with adopt to take one over. It keeps following its earlier session unless you also pass session. If both then follow the same session, unfollow the new one.",
            "followers": followers,
            "more": more,
        })))
    }

    async fn target(
        &self,
        registrations: &[Registration],
        session: Option<&str>,
        provider: Option<crate::session::Provider>,
        initial_limit: usize,
    ) -> Result<Target> {
        let matches_provider =
            |target: &Target| provider.is_none_or(|provider| provider == target.key.provider);
        let Some(id) = session else {
            let target =
                Self::current(registrations)?.ok_or_else(|| missing_registration(FOLLOWING))?;
            if !matches_provider(target) {
                return Err("provider does not match the current session".into());
            }
            return Ok(target.clone());
        };
        if !SessionKey::valid_id(id) {
            return Err("Invalid session ID or prefix.".into());
        }
        let host_registrations = self.host_registrations()?;
        let mut exact = host_registrations
            .iter()
            .map(|registration| &registration.target)
            .filter(|target| target.key.id == id && matches_provider(target));
        let registered = match (exact.next(), exact.next()) {
            (Some(target), None) => Some(target.clone()),
            (Some(_), Some(_)) => {
                return Err("Multiple providers match this session ID. Pass 'provider'.".into());
            }
            _ => None,
        };
        let id = id.to_owned();
        let store = self.store.clone();
        tokio::task::spawn_blocking(move || {
            let mut target = match registered {
                Some(target) => target,
                None => explicit_target(&id, provider)?,
            };
            if !target.cwd.as_ref().is_some_and(|cwd| cwd.is_absolute()) {
                target.cwd = target_cwd(&store, &target.key, &target.file(), initial_limit)?;
            }
            if target.cwd.is_none() {
                return Err(missing_cwd(&target.key));
            }
            Ok(target)
        })
        .await?
    }

    async fn recover_target_cwd(&self, mut target: Target, initial_limit: usize) -> Result<Target> {
        let store = self.store.clone();
        tokio::task::spawn_blocking(move || {
            let file = recovery_file(&target);
            // The first review moves on if the session has.
            if target.cwd.as_ref().is_some_and(|cwd| cwd.is_dir()) {
                return Ok(target);
            }
            let cwd = target_cwd(&store, &target.key, &file, initial_limit)?;
            target.cwd = cwd.or(target.cwd);
            Ok(target)
        })
        .await?
    }

    fn owner_for(&self, registrations: &[Registration], target: &Target) -> Option<Owner> {
        match registrations {
            [registration] => Some(Owner::Session(registration.target.key.clone())),
            [] => self.host.map(Owner::Process),
            _ => registrations
                .iter()
                .any(|item| item.target.key == target.key)
                .then(|| Owner::Session(target.key.clone())),
        }
    }

    fn has_saved_target(&self, owner: Option<&Owner>, target: &SessionKey) -> Result<bool> {
        Ok(self.store.ids()?.into_iter().any(|id| {
            self.store
                .get_readable(id)
                .is_some_and(|item| item.owner.as_ref() == owner && item.target.key == *target)
        }))
    }

    async fn start(
        &self,
        owner: Option<Owner>,
        target: Target,
        settings: Settings,
        automatic: bool,
    ) -> Result<Option<Uuid>> {
        let provisional = matches!(owner, Some(Owner::Process(_)))
            && self
                .caller
                .lock()
                .unwrap()
                .as_ref()
                .is_none_or(|caller| *caller == target.key);
        if automatic && self.reviewer_target(&target)? {
            return Ok(None);
        }
        let depth = self.target_depth(&target, 0)?;
        let control = self.control(&target, settings, false)?;
        let file = target.file();
        let initial_limit = control.settings.initial_context_bytes;
        let history =
            tokio::task::spawn_blocking(move || History::open(file, initial_limit)).await??;
        let _startup_lock = if automatic {
            if self.reviewer_target(&target)? {
                return Ok(None);
            }
            let lock = self.store.lock_auto_follow()?;
            if self.has_saved_target(owner.as_ref(), &target.key)? {
                return Ok(None);
            }
            Some(lock)
        } else {
            None
        };
        let mut live = self.live.lock().unwrap();
        live.admit()?;
        let id = Uuid::new_v4();
        let activated_at = Some(crate::state::now_ms());
        let mut definition = Definition {
            version: crate::state::VERSION,
            version_at: activated_at,
            id,
            owner,
            depth,
            target,
            started_in: None,
            settings: control.settings.clone(),
            reviewer: control.reviewer.clone(),
            reviewer_timeout: Some(control.timeout),
            saved_session: None,
            review_generation: 0,
            reviewer_indexed: true,
            reviewer_reviews: 0,
            raised: None,
            activated_at,
            transcript: None,
            commit_mark: None,
            attempted_rechecks: Default::default(),
            paused: false,
            error: None,
            restore_error: None,
            health: Health::new(),
            review_starts: Default::default(),
            rejections: Default::default(),
            sent: Default::default(),
            last_review: None,
            untold: Vec::new(),
            cursor: 0,
            findings: Default::default(),
            next_finding: 0,
            update_base: 0,
            update_log: None,
            raised_again: Default::default(),
            raised_updates: Default::default(),
            update_events: Default::default(),
            added: Default::default(),
            unknown: Default::default(),
        };
        definition.track_commits();
        let lease = self.store.create(&definition)?;
        if provisional {
            live.provisional.insert(id);
        }
        live.followers.insert(
            id,
            follower::start(
                self.launcher.clone(),
                self.store.clone(),
                &definition,
                history,
                control,
                lease,
                None,
            ),
        );
        self.notify_resource_list();
        Ok(Some(id))
    }

    async fn lease(&self, id: Uuid) -> Result<Lease> {
        self.store
            .try_lease(id)
            .await?
            .ok_or_else(|| "Follower lease is held by a live server.".into())
    }

    async fn adopt(
        &self,
        id: &str,
        session: Option<&str>,
        provider: Option<crate::session::Provider>,
        patch: Patch,
        registrations: &[Registration],
    ) -> Result<Value> {
        let id = id.parse().map_err(|_| "invalid follower ID")?;
        if self.store.get(id)?.is_none() {
            return Err("unknown follower ID".into());
        }
        let lease = self.lease(id).await?;
        let definition = self.store.get(id)?.ok_or("unknown follower ID")?;
        let target = if session.is_some() {
            let mut target = self
                .target(
                    registrations,
                    session,
                    provider,
                    definition.settings.initial_context_bytes,
                )
                .await?;
            let saved = &definition.target;
            if saved.key == target.key && saved.cwd.as_ref().is_some_and(|cwd| cwd.is_dir()) {
                target.cwd.clone_from(&saved.cwd);
            }
            target
        } else {
            Self::current(registrations)?.ok_or_else(|| missing_registration(ADOPTING))?;
            if provider.is_some_and(|provider| provider != definition.target.key.provider) {
                return Err("provider does not match the saved target session".into());
            }
            self.recover_target_cwd(
                definition.target.clone(),
                definition.settings.initial_context_bytes,
            )
            .await?
        };
        let Some(owner @ Owner::Session(_)) = self.owner_for(registrations, &target) else {
            Self::current(registrations)?.ok_or_else(|| missing_registration(ADOPTING))?;
            return Err("Adopting requires a registered owner session.".into());
        };
        let control = self.patch_control(&definition, &target, patch)?;
        self.activate_saved(&definition, lease, owner, target, control, true)
            .await?;
        let state = if definition.paused { "paused" } else { "idle" };
        Ok(self.with_reviewer(id, confirmation(id, state)))
    }

    fn with_reviewer(&self, id: Uuid, mut confirmation: Value) -> Value {
        if let Some(definition) = self.store.get_readable(id) {
            confirmation["reviewer"] = json!(documents::ResolvedReviewer {
                provider: definition.reviewer.provider,
                selection: definition.reviewer.selection,
            });
        }
        confirmation
    }

    async fn activate_saved(
        &self,
        definition: &Definition,
        lease: Lease,
        owner: Owner,
        target: Target,
        control: Control,
        adopt: bool,
    ) -> Result<bool> {
        let retargeted = definition.target.key != target.key;
        let checkpoint = if retargeted {
            None
        } else {
            definition.transcript.clone()
        };
        let prior_path = definition.target.transcript_path.clone();
        let (target, history) = tokio::task::spawn_blocking(move || {
            let mut target = target;
            let file = recovery_file(&target);
            target.transcript_path.clone_from(&file.path);
            let rotated = prior_path != file.path;
            let history =
                History::restore(file, checkpoint, retargeted, rotated).map_err(|error| {
                    format!(
                        "Could not restore transcript {}: {error}",
                        target.transcript_path.display()
                    )
                })?;
            Ok::<_, crate::Error>((target, history))
        })
        .await??;
        if !adopt && self.reviewer_target(&target)? {
            return Ok(false);
        }
        let depth = self.target_depth(&target, if retargeted { 0 } else { definition.depth })?;
        let mut live = self.live.lock().unwrap();
        live.admit()?;
        let id = definition.id;
        let restored_at = crate::state::now_ms();
        // Only replace activation fields. Hooks may have delivered items while
        // we read the transcript.
        let keys = changed_keys(&definition.settings, &control.settings);
        let updated = self.store.update(id, true, |stored| {
            stored.version = crate::state::VERSION;
            stored.version_at = Some(restored_at);
            stored.owner = Some(owner);
            stored.depth = depth;
            if retargeted {
                for record in stored.findings.values_mut() {
                    record.preserve_origin(&stored.target.key);
                }
                stored.transcript = None;
                stored.commit_mark = None;
                stored.started_in = None;
                stored.untold.clear();
                stored.sent = Default::default();
            }
            stored.target = target;
            stored.settings = control.settings.clone();
            stored.track_commits();
            if stored.saved_session.as_ref().is_some_and(|saved| {
                saved.provider != control.reviewer.provider
                    || saved.cwd != control.cwd
                    || saved.session_key() == stored.target.key
            }) {
                stored.saved_session = None;
                stored.reviewer_reviews = 0;
            }
            // A server that stopped may not have saved the last review.
            stored.raised = None;
            stored.activated_at = Some(restored_at);
            stored.reviewer = control.reviewer.clone();
            stored.reviewer_timeout = Some(control.timeout);
            stored.error = None;
            stored.restore_error = None;
            let keys = (!keys.is_empty()).then(|| keys.join(", "));
            stored.log(if adopt { "adopted" } else { "restored" }, keys);
            stored.health.task_started(restored_at);
            stored.rejections.restarted();
            if adopt {
                stored.health.clear_failures(restored_at);
                stored.stop_backing_off(restored_at);
                stored.health.forget_reviews();
            }
            Ok(Some(()))
        })?;
        if updated.is_none() {
            return Err("unknown follower ID".into());
        }
        let updated = self.store.get(id)?.ok_or("unknown follower ID")?;
        live.followers.insert(
            id,
            follower::start(
                self.launcher.clone(),
                self.store.clone(),
                &updated,
                history,
                control,
                lease,
                Some(restored_at),
            ),
        );
        self.notify_resource_list();
        Ok(true)
    }

    fn control(&self, target: &Target, settings: Settings, paused: bool) -> Result<Control> {
        let (reviewer, timeout) = self.config.reviewer(&settings, target.key.provider)?;
        self.resolved_control(target, settings, paused, reviewer, timeout)
    }

    fn saved_control(
        &self,
        definition: &Definition,
        target: &Target,
        settings: Settings,
    ) -> Result<Control> {
        self.resolved_control(
            target,
            settings,
            definition.paused,
            definition.reviewer.clone(),
            definition.timeout(),
        )
    }

    fn patch_control(
        &self,
        definition: &Definition,
        target: &Target,
        patch: Patch,
    ) -> Result<Control> {
        let changes_provider = patch.reviewer.is_some();
        let changes_reviewer = patch.changes_reviewer();
        let settings = definition.settings.clone().tool_patched(patch)?;
        if changes_provider
            || matches!(settings.reviewer, Reviewer::Auto | Reviewer::Other)
                && definition.target.key.provider != target.key.provider
        {
            self.control(target, settings, definition.paused)
        } else if changes_reviewer {
            let current = &definition.reviewer;
            let (reviewer, timeout) =
                self.config
                    .reviewer_on(current.provider, current.selection, &settings)?;
            self.resolved_control(target, settings, definition.paused, reviewer, timeout)
        } else {
            self.saved_control(definition, target, settings)
        }
    }

    fn resolved_control(
        &self,
        target: &Target,
        settings: Settings,
        paused: bool,
        reviewer: config::ReviewerPlan,
        timeout: Duration,
    ) -> Result<Control> {
        config::validate_model(reviewer.model.as_deref())?;
        Ok(Control {
            settings,
            reviewer,
            cwd: target
                .cwd
                .clone()
                .filter(|cwd| cwd.is_absolute())
                .ok_or_else(|| missing_cwd(&target.key))?,
            timeout,
            paused,
            generation: 0,
            pause_epoch: 0,
        })
    }

    /// Without `all`, a session sees live followers, its own, and those of its
    /// directory.
    fn visible(
        &self,
        all: bool,
        current: Option<&Target>,
        definition: &Definition,
        worker: Option<&Live>,
    ) -> bool {
        all || worker.is_some_and(Live::active)
            || current.is_some_and(|current| {
                current.cwd.is_some() && current.cwd == definition.target.cwd
                    || self.owns(Some(&current.key), definition)
            })
    }

    fn followers(&self, input: FollowersInput) -> Result<Value> {
        let registrations = self.registrations()?;
        let current = Self::current(&registrations).ok().flatten();
        let live = self.live.lock().unwrap();
        let mut followers = Vec::new();
        let mut inactive = Vec::new();
        for id in self.store.ids()? {
            let Some(definition) = self.store.get_readable(id) else {
                continue;
            };
            let worker = live.followers.get(&id);
            if !self.visible(input.all, current, &definition, worker) {
                continue;
            }
            if worker.is_some() || self.store.is_leased(id)? {
                followers.push(self.describe_follower(&definition, worker, input.detail)?);
            } else {
                // The session's own followers come first, then the latest ones.
                let owned = self.owns(current.map(|target| &target.key), &definition);
                let rank = Reverse((owned, self.store.last_active(&definition), id));
                inactive.push((rank, definition));
            }
        }
        inactive.sort_unstable_by_key(|(rank, _)| *rank);
        for (_, definition) in inactive.iter().take(INACTIVE_FOLLOWERS) {
            followers.push(self.describe_follower(definition, None, input.detail)?);
        }
        // Always present and short, so a caller can tell which build answered.
        let mut output = json!({"version": build_label(), "followers": followers});
        if inactive.len() > INACTIVE_FOLLOWERS {
            output["more_inactive"] = json!(inactive.len() - INACTIVE_FOLLOWERS);
        }
        let warnings: Vec<_> = self
            .config
            .warnings
            .iter()
            .cloned()
            .chain(self.store.warning())
            .collect();
        if !warnings.is_empty() {
            output["warnings"] = json!(warnings);
        }
        if input.detail {
            output["build"] = build_info();
        }
        Ok(output)
    }

    fn describe_follower(
        &self,
        definition: &Definition,
        worker: Option<&Live>,
        detail: bool,
    ) -> Result<Value> {
        let active = worker.is_some_and(Live::active);
        let leased_elsewhere = !active && self.store.is_leased(definition.id)?;
        Ok(follower_document(
            definition,
            worker,
            detail,
            leased_elsewhere,
        ))
    }

    fn owns(&self, current: Option<&SessionKey>, definition: &Definition) -> bool {
        match definition.owner.as_ref() {
            Some(Owner::Session(owner)) => current == Some(owner),
            Some(Owner::Process(owner)) => self.host == Some(*owner),
            None => false,
        }
    }

    async fn active_id(&self, id: Uuid, access: AccessFollower) -> Result<Uuid> {
        if self
            .live
            .lock()
            .unwrap()
            .followers
            .get(&id)
            .is_some_and(Live::active)
        {
            return Ok(id);
        }
        let definition = self.store.get(id)?.ok_or("unknown follower ID")?;
        let registrations = self.registrations()?;
        let current = Self::current(&registrations).ok().flatten();
        let session_owner = definition.owner.as_ref().filter(|owner| {
            matches!((owner, current), (Owner::Session(key), Some(target)) if *key == target.key)
        });
        let restore = match access {
            AccessFollower::LiveOnly => false,
            AccessFollower::Restore => self.config.restore,
            AccessFollower::Resume => true,
        };
        if restore
            && let (Some(owner), Some(current)) = (session_owner, current)
            && self
                .restore_one(id, owner, current, &definition.target.key)
                .await?
                == RestoreOutcome::Restored
        {
            return Ok(id);
        }
        if self
            .live
            .lock()
            .unwrap()
            .followers
            .get(&id)
            .is_some_and(Live::active)
        {
            return Ok(id);
        }
        let foreign = definition
            .owner
            .as_ref()
            .filter(|_| !self.owns(current.map(|target| &target.key), &definition));
        let reason = if self.store.is_leased(id)? {
            "leased elsewhere".to_owned()
        } else if let Some(owner) = foreign {
            format!("owned by {}", owner.name())
        } else if session_owner.is_some() && !self.config.restore {
            return Err(format!(
                "Follower {id} is inactive and restore is disabled. Use resume or follow with adopt."
            ).into());
        } else {
            "inactive".to_owned()
        };
        Err(
            format!("Follower {id} is {reason}. Use follow with adopt when it is available.")
                .into(),
        )
    }

    async fn mutation_id(&self, id: &str, access: AccessFollower) -> Result<Uuid> {
        self.active_id(id.parse().map_err(|_| "invalid follower ID")?, access)
            .await
    }

    fn update(
        &self,
        id: Uuid,
        change: impl FnOnce(&mut Definition) -> Result<Value>,
    ) -> Result<Value> {
        self.store
            .update(id, true, |definition| change(definition).map(Some))?
            .ok_or_else(|| "unknown follower ID".into())
    }

    async fn updates(&self, input: Updates) -> Result<Value> {
        let id = self
            .mutation_id(&input.id, AccessFollower::LiveOnly)
            .await?;
        let limit = page_limit(input.limit)?;
        let registrations = self.registrations().unwrap_or_default();
        let caller = Self::current(&registrations).ok().flatten();
        let mut response = None;
        self.store.update(id, true, |definition| {
            let previous = definition.cursor;
            let after = input.after.unwrap_or(previous);
            if after > definition.update_count() {
                return Err("cursor is beyond the end of this follower's items".into());
            }
            let mut entries = definition.updates_after(after).peekable();
            let read: Vec<_> = entries.by_ref().take(limit).collect();
            let cursor = entries
                .peek()
                .map_or(definition.update_count(), |(position, _)| position - 1);
            let more = entries.count();
            if after <= previous {
                definition.cursor = previous.max(cursor);
            }
            // The session has seen these, so hooks do not send them.
            let now = crate::state::now_ms();
            let mut changed = definition.cursor != previous;
            if caller.is_some_and(|caller| caller.key == definition.target.key) {
                for (position, index) in &read {
                    // An item from an earlier session waits for that session.
                    let Some(record) = definition
                        .findings
                        .get_mut(index)
                        .filter(|record| record.is_from_current_target(&definition.target.key))
                    else {
                        continue;
                    };
                    if record.status() == Status::New {
                        record.set_status(Status::Delivered, now);
                        changed = true;
                    }
                    let raised = definition.raised_again.get_mut(index);
                    if let Some(raised) = raised.filter(|raised| raised.position == *position) {
                        changed |= !raised.told;
                        raised.told = true;
                    }
                }
            }
            let updates = read
                .into_iter()
                .map(|(position, index)| {
                    let record = &definition.findings[&index];
                    let event = definition.event_at(position, index);
                    Update {
                        summary: Summary::new(definition.finding_id(index), record),
                        event,
                        hint: (event == UpdateEvent::RaisedAgain
                            && definition.raised_again.contains_key(&index)
                            && record.status() == Status::Resolved)
                            .then(|| record.ask_user()),
                        detail: input.detail.then_some(record.finding.detail.as_str()),
                        evidence: input.detail.then_some(&record.finding.evidence),
                    }
                })
                .collect();
            response = Some(serde_json::to_value(UpdatesPage {
                id,
                label: definition.settings.shown_label(),
                cursor,
                more,
                updates,
            })?);
            Ok(changed.then_some(()))
        })?;
        response.ok_or_else(|| "unknown follower ID".into())
    }

    fn item(&self, input: ItemInput) -> Result<Value> {
        let action = input.action;
        let reads = input.fields.is_some()
            || input.max_chars.is_some()
            || input.comments_limit.is_some()
            || input.rechecks_limit.is_some();
        if reads && action != ItemAction::Get {
            return Err("fields, max_chars, comments_limit and rechecks_limit are only accepted for the get action".into());
        }
        let text = input.text.as_deref().map(str::trim);
        if text.is_some() && matches!(action, ItemAction::Get | ItemAction::Reopen) {
            return Err(
                "text is only accepted for the comment, ack, dismiss and resolve actions".into(),
            );
        }
        if text.map_or(action == ItemAction::Comment, |text| {
            text.is_empty() || text.len() > 4096
        }) {
            return Err("text must be nonempty and at most 4096 bytes".into());
        }
        let ids = match (input.id, input.ids) {
            (Some(id), None) => {
                let id = Id::from_reference(&id)?;
                if action != ItemAction::Get {
                    return Ok(serde_json::to_value(self.change_item(id, action, text)?)?);
                }
                let mut view = View {
                    max_chars: input.max_chars,
                    comments_limit: input.comments_limit,
                    rechecks_limit: input.rechecks_limit,
                    ..View::default()
                };
                if let Some(fields) = input.fields {
                    view.select("item", fields)?;
                }
                let definition = self.store.get(id.follower)?.ok_or("unknown item ID")?;
                let record = definition
                    .findings
                    .get(&id.index)
                    .ok_or("unknown item ID")?;
                return Ok(record.document(id, &definition.target.key, &view));
            }
            (None, Some(ids)) => ids,
            _ => return Err("pass either id or ids".into()),
        };
        if !action.closes() || !(1..=MAX_CHANGED_ITEMS).contains(&ids.len()) {
            return Err(format!(
                "ids takes 1 to {MAX_CHANGED_ITEMS} items and is only accepted for the ack, dismiss and resolve actions"
            )
            .into());
        }
        // Nothing changes when one of them is not an ID.
        let mut unique = Vec::new();
        for id in &ids {
            let id = Id::from_reference(id)?;
            if !unique.contains(&id) {
                unique.push(id);
            }
        }
        let items = unique
            .into_iter()
            .map(|id| match self.change_item(id, action, text) {
                Ok(changed) => ChangedItem {
                    id: changed.id,
                    status: changed.status,
                    error: None,
                },
                Err(error) => ChangedItem {
                    id: id.to_string(),
                    status: None,
                    error: Some(bounded_redaction(&error.to_string(), 1024)),
                },
            })
            .collect();
        Ok(serde_json::to_value(ChangedItems { items })?)
    }

    fn change_item(&self, id: Id, action: ItemAction, text: Option<&str>) -> Result<Confirmation> {
        let live = self.live.lock().unwrap();
        let active = live.followers.get(&id.follower).is_some_and(Live::active);
        // Take the registrations before the follower transaction. Neither an
        // item edit nor its ownership check may acquire a follower lease.
        let registrations = if active {
            Vec::new()
        } else {
            self.registrations()?
        };
        let current = Self::current(&registrations).ok().flatten();
        let mut confirmation = None;
        self.store.update(id.follower, true, |definition| {
            if !active {
                if self.store.is_leased(id.follower)? {
                    return Err(format!(
                        "Follower {} is leased elsewhere. Use follow with adopt when it is available.",
                        id.follower,
                    ).into());
                }
                match (&definition.owner, current) {
                    (Some(Owner::Session(key)), Some(target)) if *key == target.key => {}
                    (Some(owner), _) => return Err(format!(
                        "Follower {} is owned by {}. Use follow with adopt when it is available.", id.follower, owner.name(),
                    ).into()),
                    (None, _) => return Err(format!(
                        "Follower {} is inactive. Use follow with adopt when it is available.", id.follower,
                    ).into()),
                }
            }
            let rechecks = definition.settings.rechecks;
            let record = definition
                .findings
                .get_mut(&id.index)
                .ok_or("unknown item ID")?;
            let before = record.status();
            let at = crate::state::now_ms();
            match action {
                ItemAction::Ack => record.set_status(Status::Acked, at),
                ItemAction::Dismiss => record.set_status(Status::Dismissed, at),
                ItemAction::Resolve => {
                    record.set_status(Status::Resolved, at);
                    if !rechecks {
                        record.skip_recheck();
                    }
                }
                ItemAction::Reopen => record.reopen(at),
                ItemAction::Comment => {}
                ItemAction::Get => unreachable!("get is read before opening a transaction"),
            }
            if let Some(text) = text {
                record.add_note(bounded_redaction(text, 4096), action.reason(), at);
            }
            let status = record.status();
            if matches!(action, ItemAction::Ack | ItemAction::Resolve) {
                definition.stop_backing_off(at);
            }
            if before != Status::New && status == Status::New {
                definition.record_reopen(id.index);
            }
            confirmation = Some(Confirmation {
                id: id.to_string(),
                state: None,
                status: Some(status),
                updated_at: at,
                reviewer: None,
                hint: None,
            });
            Ok(Some(()))
        })?;
        confirmation.ok_or_else(|| "unknown item ID".into())
    }

    async fn review_now(&self, input: ReviewNowInput) -> Result<Value> {
        if input
            .wait_seconds
            .is_some_and(|seconds| !(1..=300).contains(&seconds))
        {
            return Err("wait_seconds must be 1 to 300".into());
        }
        let requested_at = crate::state::now_ms();
        let deadline = input
            .wait_seconds
            .map(|seconds| Instant::now() + Duration::from_secs(seconds));
        let id = self.mutation_id(&input.id, AccessFollower::Restore).await?;
        let outcome = {
            let live = self.live.lock().unwrap();
            let follower = live
                .followers
                .get(&id)
                .filter(|worker| worker.active())
                .ok_or("Follower became inactive. Use follow with adopt to start it.")?;
            follower.review_now()?
        };
        let mut state = outcome.await;
        let mut review = None;
        if let Some(deadline) = deadline
            && matches!(state, ReviewNow::Queued)
        {
            (state, review) = self.wait_for_review(id, requested_at, deadline).await;
        }
        Ok(serde_json::to_value(ReviewNowConfirmation {
            id: id.to_string(),
            state,
            review,
            updated_at: crate::state::now_ms(),
        })?)
    }

    /// Waits for a review that read the session after the request, because an
    /// earlier one did not see the newest work.
    async fn wait_for_review(
        &self,
        id: Uuid,
        requested_at: u64,
        deadline: Instant,
    ) -> (ReviewNow, Option<documents::ReviewOutcome>) {
        while Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(250)).await;
            let Some(definition) = self.store.get_readable(id) else {
                break;
            };
            let paused = definition.paused;
            let failures = definition.health.failures;
            if let Some(review) = definition
                .last_review
                .filter(|review| review.read_at >= Some(requested_at))
            {
                let input_shortened = review
                    .input_shortened()
                    .then_some("See warnings in followers with detail:true.");
                let failures = failures.filter(|_| review.error.is_some());
                return (
                    ReviewNow::Completed,
                    Some(documents::ReviewOutcome {
                        reason: review.reason,
                        completed_at: review.completed_at,
                        failed: review.error.is_some(),
                        failure: failures.map(|failures| failures.class),
                        stopped: failures.is_some_and(|failures| failures.stopped),
                        coverage: review.coverage,
                        input_shortened,
                        items: review.findings,
                        rechecks_confirmed: review.rechecks_confirmed,
                        repeats: review.repeats,
                        dropped: review.dropped,
                    }),
                );
            }
            if paused {
                break;
            }
            let live = self.live.lock().unwrap();
            let Some(follower) = live.followers.get(&id).filter(|worker| worker.active()) else {
                break;
            };
            if follower
                .last_review_skip_at()
                .is_some_and(|at| at >= requested_at)
            {
                return (ReviewNow::NothingNew, None);
            }
        }
        (ReviewNow::Queued, None)
    }

    async fn pause(&self, input: FollowerId, paused: bool) -> Result<Value> {
        let access = if paused {
            AccessFollower::Restore
        } else {
            AccessFollower::Resume
        };
        let id = self.mutation_id(&input.id, access).await?;
        let live = self.live.lock().unwrap();
        let follower = live
            .followers
            .get(&id)
            .filter(|worker| worker.active())
            .ok_or("Follower is inactive. Use follow with adopt to start it.")?;
        let response = self.update(id, |definition| {
            definition.paused = paused;
            definition.log(if paused { "paused" } else { "resumed" }, None);
            if !paused {
                let now = crate::state::now_ms();
                definition.health.clear_failures(now);
                definition.stop_backing_off(now);
            }
            Ok(confirmation(id, if paused { "paused" } else { "idle" }))
        })?;
        follower.set_paused(paused);
        Ok(response)
    }

    async fn configure(&self, input: Configure) -> Result<Value> {
        let id = self.mutation_id(&input.id, AccessFollower::Restore).await?;
        let (response, stopped) = {
            let live = self.live.lock().unwrap();
            // It can search PATH, which must not keep the store busy. Settings
            // only change under the lock on `live`.
            let saved = self.store.get(id)?.ok_or("unknown follower ID")?;
            let mut changed = self.patch_control(&saved, &saved.target, input.patch)?;
            let keys = changed_keys(&saved.settings, &changed.settings);
            let response = self.update(id, |definition| {
                definition.review_generation = definition.review_generation.wrapping_add(1);
                changed.generation = definition.review_generation;
                definition.settings = changed.settings.clone();
                if !keys.is_empty() {
                    definition.log("configured", Some(keys.join(", ")));
                }
                definition.track_commits();
                if definition.reviewer.provider != changed.reviewer.provider
                    || definition.reviewer.model != changed.reviewer.model
                    || definition.reviewer.effort != changed.reviewer.effort
                {
                    definition.saved_session = None;
                    definition.reviewer_reviews = 0;
                }
                definition.reviewer = changed.reviewer.clone();
                definition.reviewer_timeout = Some(changed.timeout);
                let now = crate::state::now_ms();
                definition.health.clear_failures(now);
                if keys.iter().any(|key| key == "focus") {
                    definition.stop_backing_off(now);
                }
                Ok(confirmation(
                    id,
                    if definition.paused { "paused" } else { "idle" },
                ))
            })?;
            let stopped = live
                .followers
                .get(&id)
                .map(|follower| follower.configure(changed));
            (response, stopped)
        };
        if let Some(stopped) = stopped {
            stopped.await;
        }
        Ok(self.with_reviewer(id, response))
    }

    fn log(&self, follower: Option<Uuid>, event: log::Event) {
        let registrations = self.registrations().unwrap_or_default();
        let session = Self::current(&registrations).ok().flatten();
        let session = session.map(|target| &target.key);
        self.store.record(log::Entry::new(session, follower, event));
    }

    /// Turns a result into a tool reply and records its size.
    fn respond<T: Serialize>(
        &self,
        tool: &str,
        follower: Option<Uuid>,
        result: Result<T>,
    ) -> tower_mcp::Result<CallToolResult> {
        let (text, reply) = response(result)?;
        let event = log::Event::Tool {
            tool: tool.to_owned(),
            size: Size::of(&text),
        };
        self.log(follower, event);
        Ok(reply)
    }

    async fn unfollow(&self, input: FollowerId) -> Result<Value> {
        let id = input.id.parse().map_err(|_| "invalid follower ID")?;
        if self.store.get(id)?.is_none() {
            return Err("unknown follower ID".into());
        }
        let active = |live: &LiveFollowers| live.followers.get(&id).is_some_and(Live::active);
        // The lease keeps other servers from starting an inactive follower.
        let _lease = if active(&self.live.lock().unwrap()) {
            None
        } else {
            Some(self.lease(id).await?)
        };
        if let Err(error) = self.store.remove(id) {
            let waiting = {
                let followers = &mut self.live.lock().unwrap().followers;
                let waits = followers.get(&id).is_some_and(Live::waiting);
                waits.then(|| followers.remove(&id)).flatten()
            };
            if let Some(follower) = waiting {
                follower.stop().await?;
            }
            return Err(error);
        }
        self.notify_resource_list();
        let follower = {
            let mut live = self.live.lock().unwrap();
            live.provisional.remove(&id);
            live.followers.remove(&id)
        };
        if let Some(follower) = follower.filter(Live::active) {
            follower.stop().await?;
        }
        Ok(confirmation(id, "removed"))
    }

    fn live_target(
        &self,
        live: &LiveFollowers,
        owner: &Owner,
        target: &SessionKey,
    ) -> Option<Uuid> {
        live.followers.iter().find_map(|(&id, follower)| {
            (follower.active()
                && self.store.get_readable(id).is_some_and(|definition| {
                    definition.owner.as_ref() == Some(owner) && definition.target.key == *target
                }))
            .then_some(id)
        })
    }

    fn claim_process_followers(&self, registrations: &[Registration]) -> Result<()> {
        let Some(host) = self.host else {
            return Ok(());
        };
        let mut live = self.live.lock().unwrap();
        let provisional: Vec<_> = live.provisional.iter().copied().collect();
        for id in provisional {
            let Some(definition) = self.store.get_readable(id) else {
                live.provisional.remove(&id);
                continue;
            };
            if !registrations
                .iter()
                .any(|registration| registration.target.key == definition.target.key)
            {
                continue;
            }
            self.store.update(id, true, |definition| {
                if definition.owner == Some(Owner::Process(host)) {
                    definition.owner = Some(Owner::Session(definition.target.key.clone()));
                    Ok(Some(()))
                } else {
                    Ok(None)
                }
            })?;
            live.provisional.remove(&id);
        }
        Ok(())
    }

    /// Logs an error once, because the pass runs every few seconds.
    async fn startup_step(&self) -> Result<StartupProgress> {
        let result = self.try_startup_step().await;
        let error = result.as_ref().err().map(ToString::to_string);
        let mut logged = self.startup_error.lock().unwrap();
        if let Err(error) = &result
            && logged.as_deref() != Some(&*error.to_string())
        {
            log_startup_error(error);
        }
        *logged = error;
        drop(logged);
        result
    }

    async fn try_startup_step(&self) -> Result<StartupProgress> {
        let mut attempts = self.startup_lock.lock().await;
        if !self.live.lock().unwrap().provisional.is_empty() {
            self.claim_process_followers(&self.ordinary_registrations()?)?;
        }
        // The sessions of a process can change after the startup is complete.
        for registration in self.registrations()? {
            self.store.session_reloaded(&registration.target.key)?;
        }
        if attempts.complete
            && self
                .caller
                .lock()
                .unwrap()
                .as_ref()
                .is_none_or(|caller| attempts.session.as_ref() == Some(caller))
        {
            return Ok(StartupProgress::Complete);
        }
        let registrations = self.registrations()?;
        let Some(target) = Self::current(&registrations)? else {
            return Ok(StartupProgress::WaitingForRegistration);
        };
        if attempts.session.as_ref() != Some(&target.key) {
            *attempts = StartupAttempts {
                session: Some(target.key.clone()),
                ..StartupAttempts::default()
            };
        }
        if !self.startup_pass(target, &mut attempts).await? {
            return Ok(StartupProgress::WaitingForFollowers);
        }
        attempts.complete = true;
        eprintln!("seguimi startup: restore and auto-follow complete");
        Ok(StartupProgress::Complete)
    }

    async fn startup(&self) {
        let deadline = Instant::now() + test_interval("SEGUIMI_TEST_STARTUP_MS", STARTUP_WAIT);
        let mut delay = Duration::from_millis(50);
        loop {
            let pending = match timeout_at(deadline, self.startup_step()).await {
                Ok(Ok(StartupProgress::Complete)) => break,
                Ok(Ok(StartupProgress::WaitingForRegistration)) => {
                    "waiting for the nearest host's session registration"
                }
                Ok(Ok(StartupProgress::WaitingForFollowers)) => "waiting for pending followers",
                Ok(Err(_)) => "waiting to retry the startup pass",
                Err(_) => "waiting for the startup pass",
            };
            if Instant::now() >= deadline {
                eprintln!(
                    "seguimi startup: initial window ended ({pending}); retrying on requests and timer ticks"
                );
                break;
            }
            eprintln!("seguimi startup: {pending}; retrying");
            sleep_until((Instant::now() + delay).min(deadline)).await;
            delay = (delay * 2).min(Duration::from_secs(1));
        }

        let interval = test_interval("SEGUIMI_TEST_LATE_RESTORE_MS", Duration::from_secs(5));
        // A later tool call can name another session and reopen startup.
        loop {
            tokio::time::sleep(interval).await;
            self.restore_pending().await;
        }
    }

    async fn restore_pending(&self) {
        let _ = self.startup_step().await;
    }

    async fn startup_pass(&self, current: &Target, attempts: &mut StartupAttempts) -> Result<bool> {
        if !self.config.restore && !self.config.auto_follow {
            return Ok(true);
        }
        let owner = Owner::Session(current.key.clone());
        let mut saved: Vec<_> = self
            .store
            .ids()?
            .into_iter()
            .filter_map(|id| self.store.get_readable(id))
            .filter(|item| self.config.restore && item.owner.as_ref() == Some(&owner))
            .map(|item| (self.store.last_active(&item), item))
            .collect();
        saved.sort_unstable_by_key(|(at, item)| Reverse((*at, item.id)));

        let mut settled = true;
        let mut followed = false;
        for (_, definition) in saved {
            let id = definition.id;
            let key = &definition.target.key;
            followed |= *key == current.key;
            if self
                .live
                .lock()
                .unwrap()
                .followers
                .get(&id)
                .is_some_and(Live::active)
            {
                continue;
            }
            let attempt = attempts.followers.entry(id).or_default();
            if attempt.exhausted() {
                continue;
            }
            if attempt.waiting() {
                settled = false;
                continue;
            }
            let result = match self.reviewer_target(&definition.target) {
                Ok(true) => continue,
                Ok(false) => self.restore_one(id, &owner, current, key).await,
                Err(error) => Err(error),
            };
            let reason = match result {
                Ok(RestoreOutcome::Restored) => {
                    eprintln!("seguimi startup: restored follower {id}");
                    continue;
                }
                Ok(RestoreOutcome::Skipped) => continue,
                Ok(RestoreOutcome::Busy) => {
                    settled = false;
                    let message = if attempt.busy_lease() {
                        "retrying every 30 seconds"
                    } else {
                        "will retry"
                    };
                    eprintln!(
                        "seguimi startup: follower {id}: lease held or definition changed ({message})"
                    );
                    continue;
                }
                Err(error) => bounded_redaction(&error.to_string(), 1024),
            };
            let retry = attempt.hard_failure();
            settled &= !retry;
            if retry {
                eprintln!("seguimi startup: deferred follower {id}: {reason} (will retry)");
                continue;
            }
            if let Err(error) = self.store.update(id, true, |saved| {
                if saved.owner.as_ref() == Some(&owner)
                    && saved.target.key == *key
                    && !self.store.is_leased(id)?
                    && (saved.restore_error.as_deref() != Some(reason.as_str())
                        || !saved.health.is_unrestored())
                {
                    saved.restore_error = Some(reason.clone());
                    saved.log("not_restored", Some(reason.clone()));
                    saved.health.not_restored();
                    Ok(Some(()))
                } else {
                    Ok(None)
                }
            }) {
                log_startup_error(&error);
            }
            eprintln!(
                "seguimi startup: skipped follower {id}: {reason} (left inactive after 3 attempts)"
            );
        }
        let auto = &mut attempts.auto_follow;
        if self.config.auto_follow
            && !auto.exhausted()
            && !followed
            && self
                .live_target(&self.live.lock().unwrap(), &owner, &current.key)
                .is_none()
            && (self.config.restore || !self.has_saved_target(Some(&owner), &current.key)?)
        {
            if auto.waiting() {
                settled = false;
            } else {
                let reason = match self
                    .start(
                        Some(owner),
                        current.clone(),
                        self.config.defaults.clone(),
                        true,
                    )
                    .await
                {
                    Ok(Some(id)) => {
                        eprintln!("seguimi startup: started auto-follow follower {id}");
                        return Ok(settled);
                    }
                    Ok(None) => {
                        auto.busy_lease();
                        return Ok(false);
                    }
                    Err(error) => bounded_redaction(&error.to_string(), 1024),
                };
                let retry = auto.hard_failure();
                settled &= !retry;
                let next = if retry {
                    "will retry"
                } else {
                    "stopped after 3 attempts"
                };
                eprintln!("seguimi startup: auto-follow skipped: {reason} ({next})");
            }
        }
        Ok(settled)
    }

    async fn restore_one(
        &self,
        id: Uuid,
        owner: &Owner,
        current: &Target,
        key: &SessionKey,
    ) -> Result<RestoreOutcome> {
        let lease = match self.store.try_lease(id).await {
            Ok(Some(lease)) => lease,
            Ok(None) if self.store.get_readable(id).is_some() => return Ok(RestoreOutcome::Busy),
            Ok(None) => return Ok(RestoreOutcome::Skipped),
            Err(error) if crate::state::is_busy(&error) => return Ok(RestoreOutcome::Busy),
            Err(error) => return Err(error),
        };
        let Some(definition) = self
            .store
            .get_readable(id)
            .filter(|item| item.owner.as_ref() == Some(owner) && item.target.key == *key)
        else {
            return Ok(RestoreOutcome::Skipped);
        };
        if self.reviewer_target(&definition.target)? {
            return Ok(RestoreOutcome::Skipped);
        }
        let target = if definition.target.key == current.key {
            Target {
                cwd: definition.target.cwd.clone(),
                ..current.clone()
            }
        } else {
            definition.target.clone()
        };
        let target = self
            .recover_target_cwd(target, definition.settings.initial_context_bytes)
            .await?;
        let control = self.saved_control(&definition, &target, definition.settings.clone())?;
        let restored = self
            .activate_saved(&definition, lease, owner.clone(), target, control, false)
            .await?;
        Ok(if restored {
            RestoreOutcome::Restored
        } else {
            RestoreOutcome::Skipped
        })
    }

    async fn shutdown(&self) -> Result<()> {
        let followers = {
            let mut live = self.live.lock().unwrap();
            live.closed = true;
            std::mem::take(&mut live.followers)
        };
        let mut tasks = tokio::task::JoinSet::new();
        for follower in followers.into_values() {
            tasks.spawn(follower.stop());
        }
        let mut result = Ok(());
        while let Some(task) = tasks.join_next().await {
            result = result.and(task.map_err(crate::Error::from).and_then(|result| result));
        }
        result
    }
}

fn follower_document(
    definition: &Definition,
    worker: Option<&Live>,
    detail: bool,
    leased_elsewhere: bool,
) -> Value {
    let active = worker.is_some_and(Live::active);
    let failures = definition.health.failures;
    let state = if worker.is_some_and(Live::waiting) {
        "waiting_for_store"
    } else if worker.is_some_and(Live::reviewing) {
        "reviewing"
    } else if worker.is_some() && definition.error.is_some()
        || active && failures.is_some_and(|failures| failures.stopped)
    {
        "error"
    } else if !active {
        "inactive"
    } else if definition.paused {
        "paused"
    } else {
        "idle"
    };
    let target = FollowerTarget {
        session: &definition.target.key,
        cwd: definition.target.cwd.as_deref(),
        transcript_path: detail.then_some(definition.target.transcript_path.as_path()),
    };
    let last_review = definition.last_review.as_ref();
    let focus = redact_str(&definition.settings.focus);
    serde_json::to_value(FollowerDocument {
        id: definition.id,
        label: definition.settings.shown_label(),
        state,
        restore_error: (!active && !leased_elsewhere)
            .then_some(definition.restore_error.as_deref())
            .flatten(),
        leased_elsewhere: (detail || leased_elsewhere).then_some(leased_elsewhere),
        reviewer_provider: definition.reviewer.provider,
        delivery: definition.settings.delivery,
        target,
        focus: if detail {
            focus.into_owned()
        } else {
            focus.chars().take(120).collect()
        },
        last_review: if detail {
            LastReview::Detail(last_review.map(PublicReview))
        } else {
            LastReview::Summary(last_review.map(|review| ReviewSummary {
                reason: &review.reason,
                completed_at: review.completed_at,
                failed: review.error.is_some(),
                coverage: review.coverage.as_ref(),
            }))
        },
        last_outcome: definition.health.last_outcome,
        failures,
        held: worker
            .filter(|worker| worker.active() && !definition.paused)
            .and_then(Live::held),
        last_review_skip_at: worker.and_then(Live::last_review_skip_at),
        items: item_counts(definition),
        budget: worker.filter(|worker| worker.active()).map_or_else(
            || {
                Budget::new(
                    definition.settings.reviews_per_hour,
                    &definition.review_starts,
                )
            },
            Live::budget,
        ),
        detail: detail.then(|| FollowerDetail {
            paused: definition.paused,
            owner: json!(definition.owner),
            depth: definition.depth,
            restored: worker.and_then(Live::restored_at).is_some(),
            restored_at: worker.and_then(Live::restored_at),
            active,
            reviewer_reviews: definition.reviewer_reviews,
            error: definition.error.clone(),
            reviewer: json!(definition.reviewer),
            settings: effective_settings(definition),
            build: build_info(),
        }),
    })
    .expect("follower document is serializable")
}

/// `configure` stores the model, effort and timeout apart from those of the
/// configuration file.
fn effective_settings(definition: &Definition) -> Value {
    let mut settings = definition.settings.public();
    if let Some(settings) = settings.as_object_mut() {
        settings.remove("tool_reviewer");
    }
    settings["focus"] = json!(redact_str(&definition.settings.focus));
    settings["model"] = json!(definition.reviewer.model);
    settings["effort"] = json!(definition.reviewer.effort);
    settings["timeout_seconds"] = json!(definition.timeout().as_secs());
    settings
}

fn log_startup_error(error: &crate::Error) {
    eprintln!(
        "seguimi startup: {}",
        bounded_redaction(&error.to_string(), 1024)
    );
}

fn item_counts(definition: &Definition) -> Counts {
    let mut counts = [0; 7];
    for record in definition.findings.values() {
        counts[match record.status() {
            Status::New => 0,
            Status::Delivered => 1,
            Status::Acked => 2,
            Status::Dismissed => 3,
            Status::Resolved => 4,
            Status::Disputed => 5,
            Status::Expired => 6,
        }] += 1;
    }
    // Only a recheck can settle a disputed item.
    let disputed = if definition.settings.rechecks {
        counts[5]
    } else {
        0
    };
    let open = definition
        .findings
        .values()
        .filter(|record| record.is_open());
    Counts {
        total: definition.findings.len(),
        new: counts[0],
        delivered: counts[1],
        acked: counts[2],
        dismissed: counts[3],
        resolved: counts[4],
        disputed: counts[5],
        expired: counts[6],
        open: open.count() + disputed,
        unread: definition.unread_count(),
    }
}

fn confirmation(id: Uuid, state: &str) -> Value {
    serde_json::to_value(Confirmation {
        id: id.to_string(),
        state: Some(state.to_owned()),
        status: None,
        updated_at: crate::state::now_ms(),
        reviewer: None,
        hint: None,
    })
    .expect("confirmation is serializable")
}

fn page_limit(limit: Option<usize>) -> Result<usize> {
    let limit = limit.unwrap_or(10);
    if !(1..=100).contains(&limit) {
        return Err("limit must be 1 to 100".into());
    }
    Ok(limit)
}

fn test_interval(name: &str, default: Duration) -> Duration {
    if cfg!(debug_assertions)
        && let Ok(value) = std::env::var(name)
        && let Ok(millis) = value.parse::<u64>()
    {
        return Duration::from_millis(millis.max(1));
    }
    default
}

const VERSION: &str = env!("CARGO_PKG_VERSION");

fn build_commit() -> &'static str {
    option_env!("SEGUIMI_BUILD_COMMIT")
        .or(option_env!("GITHUB_SHA"))
        .filter(|commit| {
            (7..=64).contains(&commit.len()) && commit.bytes().all(|byte| byte.is_ascii_hexdigit())
        })
        .unwrap_or("unknown")
}

fn build_info() -> Value {
    json!({"version": VERSION, "commit": build_commit(), "tree": env!("SEGUIMI_BUILD_TREE")})
}

/// The same text `seguimi --version` prints after the name.
pub fn build_label() -> &'static str {
    concat!(
        env!("CARGO_PKG_VERSION"),
        " (",
        env!("SEGUIMI_BUILD_LABEL"),
        ")"
    )
}

fn server_router() -> McpRouter {
    McpRouter::new()
        .server_info("seguimi", format!("{VERSION}+{}", build_commit()))
        .server_description(format!(
            "Independent session reviews. Build commit {}",
            build_commit()
        ))
}

/// What is still possible without a registered session.
const FOLLOWING: &str = "You can pass the session ID in 'session', but without hooks no item reaches the session on its own.";
const ADOPTING: &str =
    "Only a registered session can adopt a follower, also when 'session' is passed.";

fn missing_registration(hint: &str) -> crate::Error {
    format!("No session is registered for this process. Seguimi's hooks register it. Check `seguimi plugin status`. If Codex's plugin is installed and current, look in /hooks whether Codex trusts its hooks. Other likely causes: the plugin is not installed, hooks are turned off in seguimi's configuration, or the session was opened before the install and needs a restart. {hint}").into()
}

fn target_cwd(
    store: &Store,
    key: &SessionKey,
    file: &crate::session::SessionFile,
    initial_limit: usize,
) -> Result<Option<PathBuf>> {
    if let Some(cwd) = store.registered_cwd(key)? {
        return Ok(Some(cwd));
    }
    Ok(
        crate::session::session_cwd(file, initial_limit.min(HISTORY_LIMIT))
            .ok()
            .flatten(),
    )
}

fn missing_cwd(key: &SessionKey) -> crate::Error {
    format!("Could not determine the working directory for {} session {} from its transcript or hook registration.", key.provider, key.id).into()
}

fn recovery_file(target: &Target) -> crate::session::SessionFile {
    let file = target.file();
    let missing = file
        .path
        .metadata()
        .is_err_and(|error| error.kind() == std::io::ErrorKind::NotFound);
    let candidate = if missing {
        let roots = crate::session::Roots::from_env();
        crate::session::find_by_provider(&roots, file.provider, &file.id).ok()
    } else if file.provider == crate::session::Provider::Codex
        && crate::session::SessionFile::from_path(&file.path)
            .is_some_and(|named| named.provider == file.provider && named.id == file.id)
    {
        // Codex can create a newer file for a reverted thread and keep the
        // original alongside it.
        let roots = crate::session::Roots::from_env();
        crate::session::find_active(&roots, file.provider, &file.id).ok()
    } else {
        None
    };
    candidate
        .filter(|found| found.id == file.id && (missing || found.supersedes(&file)))
        .unwrap_or(file)
}

fn explicit_target(id: &str, provider: Option<crate::session::Provider>) -> Result<Target> {
    let roots = crate::session::Roots::from_env();
    let file = match provider {
        Some(provider) => crate::session::find_by_provider(&roots, provider, id)?,
        None => crate::session::find(&roots, id)?,
    };
    if !file.path.metadata()?.is_file() {
        return Err("session transcript must be a regular file".into());
    }
    Ok(Target {
        key: SessionKey {
            provider: file.provider,
            id: file.id,
        },
        transcript_path: file.path,
        cwd: None,
    })
}

/// The settings whose value differs.
fn changed_keys(before: &Settings, after: &Settings) -> Vec<String> {
    let values = |settings: &Settings| {
        let mut values = match settings.public() {
            Value::Object(values) => values,
            _ => Map::new(),
        };
        if let Some(Value::Object(reviewer)) = values.remove("tool_reviewer") {
            values.extend(reviewer.into_iter().filter(|(_, value)| !value.is_null()));
        }
        values
    };
    let (before, after) = (values(before), values(after));
    // An unset value is left out of the JSON.
    let keys: BTreeSet<_> = before.keys().chain(after.keys()).collect();
    keys.into_iter()
        .filter(|key| before.get(*key) != after.get(*key))
        .cloned()
        .collect()
}

fn response<T: Serialize>(result: Result<T>) -> tower_mcp::Result<(String, CallToolResult)> {
    let (value, is_error) = match result {
        Ok(value) => (serde_json::to_value(value)?, false),
        Err(error) => {
            let mut value = json!({"error": bounded_redaction(&error.to_string(), 4096)});
            if let Some(ambiguous) = error.downcast_ref::<AmbiguousSession>() {
                value["candidates"] = json!(ambiguous.0);
            }
            (value, true)
        }
    };
    let text = value.to_string();
    let mut result = CallToolResult::text(text.clone());
    result.structured_content = Some(value);
    result.is_error = is_error;
    Ok((text, result))
}

fn router(app: Arc<App>) -> McpRouter {
    resources::templates(server_router(), &app)
        .resources_list_changed(true)
        .tools_list_changed(false)
        .mcp_logging(false)
        .instructions("Attach an independent reviewer with follow. Use followers for reviewer state and updates for its items. Use item to read or change an item. For the first use in a project, read seguimi://skills/setup. seguimi://skills/patterns and seguimi://skills/items cover settings and handling items.")
        .tool(ToolBuilder::new("follow").description("Follow a provider session with an independent reviewer, or adopt an inactive follower.")
            .output_schema(documents::schema::<Confirmation>())
            .extractor_handler(app.clone(), |State(app): State<Arc<App>>, Json(input): Json<FollowInput>| async move {
                let result = app.follow(input).await;
                let follower = result.as_ref().ok().and_then(|value| value["id"].as_str()?.parse().ok());
                app.respond("follow", follower, result)
            }).build())
        .tool(ToolBuilder::new("followers").description("List followers. Read seguimi://schemas/follower for field names and detail options.")
            .output_schema(documents::schema::<FollowersPage>())
            .read_only()
            .extractor_handler(app.clone(), |State(app): State<Arc<App>>, Json(input): Json<FollowersInput>| async move {
                app.respond("followers", None, app.followers(input))
            }).build())
        .tool(ToolBuilder::new("updates").description("Read item changes and advance the shared cursor. Read seguimi://schemas/update for fields.")
            .output_schema(documents::schema::<UpdatesPage>())
            .extractor_handler(app.clone(), |State(app): State<Arc<App>>, Json(input): Json<Updates>| async move {
                let follower = input.id.parse().ok();
                let result = app.updates(input).await;
                app.respond("updates", follower, result)
            }).build())
        .tool(ToolBuilder::new("item").description("Read, comment on or close review items. Read seguimi://schemas/item for the names accepted by fields.")
            .output_schema(documents::item_tool_schema())
            .extractor_handler(app.clone(), |State(app): State<Arc<App>>, Json(input): Json<ItemInput>| async move {
                let first = input.id.as_ref().or_else(|| input.ids.as_ref()?.first());
                let follower = first.and_then(|id| Id::from_reference(id).ok()).map(|id| id.follower);
                let result = app.item(input);
                app.refresh_subscriptions();
                app.respond("item", follower, result)
            }).build())
        .tool(ToolBuilder::new("review_now").description("Request a review outside the automatic schedule. Returns nothing_new if the change check quickly finds nothing to review, or queued if a review can still run. With wait_seconds it returns completed and a summary once the review ends. See last_review_skip_at in followers for later skips. The budget still applies.")
            .output_schema(documents::schema::<ReviewNowConfirmation>())
            .extractor_handler(app.clone(), |State(app): State<Arc<App>>, Json(input): Json<ReviewNowInput>| async move {
                let follower = input.id.parse().ok();
                let result = app.review_now(input).await;
                app.respond("review_now", follower, result)
            }).build())
        .tool(ToolBuilder::new("pause").description("Pause automatic reviews for a follower.")
            .output_schema(documents::schema::<Confirmation>())
            .extractor_handler(app.clone(), |State(app): State<Arc<App>>, Json(input): Json<FollowerId>| async move {
                let follower = input.id.parse().ok();
                let result = app.pause(input, true).await;
                app.respond("pause", follower, result)
            }).build())
        .tool(ToolBuilder::new("resume").description("Resume automatic reviews for a follower.")
            .output_schema(documents::schema::<Confirmation>())
            .extractor_handler(app.clone(), |State(app): State<Arc<App>>, Json(input): Json<FollowerId>| async move {
                let follower = input.id.parse().ok();
                let result = app.pause(input, false).await;
                app.respond("resume", follower, result)
            }).build())
        .tool(ToolBuilder::new("configure").description("Apply settings to one follower.")
            .output_schema(documents::schema::<Confirmation>())
            .extractor_handler(app.clone(), |State(app): State<Arc<App>>, Json(input): Json<Configure>| async move {
                let follower = input.id.parse().ok();
                let result = app.configure(input).await;
                app.respond("configure", follower, result)
            }).build())
        .tool(ToolBuilder::new("unfollow").description("Stop a follower, cancel any running review, and hide it with its items. They are deleted after retention_days. Also removes an inactive follower.")
            .output_schema(documents::schema::<Confirmation>())
            .extractor_handler(app, |State(app): State<Arc<App>>, Json(input): Json<FollowerId>| async move {
                let follower = input.id.parse().ok();
                let result = app.unfollow(input).await;
                app.respond("unfollow", follower, result)
            }).build())
}

pub async fn serve() -> Result<()> {
    let signal = shutdown_signal()?;
    let ancestor = crate::runtime::ancestor();
    let depth = ancestor
        .as_ref()
        .map_or(0, |parent| parent.depth.saturating_add(1))
        .max(crate::runtime::worker_depth());
    let (state_dir, config_path) = match &ancestor {
        Some(parent) => (parent.state_dir.clone(), parent.config_path.clone()),
        None => (
            std::path::absolute(config::state_dir()?)?,
            config::config_path().map(std::path::absolute).transpose()?,
        ),
    };
    let config = match &ancestor {
        Some(parent) if depth > parent.max_depth => None,
        _ => Some(Config::load_at(config_path.as_deref(), ancestor.is_none())?),
    };
    let max_depth = ancestor.as_ref().map_or_else(
        || {
            config
                .as_ref()
                .expect("loaded root configuration")
                .max_depth
        },
        |parent| parent.max_depth,
    );
    if depth > max_depth {
        eprintln!(
            "seguimi: server depth {depth} exceeds max_depth {max_depth}; serving an empty MCP session"
        );
        let router = server_router();
        let mut transport = StdioTransport::new(router)
            .protocol_support(ProtocolSupport::stable())
            .pipes(StdioPipes::Shared);
        return tokio::select! {
            () = signal => Ok(()),
            result = transport.run() => result.map_err(Into::into),
        };
    }
    let mut config = config.expect("loaded configuration for enabled server");
    config.max_depth = max_depth;
    let _breadcrumb =
        crate::runtime::publish(depth, max_depth, state_dir.clone(), config_path.clone())
            .unwrap_or_else(|error| {
                eprintln!("seguimi: could not publish server breadcrumb: {error}");
                None
            });
    let store = Store::new(state_dir.clone());
    let _registration = store.enter_server(depth, max_depth).unwrap_or_else(|error| {
        eprintln!("seguimi: server registry unavailable at depth {depth}, using breadcrumb and worker depth: {error}");
        None
    });
    if let Err(error) = store.import_followers() {
        // The tools say so too.
        eprintln!("seguimi: {error}");
    }
    // A nested server does not know the user's environment.
    if ancestor.is_none() {
        store.remove_old_history(config.retention_days);
    }
    store.rotate_log();
    let app = Arc::new(App {
        launcher: Arc::new(Launcher::new(
            config.max_concurrent_reviews,
            state_dir,
            config_path,
        )),
        depth,
        config,
        store,
        host: process::host(),
        live: Mutex::default(),
        resources: resources::Subscriptions::default(),
        caller: Mutex::default(),
        startup_lock: tokio::sync::Mutex::default(),
        startup_error: Mutex::default(),
    });
    let resource_app = app.clone();
    let mut transport = StdioTransport::new(router(app.clone()))
        .protocol_support(ProtocolSupport::stable())
        .drain_timeout(STDIO_DRAIN_LIMIT)
        .pipes(StdioPipes::Shared)
        .layer(tower::layer::layer_fn(move |router| {
            resources::Service::new(router, resource_app.clone())
        }));
    let handle = transport.handle();
    let auto = async {
        app.startup().await;
        std::future::pending::<()>().await;
    };
    let cleanup = app.shutdown();
    let mut serving = std::pin::pin!(transport.run());
    let result = tokio::select! {
        biased;
        () = signal => Ok(()),
        result = &mut serving => result.map_err(Into::into),
        () = handle.stopping() => {
            let (transport, shutdown) = tokio::join!(tokio::time::timeout(STDIO_DRAIN_LIMIT, serving), cleanup);
            return transport.map_err(|_| -> crate::Error { "stdio shutdown exceeded five seconds".into() })?
                .map_err(Into::into).and(shutdown);
        }
        () = auto => Ok(()),
        () = app.watch_subscriptions() => Ok(()),
    };
    result.and(cleanup.await)
}

#[cfg(unix)]
fn shutdown_signal() -> std::io::Result<impl Future<Output = ()>> {
    use tokio::signal::unix::{SignalKind, signal};

    let mut interrupt = signal(SignalKind::interrupt())?;
    let mut terminate = signal(SignalKind::terminate())?;
    let mut hangup = signal(SignalKind::hangup())?;
    Ok(async move {
        tokio::select! {
            _ = interrupt.recv() => {}
            _ = terminate.recv() => {}
            _ = hangup.recv() => {}
        }
    })
}

#[cfg(not(unix))]
fn shutdown_signal() -> std::io::Result<impl Future<Output = ()>> {
    Ok(async {
        let _ = tokio::signal::ctrl_c().await;
    })
}
