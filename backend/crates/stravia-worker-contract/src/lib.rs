#![forbid(unsafe_code)]

//! Pure transport-neutral wire protocol, DTOs, framing, and error contracts
//! shared between Stravia Platform and StraviaWorker.

pub mod constants;
pub mod error;
pub mod ids;
pub mod secret;
pub mod state;
pub mod version;

pub mod enrollment;
pub mod entitlement;
pub mod snapshot;
// Ticket 03 modules anchor (stream, transfer)
// Ticket 04 modules anchor (component, extension, task)
// Ticket 05 modules anchor (model_download, model_ops)
// Ticket 06 modules anchor (control, envelope)

pub use constants::*;
pub use error::{HelloRejectCode, TaskCancelReason, TaskError, TaskErrorCategory, TaskErrorCode};
pub use ids::{
    ComponentId, DeviceId, ExtSessionId, InstanceId, JobId, PlatformProcessId, RequestId,
    RuntimeId, StreamId, TaskId, UploadReceipt, WorkerEngineId, WorkerId, WorkerModelId,
};
pub use secret::{REDACTED_PLACEHOLDER, RedactedSecret};
pub use state::{
    DeploymentMode, OffloadPolicy, WorkerAdminState, WorkerCapability, WorkerConnectionState,
};
pub use version::{
    NegotiatedProtocol, ProtocolNegotiationError, ProtocolVersion, negotiate_protocol,
};

pub use enrollment::{EnrollRequest, EnrollResponse};
pub use entitlement::{
    EffectiveEntitlementBundle, NodePolicy, OfficialGrantEnvelope, OutboundProxyPolicy,
};
pub use snapshot::{
    AcceleratorBackend, CapabilitySlot, GpuDeviceSnapshot, GpuDeviceTelemetry, HardwareSnapshot,
    InstalledComponentSnapshot, InstalledEngineRuntimeSnapshot, ModelCapabilityMetadata,
    ModelInstallState, ModelLicenseClass, ModelPurposeKind, ModelSourceKind, ModelSourceMetadata,
    NodeSnapshot, RuntimeSnapshot, StorageSnapshot, TelemetrySnapshot, WorkerModelSnapshot,
};
// Ticket 03 re-exports anchor
// Ticket 04 re-exports anchor
// Ticket 05 re-exports anchor
// Ticket 06 re-exports anchor
