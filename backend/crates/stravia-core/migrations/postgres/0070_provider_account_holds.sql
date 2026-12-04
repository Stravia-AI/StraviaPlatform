CREATE TABLE provider_account_holds (
    provider_id TEXT PRIMARY KEY REFERENCES providers(id) ON DELETE CASCADE,
    held BOOLEAN NOT NULL,
    reason TEXT CHECK (reason IS NULL OR reason IN ('verification_required', 'appeal_required', 'account_suspended')),
    source_operation TEXT,
    account_label TEXT,
    action_url TEXT,
    learn_more_url TEXT,
    held_at TEXT,
    updated_at TEXT NOT NULL,
    evidence_revision BIGINT NOT NULL DEFAULT 0,
    evidence_oauth_connection_id TEXT,
    evidence_at_micros BIGINT NOT NULL DEFAULT 0,
    cleared_at_micros BIGINT NOT NULL DEFAULT 0,
    CHECK (NOT held OR reason IS NOT NULL)
);
