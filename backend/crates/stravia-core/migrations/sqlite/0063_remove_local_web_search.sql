-- Retire the removed Local multi-round Web Search backend and its turn/time budget fields.
-- Legacy local bindings are disabled and cleared so persisted configs deserialize cleanly;
-- existing External Route bindings are preserved with obsolete budget fields stripped.
UPDATE settings
SET value = json_remove(
        json_set(value, '$.enabled', json('false'), '$.backend', json('null')),
        '$.max_turns',
        '$.total_time_seconds'
    )
WHERE name = 'web_search_config'
  AND json_valid(value)
  AND json_type(value) = 'object'
  AND json_extract(value, '$.backend.kind') = 'local';

UPDATE settings
SET value = json_remove(value, '$.max_turns', '$.total_time_seconds')
WHERE name = 'web_search_config'
  AND json_valid(value)
  AND json_type(value) = 'object'
  AND (
      json_type(value, '$.max_turns') IS NOT NULL
      OR json_type(value, '$.total_time_seconds') IS NOT NULL
  );
