//! `stravia-core` 统一集成测试入口：将原本 13 个独立二进制合并为单一目标，
//! 消除重复编译与大体积静态链接开销，同时在单进程运行与 `cargo nextest` 下保持模块名完整。

mod support;
mod vendor_observation;
mod vendor_plugin_artifacts;

#[path = "integration/admin.rs"]
mod admin;
#[path = "integration/passthrough_fidelity.rs"]
mod passthrough_fidelity;
#[path = "integration/provider_model_history.rs"]
mod provider_model_history;
#[path = "integration/provider_protocols.rs"]
mod provider_protocols;
#[path = "integration/route_output_modality.rs"]
mod route_output_modality;
#[path = "integration/target_required_model_migration.rs"]
mod target_required_model_migration;
#[path = "integration/vendor_builtin_contract.rs"]
mod vendor_builtin_contract;
#[path = "integration/vendor_builtin_update_contract.rs"]
mod vendor_builtin_update_contract;
#[path = "integration/vendor_capability_contract.rs"]
mod vendor_capability_contract;
#[path = "integration/vendor_catalog_parity.rs"]
mod vendor_catalog_parity;
#[path = "integration/vendor_continuation_replay.rs"]
mod vendor_continuation_replay;
#[path = "integration/vendor_management_lifecycle.rs"]
mod vendor_management_lifecycle;
#[path = "integration/vendor_plugin_lifecycle.rs"]
mod vendor_plugin_lifecycle;
