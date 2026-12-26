use serde::{Deserialize, Serialize};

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

macro_rules! define_open_string_enum {
    (
        $(#[$enum_meta:meta])*
        pub enum $name:ident {
            $(
                $(#[$variant_meta:meta])*
                $variant:ident => $wire:literal,
            )+
        }
        $(#[$fallback_meta:meta])*
        fallback: $fallback:ident(String),
        expecting: $expecting:literal,
        empty_error: $empty_error:literal $(,)?
    ) => {
        $(#[$enum_meta])*
        #[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
        pub enum $name {
            $(
                $(#[$variant_meta])*
                $variant,
            )+
            $(#[$fallback_meta])*
            $fallback(String),
        }

        impl $name {
            pub fn as_str(&self) -> &str {
                match self {
                    $(Self::$variant => $wire,)+
                    Self::$fallback(value) => value.as_str(),
                }
            }
        }

        impl std::fmt::Display for $name {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str(self.as_str())
            }
        }

        impl From<&str> for $name {
            fn from(value: &str) -> Self {
                match value {
                    $($wire => Self::$variant,)+
                    _ => Self::$fallback(value.to_owned()),
                }
            }
        }

        impl From<String> for $name {
            fn from(value: String) -> Self {
                match value.as_str() {
                    $($wire => Self::$variant,)+
                    _ => Self::$fallback(value),
                }
            }
        }

        impl serde::Serialize for $name {
            fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
                serializer.serialize_str(self.as_str())
            }
        }

        impl<'de> serde::Deserialize<'de> for $name {
            fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
                struct OpenStringVisitor;

                impl serde::de::Visitor<'_> for OpenStringVisitor {
                    type Value = $name;

                    fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                        formatter.write_str($expecting)
                    }

                    fn visit_str<E: serde::de::Error>(self, value: &str) -> Result<Self::Value, E> {
                        if value.trim().is_empty() {
                            return Err(E::custom($empty_error));
                        }
                        Ok($name::from(value))
                    }

                    fn visit_string<E: serde::de::Error>(
                        self,
                        value: String,
                    ) -> Result<Self::Value, E> {
                        if value.trim().is_empty() {
                            return Err(E::custom($empty_error));
                        }
                        Ok($name::from(value))
                    }
                }

                deserializer.deserialize_string(OpenStringVisitor)
            }
        }
    };
}

pub(crate) use define_open_string_enum;

define_open_string_enum! {
    pub enum WorkerCapability {
        Tts => "tts",
        Stt => "stt",
        Embedding => "embedding",
        Rerank => "rerank",
        MediaPreprocess => "media_preprocess",
        ImageGeneration => "image_generation",
    }
    /// Extension or future capability string (never hardcoded in CE).
    fallback: Custom(String),
    expecting: "a non-empty worker capability string",
    empty_error: "worker capability must not be empty",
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
    fn worker_connection_state_json_roundtrip() {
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
