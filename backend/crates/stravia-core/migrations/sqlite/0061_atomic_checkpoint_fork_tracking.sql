-- 记录原子状态 checkpoint 分叉次数与 lineage 是否属于分叉支路，供插件识别 rewind/fork。
ALTER TABLE vendor_atomic_checkpoints ADD COLUMN fork_count BIGINT NOT NULL DEFAULT 0;
ALTER TABLE vendor_atomic_lineages ADD COLUMN branched BOOLEAN NOT NULL DEFAULT FALSE;
