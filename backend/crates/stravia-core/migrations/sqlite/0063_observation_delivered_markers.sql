-- 已交付客户端的 History Marker 索引，用于诊断归属与软血缘锚定，随 Run 级联删除。
CREATE TABLE observation_delivered_markers (
    principal TEXT NOT NULL,
    marker_reference TEXT NOT NULL,
    run_id TEXT NOT NULL REFERENCES inference_run_observations(id) ON DELETE CASCADE,
    interaction_id TEXT NOT NULL REFERENCES interaction_observations(id) ON DELETE CASCADE,
    expires_at INTEGER NOT NULL,
    PRIMARY KEY (principal, marker_reference, run_id)
);

CREATE INDEX observation_delivered_markers_expiry_idx
    ON observation_delivered_markers(expires_at);
CREATE INDEX observation_delivered_markers_interaction_idx
    ON observation_delivered_markers(interaction_id);
CREATE INDEX observation_delivered_markers_run_idx
    ON observation_delivered_markers(run_id);
