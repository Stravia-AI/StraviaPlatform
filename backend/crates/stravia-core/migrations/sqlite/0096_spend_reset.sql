-- 空计划沿用原有累计金额和手动清零时间，不扫描或重算历史账目。
ALTER TABLE api_key_spend ADD COLUMN reset_policy TEXT;
ALTER TABLE api_key_spend ADD COLUMN next_reset_at INTEGER;
ALTER TABLE project_spend ADD COLUMN reset_policy TEXT;
ALTER TABLE project_spend ADD COLUMN next_reset_at INTEGER;
