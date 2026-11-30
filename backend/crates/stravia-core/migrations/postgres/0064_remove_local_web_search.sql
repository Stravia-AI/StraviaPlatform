-- Retire the removed Local multi-round Web Search backend and its turn/time budget fields.
-- Legacy local bindings are disabled and cleared so persisted configs deserialize cleanly;
-- existing External Route bindings are preserved with obsolete budget fields stripped.
UPDATE settings
SET value = (
        jsonb_set(
            jsonb_set(value::jsonb, '{enabled}', 'false'::jsonb, true),
            '{backend}',
            'null'::jsonb,
            true
        ) - 'max_turns' - 'total_time_seconds'
    )::text
WHERE name = 'web_search_config'
  AND pg_input_is_valid(value, 'jsonb')
  AND jsonb_typeof(value::jsonb) = 'object'
  AND value::jsonb #>> '{backend,kind}' = 'local';

UPDATE settings
SET value = (value::jsonb - 'max_turns' - 'total_time_seconds')::text
WHERE name = 'web_search_config'
  AND pg_input_is_valid(value, 'jsonb')
  AND jsonb_typeof(value::jsonb) = 'object'
  AND (value::jsonb ? 'max_turns' OR value::jsonb ? 'total_time_seconds');
