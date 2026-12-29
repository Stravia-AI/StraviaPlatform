-- 插件 GC 按头节点反查引用，空头无需索引。
CREATE INDEX idx_vendor_atomic_cells_journal_head
    ON vendor_atomic_cells (journal_head) WHERE journal_head IS NOT NULL;
CREATE INDEX idx_vendor_atomic_checkpoint_cells_journal_head
    ON vendor_atomic_checkpoint_cells (journal_head) WHERE journal_head IS NOT NULL;
CREATE INDEX idx_vendor_atomic_lineages_boundary_head
    ON vendor_atomic_lineages (boundary_head) WHERE boundary_head IS NOT NULL;
CREATE INDEX idx_vendor_atomic_checkpoints_boundary_head
    ON vendor_atomic_checkpoints (boundary_head) WHERE boundary_head IS NOT NULL;

-- Optional hint only: detached parents and v1 imports may have no day.
ALTER TABLE inference_run_observations ADD COLUMN parent_partition_day date;

ALTER TABLE rpm_window_counters SET (fillfactor=75, autovacuum_vacuum_scale_factor=0.01, autovacuum_vacuum_threshold=50);
ALTER TABLE spend_ledgers SET (autovacuum_vacuum_scale_factor=0.01);
