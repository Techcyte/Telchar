ALTER TABLE shared_build_attempts ADD COLUMN output_substitution text
    CHECK (output_substitution IN ('force_on', 'passthru', 'force_off'));
-- Existing executions used unconditional gateway substitution and ordinary Nix defaults.
-- Preserve their downstream behavior rather than retroactively force overrides.
UPDATE shared_build_attempts SET output_substitution = 'passthru';
