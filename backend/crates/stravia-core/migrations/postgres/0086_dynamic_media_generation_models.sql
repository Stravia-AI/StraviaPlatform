-- 生成工具自动发现 Route，持久化配置只保留各类型启停，不再保存模型绑定。
-- 纯数据转换与 SQLx 完成标记在同一事务提交，不读取或改写 Route。
UPDATE settings
SET value = jsonb_build_object(
    'image', jsonb_build_object('enabled', COALESCE(value::jsonb #> '{image,enabled}', value::jsonb -> 'enabled', 'false'::jsonb)),
    'speech', jsonb_build_object('enabled', COALESCE(value::jsonb #> '{speech,enabled}', 'false'::jsonb))
)::text
WHERE name = 'media_generation_config';

UPDATE projects
SET feature_overrides_json = jsonb_set(
    feature_overrides_json,
    '{media_generation,image,config}',
    jsonb_build_object('enabled', COALESCE(feature_overrides_json #> '{media_generation,image,config,enabled}', 'false'::jsonb))
)
WHERE feature_overrides_json #>> '{media_generation,image,mode}' = 'override';

UPDATE projects
SET feature_overrides_json = jsonb_set(
    feature_overrides_json,
    '{media_generation,speech,config}',
    jsonb_build_object('enabled', COALESCE(feature_overrides_json #> '{media_generation,speech,config,enabled}', 'false'::jsonb))
)
WHERE feature_overrides_json #>> '{media_generation,speech,mode}' = 'override';
