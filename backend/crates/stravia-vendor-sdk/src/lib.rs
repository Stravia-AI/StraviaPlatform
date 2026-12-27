//! Guest-side SDK for Stravia vendor Wasm plugins.
//!
//! A plugin crate links this SDK, fills a [`VendorDescriptor`], implements
//! [`VendorGuest`] for the capabilities it claims, and calls
//! [`export_vendor!`] once. The generated component exposes the versioned
//! `stravia:vendor@1.0.0` world and calls host-native protocol codecs and
//! shared platform helpers via `stravia:codec@1.0.0` and `stravia:platform@2.0.0`.
//! All model traffic flows through the pure canonical DTOs in
//! [`stravia_protocol_contract::protocol::ir`].
//!
//! The WIT contract lives in `wit/` of this crate and is the single source for
//! both guest bindings (here) and host bindings (`stravia-vendor-runtime`).

#[doc(hidden)]
pub mod bindings {
    wit_bindgen::generate!({
        world: "vendor",
        path: "wit",
        generate_all,
        pub_export_macro: true,
    });
}

pub mod codec;
mod descriptor;
mod envelope;
#[doc(hidden)]
pub mod guest;
mod host_api;
mod language_tag;
pub mod net;
pub mod platform;
pub mod state;
pub mod tool_feedback;

/// 供导出宏在最终 guest 中嵌入 state world 的生成元数据。
#[cfg(target_arch = "wasm32")]
#[doc(hidden)]
pub const __STATE_IMPORT_COMPONENT_TYPE: [u8; state::IMPORT_COMPONENT_TYPE.len()] =
    state::IMPORT_COMPONENT_TYPE;

/// 供导出宏在最终 guest 中嵌入 codec world 的生成元数据。
#[cfg(target_arch = "wasm32")]
#[doc(hidden)]
pub const __CODEC_IMPORT_COMPONENT_TYPE: [u8; codec::IMPORT_COMPONENT_TYPE.len()] =
    codec::IMPORT_COMPONENT_TYPE;

/// 供导出宏在最终 guest 中嵌入 platform world 的生成元数据。
#[cfg(target_arch = "wasm32")]
#[doc(hidden)]
pub const __PLATFORM_IMPORT_COMPONENT_TYPE: [u8; platform::IMPORT_COMPONENT_TYPE.len()] =
    platform::IMPORT_COMPONENT_TYPE;

#[cfg(test)]
#[allow(dead_code)]
#[path = "../build-support/messages.rs"]
mod message_build_support;

pub use crate::bindings::stravia::vendor::host::LogLevel;
pub use descriptor::{
    AuthCallback, AuthCallbackPort, AuthDescriptor, AuthFlow, AuthManualInput, AuthManualInputType,
    Capability, CapabilitySupport, ChannelDescriptor, ChannelFeature, ChannelInferenceCaps,
    ConfigField, ConfigFieldKind, ConfigGroup, ConfigGroupGenerator,
    ConfigGroupGeneratorPlaceholder, DEFAULT_IMAGE_REFERENCE_LIMIT, DataCompatibility,
    DefaultModelsSource, EnumOption, FieldCondition, LocalizedText, MAX_EGRESS_SHAPES,
    MAX_PROVIDER_ICON_BYTES, MODELS_SOURCE_CATALOG, NetworkDeclaration, OriginDeclaration,
    OriginHost, ProviderDescriptor, StaticProtocol, VendorDescriptor, VendorKind,
    resolve_image_reference_limit, valid_client_header_name,
};
pub use envelope::{CANONICAL_FORMAT_VERSION, CanonicalEnvelope, decode_payload, encode_payload};
pub use guest::{
    AccountHoldReason, AccountHoldSignal, AllowanceAmount, AllowanceBilling, AllowanceBillingKind,
    AllowanceBillingPeriod, AllowanceBillingPrice, AllowanceItem, AllowanceRequest,
    AllowanceResetGrant, AllowanceResetOutcome, AllowanceResetRequest, AllowanceResetResult,
    AllowanceResetUnavailableReason, AllowanceResets, AllowanceResponse, AllowanceVerification,
    AllowanceVerificationKind, AuthRequest, AuthResponse, AuthStep, CatalogSyncOutcome,
    CatalogSyncRequest, ConfigValidationMode, ConfigValidationRequest, ConfigValidationResponse,
    ConnectionCheckRequest, ConnectionCheckResponse, ConnectionCheckVerification, DiscoverRequest,
    DiscoverResponse, DiscoveredModel, ErrorKind, MediaArtifact, MediaImageAspectRatio,
    MediaImageBackground, MediaImageRequest, MediaImageResolution, MediaImageResponse,
    MediaReference, ModelAllowance, ModelErrorKind, ModelMetadata, Operation, OperationInput,
    OperationOutput, PluginError, ProviderSnapshot, SearchRequest, SearchResponse, SearchSource,
    TRANSPORT_PREFERENCE_METADATA_KEY, TransportFailure, TransportPreference, UpstreamFailure,
    ValidationIssue, VendorGuest, declares_output, discovered_output, legacy_discovered_output,
};
pub use host_api::{GuestHost, read_http_body};
pub use net::{
    Coding, ConnectRequest, Field, Fields, HttpResponse, HttpVersion, OptionError, Options,
    Request, WebSocket, WsCompression, WsMessage, WsTransport,
};
pub use stravia_protocol_contract::protocol::ir::{
    AiError, AiErrorKind, AiRequest, AiResponse, AiStreamDelta, NativeCompactionResponse,
};

/// Generated WIT bindings. Plugin code normally uses [`VendorGuest`] and the
/// re-exported helpers instead of touching this module directly.
pub mod wit {
    pub use crate::bindings::stravia::vendor::host;
    pub use crate::bindings::stravia::vendor::types;
    pub use crate::bindings::{Guest, export};
}
