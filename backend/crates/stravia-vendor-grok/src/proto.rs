//! Minimal protobuf wire codec and ConnectRPC framing for Cursor / Grok Build unified.
//!
//! Wire field numbers match the protobuf descriptors extracted from
//! Grok Build 2.0.25 (`xai-grok-agent-host.cjs`, `aiserver.v1.*`).

use std::io::Read as _;

use flate2::read::GzDecoder;
use serde_json::{Map, Value};

const MAX_CONNECT_FRAME: usize = 16 * 1024 * 1024;
const MAX_DECOMPRESSED_FRAME: usize = 32 * 1024 * 1024;

// ── Primitive protobuf wire writer ────────────────────────────────────────────

#[derive(Default, Clone)]
pub(crate) struct ProtoWriter {
    buf: Vec<u8>,
}

impl ProtoWriter {
    pub(crate) fn new() -> Self {
        Self { buf: Vec::new() }
    }

    pub(crate) fn into_bytes(self) -> Vec<u8> {
        self.buf
    }

    pub(crate) fn write_tag(&mut self, field: u32, wire_type: u8) {
        self.write_varint(((field as u64) << 3) | (wire_type as u64));
    }

    pub(crate) fn write_varint(&mut self, mut value: u64) {
        loop {
            let mut byte = (value & 0x7f) as u8;
            value >>= 7;
            if value != 0 {
                byte |= 0x80;
            }
            self.buf.push(byte);
            if value == 0 {
                break;
            }
        }
    }

    pub(crate) fn write_bool(&mut self, field: u32, value: bool) {
        if value {
            self.write_tag(field, 0);
            self.buf.push(1);
        }
    }

    pub(crate) fn write_bool_always(&mut self, field: u32, value: bool) {
        self.write_tag(field, 0);
        self.buf.push(u8::from(value));
    }

    #[cfg(test)]
    pub(crate) fn write_u64(&mut self, field: u32, value: u64) {
        if value != 0 {
            self.write_tag(field, 0);
            self.write_varint(value);
        }
    }

    pub(crate) fn write_i64_always(&mut self, field: u32, value: i64) {
        self.write_tag(field, 0);
        self.write_varint(value as u64);
    }

    pub(crate) fn write_i32(&mut self, field: u32, value: i32) {
        if value != 0 {
            self.write_tag(field, 0);
            self.write_varint(value as u64);
        }
    }

    pub(crate) fn write_enum(&mut self, field: u32, value: i32) {
        if value != 0 {
            self.write_tag(field, 0);
            self.write_varint(value as u64);
        }
    }

    pub(crate) fn write_f64(&mut self, field: u32, value: f64) {
        self.write_tag(field, 1);
        self.buf.extend_from_slice(&value.to_le_bytes());
    }

    pub(crate) fn write_f32(&mut self, field: u32, value: f32) {
        self.write_tag(field, 5);
        self.buf.extend_from_slice(&value.to_le_bytes());
    }

    pub(crate) fn write_string(&mut self, field: u32, value: &str) {
        if !value.is_empty() {
            self.write_bytes_always(field, value.as_bytes());
        }
    }

    pub(crate) fn write_string_always(&mut self, field: u32, value: &str) {
        self.write_bytes_always(field, value.as_bytes());
    }

    pub(crate) fn write_bytes(&mut self, field: u32, value: &[u8]) {
        if !value.is_empty() {
            self.write_bytes_always(field, value);
        }
    }

    pub(crate) fn write_bytes_always(&mut self, field: u32, value: &[u8]) {
        self.write_tag(field, 2);
        self.write_varint(value.len() as u64);
        self.buf.extend_from_slice(value);
    }

    pub(crate) fn write_message(&mut self, field: u32, body: &[u8]) {
        self.write_bytes_always(field, body);
    }
}

// ── Primitive protobuf wire reader ────────────────────────────────────────────

#[derive(Debug, Clone, Copy)]
pub(crate) enum WireField<'a> {
    Varint(u64),
    Fixed64([u8; 8]),
    Bytes(&'a [u8]),
    Fixed32([u8; 4]),
}

impl<'a> WireField<'a> {
    pub(crate) fn as_u64(self) -> Option<u64> {
        match self {
            Self::Varint(v) => Some(v),
            _ => None,
        }
    }

    pub(crate) fn as_i64(self) -> Option<i64> {
        self.as_u64().map(|v| v as i64)
    }

    pub(crate) fn as_i32(self) -> Option<i32> {
        self.as_u64().map(|v| v as i32)
    }

    pub(crate) fn as_bool(self) -> Option<bool> {
        self.as_u64().map(|v| v != 0)
    }

