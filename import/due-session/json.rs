//! JSON documents for local session queries.

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde_json::{Value, json};

use crate::{
    From, Kind, Message, PastTurn, SessionError, SessionFile, Status, Turn, TurnEnd, Waited,
    messages, redact,
};

/// A time as ISO 8601 in UTC, to the millisecond.
pub fn iso(time: SystemTime) -> String {
    let since = time.duration_since(UNIX_EPOCH).unwrap_or_default();
    let (days, seconds) = (since.as_secs() / 86400, since.as_secs() % 86400);
    // Days since 1970-01-01 to a date, by Howard Hinnant's algorithm.
    let z = days as i64 + 719_468;
    let era = z.div_euclid(146_097);
    let day_of_era = z.rem_euclid(146_097);
    let year_of_era =
        (day_of_era - day_of_era / 1460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let shifted_month = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * shifted_month + 2) / 5 + 1;
    let month = if shifted_month < 10 {
        shifted_month + 3
    } else {
        shifted_month - 9
    };
    let year = year_of_era + era * 400 + i64::from(month <= 2);
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}.{:03}Z",
        seconds / 3600,
        seconds % 3600 / 60,
        seconds % 60,
        since.subsec_millis()
    )
}

/// Full session status with transcript paths, as returned by show.
pub fn status(rows: &[Status]) -> Value {
    list_status(rows, true)
}

/// The list document, optionally including each transcript path.
pub fn list_status(rows: &[Status], files: bool) -> Value {
    let sessions: Vec<Value> = rows
        .iter()
        .map(|row| {
            let file = row.file.as_ref();
            let mut session = json!({
                "session_id": row.id,
                "provider": row.provider.map(|provider| provider.name()),
                "cwd": row.cwd,
                "origin": row.origin.name(),
                "state": row.state.name(),
                "turn": row.turn.map(Turn::name),
                "holder": row.holder_kind().map(|kind| json!({
                    "kind": kind,
                    "pid": row.live.as_ref().map(|live| live.pid),
                })),
                "accepts": row.accepts.ok().map(|driver| driver.name()),
                "refusal": row.accepts.err().map(|refusal| refusal.name()),
                "age_s": row.age.map(|age| age.as_secs()),
                "written_at": row.written.map(iso),
                "last_prompt": row.last_prompt,
                "compressed": file.is_some_and(|file| file.compressed),
                "archived": file.is_some_and(|file| file.archived),
            });
            if files {
                session["file"] = json!(file.map(|file| file.path.to_string_lossy()));
            }
            if let Some(live) = &row.live {
                session["waiting_for"] = json!(live.waiting_for);
            }
            if let Some(pilot) = &row.pilot {
                session["pilot"] = json!({
                    "live": pilot.live,
                    "dead": pilot.dead,
                    "taken": pilot.taken,
                    "watching": pilot.watching,
                    "at_prompt": pilot.at_prompt,
                });
            }
            session
        })
        .collect();
    json!({ "outcome": "ok", "sessions": sessions })
}

/// Redact structured tool arguments after decoding JSON escapes.
fn redact_input(input: &str) -> String {
    match serde_json::from_str::<Value>(input) {
        Ok(mut data) if data.is_object() || data.is_array() => {
            redact::redact_value(&mut data);
            data.to_string()
        }
        _ => redact::redact(input),
    }
}

/// A text as it is shown, and its full length. Lengths and the cut are in
/// UTF-16 units, as the `last` script counts.
fn cut(text: &str, chars: usize) -> (String, usize) {
    let length = text.encode_utf16().count();
    if chars == 0 || length <= chars {
        return (text.to_owned(), length);
    }
    let mut kept = String::new();
    let mut used = 0;
    for c in text.chars() {
        if used + c.len_utf16() > chars {
            // The cut falls inside a character of two units: the script
            // shows half of it, as `?`.
            if used < chars {
                kept.push('?');
            }
            break;
        }
        used += c.len_utf16();
        kept.push(c);
    }
    (
        format!("{kept}\n[cut: {} more characters]", length - chars),
        length,
    )
}

/// Bash Bash Read -> ["Bash x2", "Read"]
fn collapse(names: &[String]) -> Vec<String> {
    let mut runs: Vec<(&str, usize)> = Vec::new();
    for name in names {
        match runs.last_mut() {
            Some((last, count)) if *last == name => *count += 1,
            _ => runs.push((name, 1)),
        }
    }
    runs.into_iter()
        .map(|(name, count)| {
            if count == 1 {
                name.to_owned()
            } else {
                format!("{name} x{count}")
            }
        })
        .collect()
}

