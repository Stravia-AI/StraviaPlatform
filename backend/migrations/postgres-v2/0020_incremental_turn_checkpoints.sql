-- NULL 表示普通节点、根或旧全量帧。逻辑父边仍由 parent_pk 独立维护。
ALTER TABLE turn_nodes
    ADD COLUMN prev_checkpoint_pk BIGINT,
    ADD CONSTRAINT turn_nodes_prev_checkpoint_fk
        FOREIGN KEY (prev_checkpoint_pk, scope_id, kind)
        REFERENCES turn_nodes(node_pk, scope_id, kind) DEFERRABLE INITIALLY DEFERRED,
    ADD CONSTRAINT turn_nodes_prev_checkpoint_valid CHECK (
        prev_checkpoint_pk IS NULL OR
        (is_checkpoint AND parent_pk IS NOT NULL AND prev_checkpoint_pk <> node_pk)
    );

-- 正向跳读走主键；仅为 GC 删除时的外键反查维护窄索引。
CREATE INDEX idx_turn_nodes_prev_checkpoint ON turn_nodes (prev_checkpoint_pk)
    WHERE prev_checkpoint_pk IS NOT NULL;
