use std::fmt;

use serde::{Deserialize, Serialize};

pub const REDACTED_PLACEHOLDER: &str = "[REDACTED]";

/// Wire-serializable secret wrapper whose `Debug` and `Display` implementations
/// unconditionally emit `[REDACTED]`.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct RedactedSecret(String);

impl RedactedSecret {
    pub fn new(secret: impl Into<String>) -> Self {
        Self(secret.into())
    }

    pub fn expose_secret(&self) -> &str {
        &self.0
    }

    pub fn into_exposed_secret(self) -> String {
        self.0
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub fn len(&self) -> usize {
        self.0.len()
    }
}

impl fmt::Debug for RedactedSecret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(REDACTED_PLACEHOLDER)
    }
}

impl fmt::Display for RedactedSecret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(REDACTED_PLACEHOLDER)
    }
}

impl From<String> for RedactedSecret {
    fn from(value: String) -> Self {
        Self(value)
    }
}

impl From<&str> for RedactedSecret {
    fn from(value: &str) -> Self {
        Self(value.to_owned())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Debug, Serialize, Deserialize, PartialEq, Eq)]
    struct CredentialCarrier {
        key_id: String,
        secret: RedactedSecret,
    }

    #[test]
    fn redacted_secret_masks_debug_and_display_unconditionally() {
        let raw = "swk_super_secret_token_998877";
        let secret = RedactedSecret::new(raw);

        assert_eq!(format!("{secret:?}"), "[REDACTED]");
        assert_eq!(format!("{secret:#?}"), "[REDACTED]");
        assert_eq!(format!("{secret}"), "[REDACTED]");
        assert!(!format!("{secret:?}").contains(raw));
        assert!(!format!("{secret}").contains(raw));

        let carrier = CredentialCarrier {
            key_id: "k1".to_owned(),
            secret: secret.clone(),
        };
        let carrier_debug = format!("{carrier:?}");
        assert!(carrier_debug.contains("[REDACTED]"));
        assert!(!carrier_debug.contains(raw));

        // Even an empty secret emits [REDACTED] without revealing emptiness.
        let empty = RedactedSecret::from("");
        assert!(empty.is_empty());
        assert_eq!(empty.len(), 0);
        assert_eq!(format!("{empty:?}"), "[REDACTED]");
        assert_eq!(format!("{empty}"), "[REDACTED]");
    }

    #[test]
    fn redacted_secret_preserves_wire_json_and_explicit_exposure() {
        let raw = "swe_enrollment_token_1234";
        let secret = RedactedSecret::from(raw);

        assert_eq!(secret.expose_secret(), raw);
        assert_eq!(secret.len(), raw.len());
        assert!(!secret.is_empty());
        assert_eq!(secret, RedactedSecret::from(raw.to_owned()));

        let json = serde_json::to_string(&secret).unwrap();
        assert_eq!(json, format!("\"{raw}\""));
        let decoded: RedactedSecret = serde_json::from_str(&json).unwrap();
        assert_eq!(decoded, secret);
        assert_eq!(decoded.into_exposed_secret(), raw);

        let carrier = CredentialCarrier {
            key_id: "k2".to_owned(),
            secret: RedactedSecret::new("swb_sidecar_secret"),
        };
        let carrier_json = serde_json::to_string(&carrier).unwrap();
        assert_eq!(
            carrier_json,
            r#"{"key_id":"k2","secret":"swb_sidecar_secret"}"#
        );
        let decoded_carrier: CredentialCarrier = serde_json::from_str(&carrier_json).unwrap();
        assert_eq!(decoded_carrier, carrier);
    }
}
