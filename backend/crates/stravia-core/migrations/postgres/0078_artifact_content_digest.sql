-- 解耦 Artifact 256-bit 内容摘要去重与紧凑外显短 ID。
-- 存量 ready 记录的 content_digest 保持 NULL 并继续按原 55 位 id 可读；
-- 新发布记录写入完整 SHA-256 十六进制摘要并受部分唯一索引约束。
ALTER TABLE artifacts ADD COLUMN content_digest TEXT;

CREATE UNIQUE INDEX idx_artifacts_content_digest
    ON artifacts(content_digest)
    WHERE content_digest IS NOT NULL;
