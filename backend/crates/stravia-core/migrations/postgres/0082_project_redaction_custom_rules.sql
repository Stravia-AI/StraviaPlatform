-- 项目内部自定义凭据保护规则：project_id 为 NULL 表示全局自定义规则，
-- 非 NULL 表示归属于指定项目的内部自定义规则，随项目删除级联清理。
ALTER TABLE credential_custom_rules
    ADD COLUMN project_id text REFERENCES projects(id) ON DELETE CASCADE;

CREATE INDEX idx_credential_custom_rules_project_id
    ON credential_custom_rules (project_id);
