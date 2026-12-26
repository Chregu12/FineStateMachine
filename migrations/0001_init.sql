CREATE TABLE instances (
    id UUID PRIMARY KEY,
    root_id UUID NOT NULL REFERENCES instances(id) ON DELETE CASCADE,
    parent_id UUID REFERENCES instances(id) ON DELETE CASCADE,
    machine TEXT NOT NULL,
    state TEXT NOT NULL,
    version BIGINT NOT NULL,
    context JSONB NOT NULL,
    created_at TIMESTAMPTZ NOT NULL,
    updated_at TIMESTAMPTZ NOT NULL
);

CREATE INDEX idx_instances_root ON instances (root_id);
CREATE INDEX idx_instances_machine_state ON instances (machine, state);
CREATE INDEX idx_instances_recent ON instances (updated_at DESC);

CREATE TABLE history (
    seq BIGSERIAL PRIMARY KEY,
    root_id UUID NOT NULL REFERENCES instances(id) ON DELETE CASCADE,
    instance_id UUID NOT NULL REFERENCES instances(id) ON DELETE CASCADE,
    machine TEXT NOT NULL,
    event TEXT NOT NULL,
    from_state TEXT,
    to_state TEXT NOT NULL,
    actor TEXT NOT NULL,
    data JSONB NOT NULL,
    occurred_at TIMESTAMPTZ NOT NULL
);

CREATE INDEX idx_history_root ON history (root_id, seq DESC);

-- Makes writes idempotent: a repeated request_id is answered, not executed.
CREATE TABLE requests (
    request_id UUID PRIMARY KEY,
    fingerprint TEXT NOT NULL,
    instance_id UUID,
    received_at TIMESTAMPTZ NOT NULL DEFAULT NOW()
);

CREATE TABLE outbox (
    id UUID PRIMARY KEY,
    aggregate_id UUID NOT NULL,
    aggregate_type TEXT NOT NULL,
    event_type TEXT NOT NULL,
    payload JSONB NOT NULL,
    correlation_id UUID,
    created_at TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    published_at TIMESTAMPTZ,
    failed_at TIMESTAMPTZ,
    locked_at TIMESTAMPTZ,
    locked_by UUID,
    attempts INT NOT NULL DEFAULT 0,
    next_retry_at TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    last_error TEXT
);

CREATE INDEX idx_outbox_pending ON outbox (next_retry_at)
WHERE published_at IS NULL AND failed_at IS NULL;
