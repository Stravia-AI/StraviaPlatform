use std::borrow::Borrow;
use std::fmt;
use std::ops::Deref;

use serde::{Deserialize, Serialize};

macro_rules! define_id {
    ($(#[$meta:meta])* $name:ident) => {
        $(#[$meta])*
        #[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
        #[serde(transparent)]
        pub struct $name(String);

        impl $name {
            pub fn new(value: impl Into<String>) -> Self {
                Self(value.into())
            }

            pub fn as_str(&self) -> &str {
                &self.0
            }

            pub fn into_inner(self) -> String {
                self.0
            }

            pub fn is_empty(&self) -> bool {
                self.0.is_empty()
            }
        }

        impl From<String> for $name {
            fn from(value: String) -> Self {
                Self(value)
            }
        }

        impl From<&str> for $name {
            fn from(value: &str) -> Self {
                Self(value.to_owned())
            }
        }

        impl From<$name> for String {
            fn from(value: $name) -> Self {
                value.0
            }
        }

        impl Deref for $name {
            type Target = str;

            fn deref(&self) -> &Self::Target {
                &self.0
            }
        }

        impl AsRef<str> for $name {
            fn as_ref(&self) -> &str {
                &self.0
            }
        }

        impl Borrow<str> for $name {
            fn borrow(&self) -> &str {
                &self.0
            }
        }

        impl PartialEq<str> for $name {
            fn eq(&self, other: &str) -> bool {
                self.0 == other
            }
        }

        impl PartialEq<&str> for $name {
            fn eq(&self, other: &&str) -> bool {
                self.0 == *other
            }
        }

        impl PartialEq<String> for $name {
            fn eq(&self, other: &String) -> bool {
                self.0 == *other
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                self.0.fmt(f)
            }
        }
    };
}

define_id!(
    /// Persistent UUIDv7 identifier of a managed Worker node.
    WorkerId
);
define_id!(
    /// Identifier of an execution engine (for example `"audio.cpp"`).
    WorkerEngineId
);
define_id!(
    /// Installed model variant identifier (for example `"audiocpp/kokoro_82m_q8_0"`).
    WorkerModelId
);
define_id!(
    /// Per-process Worker UUID distinguishing a brief disconnect from a restart.
    RuntimeId
);
define_id!(
    /// Persistent Platform instance UUID.
    InstanceId
);
define_id!(
    /// Per-process Platform UUID used for Platform restart reconciliation.
    PlatformProcessId
);
define_id!(
    /// UUIDv7 identifier for a core task.
    TaskId
);
define_id!(
    /// UUIDv7 identifier for an on-demand binary stream.
    StreamId
);
define_id!(
    /// UUIDv7 identifier for a long-lived model download or component job.
    JobId
);
define_id!(
    /// Opaque UUIDv7 returned after Platform validates and commits a Transfer upload.
    UploadReceipt
);
define_id!(
    /// Compute device identifier (for example `"cuda:0"`, `"vulkan:0"`, `"metal:0"`, `"cpu"`).
    DeviceId
);
define_id!(
    /// Pluggable runtime component identifier (for example `"engine-audio"`).
    ComponentId
);
define_id!(
    /// UUIDv7 correlating request/response RPCs.
    RequestId
);
define_id!(
    /// Opaque namespace-neutral session identifier for extension reconciliation.
    ExtSessionId
);

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::*;

    macro_rules! assert_id_contract {
        ($ty:ty, $sample:expr) => {{
            let sample: &str = $sample;
            let id = <$ty>::new(sample);
            assert_eq!(id.as_str(), sample);
            assert_eq!(&*id, sample);
            assert_eq!(id.as_ref(), sample);
            assert_eq!(id.to_string(), sample);
            assert!(!id.is_empty());
            assert_eq!(id, *sample);
            assert_eq!(id, sample);
            assert_eq!(id, sample.to_owned());

            let from_str = <$ty>::from(sample);
            let from_string = <$ty>::from(sample.to_owned());
            assert_eq!(id, from_str);
            assert_eq!(id, from_string);

            let json = serde_json::to_string(&id).unwrap();
            assert_eq!(json, format!("\"{sample}\""));
            let decoded: $ty = serde_json::from_str(&json).unwrap();
            assert_eq!(decoded, id);

            // Borrow<str> enables zero-allocation map lookup by &str.
            let mut map = BTreeMap::new();
            map.insert(id.clone(), 42u8);
            assert_eq!(map.get(sample), Some(&42u8));

            let empty = <$ty>::new("");
            assert!(empty.is_empty());

            let owned: String = id.clone().into();
            assert_eq!(owned, sample);
            assert_eq!(id.into_inner(), sample);
        }};
    }

    #[test]
    fn all_strong_ids_roundtrip_and_support_str_ergonomics() {
        assert_id_contract!(WorkerId, "0196a1b2-0000-7000-8000-000000000001");
        assert_id_contract!(WorkerEngineId, "audio.cpp");
        assert_id_contract!(WorkerModelId, "audiocpp/kokoro_82m_q8_0");
        assert_id_contract!(RuntimeId, "0196a1b2-0000-7000-8000-000000000002");
        assert_id_contract!(InstanceId, "0196a1b2-0000-7000-8000-000000000003");
        assert_id_contract!(PlatformProcessId, "0196a1b2-0000-7000-8000-000000000004");
        assert_id_contract!(TaskId, "0196a1b2-0000-7000-8000-000000000005");
        assert_id_contract!(StreamId, "0196a1b2-0000-7000-8000-000000000006");
        assert_id_contract!(JobId, "0196a1b2-0000-7000-8000-000000000007");
        assert_id_contract!(UploadReceipt, "0196a1b2-0000-7000-8000-000000000008");
        assert_id_contract!(DeviceId, "cuda:0");
        assert_id_contract!(ComponentId, "engine-audio");
        assert_id_contract!(RequestId, "0196a1b2-0000-7000-8000-000000000009");
        assert_id_contract!(ExtSessionId, "ext-sess-01");
    }
}