/// A recorded UTC time in milliseconds since the epoch.
pub fn timestamp(at: Option<i64>) -> Option<String> {
    at.map(|at| iso(UNIX_EPOCH + Duration::from_millis(at.max(0) as u64)))
}

struct Show<'a> {
    chars: usize,
    /// For text a person or the model wrote.
    redact: &'a dyn Fn(&str) -> String,
    /// For what a tool was called with.
    redact_input: &'a dyn Fn(&str) -> String,
}

impl Show<'_> {
    fn text(&self, text: Option<&str>) -> (String, usize) {
        cut(&(self.redact)(text.unwrap_or("")), self.chars)
    }

    fn turn(&self, turn: &PastTurn, steps: bool) -> Value {
        let (prompt, prompt_chars) = self.text(turn.prompt.as_deref());
        let (answer, answer_chars) = self.text(turn.answer.as_deref());
        let mut object = json!({
            "n": turn.n,
            "from": turn.from.as_ref().map(|from| from.name()),
            "event": turn.event.as_deref().map(self.redact),
            "prompt": turn.prompt.as_ref().map(|_| prompt),
            "prompt_chars": prompt_chars,
            "steers": turn.steers.iter().map(|steer| self.text(Some(steer)).0).collect::<Vec<_>>(),
            "end": turn.end.name(),
            "reason": turn.reason.as_deref().map(self.redact),
            "answer": turn.answer.as_ref().map(|_| answer),
            "answer_chars": answer_chars,
            "started_at": timestamp(turn.started),
            "ended_at": timestamp(turn.ended),
            "took_s": turn.took_s.map(|took| took.round() as i64),
            "tools": turn.tools.len(),
            "notes": turn.notes,
        });
        if steps {
            let names: Vec<String> = turn.tools.iter().map(|name| (self.redact)(name)).collect();
            object["tool_names"] = json!(collapse(&names));
        }
        object
    }

    fn message(&self, message: &Message) -> Value {
        let (text, text_chars) = match (message.kind, message.text.as_deref()) {
            (Kind::Tool, Some(input)) => cut(&(self.redact_input)(input), self.chars),
            (_, text) => self.text(text),
        };
        let mut object = json!({
            "turn": message.turn,
            "type": message.kind.name(),
            "written_at": timestamp(message.at),
            "text": text,
            "text_chars": text_chars,
        });
        if let Some(name) = &message.name {
            object["name"] = json!((self.redact)(name));
        }
        if message.steer {
            object["steer"] = json!(true);
        } else if message.kind == Kind::Prompt {
            object["from"] = json!(message.from.as_ref().map(|from| from.name()));
            object["event"] = json!(message.event.as_deref().map(self.redact));
        }
        object
    }
}

/// Selecting and rendering turns or messages from session history.
#[non_exhaustive]
pub struct LastOptions<'a> {
    /// Maximum entries to include, counting turns or messages according to the mode.
    /// None defaults to one turn or ten messages.
    pub count: Option<usize>,
    /// Limit the selection to this one-based turn number and earlier turns.
    pub turn: Option<usize>,
    /// Include tool names in turn summaries.
    pub steps: bool,
    /// Maximum text length in UTF-16 code units before truncation. Zero keeps all text.
    pub chars: usize,
    /// Select a message list with these message kinds instead of turn summaries.
    pub types: Option<&'a [Kind]>,
    /// Exclude turns started by the harness.
    pub no_harness: bool,
    /// Mask recognized secrets in output.
    pub redact: bool,
}

impl LastOptions<'_> {
    /// Render turn summaries with redaction and the given text limit.
    pub fn new(chars: usize) -> Self {
        Self {
            count: None,
            turn: None,
            steps: false,
            chars,
            types: None,
            no_harness: false,
            redact: true,
        }
    }
}

