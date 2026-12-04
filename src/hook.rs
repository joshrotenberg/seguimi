use std::{
    cmp::Reverse,
    collections::{HashMap, HashSet},
    io::{self, Read},
    path::PathBuf,
};

use crate::session::Provider;
use clap::ValueEnum;
use serde::Deserialize;
use uuid::Uuid;

use crate::{
    Result,
    config::{self, Config, Delivery, Settings, Severity, TellUser},
    delivery::{Hook, MAX_USER_BYTES, Outgoing},
    findings::{Id, Record, Status},
    health::{Returns, frees_at},
    process,
    state::{Definition, Owner, SessionKey, Store, Target},
};

const MAX_PAYLOAD_BYTES: u64 = 1024 * 1024;

#[derive(Clone, Copy, PartialEq, ValueEnum)]
pub enum HostProvider {
    Claude,
    Codex,
}

impl From<HostProvider> for Provider {
    fn from(provider: HostProvider) -> Self {
        match provider {
            HostProvider::Claude => Self::Claude,
            HostProvider::Codex => Self::Codex,
        }
    }
}

#[derive(Deserialize)]
struct Payload {
    session_id: String,
    transcript_path: Option<PathBuf>,
    cwd: PathBuf,
    hook_event_name: Event,
    #[serde(default)]
    stop_hook_active: bool,
    /// Only a subagent has one. `agent_type` is also set for a main session
    /// started with `--agent`.
    agent_id: Option<String>,
}

#[derive(Deserialize)]
enum Event {
    SessionStart,
    UserPromptSubmit,
    PostToolUse,
    Stop,
    SessionEnd,
}

pub fn run(provider: Option<HostProvider>) {
    if let Err(error) = handle(io::stdin().lock(), provider) {
        eprintln!(
            "seguimi hook: {}",
            crate::text::bounded_redaction(&error.to_string(), 256)
        );
    }
}

fn handle(input: impl Read, provider: Option<HostProvider>) -> Result<()> {
    let mut body = Vec::new();
    input.take(MAX_PAYLOAD_BYTES + 1).read_to_end(&mut body)?;
    if body.len() as u64 > MAX_PAYLOAD_BYTES {
        return Ok(());
    }
    let Ok(payload) = serde_json::from_slice::<Payload>(&body) else {
        return Ok(());
    };
    if payload.agent_id.is_some_and(|id| !id.is_empty())
        || matches!(payload.hook_event_name, Event::Stop) && payload.stop_hook_active
    {
        return Ok(());
    }
    if !SessionKey::valid_id(&payload.session_id)
        || !payload.cwd.is_absolute()
        || !Config::load()?.hooks.enabled
    {
        return Ok(());
    }
    let key = SessionKey {
        provider: match provider {
            Some(provider) => provider.into(),
            None => infer_provider(payload.transcript_path.as_deref())?,
        },
        id: payload.session_id,
    };
    let target = payload
        .transcript_path
        .filter(|path| path.is_absolute())
        .map(|path| Target {
            key: key.clone(),
            transcript_path: path,
            cwd: Some(payload.cwd),
        });
    let store = Store::new(config::state_dir()?);
    if !matches!(
        payload.hook_event_name,
        Event::SessionStart | Event::SessionEnd
    ) && store.reviewer_depth(&key)?.is_some()
    {
        return Ok(());
    }
    // A session whose SessionStart hook was missed is registered by the next one.
    if !matches!(payload.hook_event_name, Event::SessionEnd)
        && let Some(host) = process::host()
        && let Some(target) = target
        && (matches!(payload.hook_event_name, Event::SessionStart)
            || !store.has_registration(host, &key))
        && let Err(error) = store.register(host, target)
    {
        eprintln!(
            "seguimi hook: {}",
            crate::text::bounded_redaction(&error.to_string(), 256)
        );
    }
    match payload.hook_event_name {
        Event::SessionStart => Ok(()),
        Event::SessionEnd => {
            if let Some(host) = process::host() {
                store.unregister(host, &key)?;
            }
            Ok(())
        }
        Event::UserPromptSubmit => deliver(&store, &key, Hook::Prompt),
        Event::PostToolUse => deliver(&store, &key, Hook::Tool),
        Event::Stop => stop(&store, &key),
    }
}

fn infer_provider(path: Option<&std::path::Path>) -> Result<Provider> {
    let path = path.ok_or("pass --provider for a payload without a transcript path")?;
    if path.components().any(|part| part.as_os_str() == ".codex") {
        return Ok(Provider::Codex);
    }
    let file =
        crate::session::SessionFile::from_path(path).ok_or("unrecognized transcript path")?;
    Ok(file.provider.name().parse()?)
}

