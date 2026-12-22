-- 仅保存准入、回执及恢复所需的不透明标识，不从历史观测反推。
CREATE TABLE instance_window_clock (
    instance_id TEXT PRIMARY KEY NOT NULL,
    last_at_ms BIGINT NOT NULL
);
CREATE TABLE instance_window_requests (
    operation_id TEXT PRIMARY KEY NOT NULL,
    instance_id TEXT NOT NULL,
    generation TEXT NOT NULL,
    started_at_ms BIGINT NOT NULL,
    expires_at_ms BIGINT NOT NULL CHECK (expires_at_ms = started_at_ms + 86400000),
    state TEXT NOT NULL CHECK (state IN ('dispatched', 'charged', 'review')),
    evidence TEXT
);
CREATE INDEX instance_window_expiry ON instance_window_requests(instance_id, expires_at_ms);

-- 同一根可并发派发多个工具；公开结果与计次必须在同一笔事务内提交。
CREATE TABLE instance_window_publications (
    marker_reference TEXT PRIMARY KEY NOT NULL,
    operation_id TEXT NOT NULL REFERENCES instance_window_requests(operation_id) ON DELETE CASCADE
);
CREATE INDEX instance_window_operation ON instance_window_publications(operation_id);
CREATE FUNCTION charge_instance_window_publication() RETURNS TRIGGER LANGUAGE plpgsql AS $$
BEGIN
    UPDATE instance_window_requests SET state = 'charged', evidence = NEW.reference
    WHERE operation_id = (SELECT operation_id FROM instance_window_publications WHERE marker_reference = NEW.reference)
      AND state <> 'charged';
    RETURN NEW;
END;
$$;
CREATE TRIGGER instance_window_publication AFTER UPDATE OF execution_state ON history_markers
FOR EACH ROW WHEN (NEW.execution_state = 'completed' AND OLD.execution_state IN ('pending', 'running'))
EXECUTE FUNCTION charge_instance_window_publication();
