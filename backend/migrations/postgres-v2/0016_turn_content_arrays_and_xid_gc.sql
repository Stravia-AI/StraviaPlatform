-- 停写并持维护会话锁；中断后只允许继续升级。NULL 是尚未完成的批次标记。
DO $migration$
DECLARE
    high_pk bigint;
    last_pk bigint;
BEGIN
    ALTER TABLE turn_nodes
        ADD COLUMN IF NOT EXISTS content_ids bigint[],
        ADD COLUMN IF NOT EXISTS created_xid xid8 NOT NULL DEFAULT pg_current_xact_id(),
        ADD COLUMN IF NOT EXISTS is_checkpoint boolean NOT NULL DEFAULT false;
    ALTER TABLE contents
        ADD COLUMN IF NOT EXISTS created_xid xid8 NOT NULL DEFAULT pg_current_xact_id(),
        ADD COLUMN IF NOT EXISTS gc_mark_xid xid8;
    CREATE TABLE IF NOT EXISTS content_gc_dirty_scopes (
        scope_id bigint PRIMARY KEY,
        marked_at timestamptz NOT NULL DEFAULT clock_timestamp()
    );
    COMMIT;
    LOOP
        SELECT max(node_pk) INTO high_pk FROM (
            SELECT node_pk FROM turn_nodes
            WHERE (last_pk IS NULL OR node_pk > last_pk) AND content_ids IS NULL
            ORDER BY node_pk LIMIT 1024
        ) batch;
        EXIT WHEN high_pk IS NULL;
        UPDATE turn_nodes n SET content_ids = ARRAY(
            SELECT r.content_id FROM turn_node_contents r
            WHERE r.node_pk = n.node_pk ORDER BY r.ordinal
        ), is_checkpoint = n.parent_pk IS NULL
        WHERE (last_pk IS NULL OR n.node_pk > last_pk) AND n.node_pk <= high_pk
          AND n.content_ids IS NULL;
        last_pk := high_pk;
        COMMIT;
    END LOOP;
END $migration$;

-- CE_ATOMIC_LEDGER
ALTER TABLE turn_nodes ALTER COLUMN content_ids SET NOT NULL,
    ALTER COLUMN content_ids SET DEFAULT '{}';
-- PG18 没有 xid8 的 BRIN 操作符类。numeric 精确保留无符号 64 位顺序。
CREATE INDEX IF NOT EXISTS idx_turn_nodes_created_xid ON turn_nodes
    USING brin (((created_xid::text)::numeric)) WITH (pages_per_range = 32, autosummarize = on);
