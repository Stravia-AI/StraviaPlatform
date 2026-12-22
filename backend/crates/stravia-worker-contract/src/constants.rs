//! Locked wire protocol limits, lifecycle timers, prefixes, paths, exit codes,
//! and CE-neutral well-known identifiers.

// Protocol version baseline
pub const PROTOCOL_VERSION_MAJOR: u16 = 1;
pub const PROTOCOL_VERSION_MINOR: u16 = 0;

// Wire framing, queue & payload size limits (bytes / counts)
pub const MAX_CONTROL_FRAME_BYTES: usize = 8 * 1024 * 1024;
pub const MAX_OUTBOUND_CONTROL_QUEUE: usize = 128;
pub const MAX_INLINE_PAYLOAD_BYTES: usize = 2 * 1024 * 1024;
pub const MAX_COMPRESSED_TEXT_INLINE_BYTES: usize = 4 * 1024 * 1024;
pub const MAX_DECOMPRESSED_TEXT_PAYLOAD_BYTES: usize = 10 * 1024 * 1024;
pub const MAX_TRANSFER_OBJECT_BYTES: u64 = 100 * 1024 * 1024;
pub const MAX_STT_UPLOAD_BYTES: u64 = 25 * 1024 * 1024;

// Heartbeat, reconnect, TTL & lifecycle timers
pub const HEARTBEAT_INTERVAL_SECS: u64 = 15;
pub const HEARTBEAT_INTERVAL_MS: u64 = 15_000;
pub const HEARTBEAT_TIMEOUT_SECS: u64 = 45;
pub const HEARTBEAT_TIMEOUT_MS: u64 = 45_000;
pub const RECONNECT_GRACE_SECS: u64 = 60;
pub const RECONNECT_GRACE_MS: u64 = 60_000;
pub const ENTITLEMENT_DOWNGRADE_GRACE_SECS: u64 = 60;
pub const STREAM_TOKEN_TTL_SECS: u64 = 30;
pub const STREAM_TOKEN_TTL_MS: u64 = 30_000;
pub const TRANSFER_GRANT_TTL_SECS: u64 = 15 * 60;
pub const TRANSFER_GRANT_TTL_MS: u64 = 15 * 60 * 1_000;
pub const ENROLLMENT_TOKEN_TTL_SECS: u64 = 15 * 60;
pub const CREDENTIAL_ROTATION_GRACE_SECS: u64 = 5 * 60;
pub const DEFAULT_IDLE_UNLOAD_SECS: u64 = 300;
pub const DOWNLOAD_PROGRESS_THROTTLE_MS: u64 = 500;

// Credential prefixes
pub const ENROLLMENT_TOKEN_PREFIX: &str = "swe_";
pub const WORKER_CREDENTIAL_PREFIX: &str = "swk_";
pub const SIDECAR_BOOTSTRAP_PREFIX: &str = "swb_";

// Worker HTTP/WS path constants
pub const WORKER_API_PREFIX: &str = "/worker/v1";
pub const WORKER_ENROLL_PATH: &str = "/worker/v1/enroll";
pub const WORKER_WS_PATH: &str = "/worker/v1/ws";
pub const WORKER_STREAMS_PATH_PREFIX: &str = "/worker/v1/streams/";
pub const WORKER_TRANSFERS_PATH_PREFIX: &str = "/worker/v1/transfers/";

// Deterministic Worker process exit codes
pub const EXIT_CODE_OK: i32 = 0;
pub const EXIT_CODE_RECOVERABLE_ERROR: i32 = 1;
pub const EXIT_CODE_CONFIG_ERROR: i32 = 2;
pub const EXIT_CODE_PROTOCOL_INCOMPATIBLE: i32 = 10;
pub const EXIT_CODE_CREDENTIAL_REVOKED: i32 = 11;

// Well-known CE-neutral engine & component IDs
pub const ENGINE_ID_AUDIO_CPP: &str = "audio.cpp";
pub const COMPONENT_ID_ENGINE_AUDIO: &str = "engine-audio";
pub const ENGINE_ID_LLAMA_CPP: &str = "llama.cpp";
pub const COMPONENT_ID_ENGINE_LLAMA: &str = "engine-llama";