    pub(crate) fn as_f64(self) -> Option<f64> {
        match self {
            Self::Fixed64(b) => Some(f64::from_le_bytes(b)),
            Self::Fixed32(b) => Some(f64::from(f32::from_le_bytes(b))),
            _ => None,
        }
    }

    pub(crate) fn as_bytes(self) -> Option<&'a [u8]> {
        match self {
            Self::Bytes(b) => Some(b),
            _ => None,
        }
    }

    pub(crate) fn as_str(self) -> Option<&'a str> {
        std::str::from_utf8(self.as_bytes()?).ok()
    }
}

pub(crate) struct ProtoReader<'a> {
    data: &'a [u8],
    pos: usize,
}

impl<'a> ProtoReader<'a> {
    pub(crate) fn new(data: &'a [u8]) -> Self {
        Self { data, pos: 0 }
    }

    pub(crate) fn next_field(&mut self) -> Result<Option<(u32, WireField<'a>)>, String> {
        if self.pos >= self.data.len() {
            return Ok(None);
        }
        let tag = self.read_varint()?;
        let field = u32::try_from(tag >> 3).map_err(|_| "protobuf field number overflow")?;
        if field == 0 {
            return Err("invalid protobuf field number 0".into());
        }
        let wire_type = (tag & 0x07) as u8;
        let value = match wire_type {
            0 => WireField::Varint(self.read_varint()?),
            1 => {
                let slice = self.read_slice(8)?;
                WireField::Fixed64(slice.try_into().unwrap())
            }
            2 => {
                let len =
                    usize::try_from(self.read_varint()?).map_err(|_| "protobuf length overflow")?;
                WireField::Bytes(self.read_slice(len)?)
            }
            5 => {
                let slice = self.read_slice(4)?;
                WireField::Fixed32(slice.try_into().unwrap())
            }
            other => return Err(format!("unsupported protobuf wire type {other}")),
        };
        Ok(Some((field, value)))
    }

    fn read_varint(&mut self) -> Result<u64, String> {
        let mut out = 0u64;
        let mut shift = 0u32;
        for _ in 0..10 {
            let byte = *self
                .data
                .get(self.pos)
                .ok_or_else(|| "truncated protobuf varint".to_owned())?;
            self.pos += 1;
            out |= u64::from(byte & 0x7f)
                .checked_shl(shift)
                .ok_or_else(|| "protobuf varint overflow".to_owned())?;
            if byte & 0x80 == 0 {
                return Ok(out);
            }
            shift += 7;
        }
        Err("protobuf varint exceeds 10 bytes".into())
    }

    fn read_slice(&mut self, len: usize) -> Result<&'a [u8], String> {
        let end = self
            .pos
            .checked_add(len)
            .ok_or_else(|| "protobuf slice overflow".to_owned())?;
        if end > self.data.len() {
            return Err("truncated protobuf bytes".into());
        }
        let slice = &self.data[self.pos..end];
        self.pos = end;
        Ok(slice)
    }
}

// ── google.protobuf.Struct / Value ────────────────────────────────────────────

pub(crate) fn encode_struct(obj: &Map<String, Value>) -> Vec<u8> {
    let mut out = ProtoWriter::new();
    for (k, v) in obj {
        let mut entry = ProtoWriter::new();
        entry.write_string_always(1, k);
        entry.write_message(2, &encode_proto_value(v));
        out.write_message(1, &entry.into_bytes());
    }
    out.into_bytes()
}

pub(crate) fn encode_proto_value(value: &Value) -> Vec<u8> {
    let mut out = ProtoWriter::new();
    match value {
        Value::Null => {
            out.write_tag(1, 0);
            out.write_varint(0);
        }
        Value::Number(n) => {
            let num = n
                .as_f64()
                .or_else(|| n.as_i64().map(|v| v as f64))
                .or_else(|| n.as_u64().map(|v| v as f64))
                .unwrap_or(0.0);
            out.write_f64(2, num);
        }
        Value::String(s) => out.write_string_always(3, s),
        Value::Bool(b) => out.write_bool_always(4, *b),
        Value::Object(obj) => out.write_message(5, &encode_struct(obj)),
        Value::Array(items) => {
            let mut list = ProtoWriter::new();
            for item in items {
                list.write_message(1, &encode_proto_value(item));
            }
            out.write_message(6, &list.into_bytes());
        }
    }
    out.into_bytes()
}

// ── ConnectRPC streaming envelope framing ─────────────────────────────────────

