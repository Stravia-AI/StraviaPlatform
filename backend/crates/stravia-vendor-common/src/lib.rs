//! Thin guest-side wrappers forwarding protocol codec, streaming, error
//! classification, URL, thinking, and shared vendor helper calls to the Stravia
//! host via `stravia:codec@1.0.0` and `stravia:platform@2.0.0`.

pub mod account;
pub mod account_hold;
pub mod allowance;
pub mod common;
pub mod connection_check;
pub mod gemini;
pub mod oauth;
pub mod origin;
pub mod parameters;
pub mod plan;
pub mod thinking;

pub use common::{
    decode_ai_response, decode_compaction, decode_compaction_preserving_upstream_errors,
    decode_inference, emit_deltas, encode_inference_request, endpoint, endpoint_url, header_pairs,
    model_discovery_url, model_error, plugin_error, unsupported, upstream_error,
};
pub use stravia_vendor_sdk::codec::{
    EncodedRequest, EndpointCapabilitiesSpec, ResponseAccumulator, StreamDecoder,
};

#[cfg(not(target_arch = "wasm32"))]
#[inline]
pub fn ensure_native_platform() {
    stravia_vendor_platform::ensure_native_registered();
}

#[cfg(target_arch = "wasm32")]
#[inline]
pub fn ensure_native_platform() {}
