pub mod admin_seam;
pub mod admission;
pub mod agent;
pub mod audio_speech;
pub mod audio_transcription;
pub mod auth;
mod compaction;
pub mod config;
pub mod connect_client_apply;
pub use stravia_observation::content_store;
mod content_upgrade;
mod credential_mapping_upgrade;
pub mod data_paths;
pub mod db;
pub mod error;
pub use stravia_observation::flight_recorder;
pub mod fingerprint;
pub mod gateway;
pub mod generation_chain;
pub use stravia_observation::history_marker;
pub use stravia_observation::history_recall;
pub mod history_retention;
pub use stravia_observation::history_tail;
pub mod hook;
pub mod instance_window;
pub use stravia_observation::interaction_observation;
pub mod logging;
pub mod media;
pub mod media_generation;
mod memory;
pub mod migrations;
pub mod model_turn;
#[cfg(test)]
mod observation_tests;
pub mod outbound_proxy;
pub use stravia_observation::performance;
pub mod platform_llm;
pub mod plugin;
pub mod policy;
pub mod pricing;
pub mod project;
pub mod project_features;
pub mod protocol;
pub mod provider_catalog;
pub mod provider_models;
pub mod proxy;
pub mod public_tools;
pub mod resource_lifecycle;
pub mod reversible_redaction;
pub mod router;
pub mod rpm;
mod run_usage;
pub mod runtime_cache;
mod runtime_config;
pub mod runtime_resources;
pub use stravia_observation::spend_reset;
pub use stravia_observation::startup_progress;
pub mod storage;
pub use stravia_observation::storage_codec;
#[cfg(feature = "test-support")]
pub use stravia_observation::storage_test_faults;
#[cfg(any(test, feature = "test-support"))]
pub mod test_support;
pub mod text_retrieval;
pub mod thinking;
pub mod tool_composition;
pub(crate) mod tool_execution;
pub mod turn_chain;
pub mod web_access;
pub mod web_search;
// 前缀迁移与取消发布依赖内部测试接口，不让集成测试反向开启整个 Core 的测试特性。
#[cfg(test)]
mod pg18_domain2_providers_routes;
#[cfg(test)]
mod route_output_modality;
#[cfg(test)]
mod worker_tests;

pub use error::{ResourceBlocker, ResourceInUseError};
pub use gateway::{
    Gateway, GatewayBuilder, GatewayExtension, GatewayExtensions, GatewayShutdownHook,
    PreparedGateway, RuntimeStorageKind, SlotConflict,
};
pub use project::{NoopProjectLifecycleHook, ProjectLifecycleHook};
pub use project_features::{
    AudioUnderstandingOverride, EffectiveProjectConfig, EffectiveProjectConfigResolver,
    EffectiveProjectConfigView, EffectiveReversibleRedactionConfig,
    EffectiveReversibleRedactionView, FeatureOverride, FeatureOverrideMode,
    ImageUnderstandingOverride, MediaGenerationOverrides, MediaUnderstandingOverrides,
    ProjectFeatureOverrides, ReversibleRedactionProjectOverride, WebSearchOverride,
};
pub use stravia_media::{
    ExecutionLocation, FALLBACK_WORKER_UNAVAILABLE_TO_LOCAL, MediaOffloadError,
    MediaPreprocessCapability, MediaPreprocessOutcome, MediaPreprocessRequest,
    MediaPreprocessorBackend, NoopMediaPreprocessorBackend, OffloadPolicy,
    execute_with_offload_policy,
};
pub use stravia_runtime_contract::{db::ExtensionTx, usage::BeforeKeyDeletedHook};
pub use stravia_worker::{
    AuthenticatedWorker, CE_MAX_ONLINE_WORKERS, CeSingleWorkerAdmissionPolicy,
    CeWorkerEntitlementProvider, ConsumedStreamDelivery, ControlCloseFrame, ControlFrame,
    ControlFrameSink, ControlFrameSource, ControlTransportError, EphemeralFileMetadata,
    EphemeralStoreError, EphemeralTransferStore, IssueDownloadGrantRequest,
    IssueUploadGrantRequest, IssuedStreamToken, IssuedWorkerDownloadGrant, IssuedWorkerUploadGrant,
    LocalEphemeralTransferCleaner, MaintenanceSweepHook, NoopEphemeralTransferCleaner,
    NoopMaintenanceSweepHook, NoopWorkerDeleteGuard, OpenStreamRequest, OpenedCoreStream,
    OrphanEphemeralFileCleaner, PreparedCoreStream, SidecarBootstrapManager, StoredEphemeralFile,
    StreamTokenBinding, StreamTokenError, TransferServiceError, WorkerAdmissionPolicy,
    WorkerAdmissionRejection, WorkerAdmissionRequest, WorkerAuthError, WorkerAuthKind,
    WorkerAuthService, WorkerCapacityChanged, WorkerComponentJobHandle, WorkerControlPlane,
    WorkerControlPlaneConfig, WorkerControlSeams, WorkerControlStream, WorkerDeleteGuard,
    WorkerDispatchError, WorkerEntitlementContext, WorkerEntitlementProvider, WorkerEvent,
    WorkerExtensionContext, WorkerExtensionHandler, WorkerExtensionReconcileDecision,
    WorkerExtensionRegistry, WorkerExtensionStreamInfo, WorkerRuntimeConnectionState,
    WorkerRuntimeSnapshot, WorkerRuntimeView, WorkerStream, WorkerStreamBroker, WorkerStreamFrame,
    WorkerStreamOpenError, WorkerStreamSink, WorkerStreamSource, WorkerTaskHandle,
    WorkerTransferService,
};
pub(crate) use tool_execution::{PreparedMarkerExecution, StartedMarkerDelivery};
pub use web_access::{
    PublicReadFetchPolicyDecision, PublicReadFetchPolicyHook, PublicReadFetchPolicyRequest,
};
