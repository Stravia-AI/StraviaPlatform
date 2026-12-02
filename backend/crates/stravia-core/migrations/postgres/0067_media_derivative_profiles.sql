-- Support multiple deterministic derivative profiles per source artifact
-- (e.g. Media Understanding vs. proxy inline image compression profiles)
-- and per-principal isolation on the primary key.
ALTER TABLE media_derivatives
    ADD COLUMN profile_key text NOT NULL DEFAULT 'media-understanding:v1';

ALTER TABLE media_derivatives
    DROP CONSTRAINT media_derivatives_pkey;

ALTER TABLE media_derivatives
    ADD CONSTRAINT media_derivatives_pkey
    PRIMARY KEY (principal, source_artifact_id, profile_key);
