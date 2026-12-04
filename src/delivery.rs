//! The only way into a session: what one hook adds to its context and shows the
//! user. Each kind of line has a function here that checks its limits.

use std::{
    collections::{BTreeMap, VecDeque},
    io::{self, Write},
};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::{
    config::{Settings, Severity},
    health::{frees_at, within_hour},
    log::{self, Log, Size},
    storage::{SessionKey, now_ms},
};

/// What a hook adds to the session's context.
const MAX_CONTEXT_BYTES: usize = 8 * 1024;
/// What a hook shows the user.
pub const MAX_USER_BYTES: usize = 8 * 1024;
/// Status lines of all of a session's followers.
const STATUS_LINES_PER_HOUR: usize = 4;
/// Room for the waiting line.
const RESERVED_BYTES: usize = 100;
const RELOAD: &str = "[seguimi] status, not a review item. This session runs an older seguimi, so its reviews are not shown. Reload the session to show them. Tell the user.";
const CLOSE_ITEMS: &str = "[seguimi] Use the `item` tool with each item ID and an action of `ack`, `dismiss` or `resolve` before stopping.";

/// What a follower sent to its session in the last hour, saved with it.
#[derive(Debug, Default, Deserialize, Serialize)]
#[serde(default)]
pub struct Sent {
    /// When its item lines were sent, in Unix milliseconds.
    lines: VecDeque<u64>,
    /// When a waiting line last replaced them.
    waiting_at: Option<u64>,
}

impl Sent {
    /// When the next item line is possible, if the hourly limit is spent.
    pub fn returns_at(&self, limit: usize, now: u64) -> Option<u64> {
        frees_at(&self.lines, limit, now)
    }
}

#[derive(Clone, Copy, Eq, PartialEq)]
pub enum Hook {
    Prompt,
    Tool,
    Stop,
}

impl Hook {
    pub fn name(self) -> &'static str {
        match self {
            Self::Prompt => "UserPromptSubmit",
            Self::Tool => "PostToolUse",
            Self::Stop => "Stop",
        }
    }
}

/// What one hook sends.
#[derive(Clone)]
pub struct Outgoing {
    hook: Hook,
    context: String,
    user: String,
    /// The last line about what the agent tells the user.
    heading: Option<&'static str>,
    has_status: bool,
    /// How many items did not fit, and the highest severity among them.
    waiting: Option<(usize, Severity)>,
    added: BTreeMap<Option<Uuid>, (usize, Size)>,
    /// Item lines that a follower may add.
    reserved: BTreeMap<Uuid, usize>,
}

impl Outgoing {
    pub fn new(hook: Hook) -> Self {
        Self {
            hook,
            context: String::new(),
            user: String::new(),
            heading: None,
            has_status: false,
            waiting: None,
            added: BTreeMap::new(),
            reserved: BTreeMap::new(),
        }
    }

    fn add(&mut self, follower: Option<Uuid>, items: usize, text: &str, limit: usize) -> bool {
        if !append(&mut self.context, text, limit) {
            return false;
        }
        let (count, size) = self.added.entry(follower).or_default();
        *count += items;
        size.bytes += usize::from(size.lines > 0);
        *size += Size::of(text);
        true
    }

    /// Adds a line about items. `heading` comes first, unless it is the last one.
    fn add_under(
        &mut self,
        heading: &'static str,
        follower: Uuid,
        items: usize,
        line: &str,
    ) -> bool {
        let limit = MAX_CONTEXT_BYTES - RESERVED_BYTES;
        let added = if self.heading == Some(heading) {
            self.add(Some(follower), items, line, limit)
        } else {
            self.add(Some(follower), items, &format!("{heading}\n{line}"), limit)
        };
        if added {
            self.heading = Some(heading);
        }
        added
    }

    fn own_items(&self, follower: Uuid) -> usize {
        self.added
            .get(&Some(follower))
            .map_or(0, |(items, _)| *items)
    }

    /// Reserves the line of an item, if the limits allow one more.
    pub fn reserve(&mut self, follower: Uuid, settings: &Settings, sent: &Sent) -> bool {
        let now = now_ms();
        let all = self.reserved.values().sum::<usize>();
        let own = self.reserved.get(&follower).copied().unwrap_or_default();
        // Lines that were added are in `sent` already.
        let open = own - self.own_items(follower);
        let recent = sent.lines.iter().filter(|at| within_hour(**at, now));
        if self.hook != Hook::Stop && own >= settings.lines_per_delivery
            || all >= settings.lines_per_hook
            || recent.count() + open >= settings.lines_per_hour
        {
            return false;
        }
        self.reserved.insert(follower, own + 1);
        true
    }

