-- Effects are outbox rows with the target `effect:<name>`. Their result only
-- counts while the instance has not left the state in the meantime.
ALTER TABLE instances ADD COLUMN entered_version BIGINT NOT NULL DEFAULT 1;
