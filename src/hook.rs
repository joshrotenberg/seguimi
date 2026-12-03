use std::{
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
    config::{self, Config, Delivery},
    findings::{Id, Status},
    process,
    state::{Definition, Owner, SessionKey, Store, Target},
};

const MAX_PAYLOAD_BYTES: u64 = 1024 * 1024;
const MAX_CONTEXT_BYTES: usize = 8 * 1024;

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
    let store = Store::new(config::state_dir()?);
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
        && matches!(definition.settings.delivery, Delivery::Push)
}

fn stop(store: &Store, key: &SessionKey) -> Result<Option<Value>> {
    let mut choices = Vec::new();
    for follower in store.session_followers(key)? {
        let Some(definition) = store.get_readable(follower) else {
            continue;
        };
        if !can_block(&definition, key) || !store.is_leased(follower)? {
            continue;
        }
        for (&index, record) in &definition.findings {
            if matches!(record.status(), Status::New | Status::Delivered)
                && record.is_from_current_target(key)
                && record.finding.severity >= definition.settings.block_severity
            {
                choices.push((record.finding.severity, Id { follower, index }));
            }
        }
    }
    choices.sort_by_key(|(severity, _)| std::cmp::Reverse(*severity));
    let mut reason = String::new();
    let mut selected = 0;
    for (_, id) in choices {
        store.update(id.follower, false, |definition| {
            if !can_block(definition, key) || !store.is_leased(id.follower)? {
                return Ok(None);
            }
            let Some(record) = definition.findings.get_mut(&id.index).filter(|record| {
                matches!(record.status(), Status::New | Status::Delivered)
                    && record.is_from_current_target(key)
                    && record.finding.severity >= definition.settings.block_severity
            }) else {
                return Ok(None);
            };
            if !append_note(&mut reason, &record.push_line(id), MAX_CONTEXT_BYTES) {
                return Ok(None);
            }
            selected += 1;
            if record.status() == Status::New {
                record.set_status(Status::Delivered, crate::state::now_ms());
                Ok(Some(()))
            } else {
                Ok(None)
            }
        })?;
        if selected == 5 {
            break;
        }
    }
    if selected == 0 {
        return Ok(None);
    }
    reason.push_str("\n[seguimi] Use the `finding` tool with each finding ID and an action of `ack`, `dismiss` or `resolve` before stopping.");
    Ok(Some(json!({"decision":"block", "reason":reason})))
}

fn deliver(store: &Store, key: &SessionKey, event: &str) -> Result<Option<Value>> {
    let mut notes = String::new();
    let followers = store.session_followers(key)?;
    let mut told = event != "UserPromptSubmit";
    for &id in &followers {
        let remaining =
            MAX_CONTEXT_BYTES.saturating_sub(notes.len() + usize::from(!notes.is_empty()));
        let Some(note) = store.update(id, false, |definition| {
            if definition.target.key != *key {
                return Ok(None);
            }
            let status = (!told)
                .then(|| status_line(store, definition, key, &followers, remaining))
                .flatten();
            told |= status.is_some();
            let remaining =
                remaining.saturating_sub(status.as_ref().map_or(0, |status| status.len() + 1));
            let lines = [status, note_for(definition, key, remaining)];
            Ok(lines
                .into_iter()
                .flatten()
                .reduce(|status, items| status + "\n" + &items))
        })?
        else {
            continue;
        };
        if !notes.is_empty() {
            notes.push('\n');
        }
        notes.push_str(&note);
    }
    Ok((!notes.is_empty()).then(|| {
        json!({
            "hookSpecificOutput": { "hookEventName": event, "additionalContext": notes }
        })
    }))
}

/// The line about a follower that no longer works, for the session that owns
/// it. `quiet` delivery gets it too, because nothing else would report it.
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
    definition.health.tell(id, paused, now, |line| {
        let others = followers
            .iter()
            .filter(|other| **other != id)
            .filter_map(|other| store.get_readable(*other))
            .map(|other| other.health.told_within_hour(now));
        line.len() <= limit && own + others.sum::<usize>() < PER_HOUR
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

fn note_for(definition: &mut Definition, key: &SessionKey, limit: usize) -> Option<String> {
    let settings = &definition.settings;
    let follower = definition.id;
    match settings.delivery {
        Delivery::Push => {
            let mut notes = String::new();
            let at = crate::state::now_ms();
            for (&index, record) in definition
                .findings
                .iter_mut()
                .filter(|(_, record)| {
                    record.is_from_current_target(key)
                        && (record.pending_dispute()
                            || record.status() == Status::New
                                && record.finding.severity >= settings.min_severity)
                })
                .take(settings.notes_per_delivery)
            {
                let note = record.push_line(Id { follower, index });
                if !append_note(&mut notes, &note, limit) {
                    break;
                }
                if record.pending_dispute() {
                    record.notify_dispute(at);
                } else {
                    record.set_status(Status::Delivered, at);
                }
            }
            (!notes.is_empty()).then_some(notes)
        }
        Delivery::Offer if limit >= 128 => {
            let at = crate::state::now_ms();
            let mut notes = String::new();
            for (&index, record) in definition
                .findings
                .iter_mut()
                .filter(|(_, record)| {
                    record.pending_dispute() && record.is_from_current_target(key)
                })
                .take(settings.notes_per_delivery)
            {
                let note = record.push_line(Id { follower, index });
                if !append_note(&mut notes, &note, limit) {
                    break;
                }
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
                    "[seguimi] {count} new finding(s). Call updates with follower ID {follower} to read them."
                );
                if append_note(&mut notes, &note, limit) {
                    for record in candidates {
                        record.offered = true;
                    }
                }
            }
            (!notes.is_empty()).then_some(notes)
        }
        _ => None,
    }
}
