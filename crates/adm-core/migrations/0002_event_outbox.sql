CREATE TABLE event_log (
    sequence INTEGER PRIMARY KEY AUTOINCREMENT,
    event_id TEXT NOT NULL UNIQUE,
    kind TEXT NOT NULL CHECK (kind IN ('project_created', 'task_created')),
    subject_id TEXT NOT NULL
);

CREATE TABLE outbox (
    event_sequence INTEGER NOT NULL PRIMARY KEY REFERENCES event_log(sequence)
);

CREATE TABLE consumer_progress (
    consumer_id TEXT NOT NULL PRIMARY KEY CHECK (length(trim(consumer_id)) > 0),
    last_sequence INTEGER NOT NULL DEFAULT 0 CHECK (last_sequence >= 0),
    effect_count INTEGER NOT NULL DEFAULT 0 CHECK (effect_count >= 0)
);

CREATE TABLE consumer_processed (
    consumer_id TEXT NOT NULL REFERENCES consumer_progress(consumer_id),
    event_sequence INTEGER NOT NULL REFERENCES outbox(event_sequence),
    PRIMARY KEY (consumer_id, event_sequence)
);
