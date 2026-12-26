//! Wasm Vendor 组件的安装、生命周期与受控宿主能力。
//!
//! Vendor 清单以已安装组件为准；协议 codec 注册表属于通用协议层，不能再与
//! 编译期 Vendor inventory 拼成一套伪插件清单。

mod artifacts;
pub(crate) mod atomic_lease;
mod builtin;
mod egress_verification;
pub use egress_verification::synthesize_egress_client_hello;
pub mod catalog_sync;
#[cfg(debug_assertions)]
pub(crate) mod development;
pub mod distribution;
pub mod execution;
pub mod lifecycle;
pub mod manager;
pub mod marketplace;
#[cfg(any(test, feature = "test-support"))]
pub mod network;
#[cfg(not(any(test, feature = "test-support")))]
pub(crate) mod network;
pub mod permissions;
pub mod store;
#[cfg(any(test, feature = "test-support"))]
pub mod test_support;
pub(crate) mod trajectory;
mod types;
pub(crate) mod volatile_state;
#[cfg(test)]
mod volatile_state_tests;

pub(crate) use builtin::CompileCache;
pub use execution::{
    VendorCallContext, VendorEvent, VendorExecution, VendorRequest, VendorSessionScope,
};
#[cfg(test)]
pub(crate) use lifecycle::VendorOperationTracker;
pub use lifecycle::VendorPublicationFence;
pub use store::PluginStorageError;
pub use store::PluginStore;
#[cfg(test)]
pub(crate) use store::atomic_journal::JournalScope;
pub use types::{
    BundledPluginSummary, ConfirmPluginUpdate, PluginBindingImpact, PluginDataDiscard,
    PluginInstallOrigin, PluginNetworkPermission, PluginPreview, PluginProvider, PluginSource,
    PluginSummary, ProviderMetadata, ProviderPluginSource,
};
