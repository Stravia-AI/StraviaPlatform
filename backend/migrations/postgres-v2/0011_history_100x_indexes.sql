-- 合流顺序：perf-integration 0009、e07v2 0010 之后；不修改既有迁移。
-- partition_day 是交互分区日，不能替代段时间；全局 Merge Append 按命中时间早停。
CREATE INDEX idx_history_search_segments_recent
    ON history_search_segments (occurred_at DESC);
