-- 停旧写者和维护器后由 CE 迁移器执行。首段必须是独立的顶层 DO。
-- 每条父 FK 由已验证的同日边接替后单独提交，全部完成才登记版本。
DO $$
DECLARE
    edge record;
    fk record;
    previous_bound text;
    days integer := 0;
    constraint_name text;
BEGIN
    -- 部分切换后不能再以剩余父 FK 推导完整拓扑；即使只差账本也要重验全部边。
    CREATE TEMP VIEW obs_expected_fk AS
    SELECT src::regclass AS src, dst::regclass AS dst,
           CASE WHEN col='sequence' THEN ARRAY['sequence','partition_day'] ELSE ARRAY['partition_day',col] END::name[] AS cols,
           CASE WHEN col='sequence' THEN ARRAY['sequence','partition_day'] ELSE ARRAY['partition_day','id'] END::name[] AS refs
    FROM (VALUES
        ('inference_run_observations','interaction_observations','interaction_id'),
        ('model_turn_observations','interaction_observations','interaction_id'),
        ('model_turn_observations','inference_run_observations','run_id'),
        ('target_attempt_observations','interaction_observations','interaction_id'),
        ('target_attempt_observations','inference_run_observations','run_id'),
        ('target_attempt_observations','model_turn_observations','model_turn_id'),
        ('observation_events','interaction_observations','interaction_id'),
        ('observation_events','inference_run_observations','run_id'),
        ('observation_events','rejected_request_observations','rejection_id'),
        ('observation_event_contents','observation_events','sequence'),
        ('observation_ephemeral_refs','interaction_observations','interaction_id'),
        ('observation_ephemeral_refs','inference_run_observations','run_id'),
        ('observation_tail_sources','interaction_observations','interaction_id'),
        ('observation_tail_sources','inference_run_observations','run_id'),
        ('credential_mapping_reuses','interaction_observations','interaction_id'),
        ('history_search_interactions','interaction_observations','interaction_id'),
        ('history_search_segments','interaction_observations','interaction_id')
    ) AS edges(src,dst,col);

    CREATE TEMP VIEW obs_parent_fk AS
    WITH family AS (SELECT src AS id FROM obs_expected_fk UNION SELECT dst FROM obs_expected_fk)
    SELECT k.conrelid AS src, k.confrelid AS dst, k.conname,
           k.confdeltype='c' AND k.confupdtype='a' AND k.convalidated AND k.conenforced
             AND NOT k.condeferrable AND k.confmatchtype='s' AS supported,
           ARRAY(SELECT a.attname FROM unnest(k.conkey) WITH ORDINALITY u(num,n)
                 JOIN pg_attribute a ON a.attrelid=k.conrelid AND a.attnum=u.num ORDER BY u.n) AS cols,
           ARRAY(SELECT a.attname FROM unnest(k.confkey) WITH ORDINALITY u(num,n)
                 JOIN pg_attribute a ON a.attrelid=k.confrelid AND a.attnum=u.num ORDER BY u.n) AS refs
    FROM pg_constraint k
    WHERE k.contype='f' AND k.conparentid=0 AND k.conrelid IN (SELECT id FROM family)
      AND k.confrelid IN (SELECT id FROM family);
    IF EXISTS (SELECT FROM obs_parent_fk p WHERE NOT p.supported OR NOT EXISTS (
        SELECT FROM obs_expected_fk e WHERE (e.src,e.dst,e.cols,e.refs)=(p.src,p.dst,p.cols,p.refs)
    )) THEN
        RAISE EXCEPTION 'unexpected observation foreign key definition';
    END IF;

    -- 只读目录（不打开所有叶表/索引）。按实际边界配对，列按名字映射，不假定 attnum 相同。
    CREATE TEMP VIEW obs_leaf_fk AS
    WITH leaves AS MATERIALIZED (
        SELECT i.inhparent, i.inhrelid, i.inhdetachpending, pg_get_expr(c.relpartbound,c.oid) AS bounds
        FROM pg_inherits i JOIN pg_class c ON c.oid=i.inhrelid
        WHERE i.inhparent IN (SELECT src FROM obs_expected_fk UNION SELECT dst FROM obs_expected_fk)
    )
    SELECT f.src AS parent_src, f.dst AS parent_dst, s.bounds, s.inhrelid AS src, d.inhrelid AS dst, f.cols, f.refs, k.conname, k.convalidated
    FROM obs_expected_fk f JOIN leaves s ON s.inhparent=f.src
    LEFT JOIN leaves d ON d.inhparent=f.dst AND d.bounds=s.bounds
                       AND NOT d.inhdetachpending AND NOT s.inhdetachpending
    LEFT JOIN pg_constraint k ON k.conrelid=s.inhrelid AND k.confrelid=d.inhrelid
      AND k.contype='f' AND k.conparentid=0 AND k.confdeltype='c' AND k.confupdtype='a'
      AND k.conenforced AND NOT k.condeferrable AND k.confmatchtype='s'
      AND f.cols=ARRAY(SELECT a.attname FROM unnest(k.conkey) WITH ORDINALITY u(num,n)
                       JOIN pg_attribute a ON a.attrelid=k.conrelid AND a.attnum=u.num ORDER BY u.n)
      AND f.refs=ARRAY(SELECT a.attname FROM unnest(k.confkey) WITH ORDINALITY u(num,n)
                       JOIN pg_attribute a ON a.attrelid=k.confrelid AND a.attnum=u.num ORDER BY u.n);

    -- 首次 COMMIT 时 PG 将只读游标物化，随后每四天释放叶表及校验索引锁。
    FOR edge IN SELECT * FROM obs_leaf_fk WHERE convalidated IS NOT TRUE ORDER BY bounds,src,dst LOOP
        IF edge.dst IS NULL THEN
            RAISE EXCEPTION 'missing matching observation partition for %', edge.src::regclass;
        END IF;
        IF previous_bound IS DISTINCT FROM edge.bounds THEN
            IF days = 4 THEN
                COMMIT;
                days := 0;
            END IF;
            previous_bound := edge.bounds;
            days := days + 1;
        END IF;
        constraint_name := edge.conname;
        IF constraint_name IS NULL THEN
            constraint_name := 'fk_obs_' || edge.cols[CASE WHEN edge.cols[1]='sequence' THEN 1 ELSE 2 END];
            EXECUTE format('ALTER TABLE %s ADD CONSTRAINT %I FOREIGN KEY (%s) REFERENCES %s (%s) ON DELETE CASCADE NOT VALID',
                           edge.src::regclass, constraint_name,
                           (SELECT string_agg(quote_ident(c), ',' ORDER BY n) FROM unnest(edge.cols) WITH ORDINALITY u(c,n)), edge.dst::regclass,
                           (SELECT string_agg(quote_ident(c), ',' ORDER BY n) FROM unnest(edge.refs) WITH ORDINALITY u(c,n)));
        END IF;
        EXECUTE format('ALTER TABLE %s VALIDATE CONSTRAINT %I', edge.src::regclass, constraint_name);
    END LOOP;
    COMMIT;

    -- DROP 会递归锁定历史约束和触发器。仅固定本次源/目标分区树，逐条释放对象锁。
    FOR fk IN SELECT * FROM obs_parent_fk ORDER BY src, conname LOOP
        EXECUTE format('LOCK TABLE ONLY %s, ONLY %s IN ACCESS EXCLUSIVE MODE', fk.src::regclass, fk.dst::regclass);
        IF EXISTS (SELECT FROM obs_leaf_fk WHERE parent_src=fk.src AND parent_dst=fk.dst AND cols=fk.cols AND refs=fk.refs AND convalidated IS NOT TRUE) THEN
            RAISE EXCEPTION 'incomplete observation leaf foreign keys for %', fk.conname;
        END IF;
        EXECUTE format('ALTER TABLE %s DROP CONSTRAINT %I', fk.src::regclass, fk.conname);
        COMMIT;
    END LOOP;
END $$;

-- CE_ATOMIC_LEDGER
DO $$
BEGIN
    IF EXISTS (SELECT FROM obs_parent_fk) OR EXISTS (SELECT FROM obs_leaf_fk WHERE convalidated IS NOT TRUE) THEN
        RAISE EXCEPTION 'observation parent foreign keys remain';
    END IF;
    DROP VIEW obs_leaf_fk, obs_parent_fk, obs_expected_fk;
END $$;
