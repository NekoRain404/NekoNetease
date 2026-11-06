-- Bulk scan chunks restore the triggers before committing, but their aggregate
-- counts lag until scan completion. Persist that debt so a crash cannot make
-- the stale counts permanent. Start dirty to repair databases from older builds.
CREATE TABLE library_maintenance (
    id INTEGER PRIMARY KEY CHECK (id = 1),
    stats_dirty INTEGER NOT NULL CHECK (stats_dirty IN (0, 1))
);

INSERT INTO library_maintenance (id, stats_dirty) VALUES (1, 1);
