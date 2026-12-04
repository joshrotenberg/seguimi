use std::{
    collections::BTreeMap,
    io::{self, Read, Write},
    path::PathBuf,
};

use crate::session::Provider;
use clap::ValueEnum;
use serde::Deserialize;
use serde_json::{Value, json};
use uuid::Uuid;

use crate::{
    Result,
    config::{self, Config, Delivery, TellUser},
    findings::{Id, Status},
    journal::Unavailable,
    log::{self, Size},
    process,
    state::{Batch, Definition, Owner, SessionKey, Store, Target},
};

const MAX_PAYLOAD_BYTES: u64 = 1024 * 1024;
const MAX_CONTEXT_BYTES: usize = 8 * 1024;
const MAX_USER_BYTES: usize = 8 * 1024;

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
    match handle(io::stdin().lock(), provider) {
        Ok(Some(output)) => {
            let _ = writeln!(io::stdout().lock(), "{output}");
        }
        Err(error) => eprintln!(
            "seguimi hook: {}",
            crate::findings::bounded_redaction(&error.to_string(), 256)
        ),
        Ok(None) => {}
    }
}

fn handle(input: impl Read, provider: Option<HostProvider>) -> Result<Option<Value>> {
    let mut body = Vec::new();
    input.take(MAX_PAYLOAD_BYTES + 1).read_to_end(&mut body)?;
    if body.len() as u64 > MAX_PAYLOAD_BYTES {
        return Ok(None);
    }
    let Ok(payload) = serde_json::from_slice::<Payload>(&body) else {
        return Ok(None);
    };
    if payload.agent_id.is_some_and(|id| !id.is_empty())
        || matches!(payload.hook_event_name, Event::Stop) && payload.stop_hook_active
    {
        return Ok(None);
    }
    if !SessionKey::valid_id(&payload.session_id)
        || !payload.cwd.is_absolute()
        || !Config::load()?.hooks.enabled
    {
        return Ok(None);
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
        return Ok(None);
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
            crate::findings::bounded_redaction(&error.to_string(), 256)
        );
    }
    match payload.hook_event_name {
        Event::SessionStart => Ok(None),
        Event::SessionEnd => {
            if let Some(host) = process::host() {
                store.unregister(host, &key)?;
            }
            Ok(None)
        }
        Event::UserPromptSubmit => deliver(&store, &key, "UserPromptSubmit"),
        Event::PostToolUse => deliver(&store, &key, "PostToolUse"),
        Event::Stop => stop(&store, &key),
    }
}

