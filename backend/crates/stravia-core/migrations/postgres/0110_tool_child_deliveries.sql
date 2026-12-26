-- 只保留已交付子调用的归属，不保存回执或可恢复执行的现场。
CREATE TABLE tool_child_deliveries (
    child_id TEXT PRIMARY KEY NOT NULL,
    marker_reference TEXT NOT NULL REFERENCES history_markers(reference) ON DELETE CASCADE,
    generation_id TEXT NOT NULL
);
CREATE INDEX tool_child_deliveries_marker ON tool_child_deliveries(marker_reference);
