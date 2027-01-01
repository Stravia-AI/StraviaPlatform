//! 装配时绑定管理操作的对象语义；目录探测和实际请求不能各猜一次对象类型。
use super::{AdminAction, OperationMeta, Registered};
use stravia_api_contract::operation::{Profile, Scope};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Target {
    Standard,
    InstanceWindow,
    MediaKind,
    RemoteSwitch,
    WorkerFilter,
    WorkerObject,
    HubCredentials,
    Discovery,
    PlatformError,
}

impl Target {
    pub(super) fn bind(meta: OperationMeta, path: &str) -> Self {
        match meta.operation_id {
            "system_instance_window" => Self::InstanceWindow,
            "media_understanding_update" => Self::MediaKind,
            "worker_switch_remote" => Self::RemoteSwitch,
            "worker_events" => Self::WorkerFilter,
            "worker_hub_credentials_delete" => Self::HubCredentials,
            "worker_component_list" | "worker_storage_gc" => Self::WorkerObject,
            "observation_platform_error_detail" | "observation_platform_error_bundle" => {
                Self::PlatformError
            }
            _ if path.starts_with("/workers/{worker_id}/model") => Self::WorkerObject,
            _ if path.starts_with("/reversible-redaction/discoveries/{id}/") => Self::Discovery,
            _ => Self::Standard,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub(super) enum Candidate {
    Project,
    Provider,
    Source,
    Vendor,
    PlatformError,
    CustomRule,
    WebProvider,
    Route,
    Worker,
    ApiKey,
}

impl Registered {
    pub(super) fn profile(&self) -> Profile {
        self.meta.profile(
            self.method.as_str(),
            self.path.strip_prefix('/').unwrap_or_default(),
        )
    }

    pub(super) fn diagnostic(&self) -> bool {
        self.profile() == Profile::Diagnostic
    }
    pub(in crate::admin_routes::cli) fn observation(&self) -> bool {
        self.profile() == Profile::Observation
    }
    pub(super) fn personal(&self) -> bool {
        self.profile() == Profile::Personal
    }
    pub(super) fn observation_report(&self) -> bool {
        (self.observation() || self.diagnostic())
            && self
                .profile()
                .scope(self.path.trim_start_matches('/'), self.project_scoped)
                == Scope::Report
    }

    // 由 handler 按解码后的项目与对象授权，不能按 URL 猜测正文范围。
    pub(in crate::admin_routes::cli) fn deferred_action(&self) -> Option<AdminAction> {
        if self.observation() {
            Some(AdminAction::Read)
        } else if self.diagnostic() {
            Some(crate::http_auth::admin_action(&self.method))
        } else {
            None
        }
    }

    pub(super) fn concrete_only(&self) -> bool {
        matches!(self.target, Target::MediaKind | Target::WorkerObject)
            || ["{token_id}", "{component_id}", "{hub}"]
                .iter()
                .any(|slot| self.path.contains(slot))
    }

    // 当前项目可能已经代入模板；相同占位符的不同资源不能共用候选 ID。
    pub(super) fn candidate(&self, route: &str) -> Option<(&'static str, Candidate)> {
        use Candidate::*;
        if self.target == Target::WorkerFilter {
            return Some(("{worker_id}", Worker));
        }
        if self.target == Target::Discovery {
            return None;
        }
        if route.contains("{id}") {
            let object = if route.starts_with("/reversible-redaction/custom-rules/{id}") {
                CustomRule
            } else if self.target == Target::PlatformError && self.diagnostic() {
                PlatformError
            } else if self
                .meta
                .permissions
                .iter()
                .any(|p| p.resource == "web_provider")
            {
                WebProvider
            } else {
                return None;
            };
            return Some(("{id}", object));
        }
        [
            ("{project_id}", Project),
            ("{provider_id}", Provider),
            ("{source_id}", Source),
            ("{vendor_id}", Vendor),
            ("{route_id}", Route),
            ("{worker_id}", Worker),
            ("{api_key_id}", ApiKey),
        ]
        .into_iter()
        .find(|(slot, _)| route.contains(slot))
    }
}
