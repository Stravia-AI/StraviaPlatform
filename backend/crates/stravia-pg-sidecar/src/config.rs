use anyhow::{Result, ensure};
use std::{fmt, path::Path};
use url::Url;

#[derive(Debug)]
pub struct SocketPathTooLong {
    pub bytes: usize,
    pub limit: usize,
}
impl fmt::Display for SocketPathTooLong {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "SocketPathTooLong: PostgreSQL socket path is {} bytes (limit {}); shorten --data-dir or use external PostgreSQL 18",
            self.bytes, self.limit
        )
    }
}
impl std::error::Error for SocketPathTooLong {}

#[derive(Clone)]
pub struct PgEndpoint(Url);
impl fmt::Debug for PgEndpoint {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("PgEndpoint([redacted])")
    }
}
impl PgEndpoint {
    /// 仅用于建立连接；Windows DSN 含本次启动的临时口令。
    pub fn expose_dsn(&self) -> &str {
        self.0.as_str()
    }

    #[cfg(windows)]
    pub(super) fn password(&self) -> Result<&str> {
        self.0
            .password()
            .ok_or_else(|| anyhow::anyhow!("missing temporary PostgreSQL credential"))
    }
}

pub struct Config {
    pub endpoint: PgEndpoint,
    pub base: String,
    pub tuning: String,
}

#[cfg(unix)]
fn effective_user() -> Result<String> {
    use anyhow::Context;
    let mut user = std::mem::MaybeUninit::<libc::passwd>::uninit();
    let mut entry = std::ptr::null_mut();
    let mut buffer = vec![0u8; 65536];
    // 与 initdb 默认超级用户及内核 peer 身份保持一致，不信任 USER / PGUSER。
    let result = unsafe {
        libc::getpwuid_r(
            libc::geteuid(),
            user.as_mut_ptr(),
            buffer.as_mut_ptr().cast(),
            buffer.len(),
            &mut entry,
        )
    };
    if result != 0 {
        return Err(std::io::Error::from_raw_os_error(result).into());
    }
    let record = unsafe { entry.as_ref() }.context("missing PostgreSQL peer account")?;
    ensure!(
        !record.pw_name.is_null(),
        "missing PostgreSQL peer username"
    );
    Ok(unsafe { std::ffi::CStr::from_ptr(record.pw_name) }
        .to_str()?
        .to_owned())
}

impl Config {
    #[cfg(unix)]
    pub(super) fn socket_path(run: &Path) -> Result<&str> {
        use anyhow::Context;
        let path = run
            .to_str()
            .context("PostgreSQL socket directory must be UTF-8")?;
        let bytes = run.join(".s.PGSQL.5432").as_os_str().len();
        let limit = if cfg!(target_os = "macos") { 104 } else { 108 };
        if bytes >= limit {
            return Err(SocketPathTooLong { bytes, limit }.into());
        }
        ensure!(!path.contains(['\n', '\r']), "invalid socket directory");
        Ok(path)
    }

    #[cfg(unix)]
    pub fn new(run: &Path) -> Result<Self> {
        let path = Self::socket_path(run)?;
        // 显式空密码覆盖 SQLx 继承的 PGPASSWORD 并阻止其读取 PGPASSFILE，UDS 仅做 peer 认证。
        let mut url = Url::parse("postgres://localhost:5432/postgres?sslmode=disable&password=")?;
        url.set_username(&effective_user()?)
            .map_err(|()| anyhow::anyhow!("invalid PostgreSQL peer account"))?;
        url.query_pairs_mut().append_pair("host", path);
        // GUC 列表先双引号包裹单个目录，再按配置文件字符串转义。
        let dir = path
            .replace('"', "\"\"")
            .replace('\\', "\\\\")
            .replace('\'', "''");
        Ok(Self {
            endpoint: PgEndpoint(url),
            base: format!(
                "listen_addresses = ''\nport = 5432\nunix_socket_directories = '\"{dir}\"'\n"
            ),
            tuning: runtime_tuning(),
        })
    }

