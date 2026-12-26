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
            "PostgreSQL socket path is {} bytes; choose a data directory shorter than the {} byte socket limit",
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

pub(super) struct Config {
    pub endpoint: PgEndpoint,
    pub base: String,
    pub tuning: String,
}

impl Config {
    #[cfg(unix)]
    pub fn new(run: &Path) -> Result<Self> {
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
        let mut url = Url::parse("postgres://localhost:5432/postgres?sslmode=disable")?;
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
            tuning: tuning(memory_bytes()),
        })
    }

    #[cfg(windows)]
    pub fn new(_run: &Path) -> Result<Self> {
        use windows_sys::Win32::Security::Cryptography::{
            BCRYPT_USE_SYSTEM_PREFERRED_RNG, BCryptGenRandom,
        };
        let mut password = [0u8; 32];
        ensure!(
            unsafe {
                BCryptGenRandom(
                    std::ptr::null_mut(),
                    password.as_mut_ptr(),
                    password.len() as u32,
                    BCRYPT_USE_SYSTEM_PREFERRED_RNG,
                )
            } == 0,
            "Windows random source unavailable"
        );
        let port = std::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))?
            .local_addr()?
            .port();
        ensure!(port >= 1024, "expected an ephemeral PostgreSQL port");
        let mut url = Url::parse(&format!(
            "postgres://postgres@127.0.0.1:{port}/postgres?sslmode=disable&hostaddr=127.0.0.1"
        ))?;
        url.set_password(Some(&hex::encode(password)))
            .map_err(|()| anyhow::anyhow!("invalid PostgreSQL endpoint"))?;
        Ok(Self {
            endpoint: PgEndpoint(url),
            base: format!(
                "listen_addresses = '127.0.0.1'\nport = {port}\npassword_encryption = 'scram-sha-256'\n"
            ),
            tuning: tuning(memory_bytes()),
        })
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

fn tuning(memory: u64) -> String {
    let buffers = if memory >= 16 << 30 { 64 } else { 32 };
    // 保持 pglz/off；待六平台 Sidecar 回归验通后再通过独立开关启用 LZ4。
    format!(
        "shared_buffers = {buffers}MB
work_mem = 4MB
maintenance_work_mem = 32MB
effective_cache_size = 256MB
max_connections = 16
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

#[cfg(test)]
mod tests {
    #[test]
    fn memory_boundary() {
        assert!(super::tuning((16 << 30) - 1).contains("shared_buffers = 32MB"));
        assert!(super::tuning(16 << 30).contains("shared_buffers = 64MB"));
    }
}
