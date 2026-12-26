CREATE TABLE IF NOT EXISTS policy (remote TEXT PRIMARY KEY, value TEXT NOT NULL);
CREATE TABLE IF NOT EXISTS traffic (
    job TEXT NOT NULL, remote TEXT NOT NULL, direction TEXT NOT NULL,
    month TEXT NOT NULL, bytes INTEGER NOT NULL, uncertain INTEGER NOT NULL,
    timed INTEGER NOT NULL DEFAULT 0,
    PRIMARY KEY (job, remote, direction)
);
CREATE INDEX IF NOT EXISTS traffic_period ON traffic(month, remote, direction);
CREATE TABLE IF NOT EXISTS traffic_minutes (
    job TEXT NOT NULL, remote TEXT NOT NULL, direction TEXT NOT NULL,
    minute INTEGER NOT NULL, bytes INTEGER NOT NULL,
    PRIMARY KEY (job, remote, direction, minute)
);
CREATE INDEX IF NOT EXISTS traffic_minutes_remote ON traffic_minutes(remote, minute, direction);
CREATE TABLE IF NOT EXISTS traffic_settlements (job TEXT PRIMARY KEY, log_stamp TEXT NOT NULL);
