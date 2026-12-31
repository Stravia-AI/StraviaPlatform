// libpq 的服务文件、地址、认证和连接选项都不能从开发环境带入隔离集群。
export function clearPostgresEnvironment(env: NodeJS.ProcessEnv) {
  for (const key of Object.keys(env)) {
    if (/^PG/.test(key)) delete env[key];
  }
}
