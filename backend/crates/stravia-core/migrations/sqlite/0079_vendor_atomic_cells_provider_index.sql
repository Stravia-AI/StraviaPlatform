-- 覆盖 providers(id) ON DELETE CASCADE 级联删除，避免删 Provider 时全表扫描 vendor_atomic_cells 阻塞 SQLite 写门。
CREATE INDEX IF NOT EXISTS vendor_atomic_cells_provider_idx
    ON vendor_atomic_cells(provider_id);
