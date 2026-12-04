use std::{
    cmp::Reverse,
    collections::{BTreeMap, HashMap, HashSet},
    io::{self, Read},
    path::PathBuf,
};

use crate::session::Provider;
use clap::ValueEnum;
use serde::Deserialize;
use uuid::Uuid;

use crate::{
    Result,
    config::{self, Config, Delivery, Severity, TellUser},
    delivery::{Hook, MAX_USER_BYTES, Outgoing},
    findings::{Id, Record, Status},
    health::{Returns, frees_at},
    journal::{Unavailable, Wanted},
    process,
    state::{Batch, Definition, Owner, SessionKey, Store, Target, is_busy},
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
        log_error(&error);
    }
}

fn log_error(error: &crate::Error) {
    eprintln!(
        "seguimi hook: {}",
        crate::text::bounded_redaction(&error.to_string(), 256)
    );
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
    let store = Store::for_hook(config::state_dir()?);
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
        log_error(&error);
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

/// What a hook sends once the followers are saved, and the error of a follower
/// that could not be changed.
type Lines = (Outgoing, Result<()>);

/// The items that a hook can print or show the user.
fn needs(definition: &Definition, session: &SessionKey, hook: Hook) -> Wanted {
    let mut wanted = Wanted::default();
    let settings = &definition.settings;
    let mut add = |status: Status, lowest| {
        let severities = Severity::ALL.into_iter().filter(|it| *it >= lowest);
        wanted
            .kinds
            .extend(severities.map(|severity| (status.label(), severity.label())));
    };
    if hook != Hook::Stop && !matches!(settings.delivery, Delivery::Quiet) {
        add(Status::New, settings.min_severity);
        if settings.rechecks {
            add(Status::Disputed, Severity::Low);
        }
    } else if hook == Hook::Stop && can_block(definition, session) {
        add(Status::New, settings.block_severity);
        add(Status::Delivered, settings.block_severity);
    }
    if settings.tell_user == TellUser::Verbose {
        let reviews = definition.untold.iter();
        wanted.numbers = reviews.flat_map(|review| review.findings.clone()).collect();
    }
    if hook != Hook::Stop && !matches!(settings.delivery, Delivery::Quiet) {
        let raised = definition.raised_again.iter();
        let untold = raised.filter(|(_, raised)| !raised.told);
        wanted.numbers.extend(untold.map(|(index, _)| *index));
    }
    wanted
}

/// Saves what `work` changes, and prints its lines after that.
fn send(
    store: &Store,
    session: &SessionKey,
    start: Outgoing,
    work: impl Fn(&[Uuid], &mut Batch, Outgoing) -> Result<Lines>,
) -> Result<()> {
    let hook = start.hook;
    let saved = store.session_followers(session).and_then(|followers| {
        store.batch(
            hook.name(),
            |definition| needs(definition, session, hook),
            |batch| {
                let (mut out, result) = work(&followers, batch, start.clone())?;
                for entry in out.finish(session) {
                    batch.record(entry);
                }
                Ok((out, result))
            },
        )
    });
    let (out, result) = match saved {
        Ok(Some(lines)) => lines,
        saved => {
            let mut out = start;
            for entry in out.finish(session) {
                store.log().write(&entry);
            }
            // Without a journal that it can read, no follower has anything to say.
            let quiet = |error: &crate::Error| error.is::<Unavailable>() || is_busy(error);
            (
                out,
                saved
                    .map(drop)
                    .or_else(|error| if quiet(&error) { Ok(()) } else { Err(error) }),
            )
        }
    };
    out.send()?;
    result
}

fn stop(store: &Store, key: &SessionKey) -> Result<()> {
    let out = Outgoing::new(Hook::Stop);
    send(store, key, out, |followers, batch, out| {
        stop_lines(store, key, followers, batch, out)
    })
}

fn stop_lines(
    store: &Store,
    key: &SessionKey,
    followers: &[Uuid],
    batch: &mut Batch,
    mut out: Outgoing,
) -> Result<Lines> {
    let mut choices = Vec::new();
    let mut untold = Vec::new();
    let mut result = Ok(());
    for (&follower, definition) in batch.read(followers) {
        if !definition.untold.is_empty() && definition.target.key == *key {
            untold.push(follower);
        }
        if !can_block(definition, key) || !store.is_leased(follower)? {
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
    for follower in untold {
        let before = out.clone();
        let updated = batch.update(follower, |definition| {
            Ok(tell(definition, &mut out).then_some(()))
        });
        if let Err(error) = updated {
            out = before;
            result = Err(error);
        }
    }
    choices.sort_by_key(|(severity, _)| Reverse(*severity));
    let mut full = HashSet::new();
    for (_, id) in choices {
        if full.contains(&id.follower) {
            continue;
        }
        let before = out.clone();
        let updated = batch.update(id.follower, |definition| {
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
            let line = record.push_line(id, version, settings);
            if !out.reserve(id.follower, settings, &definition.sent)
                || !out.item(id.follower, settings, &mut definition.sent, heading, &line)
            {
                full.insert(id.follower);
                return Ok(None);
            }
            let now = crate::state::now_ms();
            record.block_stop(now);
            record.pushed(now);
            Ok(Some(()))
        });
        if let Err(error) = updated {
            out = before;
            result = Err(error);
        }
    }
    Ok((out, result))
}

fn deliver(store: &Store, key: &SessionKey, hook: Hook) -> Result<()> {
    let mut out = Outgoing::new(hook);
    if hook == Hook::Prompt {
        match store.should_reload(key) {
            Ok(true) => out.reload(),
            Ok(false) => {}
            Err(error) => log_error(&error),
        }
    }
    send(store, key, out, |followers, batch, out| {
        new_lines(store, key, followers, batch, out)
    })
}

fn new_lines(
    store: &Store,
    key: &SessionKey,
    followers: &[Uuid],
    batch: &mut Batch,
    mut out: Outgoing,
) -> Result<Lines> {
    let definitions = batch.read(followers);
    let now = crate::state::now_ms();
    let told = definitions
        .values()
        .map(|definition| definition.health.told_within_hour(now))
        .sum();
    let (order, mut chosen) = choose(definitions, key, &mut out);
    let mut result = Ok(());
    for id in order {
        let items = chosen.remove(&id).unwrap_or_default();
        let before = out.clone();
        let updated = batch.update(id, |definition| {
            if definition.target.key != *key {
                return Ok(None);
            }
            let status = status_line(definition, key, told, &mut out);
            let items = match definition.settings.delivery {
                Delivery::Push => push(store, definition, key, &items, &mut out)?,
                Delivery::Offer => offer(definition, key, &mut out),
                Delivery::Quiet => false,
            };
            let told = tell(definition, &mut out);
            Ok((status || items || told).then_some(()))
        });
        if let Err(error) = updated {
            // What is not saved is not sent, and the other followers go on.
            out = before;
            result = Err(error);
        }
    }
    Ok((out, result))
}

/// Chooses the items to push, the most severe of all followers first and then the
/// oldest. Returns the followers too, those with the most severe items first.
fn choose(
    definitions: &BTreeMap<Uuid, Definition>,
    session: &SessionKey,
    out: &mut Outgoing,
) -> (Vec<Uuid>, HashMap<Uuid, Vec<usize>>) {
    let mut due = Vec::new();
    for (&follower, definition) in definitions.iter().filter(|(_, definition)| {
        definition.target.key == *session && matches!(definition.settings.delivery, Delivery::Push)
    }) {
        for (&index, record) in &definition.findings {
            if is_due(definition, index, session) {
                let severity = Reverse(record.finding.severity);
                due.push((severity, record.created_at, follower, index));
            }
        }
    }
    due.sort_unstable();
    let mut order = Vec::new();
    let mut chosen: HashMap<_, Vec<_>> = HashMap::new();
    for (_, _, follower, index) in due {
        let definition = &definitions[&follower];
        if out.reserve(follower, &definition.settings, &definition.sent) {
            if !order.contains(&follower) {
                order.push(follower);
            }
            chosen.entry(follower).or_default().push(index);
        }
    }
    for id in definitions.keys() {
        if !order.contains(id) {
            order.push(*id);
        }
    }
    (order, chosen)
}

/// Adds the line about a follower's condition, for the session that owns it and
/// was told `told` of them in the last hour.
/// When the follower no longer works, the line also comes after a tool call and with
/// `quiet` delivery, because nothing else would report that.
fn status_line(
    definition: &mut Definition,
    session: &SessionKey,
    told: usize,
    out: &mut Outgoing,
) -> bool {
    if !matches!(&definition.owner, Some(Owner::Session(owner)) if owner == session) {
        return false;
    }
    let now = crate::state::now_ms();
    let (id, paused) = (definition.id, definition.paused);
    let label = definition.settings.shown_label();
    let name = label.map_or_else(|| id.to_string(), |label| format!("{id} (\"{label}\")"));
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
    let health = &mut definition.health;
    health
        .tell(&name, paused, now, |line| out.status(id, line, told))
        .is_some()
        || !paused
            && !quiet
            && out.hook == Hook::Prompt
            && health
                .notify(&name, now, &returns, |line| out.status(id, line, told))
                .is_some()
}

/// Whether `push` delivery sends an item.
fn is_due(definition: &Definition, index: usize, session: &SessionKey) -> bool {
    let settings = &definition.settings;
    definition.findings.get(&index).is_some_and(|record| {
        record.is_from_current_target(session)
            && (needs_user(definition, index, record)
                || record.status() == Status::New
                    && record.finding.severity >= settings.min_severity)
    })
}

/// Whether the session has yet to hear that the user has to decide about an item.
fn needs_user(definition: &Definition, index: usize, record: &Record) -> bool {
    definition.settings.rechecks && record.pending_dispute() || definition.asks_user(index)
}

/// Records that a hook sent an item.
fn mark_sent(definition: &mut Definition, index: usize, now: u64) {
    if let Some(record) = definition.findings.get_mut(&index) {
        if record.status() == Status::New {
            record.pushed(now);
        } else {
            record.notify_dispute(now);
        }
    }
    if let Some(raised) = definition.raised_again.get_mut(&index) {
        raised.told = true;
    }
}

/// Adds the lines of the chosen items, and counts the others for the waiting line.
/// Returns whether the follower changed.
fn push(
    store: &Store,
    definition: &mut Definition,
    session: &SessionKey,
    chosen: &[usize],
    out: &mut Outgoing,
) -> Result<bool> {
    let (follower, version) = (definition.id, definition.server_version());
    let now = crate::state::now_ms();
    let heading = tell_line(definition.settings.tell_user);
    let mut pushed = false;
    for &index in chosen {
        if !is_due(definition, index, session) {
            continue;
        }
        let settings = &definition.settings;
        let line = definition.findings[&index].push_line(Id { follower, index }, version, settings);
        if !out.item(follower, settings, &mut definition.sent, heading, &line) {
            break;
        }
        pushed = true;
        mark_sent(definition, index, now);
    }
    let left = definition
        .findings
        .iter()
        .filter(|(index, _)| is_due(definition, **index, session))
        .map(|(_, record)| record.finding.severity);
    let (count, highest) = (left.clone().count(), left.max());
    let settings = &definition.settings;
    // Only a follower that runs in this session answers `updates`.
    let waiting = matches!(&definition.owner, Some(Owner::Session(owner)) if owner == session)
        && highest.is_some()
        && store.is_leased(follower)?
        && highest.is_some_and(|highest| out.wait(count, highest, settings, &mut definition.sent));
    let spent = definition.sent.returns_at(settings.lines_per_hour, now);
    if waiting || spent.is_none() {
        definition.health.lines_spent(spent.is_some(), now);
    }
    Ok(pushed || waiting)
}

/// The parked `offer` delivery: one line for all new items.
fn offer(definition: &mut Definition, session: &SessionKey, out: &mut Outgoing) -> bool {
    let (follower, version) = (definition.id, definition.server_version());
    let unread: HashSet<_> = definition
        .updates_after(definition.cursor)
        .map(|(_, index)| index)
        .collect();
    let heading = tell_line(definition.settings.tell_user);
    let mut changed = false;
    let mut candidates = Vec::new();
    let items: Vec<_> = definition.findings.keys().copied().collect();
    for index in items {
        let settings = &definition.settings;
        let record = &definition.findings[&index];
        if !record.is_from_current_target(session) {
            continue;
        }
        if needs_user(definition, index, record) {
            let line = record.push_line(Id { follower, index }, version, settings);
            if out.reserve(follower, settings, &definition.sent)
                && out.item(follower, settings, &mut definition.sent, heading, &line)
            {
                mark_sent(definition, index, crate::state::now_ms());
                changed = true;
            }
        } else if unread.contains(&index)
            && record.status() == Status::New
            && !record.offered
            && record.finding.severity >= settings.min_severity
        {
            candidates.push(index);
        }
    }
    if !candidates.is_empty() && out.offer(follower, heading, candidates.len()) {
        for index in candidates {
            if let Some(record) = definition.findings.get_mut(&index) {
                record.offered = true;
            }
        }
        changed = true;
    }
    changed
}
