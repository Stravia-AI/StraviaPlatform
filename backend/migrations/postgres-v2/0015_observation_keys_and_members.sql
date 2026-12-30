-- 停写，持分区维护会话锁。准备段独立执行；中断后只允许继续升级，不可恢复写入。
DO $migration$
DECLARE
    leaf record;
    expected bigint;
    mismatch boolean;
    days integer := 0;
    previous_bounds text;
BEGIN
    CREATE TABLE IF NOT EXISTS _stravia_event_keys_build (
        sequence bigint NOT NULL, partition_day date NOT NULL,
        CONSTRAINT observation_event_keys_pkey PRIMARY KEY (sequence, partition_day)
    );
    CREATE TABLE IF NOT EXISTS _stravia_member_index_build (
        partition_day date NOT NULL, id text NOT NULL, root_id text NOT NULL,
        project_id text, principal text NOT NULL, last_active_at timestamptz NOT NULL,
        CONSTRAINT observation_member_index_pkey PRIMARY KEY (partition_day, id)
    );
    CREATE TEMP TABLE observation_build_counts (events boolean NOT NULL, rows bigint NOT NULL);

    CREATE OR REPLACE FUNCTION sync_observation_event_key() RETURNS trigger LANGUAGE plpgsql AS $$
    BEGIN
        IF TG_OP = 'UPDATE' AND (OLD.sequence,OLD.partition_day) = (NEW.sequence,NEW.partition_day) THEN
            RETURN NULL;
        END IF;
        IF TG_OP <> 'INSERT' THEN
            DELETE FROM observation_event_keys WHERE sequence=OLD.sequence AND partition_day=OLD.partition_day;
        END IF;
        IF TG_OP <> 'DELETE' THEN
            INSERT INTO observation_event_keys VALUES (NEW.sequence,NEW.partition_day);
        END IF;
        RETURN NULL;
    END $$;

    CREATE OR REPLACE FUNCTION sync_observation_member() RETURNS trigger LANGUAGE plpgsql AS $$
    BEGIN
        IF TG_OP = 'UPDATE' THEN
            IF (OLD.partition_day,OLD.id,OLD.root_id,OLD.project_id,OLD.principal,OLD.last_active_at)
                IS DISTINCT FROM (NEW.partition_day,NEW.id,NEW.root_id,NEW.project_id,NEW.principal,NEW.last_active_at) THEN
                UPDATE observation_member_index SET partition_day=NEW.partition_day,id=NEW.id,
                    root_id=NEW.root_id,project_id=NEW.project_id,principal=NEW.principal,last_active_at=NEW.last_active_at
                WHERE partition_day=OLD.partition_day AND id=OLD.id;
            END IF;
        ELSIF TG_OP = 'DELETE' THEN
            DELETE FROM observation_member_index WHERE partition_day=OLD.partition_day AND id=OLD.id;
        ELSE
            INSERT INTO observation_member_index VALUES
                (NEW.partition_day,NEW.id,NEW.root_id,NEW.project_id,NEW.principal,NEW.last_active_at);
        END IF;
        RETURN NULL;
    END $$;

    -- 维护器和导入也调用同一个安装入口。已有叶只查目录，避免每轮维护重建触发器。
    CREATE OR REPLACE FUNCTION ensure_observation_projection(parent regclass, child regclass)
    RETURNS void LANGUAGE plpgsql AS $$
    DECLARE
        handler regproc;
    BEGIN
        IF parent='observation_events'::regclass THEN
            handler := 'sync_observation_event_key'::regproc;
        ELSIF parent='interaction_observations'::regclass THEN
            handler := 'sync_observation_member'::regproc;
        ELSE
            RAISE EXCEPTION 'unexpected observation parent %', parent;
        END IF;
        IF NOT EXISTS (SELECT FROM pg_inherits WHERE inhparent=parent AND inhrelid=child AND NOT inhdetachpending) THEN
            RAISE EXCEPTION 'not an active partition: %', child;
        END IF;
        IF NOT EXISTS (SELECT FROM pg_trigger WHERE tgrelid=child AND tgname='observation_projection') THEN
            EXECUTE format('CREATE TRIGGER observation_projection AFTER INSERT OR DELETE OR UPDATE ON %s
                FOR EACH ROW EXECUTE FUNCTION %s()',child,handler);
        END IF;
        -- tgtype 29 = ROW | INSERT | DELETE | UPDATE，不能有 WHEN 或 UPDATE OF 限制。
        IF NOT EXISTS (SELECT FROM pg_trigger WHERE tgrelid=child AND tgname='observation_projection'
            AND tgfoid=handler AND tgtype=29 AND tgenabled='O' AND tgqual IS NULL AND tgattr=''::int2vector) THEN
            RAISE EXCEPTION 'invalid projection trigger on %', child;
        END IF;
    END $$;

    FOR leaf IN
        SELECT p.inhparent AS parent,p.inhrelid AS child,p.inhdetachpending,
               pg_get_expr(c.relpartbound,c.oid) AS bounds, p.inhparent='observation_events'::regclass AS events
        FROM pg_inherits p JOIN pg_class c ON c.oid=p.inhrelid
        WHERE p.inhparent IN ('observation_events'::regclass,'interaction_observations'::regclass)
        ORDER BY bounds, parent
    LOOP
        IF leaf.bounds IS DISTINCT FROM previous_bounds THEN
            IF days=16 THEN
                COMMIT;
                days := 0;
            END IF;
            previous_bounds := leaf.bounds;
            days := days+1;
        END IF;
        PERFORM ensure_observation_projection(leaf.parent,leaf.child);
        IF leaf.events THEN
            EXECUTE format('INSERT INTO _stravia_event_keys_build SELECT sequence,partition_day FROM %s
                ON CONFLICT DO NOTHING',leaf.child::regclass);
            EXECUTE format('SELECT count(*),bool_or(t.sequence IS NULL) FROM %s s
                LEFT JOIN _stravia_event_keys_build t USING (sequence,partition_day)',leaf.child::regclass)
                INTO expected,mismatch;
        ELSE
            EXECUTE format('INSERT INTO _stravia_member_index_build
                SELECT partition_day,id,root_id,project_id,principal,last_active_at FROM %s
                ON CONFLICT DO NOTHING',leaf.child::regclass);
            EXECUTE format('SELECT count(*),bool_or(t.id IS NULL OR
                (s.root_id,s.project_id,s.principal,s.last_active_at) IS DISTINCT FROM
                (t.root_id,t.project_id,t.principal,t.last_active_at)) FROM %s s
                LEFT JOIN _stravia_member_index_build t USING (partition_day,id)',leaf.child::regclass)
                INTO expected,mismatch;
        END IF;
        IF mismatch THEN
            RAISE EXCEPTION 'inconsistent observation projection for %',leaf.child::regclass;
        END IF;
        INSERT INTO observation_build_counts VALUES (leaf.events,expected);
    END LOOP;
END $migration$;

-- CE_ATOMIC_LEDGER
-- 已验证每个事实键及对应值，两侧唯一；总数相等排除反向差集（含孤儿日）。
DO $$ BEGIN
    IF (SELECT count(*) FROM _stravia_event_keys_build) <>
       (SELECT coalesce(sum(rows),0) FROM observation_build_counts WHERE events)
    OR (SELECT count(*) FROM _stravia_member_index_build) <>
       (SELECT coalesce(sum(rows),0) FROM observation_build_counts WHERE NOT events) THEN
        RAISE EXCEPTION 'unexpected rows in observation projections';
    END IF;
END $$;
ALTER TABLE _stravia_event_keys_build RENAME TO observation_event_keys;
ALTER TABLE _stravia_member_index_build RENAME TO observation_member_index;
CREATE INDEX idx_observation_event_keys_day ON observation_event_keys (partition_day);
CREATE INDEX idx_observation_member_root_day ON observation_member_index (root_id,partition_day);
CREATE INDEX idx_observation_member_id ON observation_member_index (id);
CREATE INDEX idx_observation_member_active ON observation_member_index (last_active_at);
DROP TABLE observation_build_counts;