/// Without a journal no follower has anything to say.
fn quiet(lines: Result<Option<Lines>>) -> Result<Option<Lines>> {
    lines.or_else(|error| error.is::<Unavailable>().then_some(None).ok_or(error))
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
fn tell(definition: &mut Definition, text: &mut String) -> bool {
    let mut reviews = std::mem::take(&mut definition.untold);
    if definition.settings.tell_user != TellUser::Verbose {
        return !reviews.is_empty();
    }
    // What does not fit waits for the next hook.
    let shown = reviews
        .iter()
        .take_while(|review| {
            let note = definition.user_note(review, MAX_USER_BYTES);
            append_note(text, &note, MAX_USER_BYTES)
        })
        .count();
    definition.untold = reviews.split_off(shown);
    shown > 0
}

fn with_user_text(output: Option<Value>, text: String) -> Option<Value> {
    if text.is_empty() {
        return output;
    }
    let mut output = output.unwrap_or_else(|| json!({}));
    output["systemMessage"] = text.into();
    Some(output)
}

/// The lines of a hook, and what to log about them once they are saved.
#[derive(Default)]
struct Lines {
    text: String,
    user: String,
    added: BTreeMap<Uuid, (usize, Size)>,
}

impl Lines {
    fn log(&self, store: &Store, key: &SessionKey, event: &str) {
        for (follower, (findings, size)) in &self.added {
            log_delivery(store, key, Some(*follower), event, *findings, *size);
        }
    }
}

fn stop(store: &Store, key: &SessionKey) -> Result<Option<Value>> {
    let Some(mut lines) = quiet(store.batch(|batch| stop_lines(store, key, batch)))? else {
        return Ok(None);
    };
    if lines.text.is_empty() {
        return Ok(with_user_text(None, lines.user));
    }
    const ACTIONS: &str = "[seguimi] Use the `item` tool with each item ID and an action of `ack`, `dismiss` or `resolve` before stopping.";
    lines.log(store, key, "Stop");
    log_delivery(store, key, None, "Stop", 0, Size::of(ACTIONS));
    lines.text.push('\n');
    lines.text.push_str(ACTIONS);
    Ok(with_user_text(
        Some(json!({"decision":"block", "reason":lines.text})),
        lines.user,
    ))
}

fn stop_lines(store: &Store, key: &SessionKey, batch: &mut Batch) -> Result<Lines> {
    let mut lines = Lines::default();
    let mut choices = Vec::new();
    for follower in store.session_followers(key)? {
        let Some(definition) = store.get_readable(follower) else {
            continue;
        };
        if !definition.untold.is_empty() && definition.target.key == *key {
            batch.update(follower, |definition| {
                Ok(tell(definition, &mut lines.user).then_some(()))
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
    choices.sort_by_key(|(severity, _)| std::cmp::Reverse(*severity));
    let mut selected = 0;
    let mut level = None;
    for (_, id) in choices {
        batch.update(id.follower, |definition| {
            if !can_block(definition, key) || !store.is_leased(id.follower)? {
                return Ok(None);
            }
            let version = definition.server_version();
            let Some(record) = definition.findings.get_mut(&id.index).filter(|record| {
                record.can_block()
                    && record.is_from_current_target(key)
                    && record.finding.severity >= definition.settings.block_severity
            }) else {
                return Ok(None);
            };
            let tell_user = definition.settings.tell_user;
            record.stop_blocked = true;
            let mut note = record.push_line(id, version);
            if level != Some(tell_user) {
                note = format!("{}\n{note}", tell_line(tell_user));
            }
            if !append_note(&mut lines.text, &note, MAX_CONTEXT_BYTES) {
                return Ok(None);
            }
            level = Some(tell_user);
            selected += 1;
            let (findings, size) = lines.added.entry(id.follower).or_default();
            *findings += 1;
            *size += Size::of(&note);
            if record.status() == Status::New {
                record.set_status(Status::Delivered, crate::state::now_ms());
            }
            Ok(Some(()))
        })?;
        if selected == 5 {
            break;
        }
    }
    Ok(lines)
}

fn log_delivery(
    store: &Store,
    session: &SessionKey,
    follower: Option<Uuid>,
    hook: &str,
    findings: usize,
    size: Size,
) {
    let event = log::Event::Delivery {
        hook: hook.to_owned(),
        findings,
        size,
    };
    store.log().write(Some(session), follower, event);
}

fn deliver(store: &Store, key: &SessionKey, event: &str) -> Result<Option<Value>> {
    const RELOAD: &str = "[seguimi] status, not a review item. This session runs an older seguimi, so its reviews are not shown. Reload the session to show them. Tell the user.";
    let saved = store.batch(|batch| new_lines(store, key, event, batch));
    let mut lines = quiet(saved)?.unwrap_or_default();
    lines.log(store, key, event);
    if event == "UserPromptSubmit"
        && lines.text.len() + 1 + RELOAD.len() <= MAX_CONTEXT_BYTES
        // The lines above are already marked as delivered.
        && store.should_reload(key).unwrap_or_else(|error| {
            eprintln!("seguimi hook: {}", crate::findings::bounded_redaction(&error.to_string(), 256));
            false
        })
    {
        append_note(&mut lines.text, RELOAD, MAX_CONTEXT_BYTES);
        log_delivery(store, key, None, event, 0, Size::of(RELOAD));
    }
    let output = (!lines.text.is_empty()).then(|| {
        json!({
            "hookSpecificOutput": { "hookEventName": event, "additionalContext": lines.text }
        })
    });
    Ok(with_user_text(output, lines.user))
}

fn new_lines(store: &Store, key: &SessionKey, event: &str, batch: &mut Batch) -> Result<Lines> {
    let mut lines = Lines::default();
    let followers = store.session_followers(key)?;
    let mut told = event != "UserPromptSubmit";
    let mut level = None;
    for &id in &followers {
        let remaining = MAX_CONTEXT_BYTES
            .saturating_sub(lines.text.len() + usize::from(!lines.text.is_empty()));
        let Some((note, findings)) = batch.update(id, |definition| {
            if definition.target.key != *key {
                return Ok(None);
            }
            let status = (!told)
                .then(|| status_line(store, definition, key, &followers, remaining))
                .flatten();
            told |= status.is_some();
            let remaining =
                remaining.saturating_sub(status.as_ref().map_or(0, |status| status.len() + 1));
            let tell_user = definition.settings.tell_user;
            let line = (level != Some(tell_user)).then(|| tell_line(tell_user));
            let remaining = remaining.saturating_sub(line.map_or(0, |line| line.len() + 1));
            let (items, findings) = note_for(definition, key, remaining).unzip();
            let line = line.filter(|_| items.is_some());
            if items.is_some() {
                level = Some(tell_user);
            }
            let note = [status, line.map(str::to_owned), items]
                .into_iter()
                .flatten()
                .collect::<Vec<_>>()
                .join("\n");
            let changed = tell(definition, &mut lines.user) || !note.is_empty();
            Ok(changed.then_some((note, findings.unwrap_or(0))))
        })?
        else {
            continue;
        };
        if note.is_empty() {
            continue;
        }
        lines.added.insert(id, (findings, Size::of(&note)));
        if !lines.text.is_empty() {
            lines.text.push('\n');
        }
        lines.text.push_str(&note);
    }
    Ok(lines)
}

/// The line about a follower that does not work as it should, for the session
/// that owns it. `quiet` delivery gets it when the follower no longer works,
/// because nothing else would report that.
fn status_line(
    store: &Store,
    definition: &mut Definition,
    session: &SessionKey,
    followers: &[Uuid],
    limit: usize,
) -> Option<String> {
    const PER_HOUR: usize = 4;
    if !matches!(&definition.owner, Some(Owner::Session(owner)) if owner == session) {
        return None;
    }
    let now = crate::state::now_ms();
    let (id, paused) = (definition.id, definition.paused);
    let own = definition.health.told_within_hour(now);
    let quiet = matches!(definition.settings.delivery, Delivery::Quiet);
    let allowed = |line: &str| {
        let others = followers
            .iter()
            .filter(|other| **other != id)
            .filter_map(|other| store.get_readable(*other))
            .map(|other| other.health.told_within_hour(now));
        line.len() <= limit && own + others.sum::<usize>() < PER_HOUR
    };
    let health = &mut definition.health;
    health.tell(id, paused, now, allowed).or_else(|| {
        (!paused && !quiet)
            .then(|| health.tell_coverage(id, now, allowed))
            .flatten()
    })
}

fn append_note(notes: &mut String, note: &str, limit: usize) -> bool {
    if notes.len() + usize::from(!notes.is_empty()) + note.len() > limit {
        return false;
    }
    if !notes.is_empty() {
        notes.push('\n');
    }
    notes.push_str(note);
    true
}

/// The text about findings, and how many of them it holds.
fn note_for(
    definition: &mut Definition,
    key: &SessionKey,
    limit: usize,
) -> Option<(String, usize)> {
    let settings = &definition.settings;
    let follower = definition.id;
    let (version, rechecks) = (definition.server_version(), settings.rechecks);
    let mut pushed = 0;
    match settings.delivery {
        Delivery::Push => {
            let mut notes = String::new();
            let at = crate::state::now_ms();
            for (&index, record) in definition
                .findings
                .iter_mut()
                .filter(|(_, record)| {
                    record.is_from_current_target(key)
                        && (rechecks && record.pending_dispute()
                            || record.status() == Status::New
                                && record.finding.severity >= settings.min_severity)
                })
                .take(settings.lines_per_delivery)
            {
                let note = record.push_line(Id { follower, index }, version);
                if !append_note(&mut notes, &note, limit) {
                    break;
                }
                pushed += 1;
                if record.pending_dispute() {
                    record.notify_dispute(at);
                } else {
                    record.set_status(Status::Delivered, at);
                }
            }
            (!notes.is_empty()).then_some((notes, pushed))
        }
        Delivery::Offer if limit >= 128 => {
            let at = crate::state::now_ms();
            let mut notes = String::new();
            for (&index, record) in definition
                .findings
                .iter_mut()
                .filter(|(_, record)| {
                    rechecks && record.pending_dispute() && record.is_from_current_target(key)
                })
                .take(settings.lines_per_delivery)
            {
                let note = record.push_line(Id { follower, index }, version);
                if !append_note(&mut notes, &note, limit) {
                    break;
                }
                pushed += 1;
                record.notify_dispute(at);
            }
            let unread: std::collections::HashSet<_> = definition
                .updates_after(definition.cursor)
                .map(|(_, index)| index)
                .collect();
            let candidates = definition
                .findings
                .iter_mut()
                .filter(|(index, record)| {
                    unread.contains(index)
                        && record.status() == Status::New
                        && record.is_from_current_target(key)
                        && !record.offered
                        && record.finding.severity >= settings.min_severity
                })
                .map(|(_, record)| record)
                .collect::<Vec<_>>();
            if !candidates.is_empty() {
                let count = candidates.len();
                let note = format!(
                    "[seguimi] {count} new item(s). Call updates with follower ID {follower} to read them."
                );
                if append_note(&mut notes, &note, limit) {
                    for record in candidates {
                        record.offered = true;
                    }
                }
            }
            (!notes.is_empty()).then_some((notes, pushed))
        }
        _ => None,
    }
}
