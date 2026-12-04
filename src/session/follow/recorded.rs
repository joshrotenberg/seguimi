//! What the reader gives for recorded transcripts and damaged files, compared
//! with `tests/fixtures/transcripts/expected.txt`. Saved positions depend on
//! the offsets. `SEGUIMI_RECORD=1 cargo test recorded` writes the file again.

use std::fmt::Write as _;

use super::*;
use crate::session::{session_cwd, testdir::TestDir};

const CODEX: &str = "rollout-2026-11-28T15-57-33-id.jsonl";
const CLAUDE: &str = "s.jsonl";

const ASK: &str = r#"{"type":"user","message":{"content":"Fix it."}}"#;
const STEP: &str =
    r#"{"type":"assistant","message":{"id":"m0","stop_reason":"tool_use","content":[]}}"#;
const STARTED: &str = r#"{"type":"event_msg","payload":{"type":"task_started"}}"#;
const PROMPT: &str = r#"{"type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"Review."}]}}"#;

fn show(mut event: Event) -> String {
    if let Event::Ended { seen, .. } = &mut event {
        *seen = seen.map(|_| SystemTime::UNIX_EPOCH);
    }
    let text = format!("{event:?}");
    match text.char_indices().nth(500) {
        Some((end, _)) => format!("{}... {} bytes", &text[..end], text.len()),
        None => text,
    }
}

fn kinds(events: Vec<Event>) -> String {
    let kind = |event| {
        let text = show(event);
        text[..text.find(' ').unwrap_or(text.len())].to_owned()
    };
    events.into_iter().map(kind).collect::<Vec<_>>().join(" ")
}

fn append(file: &SessionFile, bytes: &[u8]) {
    use std::io::Write;
    let mut out = std::fs::OpenOptions::new()
        .append(true)
        .open(&file.path)
        .unwrap();
    out.write_all(bytes).unwrap();
}

/// Everything a follower gives now, and where it stands.
fn drain(out: &mut String, follow: &mut Follow) {
    loop {
        match follow.next() {
            Ok(Some(event)) => writeln!(out, "  {}", show(event)).unwrap(),
            Ok(None) => break,
            Err(error) => {
                writeln!(out, "  error {:?}", error.kind()).unwrap();
                break;
            }
        }
    }
    writeln!(out, "  at {:?}, cwd {:?}", follow.position(), follow.cwd()).unwrap();
}

/// What each way to open the file finds, with the offsets.
fn opened(out: &mut String, file: &SessionFile, limit: usize) {
    let mut line = |name: &str, opened: io::Result<(Follow, Vec<Event>, u64)>| {
        match opened {
            Ok((follow, events, start)) => writeln!(
                out,
                "{name} {limit}: {start}..{:?} {:?} {:?} {}",
                follow.position(),
                follow.cwd(),
                follow.counts(),
                kinds(events)
            ),
            Err(error) => writeln!(out, "{name} {limit}: error {:?}", error.kind()),
        }
        .unwrap()
    };
    line("tail", Follow::open_tail(file, limit));
    line("turn", Follow::open_turn_tail(file, limit));
    for (name, replayed) in [
        ("replay", replay_tail(file, limit)),
        ("replay turn", replay_turn_tail(file, limit)),
    ] {
        let (events, start, end) = replayed.unwrap();
        writeln!(out, "{name} {limit}: {start}..{end} {}", kinds(events)).unwrap();
    }
    writeln!(
        out,
        "first prompt {:?}, cwd {:?}",
        first_prompt(file).unwrap(),
        session_cwd(file, limit).unwrap()
    )
    .unwrap();
}

/// Follow a transcript from its first record, then open it in every other way.
fn transcript(out: &mut String, name: &str, bytes: &[u8]) {
    let dir = TestDir::new();
    let file = SessionFile::from_path(dir.write(name, b"")).unwrap();
    let (mut follow, _, _) = Follow::open_tail(&file, 8192).unwrap();
    let mut ends = vec![0];
    for line in bytes.split_inclusive(|byte| *byte == b'\n') {
        append(&file, line);
        ends.push(ends.last().unwrap() + line.len() as u64);
        writeln!(out, "record {}", ends[ends.len() - 2]).unwrap();
        drain(out, &mut follow);
    }
    follow.active -= SETTLE + Duration::from_millis(1);
    writeln!(out, "settled").unwrap();
    drain(out, &mut follow);
    writeln!(out, "{:?}", follow.counts()).unwrap();
    for limit in [bytes.len(), bytes.len() / 2, 300, 10] {
        opened(out, &file, limit);
    }
    for end in ends {
        for position in [end, end + 1] {
            match Follow::open_tail_after(&file, bytes.len() / 2, position) {
                Ok((follow, events, start)) => writeln!(
                    out,
                    "after {position}: {start}..{:?} {:?} {}",
                    follow.position(),
                    follow.counts(),
                    kinds(events)
                ),
                Err(error) => writeln!(out, "after {position}: error {:?}", error.kind()),
            }
            .unwrap();
        }
    }
}

/// Open a file that holds `bytes` with a small limit, then add to it.
fn then(out: &mut String, name: &str, bytes: &[u8], limit: usize, added: &[&[u8]]) {
    let dir = TestDir::new();
    let file = SessionFile::from_path(dir.write(name, bytes)).unwrap();
    opened(out, &file, limit);
    let (mut follow, _, _) = Follow::open_tail(&file, limit).unwrap();
    for bytes in added {
        append(&file, bytes);
        writeln!(out, "added {}", bytes.len()).unwrap();
        drain(out, &mut follow);
    }
}

