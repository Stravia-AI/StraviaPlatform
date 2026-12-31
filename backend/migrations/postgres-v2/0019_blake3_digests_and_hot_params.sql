-- 0019 与 CE 账本同事务。非空库必须先由 baseline.rs 持锁校验并生成临时映射；
-- 禁止独立执行 SQL 时把旧 SHA-256 静默当成 BLAKE3。保留原 ID 与所有引用。
ALTER TABLE contents SET (fillfactor=80, autovacuum_vacuum_scale_factor=0.02,
    autovacuum_vacuum_threshold=500, autovacuum_vacuum_cost_limit=1000);
DROP INDEX idx_contents_gc_candidate;
-- 仅历史 Flight Recorder 帧按旧键还原；新写入、判重与正文校验均只使用 digest。
ALTER TABLE contents ADD COLUMN legacy_digest bytea CHECK (octet_length(legacy_digest)=32);
DO $$
DECLARE rewritten bigint;
BEGIN
    IF EXISTS (SELECT FROM contents) THEN
        UPDATE contents c SET legacy_digest=NULLIF(c.digest,m.digest), digest=m.digest FROM pg_temp.stravia_digest_0019 m WHERE c.id=m.id;
        GET DIAGNOSTICS rewritten = ROW_COUNT;
        IF rewritten <> (SELECT count(*) FROM contents) THEN
            RAISE EXCEPTION 'incomplete content digest migration';
        END IF;
    END IF;
END $$;

CREATE INDEX idx_contents_legacy_digest ON contents(legacy_digest) WHERE legacy_digest IS NOT NULL;

-- 规范指纹直接解码。旧调用方也允许不透明会话标识；读写和导入共用同一转换。
CREATE OR REPLACE FUNCTION stravia_prefix_bytes(value text) RETURNS bytea
LANGUAGE sql IMMUTABLE STRICT PARALLEL SAFE AS $$
    SELECT CASE WHEN length(value)=64 AND translate(value,'0123456789abcdefABCDEF','')=''
        THEN decode(value,'hex') ELSE sha256(convert_to(value,'UTF8')) END
$$;
DROP INDEX idx_turn_nodes_created_at;
ALTER TABLE turn_nodes SET (fillfactor=90, autovacuum_vacuum_scale_factor=0.02, autovacuum_vacuum_threshold=500);
ALTER TABLE turn_nodes
    ALTER COLUMN prefix_fingerprint TYPE bytea USING stravia_prefix_bytes(prefix_fingerprint),
    ALTER COLUMN prefix_controls_fingerprint TYPE bytea USING stravia_prefix_bytes(prefix_controls_fingerprint),
    ALTER COLUMN prefix_context_fingerprint TYPE bytea USING stravia_prefix_bytes(prefix_context_fingerprint),
    ADD CHECK (octet_length(prefix_fingerprint)=32),
    ADD CHECK (octet_length(prefix_controls_fingerprint)=32),
    ADD CHECK (octet_length(prefix_context_fingerprint)=32);

DO $$
DECLARE leaf regclass;
BEGIN
    FOR leaf IN SELECT relid FROM pg_partition_tree('observation_events') WHERE isleaf LOOP
        EXECUTE format('ALTER TABLE %s SET (fillfactor=95, autovacuum_vacuum_insert_scale_factor=0.05)', leaf);
    END LOOP;
END $$;
CREATE INDEX idx_vendor_atomic_checkpoints_admission ON vendor_atomic_checkpoints (principal, admission_id);
ALTER TABLE vendor_atomic_checkpoints SET (fillfactor=80, autovacuum_vacuum_scale_factor=0.02, autovacuum_vacuum_threshold=50);
ALTER TABLE vendor_atomic_lineages SET (fillfactor=80, autovacuum_vacuum_scale_factor=0.02, autovacuum_vacuum_threshold=50);
ALTER TABLE vendor_atomic_cells SET (fillfactor=80, autovacuum_vacuum_scale_factor=0.02, autovacuum_vacuum_threshold=50);
ALTER TABLE vendor_atomic_checkpoint_cells SET (autovacuum_vacuum_scale_factor=0.02, autovacuum_vacuum_threshold=50);
ALTER TABLE prompt_admissions SET (autovacuum_vacuum_scale_factor=0.02, autovacuum_vacuum_threshold=500);
ALTER TABLE provider_allowance_latest SET (fillfactor=70, autovacuum_vacuum_scale_factor=0.01, autovacuum_vacuum_threshold=50);
ALTER TABLE history_marker_contents SET (autovacuum_vacuum_scale_factor=0.05, autovacuum_vacuum_threshold=200);
ALTER TABLE turn_node_markers SET (autovacuum_vacuum_scale_factor=0.05, autovacuum_vacuum_threshold=200);

ALTER TABLE stats_rollup_outbox SET (fillfactor=80, autovacuum_vacuum_scale_factor=0.01,
    autovacuum_vacuum_threshold=50, autovacuum_vacuum_cost_limit=1000);
ALTER TABLE stats_rollup_outbox ADD COLUMN dead boolean NOT NULL DEFAULT false, ADD COLUMN retry_at timestamptz;
-- 旧 CLAIM 以键是否存在判断死信，而不是其布尔值。
UPDATE stats_rollup_outbox SET dead=payload ? '_dead', retry_at=(payload->>'_retry_at')::timestamptz,
    payload=payload-'_dead'-'_retry_at' WHERE payload ?| ARRAY['_dead','_retry_at'];
CREATE INDEX idx_stats_rollup_outbox_live ON stats_rollup_outbox(id) WHERE NOT dead;