pub(crate) fn encode_connect_frame(payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(5 + payload.len());
    out.push(0x00);
    out.extend_from_slice(&(payload.len() as u32).to_be_bytes());
    out.extend_from_slice(payload);
    out
}

#[derive(Debug, Clone)]
pub(crate) struct ConnectFrame {
    pub(crate) flags: u8,
    pub(crate) payload: Vec<u8>,
}

impl ConnectFrame {
    pub(crate) fn is_end_stream(&self) -> bool {
        self.flags & 0x02 != 0
    }
}

#[derive(Default)]
pub(crate) struct ConnectFrameDecoder {
    buf: Vec<u8>,
}

impl ConnectFrameDecoder {
    pub(crate) fn new() -> Self {
        Self { buf: Vec::new() }
    }

    pub(crate) fn push(&mut self, chunk: &[u8]) {
        self.buf.extend_from_slice(chunk);
    }

    pub(crate) fn has_trailing_bytes(&self) -> bool {
        !self.buf.is_empty()
    }

    pub(crate) fn next_frame(&mut self) -> Result<Option<ConnectFrame>, String> {
        if self.buf.len() < 5 {
            return Ok(None);
        }
        let flags = self.buf[0];
        let len = u32::from_be_bytes([self.buf[1], self.buf[2], self.buf[3], self.buf[4]]) as usize;
        if len > MAX_CONNECT_FRAME {
            return Err(format!("ConnectRPC frame length {len} exceeds limit"));
        }
        if self.buf.len() < 5 + len {
            return Ok(None);
        }
        let raw = self.buf[5..5 + len].to_vec();
        self.buf.drain(..5 + len);
        let payload = if flags & 0x01 != 0 {
            let mut decoder = GzDecoder::new(raw.as_slice());
            let mut decompressed = Vec::new();
            let mut limited = (&mut decoder).take((MAX_DECOMPRESSED_FRAME + 1) as u64);
            limited
                .read_to_end(&mut decompressed)
                .map_err(|e| format!("failed to gunzip ConnectRPC frame: {e}"))?;
            if decompressed.len() > MAX_DECOMPRESSED_FRAME {
                return Err("decompressed ConnectRPC frame exceeds limit".into());
            }
            decompressed
        } else {
            raw
        };
        Ok(Some(ConnectFrame { flags, payload }))
    }
}

// ── BidiService messages ──────────────────────────────────────────────────────

pub(crate) fn encode_bidi_request_id(request_id: &str) -> Vec<u8> {
    let mut w = ProtoWriter::new();
    w.write_string(1, request_id);
    w.into_bytes()
}

pub(crate) fn encode_bidi_append_request(
    request_id: &str,
    append_seqno: i64,
    data_binary: &[u8],
) -> Vec<u8> {
    let mut w = ProtoWriter::new();
    w.write_message(2, &encode_bidi_request_id(request_id));
    w.write_i64_always(3, append_seqno);
    w.write_bytes_always(4, data_binary);
    w.into_bytes()
}

// ── RunInference client messages ──────────────────────────────────────────────

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) struct ModelParameter {
    pub(crate) id: String,
    pub(crate) value: String,
}

pub(crate) fn encode_requested_model(
    model_id: &str,
    max_mode: bool,
    parameters: &[ModelParameter],
) -> Vec<u8> {
    let mut w = ProtoWriter::new();
    w.write_string(1, model_id);
    w.write_bool(2, max_mode);
    for param in parameters {
        let mut pw = ProtoWriter::new();
        pw.write_string(1, &param.id);
        pw.write_string(2, &param.value);
        w.write_message(3, &pw.into_bytes());
    }
    w.into_bytes()
}

pub(crate) struct RoutingMessage<'a> {
    pub(crate) role: i32, // 1 = user, 2 = assistant
    pub(crate) text: &'a str,
}

pub(crate) struct RunConversation {
    pub(crate) id: String,
    pub(crate) fork_source: Option<String>,
}