fn can_block(definition: &Definition, session: &SessionKey) -> bool {
    definition.target.key == *session
        && matches!(&definition.owner, Some(Owner::Session(owner)) if owner == session)
        && !definition.paused
        && definition.settings.stop_block
        && matches!(definition.settings.delivery, Delivery::Push)
}

/// The line above findings about what the agent tells the user.
fn tell_line(level: TellUser) -> &'static str {
    match level {
        TellUser::Never => {
            "[seguimi] Do not mention these items to the user, unless one needs their decision."
        }
        TellUser::Mention => {
            "[seguimi] You may briefly tell the user \"the reviewer suggested X, so I did Y\". Ask them if an item needs their decision."
        }
        TellUser::Detailed => {
            "[seguimi] Now and then, list these items for the user with what you did and why. Ask them if one needs their decision."
        }
        TellUser::Verbose => {
            "[seguimi] seguimi shows the user new items. Ask them if one needs their decision."
        }
    }
}

/// Adds what `verbose` shows the user, and returns whether the follower changed.
fn tell(definition: &mut Definition, out: &mut Outgoing) -> bool {
    let mut reviews = std::mem::take(&mut definition.untold);
    if definition.settings.tell_user != TellUser::Verbose {
        return !reviews.is_empty();
    }
    // What does not fit waits for the next hook.
    let shown = reviews
        .iter()
        .take_while(|review| out.show(&definition.user_note(review, MAX_USER_BYTES)))
        .count();
    definition.untold = reviews.split_off(shown);
    shown > 0
}

fn stop(store: &Store, key: &SessionKey) -> Result<()> {
    let mut choices = Vec::new();
    let mut out = Outgoing::new(Hook::Stop);
    for follower in store.session_followers(key)? {
        let Some(definition) = store.get_readable(follower) else {
            continue;
        };
        if !definition.untold.is_empty() && definition.target.key == *key {
            store.update(follower, false, |definition| {
                Ok(tell(definition, &mut out).then_some(()))
            })?;
        }
        if !can_block(&definition, key) || !store.is_leased(follower)? {
            continue;
        }
        for (&index, record) in &definition.findings {
            if record.can_block()
                && record.is_from_current_target(key)
                && record.finding.severity >= definition.settings.block_severity
            {
                choices.push((record.finding.severity, Id { follower, index }));
            }
        }
    }
    choices.sort_by_key(|(severity, _)| Reverse(*severity));
    let mut full = HashSet::new();
    for (_, id) in choices {
        if full.contains(&id.follower) {
            continue;
        }
        store.update(id.follower, false, |definition| {
            if !can_block(definition, key) || !store.is_leased(id.follower)? {
                return Ok(None);
            }
            let version = definition.server_version();
            let settings = &definition.settings;
            let Some(record) = definition.findings.get_mut(&id.index).filter(|record| {
                record.can_block()
                    && record.is_from_current_target(key)
                    && record.finding.severity >= settings.block_severity
            }) else {
                return Ok(None);
            };
            let heading = tell_line(settings.tell_user);
            let line = record.push_line(id, version);
            if !out.item(id.follower, settings, &mut definition.sent, heading, &line) {
                full.insert(id.follower);
                return Ok(None);
            }
            record.stop_blocked = true;
            record.pushed(crate::state::now_ms());
            Ok(Some(()))
        })?;
    }
    Ok(out.send(&store.log(), key)?)
}

fn deliver(store: &Store, key: &SessionKey, hook: Hook) -> Result<()> {
    let mut out = Outgoing::new(hook);
    let followers = store.session_followers(key)?;
    let mut due = Vec::new();
    for &id in &followers {
        store.update(id, false, |definition| {
            if definition.target.key != *key {
                return Ok(None);
            }
            let status =
                hook == Hook::Prompt && status_line(store, definition, key, &followers, &mut out);
            let offered = match definition.settings.delivery {
                Delivery::Push => {
                    let items = definition.findings.iter();
                    due.extend(
                        items
                            .filter(|(_, record)| is_due(record, &definition.settings, key))
                            .map(|(&index, record)| {
                                let follower = definition.id;
                                (record.finding.severity, Id { follower, index })
                            }),
                    );
                    false
                }
                Delivery::Offer => offer(definition, key, &mut out),
                Delivery::Quiet => false,
            };
            let told = tell(definition, &mut out);
            Ok((status || offered || told).then_some(()))
        })?;
    }
    push(store, key, due, &mut out)?;
    Ok(out.send(&store.log(), key)?)
}

