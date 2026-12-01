//! Directional adjacently-tagged JSON control-plane envelopes
//! ([`PlatformToWorkerMessage`] and [`WorkerToPlatformMessage`]) and bounded
//! control-frame serialization/deserialization enforcing
//! [`crate::constants::MAX_CONTROL_FRAME_BYTES`].

use std::io::{self, Write};

use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

use crate::component::{
    ComponentFinished, ComponentInstall, ComponentPreflight, ComponentPreflightResult,
    ComponentProgress, ComponentUninstall,
};
use crate::constants::MAX_CONTROL_FRAME_BYTES;
use crate::control::{
    CapacityUpdate, CredentialRotate, CredentialRotated, DrainNotice, EntitlementUpdate, Heartbeat,
    Hello, HelloAck, InventoryUpdate, ServerGoingAway,
};
use crate::extension::{ExtCancel, ExtEvent, ExtRequest, ExtResponse};
use crate::model_download::{
    HubResolveRequest, HubResolveResponse, ModelDownloadAck, ModelDownloadCancel,
    ModelDownloadFinished, ModelDownloadPause, ModelDownloadProgress, ModelDownloadResume,
    ModelDownloadStart,
};
use crate::model_ops::{
    ModelDeleteRequest, ModelDeleteResponse, ModelImportLocalRequest, ModelImportLocalResponse,
    ModelProbeLocalRequest, ModelProbeLocalResponse, StorageGcRequest, StorageGcResponse,
};
use crate::stream::{OpenStream, OpenStreamAck, OpenStreamRejected};
use crate::task::{TaskAck, TaskCancel, TaskFinished, TaskProgress, TaskSubmit};

/// Top-level adjacently-tagged control-plane envelope sent from Platform to Worker.
///
/// Serializes on the wire as `{"type": "<snake_case_variant>", "data": { ... }}`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", content = "data", rename_all = "snake_case")]
pub enum PlatformToWorkerMessage {
    HelloAck(Box<HelloAck>),
    Heartbeat(Heartbeat),
    EntitlementUpdate(Box<EntitlementUpdate>),
    CredentialRotate(CredentialRotate),
    DrainNotice(DrainNotice),
    ServerGoingAway(ServerGoingAway),
    OpenStream(OpenStream),
    TaskSubmit(Box<TaskSubmit>),
    TaskCancel(TaskCancel),
    TaskAck(TaskAck),
    ComponentPreflight(ComponentPreflight),
    ComponentInstall(Box<ComponentInstall>),
    ComponentUninstall(ComponentUninstall),
    ExtRequest(Box<ExtRequest>),
    ExtCancel(ExtCancel),
    HubResolveRequest(Box<HubResolveRequest>),
    ModelDownloadStart(Box<ModelDownloadStart>),
    ModelDownloadPause(ModelDownloadPause),
    ModelDownloadResume(ModelDownloadResume),
    ModelDownloadCancel(ModelDownloadCancel),
    ModelDownloadAck(ModelDownloadAck),
    ModelDeleteRequest(ModelDeleteRequest),
    ModelProbeLocalRequest(ModelProbeLocalRequest),
    ModelImportLocalRequest(ModelImportLocalRequest),
    StorageGcRequest(StorageGcRequest),
}

/// Top-level adjacently-tagged control-plane envelope sent from Worker to Platform.
///
/// Serializes on the wire as `{"type": "<snake_case_variant>", "data": { ... }}`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", content = "data", rename_all = "snake_case")]
pub enum WorkerToPlatformMessage {
    Hello(Box<Hello>),
    Heartbeat(Heartbeat),
    CapacityUpdate(CapacityUpdate),
    InventoryUpdate(Box<InventoryUpdate>),
    CredentialRotated(CredentialRotated),
    OpenStreamAck(OpenStreamAck),
    OpenStreamRejected(OpenStreamRejected),
    TaskProgress(TaskProgress),
    TaskFinished(Box<TaskFinished>),
    ComponentPreflightResult(Box<ComponentPreflightResult>),
    ComponentProgress(ComponentProgress),
    ComponentFinished(Box<ComponentFinished>),
    ExtResponse(Box<ExtResponse>),
    ExtEvent(ExtEvent),
    HubResolveResponse(HubResolveResponse),
    ModelDownloadProgress(ModelDownloadProgress),
    ModelDownloadFinished(Box<ModelDownloadFinished>),
    ModelDeleteResponse(ModelDeleteResponse),
    ModelProbeLocalResponse(ModelProbeLocalResponse),
    ModelImportLocalResponse(ModelImportLocalResponse),
    StorageGcResponse(StorageGcResponse),
}

