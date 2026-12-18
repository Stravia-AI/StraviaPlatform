//! Per-operation deferred inline media handles for WASM vendor execution.
//!
//! Instead of copying tens of megabytes of base64 media bytes across the
//! host↔WASM boundary multiple times, `materialize_request` emits a short
//! per-operation opaque ASCII token (`stravia_b64_<128-bit-nonce>_<seq>`) inside
//! `MediaSource::Base64.data`. Standard protocol codecs and vendor plugins treat
//! the token as opaque base64 text; the host network layer expands registered
//! tokens strictly inside outbound HTTP/WebSocket request bodies right before
//! framing and transport encoding.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use base64::Engine as _;
use stravia_runtime_contract::Principal;
use stravia_runtime_contract::artifact::{ArtifactError, ArtifactId, ArtifactStore};
use stravia_runtime_contract::protocol::ids::{Protocol, ProtocolId};

struct InlineBlobEntry {
    artifact_id: ArtifactId,
    size: u64,
    store: Arc<dyn ArtifactStore>,
    principal: Principal,
    retention: Duration,
}

/// Operation-scoped allowlist mapping random per-operation tokens to authorized
/// Artifacts for outbound HTTP/WebSocket body expansion.
pub(crate) struct InlineMediaRegistry {
    prefix: String,
    entries: HashMap<String, InlineBlobEntry>,
    by_artifact: HashMap<ArtifactId, String>,
    next_seq: usize,
}

impl std::fmt::Debug for InlineMediaRegistry {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("InlineMediaRegistry")
            .field("entries", &self.entries.len())
            .finish()
    }
}

impl InlineMediaRegistry {
    pub(crate) fn new() -> Self {
        Self {
            prefix: format!("stravia_b64_{}_", uuid::Uuid::new_v4().simple()),
            entries: HashMap::new(),
            by_artifact: HashMap::new(),
            next_seq: 0,
        }
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        self.entries.len()
    }

    /// Registers an authorized Artifact and returns its opaque ASCII handle.
    /// Repeated occurrences of the same `ArtifactId` within one operation share
    /// the same handle.
    pub(crate) fn register(
        &mut self,
        artifact_id: ArtifactId,
        size: u64,
        store: Arc<dyn ArtifactStore>,
        principal: Principal,
        retention: Duration,
    ) -> String {
        if let Some(existing) = self.by_artifact.get(&artifact_id) {
            return existing.clone();
        }
        let token = format!("{}{}", self.prefix, self.next_seq);
        self.next_seq += 1;
        self.by_artifact.insert(artifact_id.clone(), token.clone());
        self.entries.insert(
            token.clone(),
            InlineBlobEntry {
                artifact_id,
                size,
                store,
                principal,
                retention,
            },
        );
        token
    }

    /// Expands all registered handles in an outbound request body.
    /// Fast-paths without allocation when no handle prefix appears.
    pub(crate) async fn expand_bytes(&self, input: Vec<u8>) -> Result<Vec<u8>, ArtifactError> {
        if self.entries.is_empty() {
            return Ok(input);
        }
        let prefix = self.prefix.as_bytes();
        let Some(first_match) = find_subslice(&input, prefix, 0) else {
            return Ok(input);
        };

        // Pass 1: locate verified token spans and pre-compute exact output size.
        let mut spans: Vec<(usize, usize, &str)> = Vec::new();
        let mut expected_len = input.len();
        let mut cursor = first_match;
        while let Some(start) = find_subslice(&input, prefix, cursor) {
            let digits_start = start + prefix.len();
            let mut digits_end = digits_start;
            while digits_end < input.len() && input[digits_end].is_ascii_digit() {
                digits_end += 1;
            }
            if digits_end > digits_start
                && let Ok(token) = std::str::from_utf8(&input[start..digits_end])
                && let Some(entry) = self.entries.get(token)
            {
                let b64_len = usize::try_from(entry.size)
                    .unwrap_or(0)
                    .div_ceil(3)
                    .saturating_mul(4);
                expected_len = expected_len
                    .saturating_sub(digits_end - start)
                    .saturating_add(b64_len);
                spans.push((start, digits_end, token));
                cursor = digits_end;
                continue;
            }
            cursor = start + 1;
        }

        if spans.is_empty() {
            return Ok(input);
        }

        // Pass 2: materialize unique referenced Artifacts once and assemble body.
        let mut encoded_cache: HashMap<&str, String> = HashMap::with_capacity(spans.len());
        let mut output = Vec::with_capacity(expected_len);
        let mut emitted = 0usize;
        for (start, end, token) in spans {
            output.extend_from_slice(&input[emitted..start]);
            if !encoded_cache.contains_key(token) {
                let entry = &self.entries[token];
                let (_, bytes) = entry
                    .store
                    .read_bytes(&entry.principal, &entry.artifact_id, entry.retention)
                    .await?;
                let encoded = base64::engine::general_purpose::STANDARD.encode(bytes);
                encoded_cache.insert(token, encoded);
            }
            output.extend_from_slice(encoded_cache[token].as_bytes());
            emitted = end;
        }
        output.extend_from_slice(&input[emitted..]);
        Ok(output)
    }