pub(crate) fn encode_run_request(
    conversation: &RunConversation,
    model_id: &str,
    max_mode: bool,
    parameters: &[ModelParameter],
    routing_messages: &[RoutingMessage<'_>],
) -> Vec<u8> {
    let mut w = ProtoWriter::new();
    w.write_string(1, &conversation.id);
    w.write_message(3, &encode_requested_model(model_id, max_mode, parameters));
    for msg in routing_messages {
        let mut rm = ProtoWriter::new();
        rm.write_enum(1, msg.role);
        rm.write_string(2, msg.text);
        w.write_message(4, &rm.into_bytes());
    }
    w.write_string(5, "agent");
    w.write_bool(10, true); // supports_long_reasoning_reminder
    let resumed = routing_messages.iter().any(|msg| msg.role == 2);
    w.write_string(16, if resumed { "agent" } else { "unspecified" });
    w.write_bool(17, true); // supports_agent_loop_error
    if let Some(source) = &conversation.fork_source {
        w.write_string(28, source); // prompt_cache_key
    }
    w.into_bytes()
}

pub(crate) fn encode_client_run_request(run_request: &[u8]) -> Vec<u8> {
    let mut w = ProtoWriter::new();
    w.write_message(1, run_request);
    w.into_bytes()
}

pub(crate) fn encode_client_invoke_model(
    invocation_id: &str,
    stream_request: &[u8],
    config_fingerprint: &[u8],
) -> Vec<u8> {
    let mut inv = ProtoWriter::new();
    inv.write_string(1, invocation_id);
    inv.write_message(2, stream_request);
    inv.write_bytes(6, config_fingerprint);
    let mut w = ProtoWriter::new();
    w.write_message(2, &inv.into_bytes());
    w.into_bytes()
}

pub(crate) fn encode_client_finish_run(aborted: bool, turn_completed: bool) -> Vec<u8> {
    let mut fin = ProtoWriter::new();
    fin.write_bool(1, aborted);
    fin.write_bool(2, turn_completed);
    let mut w = ProtoWriter::new();
    w.write_message(4, &fin.into_bytes());
    w.into_bytes()
}

// ── RunInference server messages ──────────────────────────────────────────────

#[derive(Debug, Clone)]
pub(crate) enum RunInferenceServerMessage {
    RunReady {
        resolved_model: Option<String>,
        config_fingerprint: Vec<u8>,
    },
    InvocationResponse {
        stream_response: Box<InferenceStreamResponse>,
    },
    InvocationEnd {
        error: Option<RunInferenceError>,
    },
    Heartbeat,
    Other,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct CursorErrorDetails {
    pub(crate) error_code: Option<i32>,
    pub(crate) title: Option<String>,
    pub(crate) detail: Option<String>,
    pub(crate) is_retryable: Option<bool>,
    pub(crate) provider_status_code: Option<u16>,
}

#[derive(Debug, Clone, Default)]
pub(crate) struct RunInferenceError {
    pub(crate) code: String,
    pub(crate) message: String,
    pub(crate) details: Option<CursorErrorDetails>,
}

#[derive(Debug, Clone, Default)]
pub(crate) struct InferenceStreamResponse {
    pub(crate) text_delta: Option<String>,
    pub(crate) thinking: Option<ThinkingPart>,
    pub(crate) tool_call: Option<ToolCallPart>,
    pub(crate) usage: Option<UsageInfo>,
    pub(crate) response_model: Option<String>,
    pub(crate) response_id: Option<String>,
    pub(crate) error: Option<StreamError>,
}

#[derive(Debug, Clone, Default)]
pub(crate) struct ThinkingPart {
    pub(crate) text: String,
    pub(crate) signature: Option<String>,
    pub(crate) redacted_thinking: Option<String>,
}

#[derive(Debug, Clone, Default)]
pub(crate) struct ToolCallPart {
    pub(crate) tool_call_id: String,
    pub(crate) tool_name: String,
    pub(crate) args_delta: Option<String>,
    pub(crate) is_complete: bool,
}

#[derive(Debug, Clone, Default)]
pub(crate) struct UsageInfo {
    pub(crate) input_tokens: u32,
    pub(crate) output_tokens: u32,
    pub(crate) cache_read_tokens: Option<u32>,
    pub(crate) cache_write_tokens: Option<u32>,
    pub(crate) reasoning_tokens: Option<u32>,
}

#[derive(Debug, Clone, Default)]
pub(crate) struct StreamError {
    pub(crate) message: String,
    pub(crate) code: String,
}

pub(crate) fn decode_server_message(bytes: &[u8]) -> Result<RunInferenceServerMessage, String> {
    let mut reader = ProtoReader::new(bytes);
    let mut msg = RunInferenceServerMessage::Other;
    while let Some((field, val)) = reader.next_field()? {
        match field {
            1 => msg = RunInferenceServerMessage::Heartbeat,
            2 => {
                if let Some(body) = val.as_bytes() {
                    let mut rr = ProtoReader::new(body);
                    let mut resolved_model = None;
                    let mut config_fingerprint = Vec::new();
                    while let Some((f, v)) = rr.next_field()? {
                        match f {
                            1 => {
                                if let Some(mb) = v.as_bytes() {
                                    resolved_model = decode_model_id(mb)?;
                                }
                            }
                            17 => {
                                if let Some(fp) = v.as_bytes() {
                                    config_fingerprint = fp.to_vec();
                                }
                            }
                            _ => {}
                        }
                    }
                    msg = RunInferenceServerMessage::RunReady {
                        resolved_model,
                        config_fingerprint,
                    };
                }
            }
            3 => {
                if let Some(body) = val.as_bytes() {
                    let mut ir = ProtoReader::new(body);
                    let mut stream_response = InferenceStreamResponse::default();
                    while let Some((f, v)) = ir.next_field()? {
                        if f == 2
                            && let Some(sb) = v.as_bytes()
                        {
                            stream_response = decode_stream_response(sb)?;
                        }
                    }
                    msg = RunInferenceServerMessage::InvocationResponse {
                        stream_response: Box::new(stream_response),
                    };
                }
            }
            4 => {
                if let Some(body) = val.as_bytes() {
                    let mut ie = ProtoReader::new(body);
                    let mut error = None;
                    while let Some((f, v)) = ie.next_field()? {
                        if f == 2
                            && let Some(eb) = v.as_bytes()
                        {
                            error = Some(decode_invocation_error(eb)?);
                        }
                    }
                    msg = RunInferenceServerMessage::InvocationEnd { error };
                }
            }
            _ => {}
        }
    }
    Ok(msg)
}

fn decode_model_id(bytes: &[u8]) -> Result<Option<String>, String> {
    let mut r = ProtoReader::new(bytes);
    while let Some((f, v)) = r.next_field()? {
        if f == 1
            && let Some(s) = v.as_str()
            && !s.is_empty()
        {
            return Ok(Some(s.to_owned()));
        }
    }
    Ok(None)
}

fn connect_code_name(code: i32) -> &'static str {
    match code {
        3 => "invalid_argument",
        7 => "permission_denied",
        8 => "resource_exhausted",
        9 => "failed_precondition",
        11 => "out_of_range",
        14 => "unavailable",
        16 => "unauthenticated",
        _ => "internal",
    }
}

pub(crate) fn error_details_enum_name(code: i32) -> Option<&'static str> {
    match code {
        1 => Some("ERROR_BAD_API_KEY"),
        2 => Some("ERROR_NOT_LOGGED_IN"),
        3 => Some("ERROR_INVALID_AUTH_ID"),
        4 => Some("ERROR_NOT_HIGH_ENOUGH_PERMISSIONS"),
        5 => Some("ERROR_BAD_MODEL_NAME"),
        7 => Some("ERROR_FREE_USER_RATE_LIMIT_EXCEEDED"),
        8 => Some("ERROR_PRO_USER_RATE_LIMIT_EXCEEDED"),
        9 => Some("ERROR_FREE_USER_USAGE_LIMIT"),
        10 => Some("ERROR_PRO_USER_USAGE_LIMIT"),
        11 => Some("ERROR_AUTH_TOKEN_NOT_FOUND"),
        12 => Some("ERROR_AUTH_TOKEN_EXPIRED"),
        23 => Some("ERROR_PRO_USER_ONLY"),
        25 => Some("ERROR_TIMEOUT"),
        36 => Some("ERROR_BAD_REQUEST"),
        41 => Some("ERROR_RESOURCE_EXHAUSTED"),
        50 => Some("ERROR_RATE_LIMITED"),
        51 => Some("ERROR_RATE_LIMITED_CHANGEABLE"),
        57 => Some("ERROR_PROVIDER_ERROR"),
        58 => Some("ERROR_MODEL_BLOCKED"),
        59 => Some("ERROR_INTERNAL"),
        60 => Some("ERROR_MAX_MODE_REQUIRED"),
        61 => Some("ERROR_MODEL_NO_LONGER_SUPPORTED"),
        _ => None,
    }
}

