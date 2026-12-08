-- Gameplay telemetry from online players who opted in: one row per finished run.
-- No route reads this table; only the Cloudflare account owner can query it.
CREATE TABLE runs (
    id INTEGER PRIMARY KEY,
    -- Random, chosen by the game, so a retried upload is stored only once.
    run_id TEXT NOT NULL,
    username_key TEXT NOT NULL REFERENCES players (username_key),
    -- Random per launch of the game, so runs can be grouped into sittings.
    session_id TEXT NOT NULL,
    started_at INTEGER NOT NULL,
    -- Active play only: pauses and the dying animation don't count.
    duration_ms INTEGER NOT NULL CHECK (duration_ms >= 0),
    score INTEGER NOT NULL CHECK (score BETWEEN 0 AND 4294967295),
    ending TEXT NOT NULL CHECK (ending IN ('died', 'quit')),
    -- JSON: [[tick, input], ...], 60 ticks per second, input is one of
    -- space, up, w, k or click.
    flaps TEXT NOT NULL CHECK (json_valid(flaps)),
    -- From Cloudflare's view of the connection; the IP address is never stored.
    country TEXT,
    version TEXT NOT NULL,
    os TEXT NOT NULL,
    received_at INTEGER NOT NULL,
    UNIQUE (username_key, run_id)
);

-- Lets the daily cleanup find expired runs without scanning the table.
CREATE INDEX runs_received ON runs (received_at);
