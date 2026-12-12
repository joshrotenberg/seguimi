-- Schema version 1. Timestamps are integer Unix milliseconds. IDs are ULIDs
-- as text unless noted.

CREATE TABLE sessions (
  provider        TEXT NOT NULL CHECK (provider IN ('claude','codex')),
  session_id      TEXT NOT NULL,            -- native ID
  transcript_path TEXT NOT NULL,
  cwd             TEXT NOT NULL,            -- latest cwd from hook payload
  host_pid        INTEGER, host_start INTEGER, -- host process identity, for follow binding
  headless        INTEGER NOT NULL DEFAULT 0, -- claude -p / codex exec
  is_reviewer     INTEGER NOT NULL DEFAULT 0, -- SEGUIMI_REVIEWER_DEPTH > 0
  started_at INTEGER NOT NULL, last_seen_at INTEGER NOT NULL, ended_at INTEGER,
  tool_calls_since_review INTEGER NOT NULL DEFAULT 0,
  turn_tool_calls INTEGER NOT NULL DEFAULT 0, -- this turn's, not seguimi's own
  turn_own_calls  INTEGER NOT NULL DEFAULT 0, -- this turn's calls of seguimi
  prompts         INTEGER NOT NULL DEFAULT 0, -- user prompts so far, for reminders
  PRIMARY KEY (provider, session_id)
);

CREATE TABLE workspaces (
  id         TEXT PRIMARY KEY,
  kind       TEXT NOT NULL CHECK (kind IN ('git','dir','transcript')),
  key        TEXT NOT NULL UNIQUE,  -- git common dir | abs path | 'session:'||provider||':'||session_id
  root       TEXT,                  -- worktree root or dir; NULL for transcript
  created_at INTEGER NOT NULL
);

CREATE TABLE followers (
  id           TEXT PRIMARY KEY,
  provider     TEXT NOT NULL, session_id TEXT NOT NULL,
  workspace_id TEXT NOT NULL REFERENCES workspaces(id),
  focus        TEXT NOT NULL,          -- preset name or 'custom'
  focus_text   TEXT,                   -- caller text for custom or extra guidance
  focus_pinned INTEGER NOT NULL DEFAULT 0, -- 0 = auto, rechecked each review
  reviewer     TEXT NOT NULL,          -- 'opposite' | 'claude' | 'codex' | 'alternate'
  trigger_stop INTEGER NOT NULL DEFAULT 1,
  trigger_tools INTEGER,               -- N tool calls; NULL = off
  stagger_ms   INTEGER NOT NULL DEFAULT 0,
  gate         INTEGER NOT NULL DEFAULT 0, -- Stop-hook gate, off by default
  label        TEXT,
  state        TEXT NOT NULL CHECK (state IN ('active','paused','stopped')),
  paused_until INTEGER,
  checkpoint_commit TEXT, checkpoint_dirty_hash TEXT, -- diff baseline
  transcript_offset INTEGER NOT NULL DEFAULT 0,
  transcript_turns INTEGER NOT NULL DEFAULT 0, -- user prompts before the offset
  transcript_anchor TEXT,              -- hash of the 256 bytes before the offset
  reviews_since_fresh INTEGER NOT NULL DEFAULT 0,
  failures_in_row INTEGER NOT NULL DEFAULT 0, backoff_until INTEGER,
  wrong_streak INTEGER NOT NULL DEFAULT 0, -- wrong closes since a fixed close or focus change
  created_at INTEGER NOT NULL, updated_at INTEGER NOT NULL,
  UNIQUE (provider, session_id, focus)
);

CREATE TABLE reviewer_sessions (           -- resumed reviewer conversations
  follower_id TEXT NOT NULL REFERENCES followers(id),
  provider    TEXT NOT NULL,               -- reviewer provider
  conversation_id TEXT NOT NULL,           -- hyphenated UUID only
  plan        TEXT NOT NULL DEFAULT '',    -- model and effort it started with
  reviews     INTEGER NOT NULL DEFAULT 0,
  input_bytes INTEGER NOT NULL DEFAULT 0,  -- prompts sent in it so far
  created_at INTEGER NOT NULL, retired_at INTEGER,
  PRIMARY KEY (follower_id, provider, conversation_id)
);

CREATE TABLE requests (
  id          TEXT PRIMARY KEY,
  follower_id TEXT REFERENCES followers(id), -- NULL for one-off review_now
  kind        TEXT NOT NULL CHECK (kind IN ('stop','tools','now')),
  oneoff_json TEXT,                        -- review_now params (focus, scope, provider)
  not_before  INTEGER NOT NULL,            -- stagger / back-off
  held        TEXT,                        -- the gate that last moved not_before
  state       TEXT NOT NULL CHECK (state IN ('queued','running','done','failed','skipped','coalesced')),
  claimed_by  INTEGER, claimed_at INTEGER, -- worker pid
  review_id   TEXT,
  created_at INTEGER NOT NULL
);
CREATE INDEX requests_queue ON requests(state, not_before);

