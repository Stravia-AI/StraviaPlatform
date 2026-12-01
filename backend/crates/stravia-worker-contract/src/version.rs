use std::collections::BTreeSet;
use std::fmt;

use serde::{Deserialize, Serialize};

use crate::constants::{PROTOCOL_VERSION_MAJOR, PROTOCOL_VERSION_MINOR};

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct ProtocolVersion {
    pub major: u16,
    pub minor: u16,
}

impl ProtocolVersion {
    pub const CURRENT: Self = Self {
        major: PROTOCOL_VERSION_MAJOR,
        minor: PROTOCOL_VERSION_MINOR,
    };

    pub const fn new(major: u16, minor: u16) -> Self {
        Self { major, minor }
    }
}

impl fmt::Display for ProtocolVersion {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}.{}", self.major, self.minor)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NegotiatedProtocol {
    pub major: u16,
    pub negotiated_minor: u16,
    /// Sorted, deduplicated intersection of platform and worker features.
    #[serde(default)]
    pub enabled_features: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("protocol major version mismatch: platform={platform}, worker={worker}")]
pub struct ProtocolNegotiationError {
    pub platform: ProtocolVersion,
    pub worker: ProtocolVersion,
}

pub fn negotiate_protocol<P, W>(
    platform_version: ProtocolVersion,
    platform_features: P,
    worker_version: ProtocolVersion,
    worker_features: W,
) -> Result<NegotiatedProtocol, ProtocolNegotiationError>
where
    P: IntoIterator,
    P::Item: AsRef<str>,
    W: IntoIterator,
    W::Item: AsRef<str>,
{
    if platform_version.major != worker_version.major {
        return Err(ProtocolNegotiationError {
            platform: platform_version,
            worker: worker_version,
        });
    }

    let mut platform_set: BTreeSet<String> = platform_features
        .into_iter()
        .filter_map(|feature| {
            let feature = feature.as_ref();
            (!feature.trim().is_empty()).then(|| feature.to_owned())
        })
        .collect();

    let mut enabled = BTreeSet::new();
    for feature in worker_features {
        let feature = feature.as_ref();
        if !feature.trim().is_empty()
            && let Some(matched) = platform_set.take(feature)
        {
            enabled.insert(matched);
        }
    }

    Ok(NegotiatedProtocol {
        major: platform_version.major,
        negotiated_minor: platform_version.minor.min(worker_version.minor),
        enabled_features: enabled.into_iter().collect(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::constants::{
        FEATURE_BINARY_STREAMS, FEATURE_EXTENSION_CHANNEL, FEATURE_TRANSFER_GRANTS,
    };

    #[test]
    fn protocol_version_current_display_and_json_roundtrip() {
        assert_eq!(ProtocolVersion::CURRENT, ProtocolVersion::new(1, 0));
        assert_eq!(ProtocolVersion::CURRENT.to_string(), "1.0");
        assert!(ProtocolVersion::new(1, 0) < ProtocolVersion::new(1, 2));
        assert!(ProtocolVersion::new(1, 9) < ProtocolVersion::new(2, 0));

        let json = serde_json::to_string(&ProtocolVersion::new(1, 3)).unwrap();
        assert_eq!(json, r#"{"major":1,"minor":3}"#);
        let parsed: ProtocolVersion = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed, ProtocolVersion::new(1, 3));

        // Forward compatibility: unknown fields ignored.
        let forward: ProtocolVersion =
            serde_json::from_str(r#"{"major":1,"minor":4,"patch":9}"#).unwrap();
        assert_eq!(forward, ProtocolVersion::new(1, 4));
    }

    #[test]
    fn negotiate_protocol_rejects_major_mismatch() {
        let err = negotiate_protocol(
            ProtocolVersion::new(1, 2),
            [FEATURE_BINARY_STREAMS],
            ProtocolVersion::new(2, 0),
            [FEATURE_BINARY_STREAMS],
        )
        .unwrap_err();
        assert_eq!(
            err,
            ProtocolNegotiationError {
                platform: ProtocolVersion::new(1, 2),
                worker: ProtocolVersion::new(2, 0),
            }
        );
        assert_eq!(
            err.to_string(),
            "protocol major version mismatch: platform=1.2, worker=2.0"
        );

        let reverse = negotiate_protocol(
            ProtocolVersion::new(2, 0),
            ["a"],
            ProtocolVersion::new(1, 5),
            ["a"],
        )
        .unwrap_err();
        assert_eq!(reverse.platform, ProtocolVersion::new(2, 0));
        assert_eq!(reverse.worker, ProtocolVersion::new(1, 5));
    }

    #[test]
    fn negotiate_protocol_converges_minor_and_intersects_features() {
        let negotiated = negotiate_protocol(
            ProtocolVersion::new(1, 5),
            vec![
                FEATURE_TRANSFER_GRANTS.to_owned(),
                "".to_owned(),
                "  ".to_owned(),
                "platform_only".to_owned(),
                FEATURE_BINARY_STREAMS.to_owned(),
                "future_shared_ext".to_owned(),
                FEATURE_BINARY_STREAMS.to_owned(),
            ],
            ProtocolVersion::new(1, 2),
            [
                "future_shared_ext",
                FEATURE_BINARY_STREAMS,
                "",
                "   ",
                "worker_only",
                FEATURE_TRANSFER_GRANTS,
                FEATURE_TRANSFER_GRANTS,
            ],
        )
        .unwrap();

        assert_eq!(
            negotiated,
            NegotiatedProtocol {
                major: 1,
                negotiated_minor: 2,
                enabled_features: vec![
                    FEATURE_BINARY_STREAMS.to_owned(),
                    "future_shared_ext".to_owned(),
                    FEATURE_TRANSFER_GRANTS.to_owned(),
                ],
            }
        );

        // Symmetric minor direction: platform minor lower than worker minor.
        let lower_platform = negotiate_protocol(
            ProtocolVersion::new(1, 0),
            [FEATURE_EXTENSION_CHANNEL],
            ProtocolVersion::new(1, 4),
            [FEATURE_EXTENSION_CHANNEL],
        )
        .unwrap();
        assert_eq!(lower_platform.negotiated_minor, 0);
        assert_eq!(
            lower_platform.enabled_features,
            vec![FEATURE_EXTENSION_CHANNEL.to_owned()]
        );

        // Disjoint feature sets converge to empty list cleanly.
        let disjoint = negotiate_protocol(
            ProtocolVersion::new(1, 1),
            ["a"],
            ProtocolVersion::new(1, 1),
            ["b"],
        )
        .unwrap();
        assert!(disjoint.enabled_features.is_empty());
    }

    #[test]
    fn negotiated_protocol_json_roundtrip_and_default_features() {
        let value = NegotiatedProtocol {
            major: 1,
            negotiated_minor: 0,
            enabled_features: vec![FEATURE_BINARY_STREAMS.to_owned()],
        };
        let json = serde_json::to_string(&value).unwrap();
        let parsed: NegotiatedProtocol = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed, value);

        let minimal: NegotiatedProtocol =
            serde_json::from_str(r#"{"major":1,"negotiated_minor":0,"unknown_field":true}"#)
                .unwrap();
        assert_eq!(
            minimal,
            NegotiatedProtocol {
                major: 1,
                negotiated_minor: 0,
                enabled_features: Vec::new(),
            }
        );
    }
}
