//! `seguimi report`: counts of reviews, items and session input, without any text.

use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    fmt::Write,
};

use clap::Args;
use serde::{Serialize, Serializer};

use crate::{
    Result, config,
    health::{HOUR, Outcome},
    log::{Event, Size},
    state::{SessionKey, Store, now_ms},
};

const ROWS: usize = 10;

#[derive(Args)]
pub struct ReportArgs {
    /// Days to count, up to now.
    #[arg(long, default_value_t = 7, value_parser = clap::value_parser!(u64).range(1..=366))]
    days: u64,
    #[arg(long)]
    json: bool,
}

#[derive(Serialize)]
struct Report {
    days: u64,
    total: Counts,
    followers: Vec<Row>,
    /// The followers that are not listed, together.
    #[serde(skip_serializing_if = "Option::is_none")]
    other_followers: Option<Counts>,
    sessions: Vec<Row>,
    #[serde(skip_serializing_if = "Option::is_none")]
    other_sessions: Option<Counts>,
}

#[derive(Serialize)]
struct Row {
    id: String,
    #[serde(flatten)]
    counts: Counts,
}

type Tally = BTreeMap<String, usize>;

#[derive(Clone, Default, Serialize)]
struct Counts {
    outcomes: Tally,
    triggers: Tally,
    errors: Tally,
    /// Triggers that waited or were skipped, by reason.
    held: Tally,
    /// Reviews whose items were not used.
    rejected: usize,
    // These are averages over the successful reviews. The tool calls include those
    // before a failed review, which the next one covers.
    tool_calls: Mean,
    input_tokens: Mean,
    output_tokens: Mean,
    prompt_bytes: Mean,
    coverage: Tally,
    kinds: Tally,
    severities: Tally,
    statuses: Tally,
    /// Items that hooks put into sessions, by hook event.
    pushed: Tally,
    /// Seconds from the start of a review to the push of its items.
    push_seconds_by_severity: BTreeMap<String, Mean>,
    push_seconds_by_trigger: BTreeMap<String, Mean>,
    hooks: Added,
    tools: Added,
    /// Tool calls that took long, by tool.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    slow_tools: BTreeMap<String, Slow>,
    /// Clock hours in which a session had an entry.
    #[serde(serialize_with = "length")]
    hours: BTreeSet<(String, u64)>,
}

/// An average.
#[derive(Clone, Copy, Default)]
struct Mean {
    sum: u64,
    count: u64,
}

impl Mean {
    fn add(&mut self, value: Option<u64>) {
        if let Some(value) = value {
            self.sum += value;
            self.count += 1;
        }
    }

    fn merge(&mut self, other: Self) {
        self.sum += other.sum;
        self.count += other.count;
    }

    fn value(self) -> Option<u64> {
        (self.count > 0).then(|| (self.sum + self.count / 2) / self.count)
    }
}

impl Serialize for Mean {
    fn serialize<S: Serializer>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error> {
        self.value().serialize(serializer)
    }
}

/// Text that came into a session.
#[derive(Clone, Copy, Default, Serialize)]
struct Added {
    #[serde(flatten)]
    size: Size,
    lines_per_hour: usize,
    bytes_per_hour: usize,
}

/// A tool call that takes longer is slow. Most take a few milliseconds.
const SLOW_MS: u64 = 2000;

#[derive(Clone, Copy, Default, Serialize)]
struct Slow {
    calls: usize,
    longest_ms: u64,
}

impl Slow {
    fn merge(&mut self, other: Self) {
        self.calls += other.calls;
        self.longest_ms = self.longest_ms.max(other.longest_ms);
    }
}

fn length<S: Serializer>(
    set: &BTreeSet<(String, u64)>,
    serializer: S,
) -> std::result::Result<S::Ok, S::Error> {
    set.len().serialize(serializer)
}

fn add(tally: &mut Tally, name: impl Serialize, count: usize) {
    if let Some(name) = text(name) {
        *tally.entry(name).or_default() += count;
    }
}

fn text(name: impl Serialize) -> Option<String> {
    match serde_json::to_value(name) {
        Ok(serde_json::Value::String(name)) => Some(name),
        _ => None,
    }
}

