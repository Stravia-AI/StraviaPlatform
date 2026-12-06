use std::fmt;

macro_rules! identity {
    ($(#[$meta:meta])* $name:ident) => {
        $(#[$meta])*
        #[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, serde::Serialize)]
        #[serde(transparent)]
        pub struct $name(String);

        impl $name {
            pub fn as_str(&self) -> &str {
                &self.0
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

        impl std::ops::Deref for $name {
            type Target = str;
            fn deref(&self) -> &str {
                &self.0
            }
        }

        impl AsRef<str> for $name {
            fn as_ref(&self) -> &str {
                &self.0
            }
        }

        impl std::borrow::Borrow<str> for $name {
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
            fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                self.0.fmt(formatter)
            }
        }
    };
}

identity!(
    /// Public identifier supplied by clients when selecting a Route.
    RouteId
);
identity!(
    /// Private persisted identifier of a Route aggregate.
    RouteKey
);
identity!(
    /// Persisted identifier of a Provider account.
    ProviderId
);
identity!(
    /// Model identifier supplied by the upstream Provider.
    UpstreamModelId
);
identity!(
    /// Private persisted identifier of one Route Target.
    TargetId
);

pub use stravia_worker_contract::{WorkerEngineId, WorkerId, WorkerModelId};

#[derive(
    Debug,
    Clone,
    Copy,
    Default,
    PartialEq,
    Eq,
    PartialOrd,
    Ord,
    Hash,
    serde::Serialize,
    serde::Deserialize,
    sqlx::Type,
)]
#[serde(rename_all = "snake_case")]
#[sqlx(type_name = "text", rename_all = "snake_case")]
pub enum BackendKind {
    #[default]
    Provider,
    Worker,
}

impl BackendKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Provider => "provider",
            Self::Worker => "worker",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "provider" => Some(Self::Provider),
            "worker" => Some(Self::Worker),
            _ => None,
        }
    }
}

impl fmt::Display for BackendKind {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

impl std::str::FromStr for BackendKind {
    type Err = &'static str;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        Self::parse(value).ok_or("invalid backend kind")
    }
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum TargetDestination {
    Model {
        provider_id: ProviderId,
        model_id: UpstreamModelId,
    },
    WorkerEngine {
        worker_id: WorkerId,
        engine_id: WorkerEngineId,
        model_id: WorkerModelId,
    },
}

impl TargetDestination {
    pub fn new(provider_id: ProviderId, model_id: UpstreamModelId) -> Self {
        Self::Model {
            provider_id,
            model_id,
        }
    }

    pub fn worker(worker_id: WorkerId, engine_id: WorkerEngineId, model_id: WorkerModelId) -> Self {
        Self::WorkerEngine {
            worker_id,
            engine_id,
            model_id,
        }
    }

    pub fn is_provider(&self) -> bool {
        matches!(self, Self::Model { .. })
    }

    pub fn is_worker(&self) -> bool {
        matches!(self, Self::WorkerEngine { .. })
    }

    pub fn backend_kind(&self) -> BackendKind {
        match self {
            Self::Model { .. } => BackendKind::Provider,
            Self::WorkerEngine { .. } => BackendKind::Worker,
        }
    }

    pub fn backend_kind_str(&self) -> &'static str {
        self.backend_kind().as_str()
    }

    pub fn as_provider(&self) -> Option<(&ProviderId, &UpstreamModelId)> {
        match self {
            Self::Model {
                provider_id,
                model_id,
            } => Some((provider_id, model_id)),
            Self::WorkerEngine { .. } => None,
        }
    }

    pub fn as_worker(&self) -> Option<(&WorkerId, &WorkerEngineId, &WorkerModelId)> {
        match self {
            Self::Model { .. } => None,
            Self::WorkerEngine {
                worker_id,
                engine_id,
                model_id,
            } => Some((worker_id, engine_id, model_id)),
        }
    }

    pub fn provider_id(&self) -> Option<&ProviderId> {
        match self {
            Self::Model { provider_id, .. } => Some(provider_id),
            Self::WorkerEngine { .. } => None,
        }
    }

    pub fn worker_id(&self) -> Option<&WorkerId> {
        match self {
            Self::Model { .. } => None,
            Self::WorkerEngine { worker_id, .. } => Some(worker_id),
        }
    }

    pub fn worker_engine_id(&self) -> Option<&WorkerEngineId> {
        match self {
            Self::Model { .. } => None,
            Self::WorkerEngine { engine_id, .. } => Some(engine_id),
        }
    }

    pub fn model(&self) -> Option<&UpstreamModelId> {
        match self {
            Self::Model { model_id, .. } => Some(model_id),
            Self::WorkerEngine { .. } => None,
        }
    }

    pub fn worker_model(&self) -> Option<&WorkerModelId> {
        match self {
            Self::Model { .. } => None,
            Self::WorkerEngine { model_id, .. } => Some(model_id),
        }
    }

    pub fn model_str(&self) -> &str {
        match self {
            Self::Model { model_id, .. } => model_id.as_str(),
            Self::WorkerEngine { model_id, .. } => model_id.as_str(),
        }
    }

    pub fn into_parts(self) -> Option<(ProviderId, UpstreamModelId)> {
        match self {
            Self::Model {
                provider_id,
                model_id,
            } => Some((provider_id, model_id)),
            Self::WorkerEngine { .. } => None,
        }
    }

    pub fn into_worker_parts(self) -> Option<(WorkerId, WorkerEngineId, WorkerModelId)> {
        match self {
            Self::Model { .. } => None,
            Self::WorkerEngine {
                worker_id,
                engine_id,
                model_id,
            } => Some((worker_id, engine_id, model_id)),
        }
    }
}
