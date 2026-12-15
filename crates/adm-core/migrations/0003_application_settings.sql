-- Rebuild the constrained event table and its dependent tables without
-- changing earlier migrations. Preserve both event IDs and sequence history.
CREATE TEMP TABLE saved_event_sequence (seq INTEGER NOT NULL);
INSERT INTO saved_event_sequence SELECT seq FROM sqlite_sequence WHERE name = 'event_log';

CREATE TABLE event_log_new (
    sequence INTEGER PRIMARY KEY AUTOINCREMENT,
    event_id TEXT NOT NULL UNIQUE,
    kind TEXT NOT NULL CHECK (kind IN ('project_created', 'task_created', 'settings_updated', 'credential_reference_updated')),
    subject_id TEXT NOT NULL
);
INSERT INTO event_log_new SELECT sequence, event_id, kind, subject_id FROM event_log;
CREATE TABLE outbox_new (
    event_sequence INTEGER NOT NULL PRIMARY KEY REFERENCES event_log_new(sequence)
);
INSERT INTO outbox_new SELECT event_sequence FROM outbox;
CREATE TABLE consumer_processed_new (
    consumer_id TEXT NOT NULL REFERENCES consumer_progress(consumer_id),
    event_sequence INTEGER NOT NULL REFERENCES outbox_new(event_sequence),
    PRIMARY KEY (consumer_id, event_sequence)
);
INSERT INTO consumer_processed_new SELECT consumer_id, event_sequence FROM consumer_processed;
DROP TABLE consumer_processed;
DROP TABLE outbox;
DROP TABLE event_log;
ALTER TABLE event_log_new RENAME TO event_log;
ALTER TABLE outbox_new RENAME TO outbox;
ALTER TABLE consumer_processed_new RENAME TO consumer_processed;
UPDATE sqlite_sequence SET seq = MAX(seq, COALESCE((SELECT seq FROM saved_event_sequence), 0))
    WHERE name = 'event_log';
INSERT INTO sqlite_sequence (name, seq)
    SELECT 'event_log', seq FROM saved_event_sequence
    WHERE NOT EXISTS (SELECT 1 FROM sqlite_sequence WHERE name = 'event_log');
DROP TABLE saved_event_sequence;

CREATE TABLE application_settings (
    singleton INTEGER NOT NULL PRIMARY KEY CHECK (singleton = 1),
    settings_json TEXT NOT NULL
);

CREATE TABLE credential_reference (
    singleton INTEGER NOT NULL PRIMARY KEY CHECK (singleton = 1),
    reference_id TEXT NOT NULL
);
