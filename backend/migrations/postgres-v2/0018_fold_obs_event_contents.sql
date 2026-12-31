-- 停写且持有迁移、分区维护会话锁。每 16 个日叶提交一次；重跑时重新比对。
-- 只移动既有引用，不推进 commit_xid，保持历史分词消费水位。
DO $fold$
DECLARE
    leaf regclass;
    refs regclass;
    idx text;
    n integer := 0;
BEGIN
    ALTER TABLE observation_events
        ADD COLUMN IF NOT EXISTS content_ids bigint[],
        ADD COLUMN IF NOT EXISTS tool_ids text[],
        ADD COLUMN IF NOT EXISTS tool_is_errors boolean[];
    IF NOT EXISTS (SELECT FROM pg_constraint WHERE conrelid='observation_events'::regclass
                   AND conname='obs_events_content_arrays_chk') THEN
        ALTER TABLE observation_events ADD CONSTRAINT obs_events_content_arrays_chk CHECK (
            (content_ids IS NULL OR cardinality(content_ids)>0)
            AND (tool_ids IS NULL)=(tool_is_errors IS NULL)
            AND (tool_ids IS NULL OR (content_ids IS NOT NULL
                AND cardinality(tool_ids)=cardinality(content_ids)
                AND cardinality(tool_is_errors)=cardinality(content_ids)))
        ) NOT VALID;
    END IF;
    CREATE INDEX IF NOT EXISTS idx_observation_events_tool_ids
        ON ONLY observation_events USING gin (tool_ids) WITH (fastupdate = off)
        WHERE tool_ids IS NOT NULL;
    COMMIT;

    FOR leaf, refs, idx IN
        SELECT e.oid::regclass, r.oid::regclass, e.relname || '_tool_ids_idx'
        FROM pg_class e JOIN pg_inherits i ON i.inhrelid=e.oid
        LEFT JOIN pg_class r ON r.relnamespace=e.relnamespace
            AND r.relname=replace(e.relname,'observation_events_', 'observation_event_contents_')
            AND EXISTS (SELECT FROM pg_inherits WHERE inhparent='observation_event_contents'::regclass AND inhrelid=r.oid)
        WHERE i.inhparent='observation_events'::regclass ORDER BY e.relname
    LOOP
        IF refs IS NOT NULL THEN
            EXECUTE format($sql$
                UPDATE %s e SET content_ids=a.ids, tool_ids=a.tools, tool_is_errors=a.errors
                FROM (SELECT sequence, partition_day, array_agg(content_id ORDER BY ordinal) ids,
                    CASE WHEN bool_or(tool_id IS NOT NULL) THEN array_agg(tool_id ORDER BY ordinal) END tools,
                    CASE WHEN bool_or(tool_id IS NOT NULL) THEN array_agg(is_error ORDER BY ordinal) END errors
                    FROM %s GROUP BY partition_day,sequence) a
                WHERE (e.partition_day,e.sequence)=(a.partition_day,a.sequence)
                  AND (e.content_ids,e.tool_ids,e.tool_is_errors) IS DISTINCT FROM (a.ids,a.tools,a.errors)
            $sql$,leaf,refs);
        END IF;
        IF NOT EXISTS (SELECT FROM pg_inherits h JOIN pg_index x ON x.indexrelid=h.inhrelid
            WHERE h.inhparent='idx_observation_events_tool_ids'::regclass AND x.indrelid=leaf) THEN
            EXECUTE format('CREATE INDEX %I ON %s USING gin (tool_ids) WITH (fastupdate = off) WHERE tool_ids IS NOT NULL',idx,leaf);
            EXECUTE format('ALTER INDEX idx_observation_events_tool_ids ATTACH PARTITION %I',idx);
        END IF;
        n := n+1;
        IF n%16=0 THEN COMMIT; END IF;
    END LOOP;
END $fold$;

-- CE_ATOMIC_LEDGER
DO $verify$
BEGIN
    IF NOT (SELECT indisvalid FROM pg_index WHERE indexrelid='idx_observation_events_tool_ids'::regclass) THEN
        RAISE EXCEPTION 'incomplete observation tool index';
    END IF;
    -- 对称比较，包括缺叶、多余引用、ordinal 缺口与 NULL 工具字段。
    IF EXISTS (
        SELECT FROM observation_event_contents r FULL JOIN (
            SELECT partition_day,sequence,t.ord-1 AS ordinal,t.content_id,t.tool_id,t.is_error
            FROM observation_events e CROSS JOIN LATERAL
                unnest(e.content_ids,e.tool_ids,e.tool_is_errors) WITH ORDINALITY t(content_id,tool_id,is_error,ord)
            WHERE e.content_ids IS NOT NULL
        ) a USING (partition_day,sequence,ordinal)
        WHERE (r.content_id,r.tool_id,r.is_error) IS DISTINCT FROM (a.content_id,a.tool_id,a.is_error)
    ) THEN RAISE EXCEPTION 'observation content reference mismatch'; END IF;
END $verify$;
ALTER TABLE observation_events VALIDATE CONSTRAINT obs_events_content_arrays_chk;
DROP TABLE observation_event_contents;
