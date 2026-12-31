-- 0015 后新增 16 个有数据的日叶；故意逆序插入，校验按 ordinal 而非物理顺序回填。
DO $$
DECLARE
    d date;
    parent text;
BEGIN
    FOR d IN SELECT current_date+n FROM generate_series(20,35) n LOOP
        FOREACH parent IN ARRAY ARRAY['observation_events','observation_event_contents'] LOOP
            EXECUTE format('CREATE TABLE %I PARTITION OF %I FOR VALUES FROM (%L) TO (%L)',
                parent||'_p'||to_char(d,'YYYYMMDD'),parent,d,d+1);
        END LOOP;
        INSERT INTO observation_events(partition_day,occurred_at,kind) VALUES(d,now(),'client_tool_result');
    END LOOP;
END $$;
WITH scope AS (INSERT INTO content_scopes(principal) VALUES('api-key:upgrade') RETURNING id)
INSERT INTO contents(scope_id,digest,format,raw_len,body)
SELECT id,sha256(b),0,1,b FROM scope CROSS JOIN unnest(ARRAY['a'::bytea,'b'::bytea]) b;
INSERT INTO observation_event_contents(partition_day,sequence,ordinal,content_id,tool_id,is_error)
SELECT partition_day,sequence,n,id,CASE n WHEN 0 THEN 'first' ELSE 'second' END,n=1
FROM observation_events CROSS JOIN (SELECT id,row_number() OVER (ORDER BY id)-1 AS n FROM contents) t
ORDER BY sequence,n DESC;
CREATE TABLE event_snapshot AS SELECT partition_day,sequence,xid8send(commit_xid) xid,
    array_agg(content_id ORDER BY ordinal) ids FROM observation_events JOIN observation_event_contents
    USING(partition_day,sequence) GROUP BY partition_day,sequence,commit_xid;