CREATE TABLE reviews (
  id TEXT PRIMARY KEY, request_id TEXT NOT NULL, follower_id TEXT,
  reviewer_provider TEXT NOT NULL, model TEXT, conversation_id TEXT, fresh INTEGER NOT NULL,
  focus TEXT NOT NULL, scope_json TEXT NOT NULL,
  input_bytes INTEGER, trimmed_json TEXT,   -- what was cut and why
  outcome TEXT NOT NULL CHECK (outcome IN ('items','empty','skipped','failed')),
  failure_kind TEXT,                        -- signin | missing_cli | no_sandbox | timeout | usage_limit | other
  coverage TEXT, more INTEGER, warnings_json TEXT,
  reply_json TEXT,                          -- the reply as the reviewer gave it, after checks
  suppressed INTEGER NOT NULL DEFAULT 0,    -- new items dropped by a suppression
  started_at INTEGER NOT NULL, ended_at INTEGER
);

CREATE TABLE items (
  id TEXT PRIMARY KEY,                     -- short form shown to agents: s-XXXX (base32, 4-6 chars)
  workspace_id TEXT NOT NULL REFERENCES workspaces(id),
  follower_id TEXT, review_id TEXT NOT NULL,
  focus TEXT NOT NULL, kind TEXT NOT NULL CHECK (kind IN ('finding','note')),
  rank INTEGER NOT NULL,                   -- 1..3 within review
  title TEXT NOT NULL, detail TEXT NOT NULL,
  location_kind TEXT NOT NULL CHECK (location_kind IN ('line','heading','turn')),
  location_json TEXT NOT NULL,             -- {file,line} | {file,heading,quote} | {turn,quote}
  quote TEXT NOT NULL,                     -- evidence quote, <= 300 chars
  fingerprint TEXT NOT NULL,               -- reviewer name + location + snippet hash
  snippet_hash TEXT NOT NULL,
  state TEXT NOT NULL CHECK (state IN ('open','claimed','closed')), -- claimed: an agent's fixed, until its reviewer confirms
  close_reason TEXT CHECK (close_reason IN ('fixed','wrong','not_now','stale','superseded')),
  closed_by TEXT CHECK (closed_by IN ('reviewer','agent','human')),
  close_note TEXT, close_evidence TEXT,
  regression_of TEXT REFERENCES items(id),
  quote_missing INTEGER NOT NULL DEFAULT 0, -- reviews in a row: quote gone, no answer
  claimed_at INTEGER,                      -- when an agent claimed it fixed
  reopened INTEGER NOT NULL DEFAULT 0,     -- times a reviewer found a claimed fix still open
  reopen_note TEXT,                        -- what the reviewer said then
  superseded_by TEXT REFERENCES items(id),
  created_at INTEGER NOT NULL, closed_at INTEGER
);
CREATE INDEX items_open ON items(workspace_id, state);

CREATE TABLE deliveries (
  item_id TEXT NOT NULL REFERENCES items(id),
  provider TEXT NOT NULL, session_id TEXT NOT NULL,
  channel TEXT NOT NULL CHECK (channel IN ('post_tool','prompt','gate','session_start','reminder','stale')),
  delivered_at INTEGER NOT NULL,
  turn INTEGER NOT NULL DEFAULT 0,         -- sessions.prompts when it was printed
  PRIMARY KEY (item_id, provider, session_id, channel)
);

CREATE TABLE status_lines (                -- follower trouble told to a session
  provider TEXT NOT NULL, session_id TEXT NOT NULL, follower_id TEXT NOT NULL,
  status TEXT NOT NULL,                    -- a key such as paused:signin; '' when it cleared
  delivered_at INTEGER NOT NULL
);
CREATE INDEX status_lines_session ON status_lines(provider, session_id, delivered_at);

CREATE TABLE item_scopes (                 -- typed keys + free tags
  item_id TEXT NOT NULL REFERENCES items(id),
  key TEXT NOT NULL,                       -- workspace|branch|worktree|path|focus|session|tag|branch_only
  value TEXT NOT NULL,
  PRIMARY KEY (item_id, key, value)
);

CREATE TABLE suppressions (                -- made by a wrong close; for the workspace and focus
  id TEXT PRIMARY KEY, workspace_id TEXT NOT NULL REFERENCES workspaces(id),
  focus TEXT NOT NULL, fingerprint TEXT NOT NULL, snippet_hash TEXT NOT NULL,
  source_item TEXT NOT NULL REFERENCES items(id), note TEXT NOT NULL,
  created_at INTEGER NOT NULL, removed_at INTEGER
);
CREATE INDEX suppressions_workspace ON suppressions(workspace_id, focus);

CREATE TABLE shadows (                     -- plain-dir workspaces: what the last review saw
  workspace_id TEXT NOT NULL, path TEXT NOT NULL,
  content_hash TEXT NOT NULL, blob BLOB,   -- capped 256 KiB per file
  seen_at INTEGER NOT NULL,
  PRIMARY KEY (workspace_id, path)
);

CREATE TABLE events (                      -- append-only log for `seguimi log` and stats
  id INTEGER PRIMARY KEY, at INTEGER NOT NULL,
  kind TEXT NOT NULL, follower_id TEXT, item_id TEXT, review_id TEXT, data_json TEXT
);
CREATE INDEX events_at ON events(at);
