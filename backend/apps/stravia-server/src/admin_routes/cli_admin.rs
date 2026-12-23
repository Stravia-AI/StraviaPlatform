//! 旧 CLI 管理入口不再注册业务操作，保留与目录共用的挂载接口。
use super::*;

mod commands;

pub(super) fn router(
    gateway: Gateway,
    _state: &AdminHttpState,
) -> (Router, Vec<serde_json::Value>) {
    let (routes, catalog) = commands::register();
    (
        Router::new().nest("/cli/admin", routes.with_state(gateway)),
        catalog,
    )
}
