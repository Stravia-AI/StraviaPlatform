-- 清理非对话推理路由（含历史 web_search / image_generation 迁移残留及未配置用途路由）
-- 下 model_backends.thinking_level_map 的存量非空数组，使其与仅推理路由支持思考等级映射的契约一致。
UPDATE model_backends
SET thinking_level_map = '[]'
WHERE thinking_level_map <> '[]'
  AND EXISTS (
      SELECT 1
      FROM models
      WHERE models.id = model_backends.model_id
        AND (models.purpose IS NULL OR models.purpose <> 'inference')
  );
