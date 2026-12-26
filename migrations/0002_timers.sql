ALTER TABLE instances ADD COLUMN due_at TIMESTAMPTZ;

CREATE INDEX idx_instances_due ON instances (due_at) WHERE due_at IS NOT NULL;