    /// Expands all registered handles in an outbound UTF-8 WebSocket text frame.
    pub(crate) async fn expand_text(&self, input: String) -> Result<String, ArtifactError> {
        if self.entries.is_empty() || !input.contains(&self.prefix) {
            return Ok(input);
        }
        let expanded = self.expand_bytes(input.into_bytes()).await?;
        String::from_utf8(expanded).map_err(|error| {
            ArtifactError::Storage(format!("expanded text payload is not valid UTF-8: {error}"))
        })
    }
}

/// Returns whether the target protocol can defer inline base64 materialization
/// to the host network layer.
///
/// Host-side expansion performs literal ASCII token substitution on outbound
/// HTTP/WebSocket request bodies right before transport encoding. Only standard
/// JSON wire protocols whose guests treat `MediaSource::Base64.data` as opaque
/// text can safely use deferred handles. Protocols that sign the serialized
/// body in the guest (AWS Bedrock SigV4), use binary/length-prefixed framing
/// or guest-side compression (e.g. `devin-connect`, `cursor-run-inference-v1`),
/// decode/validate media bytes in the guest (e.g. `kiro-*`), or use any other
/// private vendor protocol (`egress_protocol == None`) must receive eager
/// inline bytes.
pub(crate) fn supports_deferred_inline_media(
    egress_protocol: Option<ProtocolId>,
    vendor_protocol: &str,
) -> bool {
    let normalized = vendor_protocol.trim().to_ascii_lowercase();
    if normalized.contains("bedrock") {
        return false;
    }
    let protocol = egress_protocol
        .map(|id| id.protocol)
        .or_else(|| Protocol::from_identifier(&normalized));
    matches!(
        protocol,
        Some(
            Protocol::OpenAICompatible
                | Protocol::OpenResponses
                | Protocol::AnthropicMessages
                | Protocol::GoogleGemini
                | Protocol::CohereChat
                | Protocol::WatsonxTextChat
                | Protocol::GatewayLanguageModel
        )
    )
}

