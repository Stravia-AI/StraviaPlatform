-- 客户端交付也会写 finished_at，不能用它判定 Run 统计是否已经入队。
-- 旧库无法区分交付与结算；沿用旧门控，避免重算已进入历史桶的 Run。
ALTER TABLE inference_run_observations ADD COLUMN stats_rolled_up BOOLEAN NOT NULL DEFAULT FALSE;
UPDATE inference_run_observations SET stats_rolled_up = TRUE WHERE finished_at IS NOT NULL;
