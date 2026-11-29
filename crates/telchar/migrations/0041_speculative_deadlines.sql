CREATE TABLE speculative_deadlines (
    attempt_id bigint PRIMARY KEY REFERENCES shared_build_attempts(attempt_id),
    deadline timestamptz NOT NULL
);

CREATE TRIGGER singleton_ownership_fence
    BEFORE INSERT OR UPDATE OR DELETE ON speculative_deadlines
    FOR EACH STATEMENT EXECUTE FUNCTION enforce_singleton_ownership();