fn find_subslice(haystack: &[u8], needle: &[u8], from: usize) -> Option<usize> {
    if needle.is_empty() || from >= haystack.len() || haystack.len() - from < needle.len() {
        return None;
    }
    let first = needle[0];
    let last_start = haystack.len() - needle.len();
    let mut pos = from;
    while pos <= last_start {
        let rel = haystack[pos..=last_start]
            .iter()
            .position(|&byte| byte == first)?;
        let candidate = pos + rel;
        if haystack[candidate..candidate + needle.len()] == *needle {
            return Some(candidate);
        }
        pos = candidate + 1;
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use async_trait::async_trait;
    use bytes::Bytes;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use stravia_runtime_contract::artifact::{
        ArtifactByteStream, ArtifactDownload, ArtifactRef, ArtifactSettings,
    };
    use stravia_runtime_contract::protocol::ids::{
        ANTHROPIC_MESSAGES_2023_06_01, BEDROCK_CONVERSE_V1, COHERE_CHAT_V2,
        GATEWAY_LANGUAGE_MODEL_V4, GOOGLE_GEMINI_GENERATE_CONTENT_V1BETA,
        OPEN_RESPONSES_2026_04_24, OPENAI_COMPATIBLE_CHAT_COMPLETIONS_V1, WATSONX_TEXT_CHAT_V1,
    };

    struct MemoryArtifactStore {
        blobs: HashMap<ArtifactId, (String, Bytes)>,
        reads: AtomicUsize,
    }

    #[async_trait]
    impl ArtifactStore for MemoryArtifactStore {
        async fn configure(&self, _settings: &ArtifactSettings) -> Result<(), ArtifactError> {
            Ok(())
        }

        async fn ingest(
            &self,
            _principal: &stravia_runtime_contract::DataPrincipal,
            _mime_type: &str,
            _declared_size: Option<u64>,
            _stream: ArtifactByteStream,
            _retention: Duration,
        ) -> Result<ArtifactRef, ArtifactError> {
            unreachable!()
        }

        async fn download(
            &self,
            _principal: &stravia_runtime_contract::DataPrincipal,
            _id: &ArtifactId,
            _retention: Duration,
            _settings: &ArtifactSettings,
        ) -> Result<ArtifactDownload, ArtifactError> {
            unreachable!()
        }

        async fn download_relay(
            &self,
            _principal: &stravia_runtime_contract::DataPrincipal,
            _id: &ArtifactId,
            _retention: Duration,
            _settings: &ArtifactSettings,
        ) -> Result<ArtifactDownload, ArtifactError> {
            unreachable!()
        }

        async fn read_download(
            &self,
            _token: &str,
        ) -> Result<stravia_runtime_contract::artifact::ArtifactReader, ArtifactError> {
            unreachable!()
        }

        async fn read_bytes(
            &self,
            _principal: &stravia_runtime_contract::DataPrincipal,
            id: &ArtifactId,
            _retention: Duration,
        ) -> Result<(ArtifactRef, Bytes), ArtifactError> {
            self.reads.fetch_add(1, Ordering::Relaxed);
            let (mime, bytes) = self.blobs.get(id).ok_or(ArtifactError::NotFound)?;
            Ok((
                ArtifactRef {
                    id: id.clone(),
                    mime_type: mime.clone(),
                    size: bytes.len() as u64,
                },
                bytes.clone(),
            ))
        }

        async fn open(
            &self,
            _principal: &stravia_runtime_contract::DataPrincipal,
            _id: &ArtifactId,
        ) -> Result<stravia_runtime_contract::artifact::ArtifactReader, ArtifactError> {
            unreachable!()
        }

        async fn extend_retention(
            &self,
            _principal: &stravia_runtime_contract::DataPrincipal,
            _id: &ArtifactId,
            _retention: Duration,
        ) -> Result<(), ArtifactError> {
            Ok(())
        }

        async fn sweep_expired(&self) -> Result<u64, ArtifactError> {
            Ok(0)
        }
    }

    fn principal() -> Principal {
        Principal::new("key-1")
    }

    #[tokio::test]
    async fn expands_deduplicated_handles_and_ignores_spoofed_text() {
        let id_a = ArtifactId::new("a".repeat(64));
        let id_b = ArtifactId::new("b".repeat(64));
        let bytes_a = Bytes::from_static(b"\x89PNG\r\n\x1a\nhello-a");
        let bytes_b = Bytes::from_static(b"\xff\xd8\xff\xe0hello-b");
        let store = Arc::new(MemoryArtifactStore {
            blobs: HashMap::from([
                (id_a.clone(), ("image/png".into(), bytes_a.clone())),
                (id_b.clone(), ("image/jpeg".into(), bytes_b.clone())),
            ]),
            reads: AtomicUsize::new(0),
        });

        let mut registry = InlineMediaRegistry::new();
        let token_a1 = registry.register(
            id_a.clone(),
            bytes_a.len() as u64,
            store.clone(),
            principal(),
            Duration::from_secs(60),
        );
        let token_a2 = registry.register(
            id_a,
            bytes_a.len() as u64,
            store.clone(),
            principal(),
            Duration::from_secs(60),
        );
        assert_eq!(token_a1, token_a2, "same ArtifactId reuses handle");

        let token_b = registry.register(
            id_b,
            bytes_b.len() as u64,
            store.clone(),
            principal(),
            Duration::from_secs(60),
        );
        assert_eq!(registry.len(), 2);

        let spoofed_wrong_nonce = "stravia_b64_00000000000000000000000000000000_0";
        let spoofed_unknown_seq = format!("{}999", registry.prefix);
        let spoofed_uri = format!("stravia://artifacts/{}", "c".repeat(64));

        let payload = serde_json::json!({
            "inline": token_a1,
            "data_uri": format!("data:image/jpeg;base64,{token_b}"),
            "dup": token_a2,
            "user_text": format!("{spoofed_wrong_nonce} {spoofed_unknown_seq} {spoofed_uri}"),
        });
        let expanded = registry
            .expand_bytes(serde_json::to_vec(&payload).unwrap())
            .await
            .unwrap();
        let parsed: serde_json::Value = serde_json::from_slice(&expanded).unwrap();

        let expected_a = base64::engine::general_purpose::STANDARD.encode(&bytes_a);
        let expected_b = base64::engine::general_purpose::STANDARD.encode(&bytes_b);
        assert_eq!(parsed["inline"], expected_a);
        assert_eq!(parsed["dup"], expected_a);
        assert_eq!(
            parsed["data_uri"],
            format!("data:image/jpeg;base64,{expected_b}")
        );
        assert_eq!(
            parsed["user_text"],
            format!("{spoofed_wrong_nonce} {spoofed_unknown_seq} {spoofed_uri}")
        );
        assert_eq!(
            store.reads.load(Ordering::Relaxed),
            2,
            "duplicate handle references must read underlying artifact only once"
        );
    }

    #[test]
    fn only_known_json_protocols_opt_into_deferred_inline_media() {
        // Signed and private/binary/validating protocols must receive eager inline bytes.
        assert!(!supports_deferred_inline_media(
            Some(BEDROCK_CONVERSE_V1),
            "bedrock-converse/converse/v1"
        ));
        assert!(!supports_deferred_inline_media(None, "bedrock"));
        assert!(!supports_deferred_inline_media(None, "devin-connect"));
        assert!(!supports_deferred_inline_media(
            None,
            "devin-connect/get-chat-message/v1"
        ));
        assert!(!supports_deferred_inline_media(
            None,
            "cursor-run-inference-v1"
        ));
        assert!(!supports_deferred_inline_media(
            None,
            "kiro-generate-assistant-response-oauth"
        ));
        assert!(!supports_deferred_inline_media(
            None,
            "kiro-generate-assistant-response-sso-oidc"
        ));
        assert!(!supports_deferred_inline_media(
            None,
            "acme/private-binary-v1"
        ));

        // Standard JSON wire protocols (including Antigravity via Gemini, Claude Code via
        // Anthropic, and Codex via Open Responses) safely support host-side token expansion.
        assert!(supports_deferred_inline_media(
            Some(GOOGLE_GEMINI_GENERATE_CONTENT_V1BETA),
            "google-gemini/generate-content/v1beta"
        ));
        assert!(supports_deferred_inline_media(
            Some(ANTHROPIC_MESSAGES_2023_06_01),
            "anthropic-messages/messages/2023-06-01"
        ));
        assert!(supports_deferred_inline_media(
            Some(OPENAI_COMPATIBLE_CHAT_COMPLETIONS_V1),
            "openai-compatible/chat-completions/v1"
        ));
        assert!(supports_deferred_inline_media(
            Some(OPEN_RESPONSES_2026_04_24),
            "open-responses/responses/2026-04-24"
        ));
        assert!(supports_deferred_inline_media(
            Some(COHERE_CHAT_V2),
            "cohere-chat/chat/v2"
        ));
        assert!(supports_deferred_inline_media(
            Some(WATSONX_TEXT_CHAT_V1),
            "watsonx-text-chat/chat/v1"
        ));
        assert!(supports_deferred_inline_media(
            Some(GATEWAY_LANGUAGE_MODEL_V4),
            "gateway-language-model/language-model/v4"
        ));
        assert!(supports_deferred_inline_media(
            None,
            "google-gemini/generate-content/v1beta"
        ));
    }
}
