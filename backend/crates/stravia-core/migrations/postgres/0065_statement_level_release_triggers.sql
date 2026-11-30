-- 将 0040 的 7 个引用释放触发器从行级（FOR EACH ROW）升级为语句级（FOR EACH STATEMENT），
-- 消除 PostgreSQL MVCC 批量删除同一引用时的 O(N^2) 死元组索引扫描，同时按确定主键顺序
-- 加 FOR NO KEY UPDATE 锁以保留并发回收协议并避免多行锁序死锁。

DROP TRIGGER IF EXISTS turn_nodes_release_parent ON turn_nodes;
CREATE OR REPLACE FUNCTION turn_nodes_release_parent() RETURNS trigger
    LANGUAGE plpgsql
    AS $$
BEGIN
    IF NOT EXISTS (SELECT 1 FROM old_rows WHERE parent_pk IS NOT NULL) THEN
        RETURN NULL;
    END IF;
    PERFORM 1
    FROM turn_nodes p
    WHERE p.node_pk IN (
        SELECT DISTINCT parent_pk FROM old_rows WHERE parent_pk IS NOT NULL
    )
    ORDER BY p.node_pk
    FOR NO KEY UPDATE;

    INSERT INTO turn_node_gc(node_pk)
    SELECT p.node_pk
    FROM turn_nodes p
    WHERE p.node_pk IN (
        SELECT DISTINCT parent_pk FROM old_rows WHERE parent_pk IS NOT NULL
    )
      AND NOT EXISTS (
          SELECT 1 FROM turn_nodes c WHERE c.parent_pk = p.node_pk
      )
    ON CONFLICT (node_pk) DO NOTHING;
    RETURN NULL;
END $$;
CREATE TRIGGER turn_nodes_release_parent AFTER DELETE ON turn_nodes
    REFERENCING OLD TABLE AS old_rows
    FOR EACH STATEMENT EXECUTE FUNCTION turn_nodes_release_parent();

DROP TRIGGER IF EXISTS turn_node_markers_release ON turn_node_markers;
CREATE OR REPLACE FUNCTION turn_node_markers_release() RETURNS trigger
    LANGUAGE plpgsql
    AS $$
BEGIN
    IF NOT EXISTS (SELECT 1 FROM old_rows) THEN
        RETURN NULL;
    END IF;
    PERFORM 1
    FROM history_markers m
    WHERE m.reference IN (SELECT DISTINCT reference FROM old_rows)
    ORDER BY m.reference
    FOR NO KEY UPDATE;

    INSERT INTO history_marker_gc(reference)
    SELECT m.reference
    FROM history_markers m
    WHERE m.reference IN (SELECT DISTINCT reference FROM old_rows)
      AND NOT EXISTS (
          SELECT 1 FROM turn_node_markers r WHERE r.reference = m.reference
      )
    ON CONFLICT (reference) DO NOTHING;
    RETURN NULL;
END $$;
CREATE TRIGGER turn_node_markers_release AFTER DELETE ON turn_node_markers
    REFERENCING OLD TABLE AS old_rows
    FOR EACH STATEMENT EXECUTE FUNCTION turn_node_markers_release();

DROP TRIGGER IF EXISTS turn_node_redaction_mappings_release ON turn_node_redaction_mappings;
CREATE OR REPLACE FUNCTION turn_node_redaction_mappings_release() RETURNS trigger
    LANGUAGE plpgsql
    AS $$
BEGIN
    IF NOT EXISTS (SELECT 1 FROM old_rows) THEN
        RETURN NULL;
    END IF;
    PERFORM 1
    FROM reversible_redaction_mappings m
    WHERE m.reference IN (SELECT DISTINCT reference FROM old_rows)
    ORDER BY m.reference
    FOR NO KEY UPDATE;

    INSERT INTO redaction_mapping_gc(reference)
    SELECT m.reference
    FROM reversible_redaction_mappings m
    WHERE m.reference IN (SELECT DISTINCT reference FROM old_rows)
      AND NOT EXISTS (
          SELECT 1 FROM turn_node_redaction_mappings r WHERE r.reference = m.reference
      )
    ON CONFLICT (reference) DO NOTHING;
    RETURN NULL;
END $$;
CREATE TRIGGER turn_node_redaction_mappings_release AFTER DELETE ON turn_node_redaction_mappings
    REFERENCING OLD TABLE AS old_rows
    FOR EACH STATEMENT EXECUTE FUNCTION turn_node_redaction_mappings_release();

DROP TRIGGER IF EXISTS turn_node_compactions_release ON turn_node_compactions;
CREATE OR REPLACE FUNCTION turn_node_compactions_release() RETURNS trigger
    LANGUAGE plpgsql
    AS $$
