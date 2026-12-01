use aws_lc_rs::constant_time::verify_slices_are_equal;
use aws_lc_rs::digest::{Context, SHA256, digest};
use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use stravia_worker_contract::{ENROLLMENT_TOKEN_PREFIX, WORKER_CREDENTIAL_PREFIX};

/// Streaming lowercase SHA-256 digest builder.
pub struct Sha256Hasher(Context);

impl Sha256Hasher {
    pub fn new() -> Self {
        Self(Context::new(&SHA256))
    }

    pub fn update(&mut self, data: &[u8]) {
        self.0.update(data);
    }

    pub fn finish_hex(self) -> String {
        hex_bytes(self.0.finish().as_ref())
    }
}

impl Default for Sha256Hasher {
    fn default() -> Self {
        Self::new()
    }
}

/// Generate an RFC 9562 UUIDv7 identifier without requiring extra crate features.
pub fn new_uuid_v7() -> String {
    let millis = u64::try_from(chrono::Utc::now().timestamp_millis().max(0)).unwrap_or(0);
    let mut bytes = rand::random::<[u8; 16]>();
    let ts_bytes = millis.to_be_bytes();
    bytes[..6].copy_from_slice(&ts_bytes[2..8]);
    // Set version 7 (0111) in byte 6 high nibble and RFC 4122 variant (10) in byte 8.
    bytes[6] = (bytes[6] & 0x0f) | 0x70;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    uuid::Uuid::from_bytes(bytes).to_string()
}

/// Encode arbitrary bytes as lowercase hexadecimal.
pub fn hex_bytes(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        use std::fmt::Write as _;
        let _ = write!(out, "{byte:02x}");
    }
    out
}

/// Compute lowercase 64-character hexadecimal SHA-256 digest.
pub fn sha256_hex(input: &[u8]) -> String {
    let sum = digest(&SHA256, input);
    hex_bytes(sum.as_ref())
}

/// Constant-time slice equality check.
pub fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    verify_slices_are_equal(a, b).is_ok()
}

/// Generate a high-entropy one-time worker enrollment token (`swe_<random>`).
pub fn generate_enrollment_token() -> String {
    let random_bytes = rand::random::<[u8; 32]>();
    format!(
        "{ENROLLMENT_TOKEN_PREFIX}{}",
        URL_SAFE_NO_PAD.encode(random_bytes)
    )
}

/// Generate a high-entropy transfer grant token (`swt_<random>`).
pub fn generate_transfer_token() -> String {
    let random_bytes = rand::random::<[u8; 32]>();
    format!("swt_{}", URL_SAFE_NO_PAD.encode(random_bytes))
}

/// Generate a high-entropy single-use binary stream token (`sws_<random>`).
pub fn generate_stream_token() -> String {
    let random_bytes = rand::random::<[u8; 32]>();
    format!("sws_{}", URL_SAFE_NO_PAD.encode(random_bytes))
}

/// Generate a structured long-lived worker credential `(key_id, raw_credential, secret_hash)`.
///
/// Format: `swk_<key_id>.<secret>`, where `secret_hash = sha256_hex(secret.as_bytes())`.
pub fn generate_worker_credential() -> (String, String, String) {
    let key_bytes = rand::random::<[u8; 16]>();
    let secret_bytes = rand::random::<[u8; 32]>();
    let key_id = URL_SAFE_NO_PAD.encode(key_bytes);
    let secret = URL_SAFE_NO_PAD.encode(secret_bytes);
    let raw_credential = format!("{WORKER_CREDENTIAL_PREFIX}{key_id}.{secret}");
    let secret_hash = sha256_hex(secret.as_bytes());
    (key_id, raw_credential, secret_hash)
}

/// Parse a structured worker credential `swk_<key_id>.<secret>` into `(key_id, secret)`.
pub fn parse_worker_credential(raw: &str) -> Option<(&str, &str)> {
    let body = raw.strip_prefix(WORKER_CREDENTIAL_PREFIX)?;
    let (key_id, secret) = body.split_once('.')?;
    if key_id.is_empty()
        || secret.is_empty()
        || secret.contains('.')
        || key_id.chars().any(char::is_whitespace)
        || secret.chars().any(char::is_whitespace)
    {
        return None;
    }
    Some((key_id, secret))
}

/// Constant-time check comparing `secret` against a stored SHA-256 hex digest.
pub fn verify_secret_hash(secret: &str, expected_secret_hash: &str) -> bool {
    let actual_hash = sha256_hex(secret.as_bytes());
    constant_time_eq(actual_hash.as_bytes(), expected_secret_hash.as_bytes())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn uuid_v7_is_valid_canonical_v7() {
        let first = new_uuid_v7();
        let parsed = uuid::Uuid::parse_str(&first).expect("valid UUID");
        assert_eq!(parsed.get_version_num(), 7);
        assert_eq!(parsed.to_string(), first);
    }

    #[test]
    fn worker_credential_generation_parses_and_verifies_in_constant_time() {
        let (key_id, raw, secret_hash) = generate_worker_credential();
        let (parsed_key_id, parsed_secret) =
            parse_worker_credential(&raw).expect("valid credential format");
        assert_eq!(parsed_key_id, key_id);
        assert!(verify_secret_hash(parsed_secret, &secret_hash));
        assert!(!verify_secret_hash("wrong-secret", &secret_hash));

        assert!(parse_worker_credential("swk_").is_none());
        assert!(parse_worker_credential("swk_.secret").is_none());
        assert!(parse_worker_credential("swk_key.").is_none());
        assert!(parse_worker_credential("swk_key.sec.ret").is_none());
        assert!(parse_worker_credential("bearer_key.secret").is_none());
    }
}