/// Decodes `aiserver.v1.ErrorDetails` (`1 error`, `2 details: CustomErrorDetails`).
pub(crate) fn decode_error_details(bytes: &[u8]) -> Result<CursorErrorDetails, String> {
    let mut r = ProtoReader::new(bytes);
    let mut out = CursorErrorDetails::default();
    while let Some((f, v)) = r.next_field()? {
        match f {
            1 => out.error_code = v.as_i32(),
            2 => {
                if let Some(cb) = v.as_bytes() {
                    let mut cr = ProtoReader::new(cb);
                    while let Some((cf, cv)) = cr.next_field()? {
                        match cf {
                            1 => {
                                if let Some(s) = cv.as_str()
                                    && !s.trim().is_empty()
                                {
                                    out.title = Some(s.trim().to_owned());
                                }
                            }
                            2 => {
                                if let Some(s) = cv.as_str()
                                    && !s.trim().is_empty()
                                {
                                    out.detail = Some(s.trim().to_owned());
                                }
                            }
                            4 => out.is_retryable = cv.as_bool(),
                            7 => {
                                if let Some(entry) = cv.as_bytes() {
                                    let mut er = ProtoReader::new(entry);
                                    let mut key = None;
                                    let mut val = None;
                                    while let Some((ef, ev)) = er.next_field()? {
                                        match ef {
                                            1 => key = ev.as_str(),
                                            2 => val = ev.as_str(),
                                            _ => {}
                                        }
                                    }
                                    if key == Some("providerStatusCode")
                                        && let Some(code) = val.and_then(|s| s.trim().parse().ok())
                                    {
                                        out.provider_status_code = Some(code);
                                    }
                                }
                            }
                            _ => {}
                        }
                    }
                }
            }
            _ => {}
        }
    }
    Ok(out)
}

