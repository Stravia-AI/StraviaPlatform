-- 停写。先核验旧表的完整、有序、零基引用，再与迁移账本一起原子删除。
DO $$
BEGIN
    IF to_regclass('turn_node_contents') IS NOT NULL THEN
        LOCK TABLE turn_node_contents, turn_nodes IN ACCESS EXCLUSIVE MODE;
        IF EXISTS (
            SELECT FROM (
                SELECT node_pk, count(*) AS links, max(ordinal) AS last_ordinal,
                       array_agg(content_id ORDER BY ordinal) AS ids
                FROM turn_node_contents GROUP BY node_pk
            ) r LEFT JOIN turn_nodes n USING (node_pk)
            WHERE r.links <> r.last_ordinal + 1 OR n.content_ids IS DISTINCT FROM r.ids
        ) THEN
            RAISE EXCEPTION 'incomplete turn content array backfill';
        END IF;
        DROP TABLE turn_node_contents;
        ALTER TABLE contents DROP CONSTRAINT contents_scope_id_id_key;
        ALTER TABLE turn_nodes DROP CONSTRAINT turn_nodes_node_pk_scope_id_key;
    END IF;
END $$;
