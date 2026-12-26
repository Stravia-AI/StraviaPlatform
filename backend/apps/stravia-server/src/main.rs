use stravia_server::host::{self, ServerHostConfig, ServerHostHooks};

#[cfg(feature = "test-harness")]
use std::path::{Path, PathBuf};
#[cfg(feature = "test-harness")]
use stravia_server::{HttpAppExtensions, host::ServerCommonArgs, test_cli_catalog};

#[derive(clap::Args)]
struct ExtraArgs {
    // 性能与 HTTP 测试必须走真实目录装配，但不能访问生产目录。
    #[cfg(feature = "test-harness")]
    #[arg(long, hide = true)]
    test_catalog_base_url: Option<String>,

    #[cfg(feature = "test-harness")]
    #[arg(long, hide = true)]
    test_plugin_marketplace_url: Option<String>,

    #[cfg(feature = "test-harness")]
    #[arg(long, env = "STRAVIA_TEST_REDIS_URL", hide = true)]
    test_redis_url: Option<String>,

    #[cfg(feature = "test-harness")]
    #[arg(long, hide = true)]
    test_tool_wait_elapsed: bool,

    #[cfg(feature = "test-harness")]
    #[arg(long, hide = true, value_parser = test_loopback_address)]
    test_handoff_barrier: Option<std::net::SocketAddr>,
    #[cfg(feature = "test-harness")]
    #[arg(long, hide = true)]
    test_cli_accounting: Option<String>,
    #[cfg(feature = "test-harness")]
    #[arg(long, hide = true)]
    test_cli_catalog: Option<PathBuf>,
}

#[cfg(feature = "test-harness")]
fn test_loopback_address(value: &str) -> Result<std::net::SocketAddr, String> {
    let address: std::net::SocketAddr = value.parse().map_err(|error| format!("{error}"))?;
    if !address.ip().is_loopback() {
        return Err("test handoff barrier must use a loopback address".into());
    }
    Ok(address)
}

struct Hooks;

impl ServerHostHooks for Hooks {
    type ExtraArgs = ExtraArgs;

    // 请求与后台写入跨线程交接大型历史树；及时复用释放页，避免逐线程 arena 驻留。
    stravia_server::server_mimalloc!();

    #[cfg(feature = "test-harness")]
    fn build_gateway_config(
        &self,
        common: &ServerCommonArgs,
        extra: &ExtraArgs,
        data_dir: PathBuf,
    ) -> anyhow::Result<stravia_core::config::GatewayConfig> {
        let mut gateway = common.gateway_config(data_dir);
        gateway.cache.redis_url = extra.test_redis_url.clone();
        gateway.catalog_base_url = extra.test_catalog_base_url.clone();
        gateway.catalog_background_refresh = gateway.catalog_base_url.is_some();
        gateway.test_plugin_marketplace_url = extra.test_plugin_marketplace_url.clone();
        gateway.test_tool_wait_elapsed = extra.test_tool_wait_elapsed;
        gateway.test_handoff_barrier = extra.test_handoff_barrier;
        gateway.test_cli_accounting = extra.test_cli_accounting.clone();
        Ok(gateway)
    }

    #[cfg(feature = "test-harness")]
    fn prepare_runtime(
        &mut self,
        _: &ServerCommonArgs,
        extra: &ExtraArgs,
        _: &Path,
    ) -> anyhow::Result<HttpAppExtensions> {
        Ok(
            HttpAppExtensions::default().with_gateway_extensions(std::sync::Arc::new(
                test_cli_catalog::Host {
                    catalog: extra.test_cli_catalog.clone(),
                    accounting: extra.test_cli_accounting.is_some(),
                },
            )),
        )
    }
}

fn main() -> anyhow::Result<()> {
    host::run_with(ServerHostConfig::community_default(), Hooks)
}

#[test]
fn configure_allocator_sets_immediate_purge_delay_by_default() {
    unsafe extern "C" {
        fn mi_option_get(option: std::ffi::c_int) -> std::ffi::c_long;
    }
    Hooks::configure_allocator();
    if std::env::var_os("MIMALLOC_PURGE_DELAY").is_none() {
        // SAFETY: 本二进制选择了 mimalloc，15 为其 purge delay 选项。
        assert_eq!(unsafe { mi_option_get(15) }, 0);
    }
}
