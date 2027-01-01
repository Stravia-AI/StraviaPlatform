//! 出站副本在此规范化。只有宿主提供目标能力时才降级指令、投影已授权的出口开关；
//! 直接编码保留调用方已选定的指令语义。
use super::{
    EncodedRequest, ProtocolAdapter, ProtocolPair, ProtocolTransform, TransformDirection,
    TransformError, adapter, prune_request,
};
use crate::codec::namespace_tools::NamespaceToolProjection;
use crate::codec::open_responses::adapter::OpenResponses20260424;
use crate::registry::ProtocolRegistry;
use stravia_runtime_contract::protocol::ids::{
    EndpointCapabilities, MidConversationSystem, OPEN_RESPONSES_2026_04_24, Protocol,
    ProtocolEndpoint,
};
use stravia_runtime_contract::protocol::ir::AiRequest;
use stravia_runtime_contract::protocol::ir::instructions::apply_instruction_capability_with_downgraded_count;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct EncodedRequestDiagnostics {
    /// 协议延迟投影时不报告计数，区别于实际降级了零条。
    pub mid_conv_system_downgraded_count: Option<u32>,
}

impl EncodedRequestDiagnostics {
    pub(crate) fn counted(count: usize) -> Self {
        Self {
            mid_conv_system_downgraded_count: Some(u32::try_from(count).unwrap_or(u32::MAX)),
        }
    }
}

#[derive(Debug)]
pub struct VendorEncodedRequest {
    pub encoded: EncodedRequest,
    pub diagnostics: EncodedRequestDiagnostics,
    pub input_gaps: Option<Vec<usize>>,
}

#[derive(Debug, thiserror::Error)]
pub enum VendorRequestError {
    #[error("{0}")]
    Instruction(&'static str),
    #[error(transparent)]
    Transform(#[from] TransformError),
}

use stravia_runtime_contract::protocol::ir::instructions::append_system_blocks;

#[test]
fn system_blocks_are_sorted_once_before_reminder_projection() {
    use stravia_runtime_contract::protocol::ir::{AiItem, Role};
    let mut user = AiItem::output_text("hello");
    user.role = Role::User;
    let mut system = AiItem::output_text("late");
    system.role = Role::System;
    let mut request = AiRequest::new("model", vec![user, system]);
    request.instructions = Some("client".into());
    request.meta.system_blocks = [
        ("b".into(), (0, "second".into())),
        ("a".into(), (0, "first".into())),
        ("z".into(), (-1, "before".into())),
    ]
    .into();
    append_system_blocks(&mut request);
    append_system_blocks(&mut request);
    project_instructions(&mut request, MidConversationSystem::UserReminder).unwrap();
    assert_eq!(
        request.instructions.as_deref(),
        Some("client\n\nbefore\n\nfirst\n\nsecond")
    );
    assert_eq!(request.items[1].role, Role::User);
    assert!(
        request.items[1]
            .content
            .to_text()
            .contains("<system-reminder>")
    );
}

pub(super) fn project_instructions(
    request: &mut AiRequest,
    capability: MidConversationSystem,
) -> Result<EncodedRequestDiagnostics, &'static str> {
    let (_, count) =
        apply_instruction_capability_with_downgraded_count(&mut request.items, capability)?;
    Ok(EncodedRequestDiagnostics::counted(count))
}

impl ProtocolTransform {
    /// 独立裁剪也支持没有注册原生编码器的私有协议，只按调用方声明的能力投影。
    pub fn prune_request_with_diagnostics(
        endpoint: ProtocolEndpoint,
        capabilities: &EndpointCapabilities,
        request: &mut AiRequest,
    ) -> Result<EncodedRequestDiagnostics, &'static str> {
        append_system_blocks(request);
        let diagnostics = project_instructions(request, capabilities.mid_conversation_system)?;
        Self::prune_request_for(endpoint, capabilities, request);
        Ok(diagnostics)
    }

    /// 普通宿主编码和可编码性探测都把未注册的私有入口视为同协议。
    pub fn resolved_ingress(request: &AiRequest, egress: ProtocolEndpoint) -> ProtocolEndpoint {
        Self::inferred_ingress(request)
            .filter(|endpoint| ProtocolRegistry::global().contains(endpoint))
            .unwrap_or(egress)
    }

    pub fn encode_vendor_request(
        egress: ProtocolEndpoint,
        request: AiRequest,
        capability: MidConversationSystem,
        include_input_gaps: bool,
    ) -> Result<VendorEncodedRequest, VendorRequestError> {
        let target = adapter(egress)?;
        let observe = include_input_gaps && egress == OPEN_RESPONSES_2026_04_24;
        let ingress = if observe {
            Self::inferred_ingress(&request).unwrap_or(egress)
        } else {
            Self::resolved_ingress(&request, egress)
        };
        let mut outbound = Outbound::new(ingress, target, request);
        let diagnostics = target
            .project_vendor_instructions(&mut outbound.request, capability)
            .map_err(VendorRequestError::Instruction)?;
        let controls = target.take_egress_controls(&mut outbound.request);
        let mut input_gaps = observe.then(Vec::new);
        let mut encoded = outbound.encode(input_gaps.as_mut())?;
        if let Some(body) = encoded.body.as_object_mut() {
            for (key, value) in controls {
                body.insert(key.into(), value);
            }
        }
        Ok(VendorEncodedRequest {
            encoded,
            diagnostics,
            input_gaps,
        })
    }
}

pub(crate) struct Outbound<'a> {
    pair: ProtocolPair,
    target: &'a dyn ProtocolAdapter,
    request: AiRequest,
}

impl<'a> Outbound<'a> {
    pub(crate) fn new(
        ingress: ProtocolEndpoint,
        target: &'a dyn ProtocolAdapter,
        mut request: AiRequest,
    ) -> Self {
        append_system_blocks(&mut request);
        request.normalize_parameters();
        Self {
            pair: ProtocolPair {
                ingress,
                egress: target.id(),
            },
            target,
            request,
        }
    }

    pub(crate) fn encode(
        self,
        gaps: Option<&mut Vec<usize>>,
    ) -> Result<EncodedRequest, TransformError> {
        let Self {
            pair,
            target,
            mut request,
        } = self;
        if gaps.is_some() {
            // 原始序列的间隙映射只对已注册的入口有效，不能静默回退到同协议。
            adapter(pair.ingress)?;
        }
        let endpoint = pair.egress;
        let wire = |source| TransformError::Wire {
            endpoint,
            direction: TransformDirection::ClientRequest.as_str(),
            source,
        };
        if request.has_sealed_agent_message() {
            return Err(wire(anyhow::anyhow!("sealed_agent_message_unsupported")));
        }
        target.prepare_request(&mut request).map_err(wire)?;
        let capabilities = target.capabilities();
        if endpoint.protocol != Protocol::OpenResponses && capabilities.function_calling {
            NamespaceToolProjection::flatten_request(&mut request)
                .map_err(|error| wire(error.into()))?;
        }
        let mut removed = Vec::new();
        prune_request(
            pair,
            &mut request,
            capabilities,
            gaps.as_ref().map(|_| &mut removed),
        );
        let path = target.request_path(&request.model, request.stream.enabled);
        let (body, headers) = match gaps {
            Some(gaps) => OpenResponses20260424::encode_pruned_with_gaps(request, removed, gaps),
            None => target.encode_request(request),
        }
        .map_err(wire)?;
        Ok(EncodedRequest {
            body,
            headers,
            path,
        })
    }
}
