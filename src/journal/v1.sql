CREATE TABLE followers (
    id TEXT PRIMARY KEY,
    doc TEXT NOT NULL,
    updated_at INTEGER NOT NULL,
    removed_at INTEGER,
    -- Schema version of the last server that took the follower. An imported
    -- follower has 0 until its session has a server with the journal.
    schema_seen INTEGER NOT NULL,
    target_provider TEXT GENERATED ALWAYS AS (json_extract(doc, '$.target.provider')) VIRTUAL,
    target_session TEXT GENERATED ALWAYS AS (json_extract(doc, '$.target.id')) VIRTUAL,
    owner_provider TEXT GENERATED ALWAYS AS (json_extract(doc, '$.owner.session.provider')) VIRTUAL,
    owner_session TEXT GENERATED ALWAYS AS (json_extract(doc, '$.owner.session.id')) VIRTUAL
) STRICT;
CREATE INDEX followers_target ON followers (target_provider, target_session);
CREATE INDEX followers_owner ON followers (owner_provider, owner_session);

-- idx is the zero-based number behind the public item ID.
CREATE TABLE items (
    follower TEXT NOT NULL REFERENCES followers (id) ON DELETE CASCADE,
    idx INTEGER NOT NULL,
    doc TEXT NOT NULL,
    kind TEXT GENERATED ALWAYS AS (json_extract(doc, '$.kind')) VIRTUAL,
    status TEXT GENERATED ALWAYS AS (json_extract(doc, '$.status')) VIRTUAL,
    severity TEXT GENERATED ALWAYS AS (json_extract(doc, '$.severity')) VIRTUAL,
    fingerprint TEXT GENERATED ALWAYS AS (json_extract(doc, '$.fingerprint')) VIRTUAL,
    updated_at INTEGER GENERATED ALWAYS AS (json_extract(doc, '$.updated_at')) VIRTUAL,
    PRIMARY KEY (follower, idx)
) STRICT;

CREATE TABLE item_events (
    id INTEGER PRIMARY KEY,
    follower TEXT NOT NULL,
    idx INTEGER NOT NULL,
    at INTEGER NOT NULL,
    event TEXT NOT NULL,
    actor TEXT NOT NULL,
    hook_event TEXT,
    text TEXT,
    FOREIGN KEY (follower, idx) REFERENCES items (follower, idx) ON DELETE CASCADE
) STRICT;
CREATE INDEX item_events_item ON item_events (follower, idx);

CREATE TABLE reviews (
    id INTEGER PRIMARY KEY,
    follower TEXT NOT NULL REFERENCES followers (id) ON DELETE CASCADE,
    doc TEXT NOT NULL,
    started_at INTEGER GENERATED ALWAYS AS (json_extract(doc, '$.started_at')) VIRTUAL,
    ended_at INTEGER GENERATED ALWAYS AS (json_extract(doc, '$.completed_at')) VIRTUAL,
    trigger TEXT GENERATED ALWAYS AS (json_extract(doc, '$.reason')) VIRTUAL,
    input_tokens INTEGER GENERATED ALWAYS AS (json_extract(doc, '$.input_tokens')) VIRTUAL,
    output_tokens INTEGER GENERATED ALWAYS AS (json_extract(doc, '$.output_tokens')) VIRTUAL,
    tool_calls INTEGER,
    cwd TEXT,
    outcome TEXT,
    coverage TEXT,
    coverage_reason TEXT,
    error_class TEXT,
    prompt_bytes INTEGER,
    range_start INTEGER,
    range_end INTEGER
) STRICT;
CREATE INDEX reviews_follower ON reviews (follower);

CREATE TABLE follower_events (
    id INTEGER PRIMARY KEY,
    follower TEXT NOT NULL REFERENCES followers (id) ON DELETE CASCADE,
    at INTEGER NOT NULL,
    event TEXT NOT NULL,
    data TEXT
) STRICT;
CREATE INDEX follower_events_follower ON follower_events (follower);

CREATE TABLE session_io (
    id INTEGER PRIMARY KEY,
    at INTEGER NOT NULL,
    provider TEXT NOT NULL,
    session TEXT NOT NULL,
    follower TEXT,
    source TEXT NOT NULL,
    lines INTEGER NOT NULL,
    bytes INTEGER NOT NULL
) STRICT;
