-- Business key, unique per machine. Existing rows are filled at startup.
ALTER TABLE instances ADD COLUMN key TEXT;
CREATE UNIQUE INDEX idx_instances_key ON instances (machine, key) WHERE key IS NOT NULL;

-- One outbox row per target.
ALTER TABLE outbox ADD COLUMN target TEXT NOT NULL DEFAULT 'default';

-- Support the periodic cleanup.
CREATE INDEX idx_outbox_published ON outbox (published_at) WHERE published_at IS NOT NULL;
CREATE INDEX idx_requests_received ON requests (received_at);