#[test]
fn the_reader_gives_the_recorded_results() {
    let mut out = String::new();
    macro_rules! recorded {
        ($provider:expr, $name:literal) => {
            writeln!(out, "\n# {}", $name).unwrap();
            let bytes = include_bytes!(concat!("../../../tests/fixtures/transcripts/", $name));
            transcript(&mut out, $provider, bytes);
        };
    }
    recorded!(CLAUDE, "claude-2.1.321.jsonl");
    recorded!(CLAUDE, "claude-cases.jsonl");
    recorded!(CODEX, "codex-0.167.0.jsonl");
    recorded!(CODEX, "codex-cases.jsonl");

    for (name, first, second) in [(CLAUDE, ASK, STEP), (CODEX, STARTED, PROMPT)] {
        let (a, b) = (format!("{first}\n"), format!("{second}\n"));
        let (a, b) = (a.as_bytes(), b.as_bytes());
        let mut case = |title: &str, bytes: &[u8], limit: usize, added: &[&[u8]]| {
            writeln!(out, "\n# {name}: {title}").unwrap();
            then(&mut out, name, bytes, limit, added);
        };
        let partial = [a, &b[..20]].concat();
        case("partial last line", &partial, 8192, &[&b[20..], a]);
        case(
            "partial last line over the limit",
            &partial,
            10,
            &[&b[20..], a],
        );
        case("last record over the limit", &[a, b].concat(), 20, &[a, b]);
        case("tail on a record boundary", &[a, b].concat(), b.len(), &[a]);
        case("tail inside a record", &[a, b].concat(), b.len() + 5, &[a]);
        let invalid = [a, b"{not json\n\n\r\n\xff\xfe\n" as &[u8], b].concat();
        case("invalid lines", &invalid, 8192, &[b"nothing\n", &invalid]);
        let utf8 = second
            .replace("m0", "m\u{0}")
            .replace("Review", "Re\u{0}view");
        let utf8: Vec<u8> = utf8
            .bytes()
            .map(|byte| if byte == 0 { 0xff } else { byte })
            .collect();
        let utf8 = [a, &utf8, b"\r\n"].concat();
        case("non-UTF-8 text", &utf8, 8192, &[&utf8]);
        let long = format!(
            "{}\n",
            if name == CLAUDE {
                ASK.replace("Fix", &"x".repeat(PIECE as usize + 10))
            } else {
                PROMPT.replace("Review", &"x".repeat(PIECE as usize + 10))
            }
        );
        let long = long.as_bytes();
        let long_then_short = [long, b].concat();
        case(
            "record over the read limit",
            b"",
            8192,
            &[&long_then_short, a],
        );
        case(
            "long record in parts",
            a,
            8192,
            &[&long[..PIECE as usize + 5], &long[PIECE as usize + 5..], b],
        );
        let filler = format!(
            "{{\"type\":\"other\",\"text\":\"{}\"}}\n",
            "y".repeat(1 << 20)
        )
        .repeat(10);
        let sparse = [filler.as_bytes(), a, b].concat();
        case(
            "more than one read without events",
            b"",
            8192,
            &[&sparse, a],
        );

        let dir = TestDir::new();
        for (title, replacement) in [
            ("truncated", a.to_vec()),
            ("replaced by as many bytes", vec![b'\n'; a.len() + b.len()]),
            ("replaced by more bytes", [b, a, b].concat()),
        ] {
            let file = SessionFile::from_path(dir.write(name, &[a, b].concat())).unwrap();
            let (mut follow, _, _) = Follow::open_tail(&file, 8192).unwrap();
            std::fs::write(&file.path, replacement).unwrap();
            writeln!(out, "\n# {name}: {title}").unwrap();
            drain(&mut out, &mut follow);
            append(&file, &[a, b, a].concat());
            drain(&mut out, &mut follow);
        }

        // Codex replaces the file of an old session with a compressed one.
        let file = SessionFile::from_path(dir.write(name, &[a, b].concat())).unwrap();
        let (mut follow, _, _) = Follow::open_tail(&file, 8192).unwrap();
        let bytes = zstd::encode_all(&[a, b, a, b].concat()[..], 3).unwrap();
        dir.write(&format!("{name}.zst"), &bytes);
        std::fs::remove_file(&file.path).unwrap();
        writeln!(out, "\n# {name}: compressed while followed").unwrap();
        drain(&mut out, &mut follow);
        writeln!(
            out,
            "opened again: {:?}",
            Follow::open_tail(&file, 8192)
                .err()
                .map(|error| error.kind())
        )
        .unwrap();
    }

    let codex = include_bytes!("../../../tests/fixtures/transcripts/codex-0.167.0.jsonl");
    for (title, bytes) in [
        ("whole", &codex[..]),
        ("partial", &codex[..codex.len() - 9]),
    ] {
        writeln!(out, "\n# compressed, {title}").unwrap();
        let dir = TestDir::new();
        let bytes = zstd::encode_all(bytes, 3).unwrap();
        let file = SessionFile::from_path(dir.write(&format!("{CODEX}.zst"), &bytes)).unwrap();
        for limit in [codex.len(), codex.len() / 2, 10] {
            opened(&mut out, &file, limit);
        }
    }

    let path = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/fixtures/transcripts/expected.txt"
    );
    if std::env::var_os("SEGUIMI_RECORD").is_some() {
        std::fs::write(path, &out).unwrap();
    }
    let expected = std::fs::read_to_string(path).unwrap();
    for (n, (found, expected)) in out.lines().zip(expected.lines()).enumerate() {
        assert_eq!(found, expected, "line {} of {path}", n + 1);
    }
    assert_eq!(out.lines().count(), expected.lines().count());
}
