//! 标准协议由宿主编码；显式完整输入仍使用原 guest 编码器。
use serde_json::Value;
use stravia_protocol_contract::protocol::ids::{OPEN_RESPONSES_2026_04_24, ProtocolEndpoint};
use stravia_vendor_common::{EncodedRequest, common};
use stravia_vendor_sdk::{
    AiRequest, ErrorKind, GuestHost, HttpResponse, PluginError, ProviderSnapshot,
    codec::{BodyHandle, EncodePatch, RequestHandle},
    net::{Fields, Request},
};

pub(crate) enum Inference {
    Request(Box<AiRequest>),
    Handle(RequestHandle),
}

pub(crate) enum Body<B = Value> {
    Local(B),
    Handle(BodyHandle),
}

impl Inference {
    pub fn private_request(self) -> Result<AiRequest, PluginError> {
        match self {
            Self::Request(request) => Ok(*request),
            Self::Handle(handle) => handle.read(),
        }
    }

    pub fn encode<B>(
        self,
        provider: &ProviderSnapshot,
        protocol: &str,
        model: &str,
        websocket_url: Option<&str>,
        mut patch: EncodePatch,
        local: impl FnOnce(AiRequest) -> Result<(EncodedRequest<B>, bool), PluginError>,
    ) -> Result<(EncodedRequest<Body<B>>, bool), PluginError> {
        match self {
            Self::Request(mut request) => {
                request.model = model.to_owned();
                let (encoded, preserve) = local(*request)?;
                Ok((encoded.map_body(Body::Local), preserve))
            }
            Self::Handle(handle) => {
                let Some(endpoint) =
                    ProtocolEndpoint::from_identifier(protocol).filter(|endpoint| {
                        ProtocolEndpoint::from_identifier(&provider.protocol) == Some(*endpoint)
                    })
                else {
                    return Err(common::plugin_error(
                        ErrorKind::Unsupported,
                        "selected protocol does not match inference handle",
                    ));
                };
                patch.mid_conversation_system =
                    crate::parameters::instruction_capability(provider, endpoint, websocket_url);
                patch.target_controls = true;
                patch.anthropic_metadata = true;
                patch.responses_websocket |= websocket_url.is_some();
                let encoded =
                    handle.encode_from_handle(model, provider.hard_output_limit(), &patch)?;
                Ok((
                    EncodedRequest {
                        path: encoded.path,
                        headers: encoded.headers,
                        body: Body::Handle(encoded.body),
                        metadata: None,
                    },
                    endpoint == OPEN_RESPONSES_2026_04_24 && encoded.native_compaction,
                ))
            }
        }
    }
}

impl Body {
    pub fn post(
        self,
        host: &GuestHost,
        url: &str,
        headers: Fields,
    ) -> Result<HttpResponse, PluginError> {
        match self {
            Self::Handle(body) => {
                host.emit_started()?;
                body.http_start("POST", url, headers, &crate::net_options())
            }
            Self::Local(value) => {
                let body = serde_json::to_vec(&value).map_err(|_| {
                    common::plugin_error(ErrorKind::Invalid, "request could not be encoded")
                })?;
                Self::post_bytes(host, url, headers, body)
            }
        }
    }

    pub fn post_bytes(
        host: &GuestHost,
        url: &str,
        headers: Fields,
        body: Vec<u8>,
    ) -> Result<HttpResponse, PluginError> {
        host.emit_started()?;
        host.http_start(
            Request {
                method: "POST".into(),
                url: url.into(),
                headers,
                body,
            },
            &crate::net_options(),
        )
    }
}
