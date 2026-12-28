-- 同一个 Run 的相邻事务可落到不同连接。连接私有的预取段会使后写的事件
-- 落在已发布的游标之前。保留 IDENTITY 和允许跳号的语义，只取消预取。
ALTER SEQUENCE observation_events_sequence_seq CACHE 1;
