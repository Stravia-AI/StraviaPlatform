-- Support multiple deterministic derivative profiles per source artifact
-- (e.g. Media Understanding vs. proxy inline image compression profiles)
-- and per-principal isolation on the primary key.
CREATE TABLE media_derivatives_new (
    principal              TEXT NOT NULL,
    source_artifact_id     TEXT NOT NULL REFERENCES artifacts(id) ON DELETE CASCADE,
    profile_key            TEXT NOT NULL DEFAULT 'media-understanding:v1',
    derivative_artifact_id TEXT NOT NULL REFERENCES artifacts(id) ON DELETE CASCADE,
    created_at             INTEGER NOT NULL,
    PRIMARY KEY (principal, source_artifact_id, profile_key)
);

INSERT INTO media_derivatives_new (
    principal,
    source_artifact_id,
    profile_key,
    derivative_artifact_id,
    created_at
)
SELECT
    principal,
    source_artifact_id,
    'media-understanding:v1',
    derivative_artifact_id,
    created_at
FROM media_derivatives;

DROP TABLE media_derivatives;
ALTER TABLE media_derivatives_new RENAME TO media_derivatives;

CREATE INDEX idx_media_derivatives_derivative ON media_derivatives(derivative_artifact_id);
