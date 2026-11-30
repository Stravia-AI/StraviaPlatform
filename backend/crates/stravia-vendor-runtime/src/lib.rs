mod bindings;
pub mod descriptor_validation;
mod error;
pub mod host;
pub mod request_compat;
mod runtime;

pub use descriptor_validation::{DescriptorError, validate_descriptor, validate_provider};
pub use error::{LoadError, RuntimeError};
pub use host::{
    HostFailure, HostHttpResponse, HostServices, HostWebSocket, LogLevel, RuntimeEvent,
    WebSocketMessage,
};
pub use request_compat::{encode_protocol_selection, encode_request_payload};
pub use runtime::{
    ComponentBytes, ComponentSource, LoadedPlugin, OperationScope, SourceError, VendorRuntime,
};
pub use stravia_vendor_platform::catalog;