/// The document for the selected turns or messages of a session.
pub fn last(file: &SessionFile, all: Vec<PastTurn>, options: &LastOptions<'_>) -> Value {
    let plain = |text: &str| text.to_owned();
    let show = Show {
        chars: options.chars,
        redact: if !options.redact {
            &plain
        } else {
            &redact::redact
        },
        redact_input: if !options.redact {
            &plain
        } else {
            &redact_input
        },
    };
    let total = all.len();
    let kept: Vec<PastTurn> = all
        .into_iter()
        .filter(|turn| !options.no_harness || turn.from != Some(From::Harness))
        .filter(|turn| options.turn.is_none_or(|k| turn.n <= k))
        .collect();
    let mut head = json!({
        "outcome": "ok",
        "session_id": file.id,
        "provider": file.provider.name(),
        "file": file.path.to_string_lossy(),
        "turns_total": total,
    });
    match options.types {
        Some(types) => {
            let wanted: Vec<Message> = messages(&kept)
                .into_iter()
                .filter(|message| types.contains(&message.kind))
                .collect();
            let count = options.count.unwrap_or(10);
            let shown: Vec<Value> = wanted[wanted.len().saturating_sub(count)..]
                .iter()
                .map(|message| show.message(message))
                .collect();
            let mut names: Vec<&str> = types.iter().map(|kind| kind.name()).collect();
            names.sort_unstable();
            names.dedup();
            head["types"] = json!(names);
            head["messages_total"] = json!(wanted.len());
            head["messages"] = json!(shown);
        }
        None => {
            let count = options.count.unwrap_or(1);
            let shown: Vec<Value> = kept[kept.len().saturating_sub(count)..]
                .iter()
                .map(|turn| show.turn(turn, options.steps))
                .collect();
            head["turns"] = json!(shown);
        }
    }
    head
}

/// To a tenth of a second.
fn tenths(time: Duration) -> f64 {
    (time.as_secs_f64() * 10.0).round() / 10.0
}

/// The document for the turn observed by a session wait.
pub fn wait(file: &SessionFile, done: &Waited, waited: Duration) -> Value {
    let turn = done.turn.as_ref();
    json!({
        "outcome": "ok",
        "session_id": file.id,
        "provider": file.provider.name(),
        "end": done.end.name(),
        // Only a turn that ended has an answer.
        "text": turn
            .filter(|_| done.end == TurnEnd::Ended)
            .and_then(|turn| turn.answer.as_deref()),
        "from": turn.and_then(|turn| turn.from.as_ref()).map(|from| from.name()),
        "started_at": timestamp(turn.and_then(|turn| turn.started)),
        "ended_at": timestamp(turn.and_then(|turn| turn.ended)),
        "took_s": turn.and_then(|turn| turn.took_s).map(|took| took.round() as i64),
        "waited": done.waited,
        "waited_s": tenths(waited),
    })
}

/// The document for a refused or failed session query.
pub fn error(error: &SessionError) -> Value {
    match error {
        SessionError::Refused(none) => json!({
            "outcome": "refused",
            "reason": "no-session",
            "message": none.to_string(),
            "matches": {
                "count": none.matches.len(),
                "session_ids": none.matches.iter().take(5).collect::<Vec<_>>(),
            },
        }),
        SessionError::Failed {
            message,
            session_id,
        } => {
            let mut object = json!({ "outcome": "failed", "message": message });
            if let Some(id) = session_id {
                object["session_id"] = json!(id);
            }
            object
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_time_is_written_in_utc_to_the_millisecond() {
        let at =
            |seconds: u64, millis: u32| UNIX_EPOCH + Duration::new(seconds, millis * 1_000_000);
        assert_eq!(iso(at(0, 0)), "1970-01-01T00:00:00.000Z");
        assert_eq!(iso(at(951_782_400, 7)), "2000-02-29T00:00:00.007Z");
        assert_eq!(iso(at(1_795_826_186, 631)), "2026-11-28T00:36:26.631Z");
        assert_eq!(iso(at(1_798_761_599, 999)), "2026-12-31T23:59:59.999Z");
    }

    #[test]
    fn a_text_is_cut_and_its_full_length_kept() {
        assert_eq!(
            cut("abcdef", 4),
            ("abcd\n[cut: 2 more characters]".to_owned(), 6)
        );
        assert_eq!(cut("abcdef", 0), ("abcdef".to_owned(), 6));
        assert_eq!(cut("abc", 4), ("abc".to_owned(), 3));
        // A crab is two units.
        assert_eq!(cut("a\u{1f980}b", 0).1, 4);
        // A cut inside it shows half of it.
        assert_eq!(
            cut("a\u{1f980}b", 2),
            ("a?\n[cut: 2 more characters]".to_owned(), 4)
        );
    }

    #[test]
    fn tools_in_a_row_are_counted() {
        let names: Vec<String> = ["Bash", "Bash", "Read", "Bash"].map(str::to_owned).to_vec();
        assert_eq!(collapse(&names), ["Bash x2", "Read", "Bash"]);
        assert_eq!(collapse(&[]), Vec::<String>::new());
    }

    #[test]
    fn a_wait_is_reported_to_a_tenth_of_a_second() {
        assert_eq!(tenths(Duration::from_millis(3449)), 3.4);
        assert_eq!(tenths(Duration::from_millis(40)), 0.0);
    }
}
