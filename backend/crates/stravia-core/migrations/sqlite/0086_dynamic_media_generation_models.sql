-- 生成工具自动发现 Route，持久化配置只保留各类型启停，不再保存模型绑定。
-- 纯数据转换与 SQLx 完成标记在同一事务提交，不读取或改写 Route。
UPDATE settings
SET value = json_object(
    'image', json_object('enabled', json(CASE
        WHEN COALESCE(json_extract(value, '$.image.enabled'), json_extract(value, '$.enabled'), 0) THEN 'true' ELSE 'false' END)),
    'speech', json_object('enabled', json(CASE
        WHEN COALESCE(json_extract(value, '$.speech.enabled'), 0) THEN 'true' ELSE 'false' END))
)
WHERE name = 'media_generation_config';

UPDATE projects
SET feature_overrides_json = json_set(
    feature_overrides_json,
    '$.media_generation.image.config',
    json_object('enabled', json(CASE
        WHEN COALESCE(json_extract(feature_overrides_json, '$.media_generation.image.config.enabled'), 0) THEN 'true' ELSE 'false' END))
)
WHERE json_extract(feature_overrides_json, '$.media_generation.image.mode') = 'override';

UPDATE projects
SET feature_overrides_json = json_set(
    feature_overrides_json,
    '$.media_generation.speech.config',
    json_object('enabled', json(CASE
        WHEN COALESCE(json_extract(feature_overrides_json, '$.media_generation.speech.config.enabled'), 0) THEN 'true' ELSE 'false' END))
)
WHERE json_extract(feature_overrides_json, '$.media_generation.speech.mode') = 'override';
