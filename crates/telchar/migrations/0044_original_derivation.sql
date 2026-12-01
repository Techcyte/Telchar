-- Requires PostgreSQL with LZ4 TOAST support; fail explicitly without that capability.
SET LOCAL default_toast_compression = 'lz4';
ALTER TABLE shared_builds ADD COLUMN original_derivation bytea COMPRESSION lz4;
ALTER TABLE shared_builds ALTER COLUMN original_derivation SET STORAGE EXTENDED;
