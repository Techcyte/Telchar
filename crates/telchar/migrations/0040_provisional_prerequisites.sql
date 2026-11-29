ALTER TABLE shared_builds DROP CONSTRAINT shared_builds_state_check;
ALTER TABLE shared_builds ADD CONSTRAINT shared_builds_state_check CHECK (
    state IN ('claimed', 'running', 'collecting', 'provisional', 'succeeded', 'failed')
);

ALTER TABLE shared_builds DROP CONSTRAINT shared_builds_state_timestamp_check;
ALTER TABLE shared_builds ADD CONSTRAINT shared_builds_state_timestamp_check CHECK (
    (state = 'claimed' AND started_at IS NULL AND collecting_at IS NULL AND completed_at IS NULL)
    OR (state = 'running' AND started_at IS NOT NULL AND collecting_at IS NULL AND completed_at IS NULL)
    OR (state IN ('collecting', 'provisional') AND started_at IS NOT NULL AND collecting_at IS NOT NULL AND completed_at IS NULL)
    OR (state IN ('succeeded', 'failed') AND completed_at IS NOT NULL)
);

ALTER TABLE shared_builds DROP CONSTRAINT shared_builds_terminal_result_check;
ALTER TABLE shared_builds ADD CONSTRAINT shared_builds_terminal_result_check CHECK (
    (state = 'succeeded' AND result_metadata IS NOT NULL AND failure_classification IS NULL)
    OR (state = 'failed' AND result_metadata IS NOT NULL AND failure_classification IS NOT NULL)
    OR (state = 'provisional' AND result_metadata IS NOT NULL AND failure_classification IS NULL AND expires_at IS NULL)
    OR (state IN ('claimed', 'running', 'collecting') AND result_metadata IS NULL AND failure_classification IS NULL AND expires_at IS NULL)
);

CREATE TABLE provisional_prerequisites (
    attempt_id bigint NOT NULL REFERENCES shared_build_attempts(attempt_id),
    prerequisite_attempt_id bigint NOT NULL REFERENCES shared_build_attempts(attempt_id),
    PRIMARY KEY (attempt_id, prerequisite_attempt_id),
    CHECK (attempt_id <> prerequisite_attempt_id)
);

CREATE INDEX provisional_prerequisites_parent_idx
    ON provisional_prerequisites (prerequisite_attempt_id, attempt_id);

CREATE TRIGGER singleton_ownership_fence
    BEFORE INSERT OR UPDATE OR DELETE ON provisional_prerequisites
    FOR EACH STATEMENT EXECUTE FUNCTION enforce_singleton_ownership();

DROP INDEX shared_builds_active_created_idx;
CREATE INDEX shared_builds_active_created_idx
    ON shared_builds (created_at, derivation_path)
    WHERE state IN ('claimed', 'running', 'collecting', 'provisional');
