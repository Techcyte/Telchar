ALTER TABLE shared_build_attempts ADD COLUMN output_substitution text
    CHECK (output_substitution IN ('force_on', 'passthru', 'force_off'));
