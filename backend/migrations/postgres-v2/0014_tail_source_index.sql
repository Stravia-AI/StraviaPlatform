-- 停写并持有分区维护锁。准备段为独立的顶层 DO；中断后复用未发布的表。
-- 项目在 Interaction 入场时固定。回填不使用数据库墙钟过滤历史来源。
DO $$
DECLARE
    leaf record;
    days integer := 0;
    expected bigint;
    mismatch boolean;
BEGIN
    CREATE TABLE IF NOT EXISTS _stravia_tail_source_build (
        partition_day       DATE        NOT NULL,
        run_id              TEXT        NOT NULL,
        interaction_id      TEXT        NOT NULL,
        principal           TEXT        NOT NULL,
        project_id          TEXT,
        last_unit_hash      TEXT        NOT NULL,
        generation_node_id  TEXT,
        expires_at          TIMESTAMPTZ NOT NULL,
        CONSTRAINT observation_tail_source_index_pkey PRIMARY KEY (partition_day, run_id)
    );
    CREATE TEMP TABLE tail_source_counts (rows bigint NOT NULL);

    -- 按真实分区边界而非表名配对；直接访问叶子，不让通用计划打开所有历史索引。
    FOR leaf IN
        WITH leaves AS MATERIALIZED (
            SELECT p.inhparent, p.inhrelid, pg_get_expr(c.relpartbound,c.oid) AS bounds
            FROM pg_inherits p JOIN pg_class c ON c.oid=p.inhrelid
            WHERE p.inhparent IN ('observation_tail_sources'::regclass, 'interaction_observations'::regclass)
              AND NOT p.inhdetachpending
        )
        SELECT s.inhrelid AS src, i.inhrelid AS owner
        FROM leaves s LEFT JOIN leaves i ON i.bounds=s.bounds AND i.inhparent='interaction_observations'::regclass
        WHERE s.inhparent='observation_tail_sources'::regclass ORDER BY s.bounds
    LOOP
        IF leaf.owner IS NULL THEN
            RAISE EXCEPTION 'missing interaction partition for %', leaf.src::regclass;
        END IF;
        EXECUTE format('INSERT INTO _stravia_tail_source_build
            (partition_day,run_id,interaction_id,principal,project_id,last_unit_hash,generation_node_id,expires_at)
            SELECT s.partition_day,s.run_id,s.interaction_id,s.principal,i.project_id,
                   s.last_unit_hash,s.generation_node_id,s.expires_at
            FROM %s s JOIN %s i ON i.partition_day=s.partition_day AND i.id=s.interaction_id
            ON CONFLICT (partition_day,run_id) DO NOTHING', leaf.src::regclass, leaf.owner::regclass);
        -- 续跑时不能只看行数，已有键也必须与同日来源和归属完全一致。
        EXECUTE format('SELECT count(*),bool_or(i.id IS NULL OR t.run_id IS NULL OR
            (s.interaction_id,s.principal,i.project_id,s.last_unit_hash,s.generation_node_id,s.expires_at)
            IS DISTINCT FROM (t.interaction_id,t.principal,t.project_id,t.last_unit_hash,t.generation_node_id,t.expires_at))
            FROM %s s LEFT JOIN %s i ON i.partition_day=s.partition_day AND i.id=s.interaction_id
            LEFT JOIN _stravia_tail_source_build t ON t.partition_day=s.partition_day AND t.run_id=s.run_id',
            leaf.src::regclass, leaf.owner::regclass) INTO expected,mismatch;
        IF mismatch THEN
            RAISE EXCEPTION 'inconsistent tail projection for %', leaf.src::regclass;
        END IF;
        INSERT INTO tail_source_counts VALUES (expected);
        days := days + 1;
        IF days % 16 = 0 THEN
            COMMIT;
        END IF;
    END LOOP;
END $$;

-- CE_ATOMIC_LEDGER
-- 每个来源键都已核对，最终总数排除多余行（包括孤儿日）。发布与登记版本原子提交。
DO $$ BEGIN
    IF (SELECT count(*) FROM _stravia_tail_source_build) <> (SELECT coalesce(sum(rows),0) FROM tail_source_counts) THEN
        RAISE EXCEPTION 'unexpected rows in tail projection';
    END IF;
END $$;
ALTER TABLE _stravia_tail_source_build RENAME TO observation_tail_source_index;
CREATE INDEX idx_observation_tail_source_index_hash
    ON observation_tail_source_index (principal, last_unit_hash, expires_at DESC);
DROP TABLE tail_source_counts;
