-- 0107 旧写者须先排空。保留所有原始行及关联，不再根据工具发布修改计数。
CREATE TABLE instance_window_counts (
    instance_id TEXT NOT NULL,
    started_at_ms BIGINT NOT NULL,
    cumulative BIGINT NOT NULL CHECK (cumulative > 0),
    PRIMARY KEY (instance_id, started_at_ms)
);

-- 所有尚存的受理记录均计入，按原始毫秒分组。过期前缀由运行期窗口扣除。
INSERT INTO instance_window_counts(instance_id, started_at_ms, cumulative)
SELECT instance_id, started_at_ms,
       CAST(SUM(COUNT(*)) OVER (PARTITION BY instance_id ORDER BY started_at_ms ROWS UNBOUNDED PRECEDING) AS BIGINT)
FROM instance_window_requests
GROUP BY instance_id, started_at_ms;

CREATE UNIQUE INDEX instance_window_sequence ON instance_window_counts(instance_id, cumulative);
DROP TRIGGER instance_window_publication ON history_markers;
DROP FUNCTION charge_instance_window_publication();