    #[cfg(windows)]
    pub fn new(_run: &Path) -> Result<Self> {
        let password = hex::encode(rand::random::<[u8; 32]>());
        let mut url = Url::parse(
            "postgres://postgres@127.0.0.1/postgres?sslmode=disable&hostaddr=127.0.0.1",
        )?;
        url.set_password(Some(&password))
            .map_err(|()| anyhow::anyhow!("invalid PostgreSQL endpoint"))?;
        Ok(Self {
            endpoint: PgEndpoint(url),
            base: "listen_addresses = '127.0.0.1'\npassword_encryption = 'scram-sha-256'\n".into(),
            tuning: runtime_tuning(),
        })
    }
    #[cfg(windows)]
    pub fn reserve_loopback(&mut self, data: &Path) -> Result<std::net::TcpListener> {
        let listener = std::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))?;
        let port = listener.local_addr()?.port();
        ensure!(port >= 1024, "expected an ephemeral PostgreSQL port");
        self.endpoint
            .0
            .set_port(Some(port))
            .map_err(|()| anyhow::anyhow!("invalid PostgreSQL port"))?;
        super::state::atomic_write(
            &data.join("postgresql.conf"),
            format!("{}port = {port}\n", self.base).as_bytes(),
        )?;
        Ok(listener)
    }
}

#[cfg(unix)]
fn memory_bytes() -> u64 {
    let pages = unsafe { libc::sysconf(libc::_SC_PHYS_PAGES) };
    let size = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
    (pages.max(0) as u64).saturating_mul(size.max(0) as u64)
}

#[cfg(windows)]
fn memory_bytes() -> u64 {
    use windows_sys::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};
    let mut info = MEMORYSTATUSEX {
        dwLength: std::mem::size_of::<MEMORYSTATUSEX>() as u32,
        ..Default::default()
    };
    if unsafe { GlobalMemoryStatusEx(&mut info) } == 0 {
        return 0;
    }
    info.ullTotalPhys
}

pub(super) fn runtime_tuning() -> String {
    tuning(memory_bytes())
}

// 只在可丢弃的迁移集群追加覆盖项。预算按并发连接分摊，未知容量采用下限。
pub(super) fn migration_tuning(normal: &str) -> String {
    let mb = memory_bytes() >> 20;
    #[cfg(target_os = "linux")]
    let mb = std::fs::read_to_string("/sys/fs/cgroup/memory.max")
        .ok()
        .and_then(|s| s.trim().parse::<u64>().ok())
        .map_or(mb, |limit| mb.min(limit >> 20));
    let workers = stravia_v1_to_v2::parallelism() as u64;
    let shared = (mb / 16).clamp(32, 2048);
    let work = (mb / 128 / workers).clamp(4, 128);
    let maintenance = (mb / 12 / workers).clamp(16, 1024);
    let parallel = workers.min(4);
    format!(
        "{normal}shared_buffers = {shared}MB
work_mem = {work}MB
maintenance_work_mem = {maintenance}MB
max_parallel_maintenance_workers = {parallel}
max_worker_processes = 16
max_locks_per_transaction = 1024
max_wal_size = 4GB
min_wal_size = 512MB
synchronous_commit = off
wal_level = minimal
max_wal_senders = 0
autovacuum = off
full_page_writes = off
checkpoint_timeout = 30min
temp_buffers = 256MB
"
    )
}

fn tuning(memory: u64) -> String {
    let buffers = if memory >= 16 << 30 { 64 } else { 32 };
    // 保持 pglz/off；待六平台 Sidecar 回归验通后再通过独立开关启用 LZ4。
    format!(
        "shared_buffers = {buffers}MB
work_mem = 4MB
maintenance_work_mem = 32MB
effective_cache_size = 256MB
lc_messages = 'C'
max_connections = 16
max_locks_per_transaction = 256
max_wal_size = 256MB
min_wal_size = 64MB
checkpoint_timeout = 10min
io_method = 'worker'
io_workers = 2
random_page_cost = 1.1
enable_partitionwise_join = on
enable_partitionwise_aggregate = on
huge_pages = off
fsync = on
synchronous_commit = on
full_page_writes = on
"
    )
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PgEndpointFingerprint {
    pub host: String,
    pub port: u16,
    pub credential_generation: u64,
}
impl PgEndpointFingerprint {
    pub fn capture(endpoint: &PgEndpoint, credential_generation: u64) -> Result<Self> {
        let url = Url::parse(endpoint.expose_dsn())?;
        #[cfg(unix)]
        let host = url
            .query_pairs()
            .find(|(key, _)| key == "host")
            .ok_or_else(|| anyhow::anyhow!("missing PostgreSQL socket directory"))?
            .1
            .into_owned();
        #[cfg(windows)]
        let host = url
            .host_str()
            .ok_or_else(|| anyhow::anyhow!("missing PostgreSQL loopback host"))?
            .to_owned();
        Ok(Self {
            host,
            port: url
                .port()
                .ok_or_else(|| anyhow::anyhow!("missing PostgreSQL port"))?,
            credential_generation,
        })
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn memory_boundary() {
        assert!(super::tuning((16 << 30) - 1).contains("shared_buffers = 32MB"));
        assert!(super::tuning(16 << 30).contains("shared_buffers = 64MB"));
    }
}
