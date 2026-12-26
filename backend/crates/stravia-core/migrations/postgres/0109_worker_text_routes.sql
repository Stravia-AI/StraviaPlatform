-- 仅放宽用途约束，保留旧行与 NULL；验证新约束但不重写表或重放计量。
ALTER TABLE models
    DROP CONSTRAINT models_purpose_check,
    ADD CONSTRAINT models_purpose_check
        CHECK (purpose IS NULL OR purpose IN (
            'inference', 'image_generation', 'web_search', 'audio_speech', 'audio_transcription', 'embedding', 'rerank'
        ));

ALTER TABLE model_turn_observations
    DROP CONSTRAINT model_turn_observations_route_purpose_check,
    ADD CONSTRAINT model_turn_observations_route_purpose_check
        CHECK (route_purpose IS NULL OR route_purpose IN (
            'inference', 'image_generation', 'web_search', 'audio_speech', 'audio_transcription', 'embedding', 'rerank'
        ));

ALTER TABLE target_attempt_observations
    DROP CONSTRAINT target_attempt_observations_route_purpose_check,
    ADD CONSTRAINT target_attempt_observations_route_purpose_check
        CHECK (route_purpose IS NULL OR route_purpose IN (
            'inference', 'image_generation', 'web_search', 'audio_speech', 'audio_transcription', 'embedding', 'rerank'
        ));

CREATE TABLE worker_text_route_spaces (
    route_id TEXT PRIMARY KEY REFERENCES models(id) ON DELETE CASCADE,
    space_id TEXT NOT NULL CHECK (length(btrim(space_id)) > 0)
);