/// Structured error returned when encoding or decoding a bounded JSON control frame.
#[derive(Debug, thiserror::Error)]
pub enum ControlFrameError {
    #[error("control frame size {actual_bytes} exceeds limit {max_bytes}")]
    FrameTooLarge {
        actual_bytes: usize,
        max_bytes: usize,
    },
    #[error("failed to encode control frame: {0}")]
    Encode(serde_json::Error),
    #[error("failed to decode control frame: {0}")]
    Decode(serde_json::Error),
}

const INITIAL_FRAME_BUFFER_CAPACITY: usize = 256;

/// Bounded `io::Write` sink used during JSON serialization so oversized payloads
/// fail immediately without allocating unbounded memory beyond `max_bytes`.
struct BoundedUtf8Writer {
    buf: Vec<u8>,
    max_bytes: usize,
    exceeded_bytes: Option<usize>,
}

impl BoundedUtf8Writer {
    fn new(max_bytes: usize) -> Self {
        Self {
            buf: Vec::with_capacity(INITIAL_FRAME_BUFFER_CAPACITY.min(max_bytes)),
            max_bytes,
            exceeded_bytes: None,
        }
    }
}

impl Write for BoundedUtf8Writer {
    fn write(&mut self, chunk: &[u8]) -> io::Result<usize> {
        if self.exceeded_bytes.is_some() {
            return Err(io::Error::other("control frame exceeds maximum byte limit"));
        }
        let Some(needed) = self.buf.len().checked_add(chunk.len()) else {
            self.exceeded_bytes = Some(usize::MAX);
            return Err(io::Error::other("control frame exceeds maximum byte limit"));
        };
        if needed > self.max_bytes {
            self.exceeded_bytes = Some(needed);
            return Err(io::Error::other("control frame exceeds maximum byte limit"));
        }
        if self.buf.capacity() < needed {
            let next_cap = self
                .buf
                .capacity()
                .saturating_mul(2)
                .max(needed)
                .min(self.max_bytes);
            self.buf.reserve_exact(next_cap - self.buf.len());
        }
        self.buf.extend_from_slice(chunk);
        Ok(chunk.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn encode_control_frame_with_limit<T: Serialize>(
    message: &T,
    max_bytes: usize,
) -> Result<String, ControlFrameError> {
    let mut writer = BoundedUtf8Writer::new(max_bytes);
    match serde_json::to_writer(&mut writer, message) {
        Ok(()) => String::from_utf8(writer.buf).map_err(|err| {
            ControlFrameError::Encode(serde_json::Error::io(io::Error::new(
                io::ErrorKind::InvalidData,
                err,
            )))
        }),
        Err(err) => {
            if let Some(actual_bytes) = writer.exceeded_bytes {
                Err(ControlFrameError::FrameTooLarge {
                    actual_bytes,
                    max_bytes,
                })
            } else {
                Err(ControlFrameError::Encode(err))
            }
        }
    }
}

fn decode_control_frame_with_limit<T: DeserializeOwned>(
    frame: &str,
    max_bytes: usize,
) -> Result<T, ControlFrameError> {
    if frame.len() > max_bytes {
        return Err(ControlFrameError::FrameTooLarge {
            actual_bytes: frame.len(),
            max_bytes,
        });
    }
    serde_json::from_str(frame).map_err(ControlFrameError::Decode)
}

/// Serializes any control-plane payload into a UTF-8 JSON text frame,
/// rejecting frames larger than [`MAX_CONTROL_FRAME_BYTES`] (`8 MiB`) early
/// without unbounded buffer allocation.
pub fn encode_control_frame<T: Serialize>(message: &T) -> Result<String, ControlFrameError> {
    encode_control_frame_with_limit(message, MAX_CONTROL_FRAME_BYTES)
}

/// Deserializes any control-plane payload from a UTF-8 JSON text frame,
/// checking the [`MAX_CONTROL_FRAME_BYTES`] (`8 MiB`) ceiling in $O(1)$ before
/// invoking JSON parsing.
pub fn decode_control_frame<T: DeserializeOwned>(frame: &str) -> Result<T, ControlFrameError> {
    decode_control_frame_with_limit(frame, MAX_CONTROL_FRAME_BYTES)
}

/// Serializes a [`PlatformToWorkerMessage`] into a bounded UTF-8 JSON text frame.
pub fn encode_platform_message(
    message: &PlatformToWorkerMessage,
) -> Result<String, ControlFrameError> {
    encode_control_frame(message)
}

/// Deserializes a [`PlatformToWorkerMessage`] from a bounded UTF-8 JSON text frame.
pub fn decode_platform_message(frame: &str) -> Result<PlatformToWorkerMessage, ControlFrameError> {
    decode_control_frame(frame)
}

/// Serializes a [`WorkerToPlatformMessage`] into a bounded UTF-8 JSON text frame.
pub fn encode_worker_message(
    message: &WorkerToPlatformMessage,
) -> Result<String, ControlFrameError> {
    encode_control_frame(message)
}

/// Deserializes a [`WorkerToPlatformMessage`] from a bounded UTF-8 JSON text frame.
pub fn decode_worker_message(frame: &str) -> Result<WorkerToPlatformMessage, ControlFrameError> {
    decode_control_frame(frame)
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::*;
    use crate::ids::TaskId;

    #[test]
    fn bounded_writer_enforces_exact_limit_and_caps_buffer_capacity() {
        let mut writer = BoundedUtf8Writer::new(32);
        writer.write_all(b"0123456789abcdef").unwrap();
        assert!(writer.buf.capacity() <= 32);

        writer.write_all(b"0123456789abcdef").unwrap();
        assert_eq!(writer.buf.len(), 32);
        assert!(writer.buf.capacity() <= 32);

        let err = writer.write_all(b"!").unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::Other);
        assert_eq!(writer.exceeded_bytes, Some(33));
        assert_eq!(writer.buf.len(), 32);
    }

    #[test]
    fn encode_control_frame_with_limit_reports_encode_error_distinct_from_size_limit() {
        let mut invalid_map: BTreeMap<(u8, u8), u8> = BTreeMap::new();
        invalid_map.insert((1, 2), 3);

        let err = encode_control_frame_with_limit(&invalid_map, 1024).unwrap_err();
        assert!(matches!(err, ControlFrameError::Encode(_)));
    }

    #[test]
    fn encode_and_decode_with_small_limit_exact_boundary() {
        let msg = PlatformToWorkerMessage::TaskAck(TaskAck {
            task_id: TaskId::new("task-123"),
        });
        let raw = serde_json::to_string(&msg).unwrap();
        let exact_limit = raw.len();

        let encoded = encode_control_frame_with_limit(&msg, exact_limit).unwrap();
        assert_eq!(encoded, raw);
        let decoded: PlatformToWorkerMessage =
            decode_control_frame_with_limit(&encoded, exact_limit).unwrap();
        assert_eq!(decoded, msg);

        assert!(matches!(
            encode_control_frame_with_limit(&msg, exact_limit - 1),
            Err(ControlFrameError::FrameTooLarge {
                actual_bytes,
                max_bytes,
            }) if actual_bytes == exact_limit && max_bytes == exact_limit - 1
        ));
        assert!(matches!(
            decode_control_frame_with_limit::<PlatformToWorkerMessage>(&raw, exact_limit - 1),
            Err(ControlFrameError::FrameTooLarge {
                actual_bytes,
                max_bytes,
            }) if actual_bytes == exact_limit && max_bytes == exact_limit - 1
        ));
    }
}
