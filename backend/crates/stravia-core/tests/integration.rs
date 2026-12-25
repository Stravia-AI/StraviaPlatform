//! `stravia-core` 统一集成测试入口：仅保留与管理面无关的核心代理/路由/迁移集成测试。

#[path = "integration/cross_protocol_redaction_matrix.rs"]
mod cross_protocol_redaction_matrix;
#[path = "integration/passthrough_fidelity.rs"]
mod passthrough_fidelity;
#[path = "integration/provider_protocols.rs"]
mod provider_protocols;
#[path = "integration/route_output_modality.rs"]
mod route_output_modality;
#[path = "integration/target_required_model_migration.rs"]
mod target_required_model_migration;
