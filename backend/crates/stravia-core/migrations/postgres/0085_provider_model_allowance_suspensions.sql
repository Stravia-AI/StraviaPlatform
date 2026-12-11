-- Model-local Retry-After evidence, independent of Provider allowance guards.
CREATE TABLE provider_model_allowance_suspensions (
    provider_id TEXT NOT NULL,
    model_id TEXT NOT NULL,
    observed_at_micros BIGINT NOT NULL,
    until_ms BIGINT NOT NULL,
    PRIMARY KEY (provider_id, model_id),
    FOREIGN KEY (provider_id, model_id)
        REFERENCES provider_models (provider_id, model_id) ON DELETE CASCADE
);
