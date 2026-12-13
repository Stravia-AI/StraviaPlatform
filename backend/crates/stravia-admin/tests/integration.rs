//! `stravia-admin` 统一集成测试入口：覆盖管理面服务、Vendor 插件生命周期、
//! 目录定价同步、模型历史与 Vendor 验收测试。

mod support;
mod vendor_observation;
mod vendor_plugin_artifacts;

#[path = "integration/admin.rs"]
mod admin;
#[path = "integration/provider_model_history.rs"]
mod provider_model_history;
#[path = "../../../tests/vendor-acceptance/integration.rs"]
mod vendor_acceptance;
#[path = "integration/vendor_builtin_update_contract.rs"]
mod vendor_builtin_update_contract;
#[path = "integration/vendor_capability_contract.rs"]
mod vendor_capability_contract;
#[path = "integration/vendor_catalog_parity.rs"]
mod vendor_catalog_parity;
#[path = "integration/vendor_management_lifecycle.rs"]
mod vendor_management_lifecycle;
#[path = "integration/vendor_plugin_lifecycle.rs"]
mod vendor_plugin_lifecycle;
