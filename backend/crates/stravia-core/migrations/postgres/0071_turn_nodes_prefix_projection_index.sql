CREATE INDEX turn_nodes_prefix_projection_idx
    ON turn_nodes(
        scope_id,
        kind,
        prefix_projection_version,
        prefix_controls_fingerprint,
        prefix_context_fingerprint,
        prefix_item_count DESC,
        prefix_completed_at DESC,
        id DESC
    )
    WHERE prefix_projection_version IS NOT NULL
      AND prefix_controls_fingerprint IS NOT NULL
      AND prefix_context_fingerprint IS NOT NULL;
