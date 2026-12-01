use std::fmt;

use serde::{Deserialize, Deserializer, Serialize, Serializer};

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DeploymentMode {
    ManagedSidecar,
    Remote,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkerAdminState {
    Pending,
    Active,
    Draining,
    Disabled,
    Revoked,
}

impl WorkerAdminState {
    pub const fn accepts_new_work(self) -> bool {
        matches!(self, Self::Active)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkerConnectionState {
    Offline,
    Online,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OffloadPolicy {
    LocalOnly,
    PreferWorker,
    WorkerOnly,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum WorkerCapability {
    Tts,
    Stt,
    MediaPreprocess,
    ImageGeneration,
    /// Extension or future capability string (never hardcoded in CE).
    Custom(String),
}

impl WorkerCapability {
    pub fn as_str(&self) -> &str {
        match self {
            Self::Tts => "tts",
            Self::Stt => "stt",
            Self::MediaPreprocess => "media_preprocess",
            Self::ImageGeneration => "image_generation",
            Self::Custom(value) => value.as_str(),
        }
    }
}

impl fmt::Display for WorkerCapability {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl From<&str> for WorkerCapability {
    fn from(value: &str) -> Self {
        match value {
            "tts" => Self::Tts,
            "stt" => Self::Stt,
            "media_preprocess" => Self::MediaPreprocess,
            "image_generation" => Self::ImageGeneration,
            _ => Self::Custom(value.to_owned()),
        }
    }
}

impl From<String> for WorkerCapability {
    fn from(value: String) -> Self {
        match value.as_str() {
            "tts" => Self::Tts,
            "stt" => Self::Stt,
            "media_preprocess" => Self::MediaPreprocess,
            "image_generation" => Self::ImageGeneration,
            _ => Self::Custom(value),
        }
    }
}

impl Serialize for WorkerCapability {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.as_str())
    }
}

impl<'de> Deserialize<'de> for WorkerCapability {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct CapabilityVisitor;

        impl serde::de::Visitor<'_> for CapabilityVisitor {
            type Value = WorkerCapability;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("a non-empty worker capability string")
            }

            fn visit_str<E: serde::de::Error>(self, value: &str) -> Result<Self::Value, E> {
                if value.trim().is_empty() {
                    return Err(E::custom("worker capability must not be empty"));
                }
                Ok(WorkerCapability::from(value))
            }

            fn visit_string<E: serde::de::Error>(self, value: String) -> Result<Self::Value, E> {
                if value.trim().is_empty() {
                    return Err(E::custom("worker capability must not be empty"));
                }
                Ok(WorkerCapability::from(value))
            }
        }

        deserializer.deserialize_string(CapabilityVisitor)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn deployment_mode_json_roundtrip() {
        for (variant, expected) in [
            (DeploymentMode::ManagedSidecar, r#""managed_sidecar""#),
            (DeploymentMode::Remote, r#""remote""#),
        ] {
            assert_eq!(serde_json::to_string(&variant).unwrap(), expected);
            assert_eq!(
                serde_json::from_str::<DeploymentMode>(expected).unwrap(),
                variant
            );
        }
    }

    #[test]
    fn worker_admin_state_json_roundtrip_and_accepts_new_work() {
        let cases = [
            (WorkerAdminState::Pending, r#""pending""#, false),
            (WorkerAdminState::Active, r#""active""#, true),
            (WorkerAdminState::Draining, r#""draining""#, false),
            (WorkerAdminState::Disabled, r#""disabled""#, false),
            (WorkerAdminState::Revoked, r#""revoked""#, false),
        ];
        for (variant, expected_json, accepts) in cases {
            assert_eq!(serde_json::to_string(&variant).unwrap(), expected_json);
            assert_eq!(
                serde_json::from_str::<WorkerAdminState>(expected_json).unwrap(),
                variant
            );
            assert_eq!(variant.accepts_new_work(), accepts);
        }
    }

    #[test]
    fn worker_connection_state_and_offload_policy_json_roundtrip() {
        for (variant, expected) in [
            (WorkerConnectionState::Offline, r#""offline""#),
            (WorkerConnectionState::Online, r#""online""#),
        ] {
            assert_eq!(serde_json::to_string(&variant).unwrap(), expected);
            assert_eq!(
                serde_json::from_str::<WorkerConnectionState>(expected).unwrap(),
                variant
            );
        }

        for (variant, expected) in [
            (OffloadPolicy::LocalOnly, r#""local_only""#),
            (OffloadPolicy::PreferWorker, r#""prefer_worker""#),
            (OffloadPolicy::WorkerOnly, r#""worker_only""#),
        ] {
            assert_eq!(serde_json::to_string(&variant).unwrap(), expected);
            assert_eq!(
                serde_json::from_str::<OffloadPolicy>(expected).unwrap(),
                variant
            );
        }
    }

    #[test]
    fn worker_capability_flat_string_roundtrip_canonicalization_and_rejection() {
        let cases = [
            (WorkerCapability::Tts, "tts"),
            (WorkerCapability::Stt, "stt"),
            (WorkerCapability::MediaPreprocess, "media_preprocess"),
            (WorkerCapability::ImageGeneration, "image_generation"),
            (
                WorkerCapability::Custom("custom_cap".to_owned()),
                "custom_cap",
            ),
            (
                WorkerCapability::Custom("vendor.custom.v1".to_owned()),
                "vendor.custom.v1",
            ),
        ];

        for (variant, wire) in cases {
            assert_eq!(variant.as_str(), wire);
            assert_eq!(variant.to_string(), wire);
            assert_eq!(WorkerCapability::from(wire), variant);
            assert_eq!(WorkerCapability::from(wire.to_owned()), variant);

            let json = serde_json::to_string(&variant).unwrap();
            assert_eq!(json, format!("\"{wire}\""));
            let parsed: WorkerCapability = serde_json::from_str(&json).unwrap();
            assert_eq!(parsed, variant);
        }

        // Empty or whitespace-only capability strings MUST be rejected on deserialize.
        assert!(serde_json::from_str::<WorkerCapability>(r#""""#).is_err());
        assert!(serde_json::from_str::<WorkerCapability>(r#""   ""#).is_err());
        assert!(serde_json::from_str::<WorkerCapability>(r#""\t\n""#).is_err());
    }
}