/// Adds the line about a follower's condition, for the session that owns it.
/// `quiet` delivery gets it when the follower no longer works, because nothing
/// else would report that.
fn status_line(
    store: &Store,
    definition: &mut Definition,
    session: &SessionKey,
    followers: &[Uuid],
    out: &mut Outgoing,
) -> bool {
    if !matches!(&definition.owner, Some(Owner::Session(owner)) if owner == session) {
        return false;
    }
    let now = crate::state::now_ms();
    let (id, paused) = (definition.id, definition.paused);
    let settings = &definition.settings;
    let quiet = matches!(settings.delivery, Delivery::Quiet);
    let returns = Returns {
        budget: frees_at(
            &definition.review_starts,
            settings.reviews_per_hour as usize,
            now,
        ),
        lines: definition.sent.returns_at(settings.lines_per_hour, now),
    };
    let own = definition.health.told_within_hour(now);
    let mut allowed = |line: &str| {
        out.status(id, line, || {
            let others = followers
                .iter()
                .filter(|other| **other != id)
                .filter_map(|other| store.get_readable(*other))
                .map(|other| other.health.told_within_hour(now));
            own + others.sum::<usize>()
        })
    };
    let health = &mut definition.health;
    health.tell(id, paused, now, &mut allowed).is_some()
        || !paused && !quiet && health.notify(id, now, &returns, &mut allowed).is_some()
}

/// Whether `push` delivery sends an item.
fn is_due(record: &Record, settings: &Settings, session: &SessionKey) -> bool {
    record.is_from_current_target(session)
        && (settings.rechecks && record.pending_dispute()
            || record.status() == Status::New
                && !record.listed
                && record.finding.severity >= settings.min_severity)
}

/// Adds the lines of new items of all followers, the most severe first.
fn push(
    store: &Store,
    session: &SessionKey,
    mut due: Vec<(Severity, Id)>,
    out: &mut Outgoing,
) -> Result<()> {
    due.sort_by_key(|(severity, _)| Reverse(*severity));
    let mut left = HashMap::new();
    for (_, id) in &due {
        *left.entry(id.follower).or_insert(0) += 1;
    }
    for (severity, id) in due {
        // A follower that reached a limit has no more lines in this hook.
        let Some(&waiting) = left.get(&id.follower) else {
            continue;
        };
        let mut full = false;
        store.update(id.follower, false, |definition| {
            let version = definition.server_version();
            let settings = &definition.settings;
            let Some(record) = definition.findings.get_mut(&id.index).filter(|record| {
                matches!(settings.delivery, Delivery::Push) && is_due(record, settings, session)
            }) else {
                return Ok(None);
            };
            let now = crate::state::now_ms();
            let heading = tell_line(settings.tell_user);
            let line = record.push_line(id, version);
            let sent = &mut definition.sent;
            if out.item(id.follower, settings, sent, heading, &line) {
                if record.pending_dispute() {
                    record.notify_dispute(now);
                } else {
                    record.pushed(now);
                }
                if sent.returns_at(settings.lines_per_hour, now).is_none() {
                    definition.health.lines_spent(false, now);
                }
                return Ok(Some(()));
            }
            full = true;
            if !out.wait(waiting, severity, settings, sent) {
                return Ok(None);
            }
            let spent = sent.returns_at(settings.lines_per_hour, now).is_some();
            definition.health.lines_spent(spent, now);
            Ok(Some(()))
        })?;
        if full {
            left.remove(&id.follower);
        } else {
            left.insert(id.follower, waiting - 1);
        }
    }
    Ok(())
}

/// The parked `offer` delivery: one line for all new items.
fn offer(definition: &mut Definition, session: &SessionKey, out: &mut Outgoing) -> bool {
    let (follower, version) = (definition.id, definition.server_version());
    let unread: HashSet<_> = definition
        .updates_after(definition.cursor)
        .map(|(_, index)| index)
        .collect();
    let settings = &definition.settings;
    let heading = tell_line(settings.tell_user);
    let mut changed = false;
    let mut candidates = Vec::new();
    for (&index, record) in definition
        .findings
        .iter_mut()
        .filter(|(_, record)| record.is_from_current_target(session))
    {
        if settings.rechecks && record.pending_dispute() {
            let line = record.push_line(Id { follower, index }, version);
            if out.item(follower, settings, &mut definition.sent, heading, &line) {
                record.notify_dispute(crate::state::now_ms());
                changed = true;
            }
        } else if unread.contains(&index)
            && record.status() == Status::New
            && !record.offered
            && record.finding.severity >= settings.min_severity
        {
            candidates.push(record);
        }
    }
    if !candidates.is_empty() && out.offer(follower, heading, candidates.len()) {
        for record in candidates {
            record.offered = true;
        }
        changed = true;
    }
    changed
}
