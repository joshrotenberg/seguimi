use std::{
    cmp::Reverse,
    collections::{BTreeMap, HashMap},
    io::{self, Read},
    path::PathBuf,
};

use crate::session::Provider;
use clap::ValueEnum;
use serde::Deserialize;
use uuid::Uuid;

use crate::{
    Result,
    config::{self, Config, Severity, TellUser},
    delivery::{Hook, Outgoing},
    findings::{Id, Status},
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
    if payload.agent_id.is_some_and(|id| !id.is_empty()) {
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
        // The hosts record a Stop hook in the transcript.
        Event::SessionStart | Event::Stop => Ok(()),
        Event::SessionEnd => {
            if let Some(host) = process::host() {
                store.unregister(host, &key)?;
            }
            Ok(())
        }
        Event::UserPromptSubmit => deliver(&store, &key, Hook::Prompt),
        Event::PostToolUse => deliver(&store, &key, Hook::Tool),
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
    }
}

/// What a hook sends once the followers are saved, and the error of a follower
/// that could not be changed.
type Lines = (Outgoing, Result<()>);

/// The items that a hook can print.
fn needs(definition: &Definition) -> Wanted {
    if !definition.pushes() {
        return Wanted::default();
    }
    let severities = Severity::ALL.into_iter();
    let raised = definition.raised_again.iter();
    Wanted {
        kinds: severities
            .filter(|severity| *severity >= definition.settings.min_severity)
            .map(|severity| (Status::New.label(), severity.label()))
            .collect(),
        numbers: raised
            .filter(|(_, raised)| !raised.told)
            .map(|(index, _)| *index)
            .collect(),
    }
}

/// Saves what the hook sends, and prints it after that.
fn deliver(store: &Store, key: &SessionKey, hook: Hook) -> Result<()> {
    let mut start = Outgoing::new(hook);
    if hook == Hook::Prompt {
        match store.should_reload(key) {
            Ok(true) => start.reload(),
            Ok(false) => {}
            Err(error) => log_error(&error),
        }
    }
    let saved = store.session_followers(key).and_then(|followers| {
        store.batch(hook.name(), needs, |batch| {
            let (mut out, result) = new_lines(store, key, &followers, batch, start.clone())?;
            for entry in out.finish(key) {
                batch.record(entry);
            }
            Ok((out, result))
        })
    });
    let (out, result) = match saved {
        Ok(Some(lines)) => lines,
        saved => {
            let mut out = start;
            for entry in out.finish(key) {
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
            let items = push(store, definition, key, &items, &mut out)?;
            Ok((status || items).then_some(()))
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
    for (&follower, definition) in definitions
        .iter()
        .filter(|(_, definition)| definition.target.key == *session)
    {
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
/// When the follower no longer works, the line also comes after a tool call, because
/// nothing else would report that.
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
    let (id, paused, quiet) = (definition.id, definition.paused, definition.is_quiet());
    let label = definition.settings.shown_label();
    let name = label.map_or_else(|| id.to_string(), |label| format!("{id} (\"{label}\")"));
    let settings = &definition.settings;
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

/// Whether hooks have yet to send an item.
fn is_due(definition: &Definition, index: usize, session: &SessionKey) -> bool {
    let settings = &definition.settings;
    definition.findings.get(&index).is_some_and(|record| {
        record.is_from_current_target(session)
            && (definition.asks_user(index)
                || record.status() == Status::New
                    && !record.held_back
                    && record.finding.severity >= settings.min_severity)
    })
}

/// Records that a hook sent an item.
fn mark_sent(definition: &mut Definition, index: usize, now: u64) {
    if let Some(record) = definition.findings.get_mut(&index) {
        if record.status() == Status::New {
            record.pushed(now);
        } else {
            record.sent_again(now);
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