fn decode_invocation_error(bytes: &[u8]) -> Result<RunInferenceError, String> {
    let mut r = ProtoReader::new(bytes);
    let mut err = RunInferenceError::default();
    while let Some((f, v)) = r.next_field()? {
        match f {
            1 => {
                if let Some(code) = v.as_i32() {
                    err.code = connect_code_name(code).to_owned();
                } else if let Some(s) = v.as_str() {
                    err.code = s.to_owned();
                }
            }
            2 => {
                if let Some(s) = v.as_str() {
                    err.message = s.to_owned();
                }
            }
            3 => {
                if let Some(detail_bytes) = v.as_bytes() {
                    let mut dr = ProtoReader::new(detail_bytes);
                    let mut type_name = None;
                    let mut value_bytes = None;
                    while let Some((df, dv)) = dr.next_field()? {
                        match df {
                            1 => type_name = dv.as_str(),
                            2 => value_bytes = dv.as_bytes(),
                            _ => {}
                        }
                    }
                    if type_name.is_some_and(|t| t.ends_with("ErrorDetails"))
                        && let Some(vb) = value_bytes
                        && let Ok(parsed) = decode_error_details(vb)
                    {
                        err.details = Some(parsed);
                    }
                }
            }
            _ => {}
        }
    }
    Ok(err)
}