// Well-known CE-neutral protocol feature names
pub const FEATURE_BINARY_STREAMS: &str = "binary_streams";
pub const FEATURE_TRANSFER_GRANTS: &str = "transfer_grants";
pub const FEATURE_EXTENSION_CHANNEL: &str = "extension_channel";
pub const FEATURE_MODEL_DOWNLOAD: &str = "model_download";
pub const FEATURE_COMPONENT_LIFECYCLE: &str = "component_lifecycle";
pub const FEATURE_CREDENTIAL_ROTATION: &str = "credential_rotation";
pub const FEATURE_TEXT_RETRIEVAL: &str = "text_retrieval";

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wire_limits_match_spec_literals() {
        assert_eq!(PROTOCOL_VERSION_MAJOR, 1);
        assert_eq!(PROTOCOL_VERSION_MINOR, 0);

        assert_eq!(MAX_CONTROL_FRAME_BYTES, 8_388_608);
        assert_eq!(MAX_OUTBOUND_CONTROL_QUEUE, 128);
        assert_eq!(MAX_INLINE_PAYLOAD_BYTES, 2_097_152);
        assert_eq!(MAX_COMPRESSED_TEXT_INLINE_BYTES, 4_194_304);
        assert_eq!(MAX_DECOMPRESSED_TEXT_PAYLOAD_BYTES, 10_485_760);
        assert_eq!(MAX_TRANSFER_OBJECT_BYTES, 104_857_600);
        assert_eq!(MAX_STT_UPLOAD_BYTES, 26_214_400);
    }

    #[test]
    fn lifecycle_timers_and_ttls_match_spec_literals() {
        assert_eq!(HEARTBEAT_INTERVAL_SECS, 15);
        assert_eq!(HEARTBEAT_INTERVAL_MS, 15_000);
        assert_eq!(HEARTBEAT_TIMEOUT_SECS, 45);
        assert_eq!(HEARTBEAT_TIMEOUT_MS, 45_000);
        assert_eq!(RECONNECT_GRACE_SECS, 60);
        assert_eq!(RECONNECT_GRACE_MS, 60_000);
        assert_eq!(ENTITLEMENT_DOWNGRADE_GRACE_SECS, 60);
        assert_eq!(STREAM_TOKEN_TTL_SECS, 30);
        assert_eq!(STREAM_TOKEN_TTL_MS, 30_000);
        assert_eq!(TRANSFER_GRANT_TTL_SECS, 900);
        assert_eq!(TRANSFER_GRANT_TTL_MS, 900_000);
        assert_eq!(ENROLLMENT_TOKEN_TTL_SECS, 900);
        assert_eq!(CREDENTIAL_ROTATION_GRACE_SECS, 300);
        assert_eq!(DEFAULT_IDLE_UNLOAD_SECS, 300);
        assert_eq!(DOWNLOAD_PROGRESS_THROTTLE_MS, 500);
    }

    #[test]
    fn prefixes_paths_exit_codes_and_well_known_names_match_spec() {
        assert_eq!(ENROLLMENT_TOKEN_PREFIX, "swe_");
        assert_eq!(WORKER_CREDENTIAL_PREFIX, "swk_");
        assert_eq!(SIDECAR_BOOTSTRAP_PREFIX, "swb_");

        assert_eq!(WORKER_API_PREFIX, "/worker/v1");
        assert_eq!(WORKER_ENROLL_PATH, "/worker/v1/enroll");
        assert_eq!(WORKER_WS_PATH, "/worker/v1/ws");
        assert_eq!(WORKER_STREAMS_PATH_PREFIX, "/worker/v1/streams/");
        assert_eq!(WORKER_TRANSFERS_PATH_PREFIX, "/worker/v1/transfers/");

        assert_eq!(EXIT_CODE_OK, 0);
        assert_eq!(EXIT_CODE_RECOVERABLE_ERROR, 1);
        assert_eq!(EXIT_CODE_CONFIG_ERROR, 2);
        assert_eq!(EXIT_CODE_PROTOCOL_INCOMPATIBLE, 10);
        assert_eq!(EXIT_CODE_CREDENTIAL_REVOKED, 11);

        assert_eq!(ENGINE_ID_AUDIO_CPP, "audio.cpp");
        assert_eq!(COMPONENT_ID_ENGINE_AUDIO, "engine-audio");

        assert_eq!(FEATURE_BINARY_STREAMS, "binary_streams");
        assert_eq!(FEATURE_TRANSFER_GRANTS, "transfer_grants");
        assert_eq!(FEATURE_EXTENSION_CHANNEL, "extension_channel");
        assert_eq!(FEATURE_MODEL_DOWNLOAD, "model_download");
        assert_eq!(FEATURE_COMPONENT_LIFECYCLE, "component_lifecycle");
        assert_eq!(FEATURE_CREDENTIAL_ROTATION, "credential_rotation");
    }
}
