-- Byte arrays in the admitted request expand to decimal arrays in JSONB.
ALTER TABLE shared_builds
    DROP CONSTRAINT shared_builds_build_request_check,
    ADD CONSTRAINT shared_builds_build_request_check CHECK (
        build_request IS NULL
        OR (
            jsonb_typeof(build_request) = 'object'
            AND octet_length(build_request::text) <= 8388608
        )
    );