impl Counts {
    fn event(&mut self, event: &Event) {
        match event {
            Event::Review(review) => {
                add(&mut self.outcomes, review.outcome, 1);
                add(&mut self.triggers, &review.trigger, 1);
                // The review that runs again after a cancelled one counts.
                let cancelled = matches!(review.outcome, Outcome::Cancelled);
                if let Some(reason) = review.held.filter(|_| !cancelled) {
                    add(&mut self.held, reason, 1);
                }
                self.rejected += review.rejected;
                if let Some(error) = review.error {
                    add(&mut self.errors, error, 1);
                }
                match review.outcome {
                    // Its tool calls count with the next review.
                    Outcome::Cancelled => return,
                    Outcome::Skipped | Outcome::Failed => {
                        self.tool_calls.sum += u64::from(review.tool_calls);
                        return;
                    }
                    _ => {}
                }
                if let Some(coverage) = review.coverage {
                    add(&mut self.coverage, coverage, 1);
                }
                self.tool_calls.add(Some(review.tool_calls.into()));
                self.input_tokens.add(review.input_tokens);
                self.output_tokens.add(review.output_tokens);
                self.prompt_bytes
                    .add(review.prompt_bytes.map(|bytes| bytes as u64));
            }
            Event::Delivery {
                hook,
                findings,
                size,
            } => {
                if *findings > 0 {
                    add(&mut self.pushed, hook, *findings);
                }
                self.hooks.size += *size;
            }
            Event::Tool {
                tool,
                duration_ms,
                size,
            } => {
                self.tools.size += *size;
                // `review_now` can be asked to wait.
                if let Some(longest_ms) = duration_ms.filter(|ms| *ms >= SLOW_MS)
                    && tool != "review_now"
                {
                    let slow = self.slow_tools.entry(tool.clone()).or_default();
                    let calls = 1;
                    slow.merge(Slow { calls, longest_ms });
                }
            }
        }
    }

    fn per_hour(&mut self) {
        let hours = self.hours.len().max(1);
        for added in [&mut self.hooks, &mut self.tools] {
            added.lines_per_hour = added.size.lines.div_ceil(hours);
            added.bytes_per_hour = added.size.bytes.div_ceil(hours);
        }
    }

    fn reviews(&self) -> usize {
        self.outcomes.values().sum()
    }

    fn text(&self, out: &mut String) {
        let number = |value: Option<u64>| value.map_or("-".to_owned(), |value| value.to_string());
        for (name, tally) in [
            ("reviews", &self.outcomes),
            ("triggers", &self.triggers),
            ("errors", &self.errors),
            ("held triggers", &self.held),
            ("coverage", &self.coverage),
            ("item kinds", &self.kinds),
            ("item severities", &self.severities),
            ("item statuses", &self.statuses),
            ("items pushed", &self.pushed),
        ] {
            if !tally.is_empty() {
                let parts: Vec<_> = tally
                    .iter()
                    .map(|(name, count)| format!("{name} {count}"))
                    .collect();
                let _ = writeln!(out, "  {name}: {}", parts.join(", "));
            }
        }
        if self.rejected > 0 {
            let _ = writeln!(out, "  rejected reviews: {}", self.rejected);
        }
        for (name, means) in [
            ("severity", &self.push_seconds_by_severity),
            ("trigger", &self.push_seconds_by_trigger),
        ] {
            if !means.is_empty() {
                let parts: Vec<_> = means
                    .iter()
                    .map(|(name, mean)| format!("{name} {} s", number(mean.value())))
                    .collect();
                let _ = writeln!(
                    out,
                    "  from review start to push, by {name}: {}",
                    parts.join(", ")
                );
            }
        }
        if self.tool_calls.count > 0 {
            let _ = writeln!(
                out,
                "  per successful review: {} tool calls, {} input and {} output tokens, {} prompt bytes",
                number(self.tool_calls.value()),
                number(self.input_tokens.value()),
                number(self.output_tokens.value()),
                number(self.prompt_bytes.value()),
            );
        }
        if !self.slow_tools.is_empty() {
            let parts: Vec<_> = self
                .slow_tools
                .iter()
                .map(|(tool, slow)| {
                    let seconds = slow.longest_ms as f64 / 1000.0;
                    format!("{tool} {} (longest {seconds:.1} s)", slow.calls)
                })
                .collect();
            let _ = writeln!(out, "  slow tool calls: {}", parts.join(", "));
        }
        let _ = writeln!(
            out,
            "  added per hour: hooks {} lines and {} bytes, tools {} lines and {} bytes ({} hours)",
            self.hooks.lines_per_hour,
            self.hooks.bytes_per_hour,
            self.tools.lines_per_hour,
            self.tools.bytes_per_hour,
            self.hours.len(),
        );
    }
}

fn session_name(session: Option<&SessionKey>) -> String {
    session.map_or("unknown".to_owned(), |key| {
        format!("{}:{}", key.provider.name(), key.id)
    })
}

type Group = BTreeMap<String, Counts>;

/// The busiest groups, and the rest as one.
fn rows(group: Group) -> (Vec<Row>, Option<Counts>) {
    let mut rows: Vec<_> = group
        .into_iter()
        .map(|(id, counts)| Row { id, counts })
        .collect();
    rows.sort_by_key(|row| std::cmp::Reverse((row.counts.reviews(), row.counts.hooks.size.bytes)));
    let rest = rows.split_off(rows.len().min(ROWS));
    let mut rest: Option<Counts> =
        rest.into_iter()
            .map(|row| row.counts)
            .reduce(|mut sum, next| {
                sum.merge(next);
                sum
            });
    for row in &mut rows {
        row.counts.per_hour();
    }
    if let Some(rest) = &mut rest {
        rest.per_hour();
    }
    (rows, rest)
}