fn decode_stream_response(bytes: &[u8]) -> Result<InferenceStreamResponse, String> {
    let mut r = ProtoReader::new(bytes);
    let mut out = InferenceStreamResponse::default();
    while let Some((f, v)) = r.next_field()? {
        let Some(body) = v.as_bytes() else {
            continue;
        };
        match f {
            // 1: text_part (InferenceTextStreamPart: 1 text, 2 is_final)
            1 => {
                let mut tr = ProtoReader::new(body);
                while let Some((tf, tv)) = tr.next_field()? {
                    if tf == 1
                        && let Some(s) = tv.as_str()
                    {
                        out.text_delta = Some(s.to_owned());
                    }
                }
            }
            // 2: tool_call_part (InferenceToolCallStreamPart: 1 tool_call_id, 2 tool_name, 3 args, 4 is_complete)
            2 => {
                let mut tr = ProtoReader::new(body);
                let mut part = ToolCallPart::default();
                while let Some((tf, tv)) = tr.next_field()? {
                    match tf {
                        1 => {
                            if let Some(s) = tv.as_str() {
                                part.tool_call_id = s.to_owned();
                            }
                        }
                        2 => {
                            if let Some(s) = tv.as_str() {
                                part.tool_name = s.to_owned();
                            }
                        }
                        3 => {
                            if let Some(s) = tv.as_str() {
                                part.args_delta = Some(s.to_owned());
                            }
                        }
                        4 => {
                            if let Some(b) = tv.as_bool() {
                                part.is_complete = b;
                            }
                        }
                        _ => {}
                    }
                }
                out.tool_call = Some(part);
            }
            // 3: usage (InferenceUsageInfo: 1 prompt_tokens, 2 completion_tokens, 3 total_tokens)
            3 => {
                let mut ur = ProtoReader::new(body);
                let mut u = UsageInfo::default();
                while let Some((uf, uv)) = ur.next_field()? {
                    match uf {
                        1 => u.input_tokens = uv.as_u64().unwrap_or(0) as u32,
                        2 => u.output_tokens = uv.as_u64().unwrap_or(0) as u32,
                        _ => {}
                    }
                }
                out.usage = Some(u);
            }
            // 4: response_info (InferenceResponseInfo: 1 id, 2 model, 5 error_message)
            4 => {
                let mut rr = ProtoReader::new(body);
                while let Some((rf, rv)) = rr.next_field()? {
                    match rf {
                        1 => {
                            if let Some(s) = rv.as_str()
                                && !s.is_empty()
                            {
                                out.response_id = Some(s.to_owned());
                            }
                        }
                        2 => {
                            if let Some(s) = rv.as_str()
                                && !s.is_empty()
                            {
                                out.response_model = Some(s.to_owned());
                            }
                        }
                        5 => {
                            if let Some(s) = rv.as_str()
                                && !s.is_empty()
                                && out.error.is_none()
                            {
                                out.error = Some(StreamError {
                                    message: s.to_owned(),
                                    code: "internal".into(),
                                });
                            }
                        }
                        _ => {}
                    }
                }
            }
            // 5: extended_usage (InferenceExtendedUsageInfo: 1 input, 2 output, 3 cache_read, 4 cache_write, 5 max_tokens, 6 reasoning_tokens)
            5 => {
                let mut ur = ProtoReader::new(body);
                let mut u = UsageInfo::default();
                while let Some((uf, uv)) = ur.next_field()? {
                    match uf {
                        1 => u.input_tokens = uv.as_u64().unwrap_or(0) as u32,
                        2 => u.output_tokens = uv.as_u64().unwrap_or(0) as u32,
                        3 => u.cache_read_tokens = uv.as_u64().map(|v| v as u32),
                        4 => u.cache_write_tokens = uv.as_u64().map(|v| v as u32),
                        6 => u.reasoning_tokens = uv.as_u64().map(|v| v as u32),
                        _ => {}
                    }
                }
                out.usage = Some(u);
            }
            // 8: error (InferenceStreamError: 1 message, 2 code, 3 is_input_token_limit_error, 4 is_output_token_limit_error, 5 error_type)
            8 => {
                let mut er = ProtoReader::new(body);
                let mut err = StreamError::default();
                while let Some((ef, ev)) = er.next_field()? {
                    match ef {
                        1 => {
                            if let Some(s) = ev.as_str() {
                                err.message = s.to_owned();
                            }
                        }
                        2 => {
                            if let Some(s) = ev.as_str() {
                                err.code = s.to_owned();
                            }
                        }
                        _ => {}
                    }
                }
                out.error = Some(err);
            }
            // 9: thinking_part (InferenceThinkingStreamPart: 1 text, 2 signature, 3 is_final, 6 redacted_data)
            9 => {
                let mut tr = ProtoReader::new(body);
                let mut part = ThinkingPart::default();
                while let Some((tf, tv)) = tr.next_field()? {
                    match tf {
                        1 => {
                            if let Some(s) = tv.as_str() {
                                part.text = s.to_owned();
                            }
                        }
                        2 => {
                            if let Some(s) = tv.as_str()
                                && !s.is_empty()
                            {
                                part.signature = Some(s.to_owned());
                            }
                        }
                        6 => {
                            if let Some(s) = tv.as_str()
                                && !s.is_empty()
                            {
                                part.redacted_thinking = Some(s.to_owned());
                            }
                        }
                        _ => {}
                    }
                }
                out.thinking = Some(part);
            }
            _ => {}
        }
    }
    Ok(out)
}

// ── DashboardService allowance messages ───────────────────────────────────────

#[derive(Debug, Clone, Default)]
pub(crate) struct PeriodUsage {
    pub(crate) billing_cycle_start_ms: Option<i64>,
    pub(crate) billing_cycle_end_ms: Option<i64>,
    pub(crate) enabled: bool,
    pub(crate) plan_usage: Option<PlanUsage>,
    pub(crate) spend_limit_usage: Option<SpendLimitUsage>,
}

#[derive(Debug, Clone, Default)]
pub(crate) struct PlanUsage {
    pub(crate) total_spend: i32,
    pub(crate) included_spend: i32,
    pub(crate) bonus_spend: i32,
    pub(crate) remaining: i32,
    pub(crate) limit: i32,
    pub(crate) total_percent_used: Option<f64>,
}

#[derive(Debug, Clone, Default)]
pub(crate) struct SpendLimitUsage {
    pub(crate) pooled_limit: Option<i64>,
    pub(crate) individual_limit: Option<i32>,
    pub(crate) individual_used: Option<i32>,
    pub(crate) individual_remaining: Option<i32>,
    pub(crate) limit_type: Option<String>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) enum IncludedUsagePeriod {
    #[default]
    Unspecified,
    Monthly,
    Weekly,
}