BEGIN
    IF NOT EXISTS (SELECT 1 FROM old_rows) THEN
        RETURN NULL;
    END IF;
    PERFORM 1
    FROM native_compactions c
    WHERE c.id IN (SELECT DISTINCT record_id FROM old_rows)
    ORDER BY c.id
    FOR NO KEY UPDATE;

    INSERT INTO native_compaction_gc(record_id)
    SELECT c.id
    FROM native_compactions c
    WHERE c.id IN (SELECT DISTINCT record_id FROM old_rows)
      AND NOT EXISTS (
          SELECT 1 FROM turn_node_compactions r WHERE r.record_id = c.id
      )
    ON CONFLICT (record_id) DO NOTHING;
    RETURN NULL;
END $$;
CREATE TRIGGER turn_node_compactions_release AFTER DELETE ON turn_node_compactions
    REFERENCING OLD TABLE AS old_rows
    FOR EACH STATEMENT EXECUTE FUNCTION turn_node_compactions_release();

DROP TRIGGER IF EXISTS native_compaction_sources_release ON native_compaction_sources;
CREATE OR REPLACE FUNCTION native_compaction_sources_release() RETURNS trigger
    LANGUAGE plpgsql
    AS $$
BEGIN
    IF NOT EXISTS (SELECT 1 FROM old_rows WHERE source_id <> record_id) THEN
        RETURN NULL;
    END IF;
    PERFORM 1
    FROM native_compactions c
    WHERE c.id IN (
        SELECT DISTINCT source_id FROM old_rows WHERE source_id <> record_id
    )
    ORDER BY c.id
    FOR NO KEY UPDATE;

    INSERT INTO native_compaction_gc(record_id)
    SELECT c.id
    FROM native_compactions c
    WHERE c.id IN (
        SELECT DISTINCT source_id FROM old_rows WHERE source_id <> record_id
    )
      AND NOT EXISTS (
          SELECT 1 FROM native_compaction_sources r WHERE r.source_id = c.id
      )
    ON CONFLICT (record_id) DO NOTHING;
    RETURN NULL;
END $$;
CREATE TRIGGER native_compaction_sources_release AFTER DELETE ON native_compaction_sources
    REFERENCING OLD TABLE AS old_rows
    FOR EACH STATEMENT EXECUTE FUNCTION native_compaction_sources_release();

DROP TRIGGER IF EXISTS native_compactions_release_source_node ON native_compactions;
CREATE OR REPLACE FUNCTION native_compactions_release_source_node() RETURNS trigger
    LANGUAGE plpgsql
    AS $$
BEGIN
    IF NOT EXISTS (SELECT 1 FROM old_rows WHERE source_generation_id IS NOT NULL) THEN
        RETURN NULL;
    END IF;
    PERFORM 1
    FROM turn_nodes n
    WHERE n.id IN (
        SELECT DISTINCT source_generation_id
        FROM old_rows
        WHERE source_generation_id IS NOT NULL
    )
    ORDER BY n.node_pk
    FOR NO KEY UPDATE;

    INSERT INTO turn_node_gc(node_pk)
    SELECT n.node_pk
    FROM turn_nodes n
    WHERE n.id IN (
        SELECT DISTINCT source_generation_id
        FROM old_rows
        WHERE source_generation_id IS NOT NULL
    )
      AND NOT EXISTS (
          SELECT 1 FROM native_compactions c WHERE c.source_generation_id = n.id
      )
    ON CONFLICT (node_pk) DO NOTHING;
    RETURN NULL;
END $$;
CREATE TRIGGER native_compactions_release_source_node AFTER DELETE ON native_compactions
    REFERENCING OLD TABLE AS old_rows
    FOR EACH STATEMENT EXECUTE FUNCTION native_compactions_release_source_node();

DROP TRIGGER IF EXISTS public_tool_executions_release_marker ON public_tool_executions;
CREATE OR REPLACE FUNCTION public_tool_executions_release_marker() RETURNS trigger
    LANGUAGE plpgsql
    AS $$
BEGIN
    IF NOT EXISTS (SELECT 1 FROM old_rows) THEN
        RETURN NULL;
    END IF;
    PERFORM 1
    FROM history_markers m
    WHERE m.reference IN (SELECT DISTINCT marker_reference FROM old_rows)
    ORDER BY m.reference
    FOR NO KEY UPDATE;

    INSERT INTO history_marker_gc(reference)
    SELECT m.reference
    FROM history_markers m
    WHERE m.reference IN (SELECT DISTINCT marker_reference FROM old_rows)
    ON CONFLICT (reference) DO NOTHING;
    RETURN NULL;
END $$;
CREATE TRIGGER public_tool_executions_release_marker AFTER DELETE ON public_tool_executions
    REFERENCING OLD TABLE AS old_rows
    FOR EACH STATEMENT EXECUTE FUNCTION public_tool_executions_release_marker();