    fn items(&self) -> usize {
        self.added.values().map(|(items, _)| items).sum()
    }

    /// Adds the line of an item that has a reservation.
    pub fn item(
        &mut self,
        follower: Uuid,
        settings: &Settings,
        sent: &mut Sent,
        heading: &'static str,
        line: &str,
    ) -> bool {
        let now = now_ms();
        let reserved = self.reserved.get(&follower).copied().unwrap_or_default();
        // Another hook may have used the hour's lines since.
        if self.own_items(follower) >= reserved
            || sent.returns_at(settings.lines_per_hour, now).is_some()
        {
            return false;
        }
        let added = self.add_under(heading, follower, 1, line);
        if added {
            sent.lines.retain(|at| within_hour(*at, now));
            sent.lines.push_back(now);
        }
        added
    }

    /// Counts items that `item` refused, for the waiting line. A follower that has
    /// spent its hourly limit gets one such line an hour. Returns whether it counts.
    pub fn wait(
        &mut self,
        count: usize,
        highest: Severity,
        settings: &Settings,
        sent: &mut Sent,
    ) -> bool {
        let now = now_ms();
        if sent.returns_at(settings.lines_per_hour, now).is_some() {
            if sent.waiting_at.is_some_and(|at| within_hour(at, now)) {
                return false;
            }
            sent.waiting_at = Some(now);
        }
        let (others, severity) = self.waiting.unwrap_or((0, highest));
        self.waiting = Some((others + count, severity.max(highest)));
        true
    }

    /// Adds a status line. They come with a prompt, one at a time. `told` is how many
    /// the session got in the last hour.
    pub fn status(&mut self, follower: Uuid, line: &str, told: impl FnOnce() -> usize) -> bool {
        let added = self.hook == Hook::Prompt
            && !self.has_status
            && told() < STATUS_LINES_PER_HOUR
            && self.add(Some(follower), 0, line, MAX_CONTEXT_BYTES - RESERVED_BYTES);
        self.has_status |= added;
        added
    }

    /// Adds the status line of a session that runs an older build, if `due`.
    pub fn reload(&mut self, due: impl FnOnce() -> bool) {
        let limit = MAX_CONTEXT_BYTES - RESERVED_BYTES;
        let fits = append(&mut self.context.clone(), RELOAD, limit);
        if self.hook == Hook::Prompt && !self.has_status && fits && due() {
            self.has_status = self.add(None, 0, RELOAD, limit);
        }
    }

    /// Adds the line of a follower with `offer` delivery.
    pub fn offer(&mut self, follower: Uuid, heading: &'static str, count: usize) -> bool {
        let line = format!(
            "[seguimi] {count} new item(s). Call updates with follower ID {follower} to read them."
        );
        self.add_under(heading, follower, 0, &line)
    }

    /// Shows the user a note.
    pub fn show(&mut self, note: &str) -> bool {
        append(&mut self.user, note, MAX_USER_BYTES)
    }

    /// Writes the output of the hook, and records its size.
    pub fn send(mut self, log: &Log, session: &SessionKey) -> io::Result<()> {
        if self.hook == Hook::Stop && self.items() > 0 {
            self.add(None, 0, CLOSE_ITEMS, usize::MAX);
        } else if let Some((count, severity)) = self.waiting {
            let line = format!(
                "[seguimi] status, not a review item. {count} item(s) waiting, highest severity {}. Call updates.",
                severity.label()
            );
            self.add(None, 0, &line, MAX_CONTEXT_BYTES);
        }
        for (follower, (findings, size)) in &self.added {
            let event = log::Event::Delivery {
                hook: self.hook.name().to_owned(),
                findings: *findings,
                size: *size,
            };
            log.write(Some(session), *follower, event);
        }
        match self.output() {
            Some(output) => writeln!(io::stdout().lock(), "{output}"),
            None => Ok(()),
        }
    }

    fn output(self) -> Option<Value> {
        let mut output = if self.context.is_empty() {
            json!({})
        } else if self.hook == Hook::Stop {
            json!({"decision": "block", "reason": self.context})
        } else {
            json!({"hookSpecificOutput": {
                "hookEventName": self.hook.name(),
                "additionalContext": self.context,
            }})
        };
        if !self.user.is_empty() {
            output["systemMessage"] = self.user.into();
        }
        (output != json!({})).then_some(output)
    }
}

/// Adds a text on its own line if it fits, and returns whether it did.
fn append(to: &mut String, text: &str, limit: usize) -> bool {
    if to.len() + usize::from(!to.is_empty()) + text.len() > limit {
        return false;
    }
    if !to.is_empty() {
        to.push('\n');
    }
    to.push_str(text);
    true
}
