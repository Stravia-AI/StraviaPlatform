-- NULL 表示项目共享。旧密钥没有可靠的个人归属，不回填、不重算消费。
ALTER TABLE api_keys ADD COLUMN owner_user_id TEXT;
