-- 0075 完成标记：Antigravity 存量连接的 ACP 提示词与确认回复已由前置 Rust 升级钩子
-- （`antigravity_acp::upgrade_postgres`）逐条独立随机升级，保留既有路径与已升级的自定义配置。
-- 本迁移不修改表结构或外键约束。
SELECT 1;
