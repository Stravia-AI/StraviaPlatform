SELECT sequence,run_id,tool_id,kind='client_tool_handoff' FROM probes
UNION ALL
-- 缺失 ID 的调用也必须阻止该 Run 被判定为已解决。
SELECT sequence,run_id,tool_id,true FROM active WHERE tool_id IS NULL
ORDER BY sequence
