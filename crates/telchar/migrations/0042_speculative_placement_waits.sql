CREATE TABLE speculative_placement_waits (
    attempt_id bigint PRIMARY KEY REFERENCES shared_build_attempts(attempt_id)
);

CREATE TRIGGER singleton_ownership_fence
    BEFORE INSERT OR UPDATE OR DELETE ON speculative_placement_waits
    FOR EACH STATEMENT EXECUTE FUNCTION enforce_singleton_ownership();