#[derive(Debug, Clone, Default)]
pub(crate) struct PlanInfo {
    pub(crate) plan_name: Option<String>,
    pub(crate) included_amount_cents: Option<i32>,
    pub(crate) price: Option<String>,
    pub(crate) billing_cycle_end_ms: Option<i64>,
    pub(crate) included_usage_period: IncludedUsagePeriod,
    pub(crate) included_usage_resets_at_ms: Option<i64>,
}

/// Decoded `aiserver.v1.GetHardLimitResponse`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct HardLimit {
    /// Pay-as-you-go hard limit in whole USD (`2_147_483_647` means unlimited).
    pub(crate) hard_limit: i32,
    pub(crate) no_usage_based_allowed: bool,
}

pub(crate) fn decode_current_period_usage(bytes: &[u8]) -> Result<PeriodUsage, String> {
    let mut r = ProtoReader::new(bytes);
    let mut out = PeriodUsage::default();
    while let Some((f, v)) = r.next_field()? {
        match f {
            1 => out.billing_cycle_start_ms = v.as_i64(),
            2 => out.billing_cycle_end_ms = v.as_i64(),
            3 => {
                if let Some(pb) = v.as_bytes() {
                    let mut pr = ProtoReader::new(pb);
                    let mut pu = PlanUsage::default();
                    while let Some((pf, pv)) = pr.next_field()? {
                        match pf {
                            1 => pu.total_spend = pv.as_i32().unwrap_or(0),
                            2 => pu.included_spend = pv.as_i32().unwrap_or(0),
                            3 => pu.bonus_spend = pv.as_i32().unwrap_or(0),
                            4 => pu.remaining = pv.as_i32().unwrap_or(0),
                            5 => pu.limit = pv.as_i32().unwrap_or(0),
                            14 => pu.total_percent_used = pv.as_f64(),
                            _ => {}
                        }
                    }
                    out.plan_usage = Some(pu);
                }
            }
            4 => {
                if let Some(sb) = v.as_bytes() {
                    let mut sr = ProtoReader::new(sb);
                    let mut su = SpendLimitUsage::default();
                    while let Some((sf, sv)) = sr.next_field()? {
                        match sf {
                            2 => su.pooled_limit = sv.as_i64(),
                            5 => su.individual_limit = sv.as_i32(),
                            6 => su.individual_used = sv.as_i32(),
                            7 => su.individual_remaining = sv.as_i32(),
                            8 => {
                                if let Some(s) = sv.as_str()
                                    && !s.is_empty()
                                {
                                    su.limit_type = Some(s.to_owned());
                                }
                            }
                            _ => {}
                        }
                    }
                    out.spend_limit_usage = Some(su);
                }
            }
            6 => out.enabled = v.as_bool().unwrap_or(false),
            _ => {}
        }
    }
    Ok(out)
}

pub(crate) fn decode_plan_info(bytes: &[u8]) -> Result<PlanInfo, String> {
    let mut r = ProtoReader::new(bytes);
    let mut out = PlanInfo::default();
    while let Some((f, v)) = r.next_field()? {
        if f == 1
            && let Some(pb) = v.as_bytes()
        {
            let mut pr = ProtoReader::new(pb);
            while let Some((pf, pv)) = pr.next_field()? {
                match pf {
                    1 => {
                        if let Some(s) = pv.as_str()
                            && !s.is_empty()
                        {
                            out.plan_name = Some(s.to_owned());
                        }
                    }
                    2 => out.included_amount_cents = pv.as_i32(),
                    3 => {
                        if let Some(s) = pv.as_str()
                            && !s.is_empty()
                        {
                            out.price = Some(s.to_owned());
                        }
                    }
                    4 => out.billing_cycle_end_ms = pv.as_i64(),
                    6 => {
                        out.included_usage_period = match pv.as_i32() {
                            Some(1) => IncludedUsagePeriod::Monthly,
                            Some(2) => IncludedUsagePeriod::Weekly,
                            _ => IncludedUsagePeriod::Unspecified,
                        };
                    }
                    7 => out.included_usage_resets_at_ms = pv.as_i64(),
                    _ => {}
                }
            }
        }
    }
    Ok(out)
}

pub(crate) fn decode_hard_limit(bytes: &[u8]) -> Result<HardLimit, String> {
    let mut r = ProtoReader::new(bytes);
    let mut out = HardLimit::default();
    while let Some((f, v)) = r.next_field()? {
        match f {
            1 => out.hard_limit = v.as_i32().unwrap_or(0),
            2 => out.no_usage_based_allowed = v.as_bool().unwrap_or(false),
            _ => {}
        }
    }
    Ok(out)
}
