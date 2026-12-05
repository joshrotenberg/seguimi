//! The review log: one JSON line for each review, hook output, tool result and
//! settings change. It holds counts, sizes and times, and no text.

use std::{
    fs::{self, File, OpenOptions},
    io::{self, BufRead, BufReader, Write},
    ops::AddAssign,
    path::{Path, PathBuf},
};

use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::{
    health::{ErrorClass, Hold, Level, Outcome},
    storage::{SessionKey, now_ms},
};

/// The earlier file is kept until the next change, so this is half of the limit.
const FILE_LIMIT: u64 = 8 * 1024 * 1024;

#[derive(Debug, Deserialize, Serialize)]
pub struct Entry {
    /// When the event ended, in Unix milliseconds.
    pub at: u64,
    pub session: Option<SessionKey>,
    pub follower: Option<Uuid>,
    #[serde(flatten)]
    pub event: Event,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(tag = "event", rename_all = "snake_case")]
pub enum Event {
    Review(Review),
    /// Text that a hook added to the session.
    Delivery {
        hook: String,
        findings: usize,
        #[serde(flatten)]
        size: Size,
    },
    /// The result of one of seguimi's tools.
    Tool {
        tool: String,
        /// From the call to the result. It includes the wait for followers that start.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        duration_ms: Option<u64>,
        #[serde(flatten)]
        size: Size,
    },
}

impl Entry {
    pub fn new(session: Option<&SessionKey>, follower: Option<Uuid>, event: Event) -> Self {
        Self {
            at: now_ms(),
            session: session.cloned(),
            follower,
            event,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize)]
pub struct Size {
    pub lines: usize,
    pub bytes: usize,
}

impl AddAssign for Size {
    fn add_assign(&mut self, other: Self) {
        self.lines += other.lines;
        self.bytes += other.bytes;
    }
}

impl Size {
    pub fn of(text: &str) -> Self {
        Self {
            lines: text.lines().count(),
            bytes: text.len(),
        }
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct Review {
    pub trigger: String,
    /// Tool calls in the session since the last trigger.
    pub tool_calls: u32,
    /// Why the trigger waited or was passed over.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub held: Option<Hold>,
    pub directory: PathBuf,
    pub started_at: u64,
    pub duration_ms: u64,
    pub outcome: Outcome,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<ErrorClass>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompt_bytes: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub coverage: Option<Level>,
    /// The bytes of the transcript that it covered.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub range: Option<(u64, u64)>,
    /// Items beyond the limit of a review that were dropped.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub dropped: usize,
    /// Closed points that it raised again and that were dropped.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub repeats: usize,
    /// Earlier reviews that turned out to be rejected since the last entry.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub rejected: usize,
    /// The numbers of the items it added or changed.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub findings: Vec<usize>,
}

fn is_zero(number: &usize) -> bool {
    *number == 0
}

pub struct Log {
    path: PathBuf,
}

impl Log {
    pub fn new(state_dir: &Path) -> Self {
        Self {
            path: state_dir.join("review-log.jsonl"),
        }
    }

    /// Starts a new file when the current one is full. Hold the log's lock.
    pub fn rotate(&self) -> io::Result<()> {
        match fs::metadata(&self.path) {
            Ok(file) if file.len() > FILE_LIMIT => fs::rename(&self.path, self.earlier()),
            Err(error) if error.kind() != io::ErrorKind::NotFound => Err(error),
            _ => Ok(()),
        }
    }

    /// The record is for reports only, so a failure is printed and ignored.
    pub fn write(&self, entry: &Entry) {
        // Without a state directory, nothing has been followed yet.
        if let Err(error) = self.append(entry)
            && error.kind() != io::ErrorKind::NotFound
        {
            eprintln!("seguimi: could not write the review log: {}", error.kind());
        }
    }

    fn append(&self, entry: &Entry) -> io::Result<()> {
        let mut options = OpenOptions::new();
        options.create(true).append(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
        // One write, so that lines of several processes do not mix.
        let mut line = serde_json::to_vec(entry)?;
        line.push(b'\n');
        options.open(&self.path)?.write_all(&line)
    }

    /// The entries since `after`. Lines of other builds that cannot be read are
    /// left out.
    pub fn read(&self, after: u64) -> io::Result<Vec<Entry>> {
        let mut entries = Vec::new();
        for path in [self.earlier(), self.path.clone()] {
            let file = match File::open(path) {
                Ok(file) => file,
                Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
                Err(error) => return Err(error),
            };
            for line in BufReader::new(file).split(b'\n') {
                if let Ok(entry) = serde_json::from_slice::<Entry>(&line?)
                    && entry.at >= after
                {
                    entries.push(entry);
                }
            }
        }
        Ok(entries)
    }

    fn earlier(&self) -> PathBuf {
        self.path.with_extension("old.jsonl")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_both_files_and_skips_lines_it_does_not_know() {
        let dir = tempfile::tempdir().unwrap();
        let log = Log::new(dir.path());
        let write = || {
            let (tool, size) = ("updates".to_owned(), Size::default());
            log.write(&Entry::new(
                None,
                None,
                Event::Tool {
                    tool,
                    duration_ms: None,
                    size,
                },
            ));
        };
        assert!(log.read(0).unwrap().is_empty());
        log.rotate().unwrap();
        write();
        fs::write(
            log.earlier(),
            "{\"at\":5,\"event\":\"later_build\"}\nnot JSON\n{\"at\":5,\"event\":\"tool\",\"tool\":\"item\",\"lines\":1,\"bytes\":1}\n",
        )
        .unwrap();
        assert_eq!(log.read(0).unwrap().len(), 2);
        assert_eq!(log.read(6).unwrap().len(), 1);

        File::options()
            .write(true)
            .open(&log.path)
            .unwrap()
            .set_len(FILE_LIMIT + 1)
            .unwrap();
        log.rotate().unwrap();
        write();
        assert_eq!(fs::read_to_string(&log.path).unwrap().lines().count(), 1);
    }
}
