-- 0063 仅将 PostgreSQL 的 7 个引用释放触发器升级为语句级（FOR EACH STATEMENT），
-- 消除 MVCC 批量删除同一引用时的 O(N^2) 索引扫描；SQLite B-tree 删除即时生效，无需修改触发器。
SELECT 1;