impl Counts {
    fn merge(&mut self, other: Self) {
        for (into, from) in [
            (&mut self.outcomes, other.outcomes),
            (&mut self.triggers, other.triggers),
            (&mut self.errors, other.errors),
            (&mut self.held, other.held),
            (&mut self.coverage, other.coverage),
            (&mut self.kinds, other.kinds),
            (&mut self.severities, other.severities),
            (&mut self.statuses, other.statuses),
            (&mut self.pushed, other.pushed),
        ] {
            for (name, count) in from {
                *into.entry(name).or_default() += count;
            }
        }
        for (into, from) in [
            (&mut self.tool_calls, other.tool_calls),
            (&mut self.input_tokens, other.input_tokens),
            (&mut self.output_tokens, other.output_tokens),
            (&mut self.prompt_bytes, other.prompt_bytes),
        ] {
            into.merge(from);
        }
        for (into, from) in [
            (
                &mut self.push_seconds_by_severity,
                other.push_seconds_by_severity,
            ),
            (
                &mut self.push_seconds_by_trigger,
                other.push_seconds_by_trigger,
            ),
        ] {
            for (name, mean) in from {
                into.entry(name).or_default().merge(mean);
            }
        }
        for (tool, slow) in other.slow_tools {
            self.slow_tools.entry(tool).or_default().merge(slow);
        }
        self.rejected += other.rejected;
        self.hooks.size += other.hooks.size;
        self.tools.size += other.tools.size;
        self.hours.extend(other.hours);
    }
}

fn build(store: &Store, days: u64) -> Result<Report> {
    let after = now_ms().saturating_sub(days * 24 * HOUR);
    let (mut followers, mut sessions) = (Group::default(), Group::default());
    let mut total = Counts::default();
    let mut reviews: HashMap<_, Vec<(u64, String)>> = HashMap::new();
    for entry in store.entries(after)? {
        let session = session_name(entry.session.as_ref());
        let hour = (session.clone(), entry.at / HOUR);
        if let (Some(id), Event::Review(review)) = (entry.follower, &entry.event) {
            for &item in &review.findings {
                let start = (review.started_at, review.trigger.clone());
                reviews.entry((id, item)).or_default().push(start);
            }
        }
        let follower = entry.follower.map(|id| id.to_string());
        let groups = [
            follower.map(|id| followers.entry(id).or_default()),
            Some(sessions.entry(session).or_default()),
            Some(&mut total),
        ];
        for counts in groups.into_iter().flatten() {
            counts.event(&entry.event);
            counts.hours.insert(hour.clone());
        }
    }
    // Items are read from the followers that still exist.
    for id in store.ids()? {
        let Some(definition) = store.get_readable(id) else {
            continue;
        };
        let mut counts = Counts::default();
        for (&item, record) in &definition.findings {
            if record.created_at().is_some_and(|at| at >= after) {
                add(&mut counts.kinds, &record.item.kind, 1);
                add(&mut counts.severities, record.item.rating(), 1);
                add(&mut counts.statuses, record.status(), 1);
            }
            let Some(pushed) = record.pushed_at else {
                continue;
            };
            // A reopened item has more than one review.
            let review = reviews
                .get(&(id, item))
                .and_then(|reviews| reviews.iter().rfind(|(started, _)| *started <= pushed));
            if let Some((started, trigger)) = review {
                let seconds = Some((pushed - started) / 1000);
                if let Some(severity) = text(record.item.rating()) {
                    let by_severity = &mut counts.push_seconds_by_severity;
                    by_severity.entry(severity).or_default().add(seconds);
                }
                let by_trigger = &mut counts.push_seconds_by_trigger;
                by_trigger.entry(trigger.clone()).or_default().add(seconds);
            }
        }
        if !counts.kinds.is_empty() || !counts.push_seconds_by_trigger.is_empty() {
            let session = session_name(Some(&definition.target.key));
            sessions.entry(session).or_default().merge(counts.clone());
            followers
                .entry(id.to_string())
                .or_default()
                .merge(counts.clone());
            total.merge(counts);
        }
    }
    total.per_hour();
    let (followers, other_followers) = rows(followers);
    let (sessions, other_sessions) = rows(sessions);
    Ok(Report {
        days,
        total,
        followers,
        other_followers,
        sessions,
        other_sessions,
    })
}

pub fn run(args: &ReportArgs) -> Result<()> {
    let report = build(&Store::for_report(config::state_dir()?)?, args.days)?;
    if args.json {
        println!("{}", serde_json::to_string_pretty(&report)?);
        return Ok(());
    }
    let mut out = format!("Last {} days, all followers\n", report.days);
    report.total.text(&mut out);
    for (name, rows, other) in [
        ("Follower", &report.followers, &report.other_followers),
        ("Session", &report.sessions, &report.other_sessions),
    ] {
        for row in rows {
            let _ = writeln!(out, "{name} {}", row.id);
            row.counts.text(&mut out);
        }
        if let Some(other) = other {
            let _ = writeln!(out, "{name}s not listed");
            other.text(&mut out);
        }
    }
    print!("{out}");
    Ok(())
}
