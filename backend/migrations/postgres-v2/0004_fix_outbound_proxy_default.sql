-- 仅修正 0001 的原始种子，不覆盖已保存的代理配置。
UPDATE settings
SET value = '{"proxies":[]}'
WHERE name = 'outbound_proxy'
  AND value = '{"url":"","bypass":"","force_http1":false}';
