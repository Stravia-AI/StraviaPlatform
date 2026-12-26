-- The refresh queue is independent of the optional, lossy sample history.
CREATE TABLE provider_allowance_latest (
    provider_id TEXT PRIMARY KEY REFERENCES providers(id) ON DELETE CASCADE,
    account_identity TEXT NOT NULL,
    snapshot JSONB NOT NULL,
    sampled_at TIMESTAMPTZ NOT NULL,
    next_refresh_at TIMESTAMPTZ NOT NULL,
    backoff_until TIMESTAMPTZ,
    lease_owner TEXT,
    lease_until TIMESTAMPTZ,
    CHECK ((lease_owner IS NULL) = (lease_until IS NULL))
);
CREATE INDEX idx_allowance_refresh ON provider_allowance_latest (next_refresh_at, provider_id);

CREATE TABLE provider_allowance_samples_v2 (
    id UUID NOT NULL DEFAULT uuidv7(),
    provider_id TEXT NOT NULL REFERENCES providers(id) ON DELETE CASCADE,
    account_identity TEXT NOT NULL,
    model_id TEXT,
    raw_item_key TEXT NOT NULL,
    item_kind TEXT NOT NULL,
    window_seconds BIGINT,
    pool_group TEXT,
    condition TEXT,
    item_state TEXT NOT NULL,
    reset_mode TEXT,
    event_kind TEXT NOT NULL,
    used_value NUMERIC,
    remaining_value NUMERIC,
    limit_value NUMERIC,
    used_percent NUMERIC,
    amount_unit TEXT,
    currency TEXT,
    reset_at TIMESTAMPTZ,
    sampled_at TIMESTAMPTZ NOT NULL,
    is_heartbeat BOOLEAN NOT NULL,
    PRIMARY KEY (sampled_at, id)
) PARTITION BY RANGE (sampled_at);
CREATE INDEX idx_allowance_sample_history ON provider_allowance_samples_v2
    (provider_id, account_identity, raw_item_key, sampled_at DESC, id DESC);

DO $$
DECLARE
    month_start TIMESTAMP;
BEGIN
    FOR i IN -1..2 LOOP
        month_start := date_trunc('month', now() AT TIME ZONE 'UTC') + make_interval(months => i);
        EXECUTE format('CREATE TABLE IF NOT EXISTS %I PARTITION OF provider_allowance_samples_v2 FOR VALUES FROM (%L) TO (%L)',
            'provider_allowance_samples_v2_p' || to_char(month_start, 'YYYYMM'),
            month_start AT TIME ZONE 'UTC', (month_start + interval '1 month') AT TIME ZONE 'UTC');
    END LOOP;
END $$;

CREATE TABLE provider_allowance_reset_requests (
    provider_id TEXT NOT NULL REFERENCES providers(id) ON DELETE CASCADE,
    request_id TEXT NOT NULL CHECK (length(btrim(request_id)) > 0),
    status TEXT NOT NULL DEFAULT 'in_flight' CHECK (status IN ('in_flight', 'succeeded', 'failed')),
    result JSONB,
    started_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    finished_at TIMESTAMPTZ,
    PRIMARY KEY (provider_id, request_id),
    CHECK ((status = 'in_flight') = (finished_at IS NULL)),
    CHECK ((status = 'in_flight') = (result IS NULL))
);
CREATE UNIQUE INDEX uq_allowance_reset_in_flight ON provider_allowance_reset_requests (provider_id)
    WHERE status = 'in_flight';

CREATE TABLE provider_allowance_reset_baselines (
    provider_id TEXT PRIMARY KEY REFERENCES providers(id) ON DELETE CASCADE,
    account_identity TEXT NOT NULL,
    snapshot JSONB NOT NULL,
    remaining_value NUMERIC,
    sampled_at TIMESTAMPTZ NOT NULL,
    expires_at TIMESTAMPTZ NOT NULL CHECK (expires_at > sampled_at)
);
