//! 本地可信的内置操作档位。客户端按方法、模板和操作身份重新解析，不接受远端指定的输出策略。
use crate::receipt::{MediaReceipt, SystemReceipt};
use crate::{Action, OperationMeta, Permission, diagnostic_operation, observation_operation};

impl OperationMeta {
    /// 服务端只将精确的只读观测权限交给处理器延后检查对象。客户端仍按本地档位净化响应。
    pub fn profile(&self, method: &str, route: &str) -> Profile {
        match Profile::resolve(method, route, self.operation_id) {
            Profile::Observation
                if !matches!(
                    self.permissions,
                    [Permission {
                        resource: "observation",
                        action: Action::Read
                    }]
                ) =>
            {
                Profile::Generic
            }
            profile => profile,
        }
    }

    pub fn read_only(&self) -> bool {
        self.permissions
            .iter()
            .all(|p| matches!(p.action, Action::Read))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Scope {
    Global,
    Project,
    Report,
    GlobalReport,
    CurrentUser,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Profile {
    Generic,
    Personal,
    Account,
    Stats,
    GlobalStats,
    Status,
    Diagnostic,
    Observation,
    Media(MediaReceipt),
    System(&'static str, SystemReceipt),
    Redaction,
    Plugin,
    Web,
    Worker,
}

impl Profile {
    /// route 是去掉开头斜线的模板。宿主扩展不得只凭 operation_id 前缀取得内置授权语义。
    pub fn resolve(method: &str, route: &str, id: &str) -> Self {
        use Profile::*;
        match (method, route) {
            ("GET" | "PUT", "user-quota/rpm" | "user-quota/spend" | "account/preferences")
            | ("POST", "user-quota/spend/reset")
            | ("GET", "account/preferences/background") => Personal,
            ("GET" | "PUT", "currency") | ("POST", "spend/preview") => Account,
            ("GET", "settings/{key}") => System("settings_get", SystemReceipt::Setting),
            ("PUT", "settings/{key}") => System("settings_update", SystemReceipt::Setting),
            ("GET", "settings/outbound-proxy/system") => {
                System("settings_system_proxy", SystemReceipt::Proxy)
            }
            ("POST", "settings/outbound-proxy/probe") => {
                System("settings_probe", SystemReceipt::Probe)
            }
            ("GET", "updates") => System("updates_get", SystemReceipt::Update),
            ("GET", "updates/notes") => System("updates_notes", SystemReceipt::Notes),
            ("POST", "updates/check") => System("updates_check", SystemReceipt::Update),
            ("PUT", "updates/channel") => System("updates_channel", SystemReceipt::Update),
            ("PUT", "updates/skipped-version") => {
                System("updates_skipped_version", SystemReceipt::Update)
            }
            ("GET", "system/extensions") => System("system_extensions", SystemReceipt::Extensions),
            ("GET" | "PUT", "media-generation/config") => Media(MediaReceipt::Generation),
            ("GET", "media-generation/eligible-routes") => Media(MediaReceipt::EligibleRoutes),
            ("GET", "media-understanding") => Media(MediaReceipt::Understanding),
            ("PUT", "media-understanding/{kind}") => Media(MediaReceipt::Understanding),
            ("GET" | "PUT", "platform-llm") => Media(MediaReceipt::Platform),
            ("POST", "platform-llm/conversation-title") => Media(MediaReceipt::Title),
            ("POST", "platform-llm/provider-config-group") => Media(MediaReceipt::ProviderGroup),
            ("POST", "connect-clients/preview") => Media(MediaReceipt::Preview),
            ("POST", "connect-clients/omp-options") => Media(MediaReceipt::OmpOptions),
            ("POST", "connect-clients/prompts") => Media(MediaReceipt::Prompts),
            (_, "stats/projects" | "stats/workers" | "stats/providers") => GlobalStats,
            (_, "status" | "capabilities" | "instance-window") => Status,
            _ if diagnostic_operation::matches(method, route, id) => Diagnostic,
            _ if observation_operation::matches(method, route, id) => Observation,
            _ if route.starts_with("stats/") => Stats,
            _ if route.starts_with("reversible-redaction/") => Redaction,
            _ if route.starts_with("web-") => Web,
            _ => match route.split('/').next() {
                Some("vendor-plugins" | "plugin-sources" | "plugin-marketplace") => Plugin,
                Some("workers") => Worker,
                _ => Generic,
            },
        }
    }

    pub fn account(self) -> bool {
        matches!(self, Self::Personal | Self::Account)
    }
    pub fn system(self) -> bool {
        matches!(self, Self::System(..))
    }
    pub fn stats(self) -> bool {
        matches!(self, Self::Stats | Self::GlobalStats)
    }

    /// 显式项目写入的 project_id 是目标参数，不是当前项目选择器。
    pub fn scope(self, route: &str, implicit_project: bool) -> Scope {
        match self {
            Self::GlobalStats => Scope::GlobalReport,
            Self::Observation if route != "observations/client-error-groups" => Scope::Report,
            Self::Stats | Self::Diagnostic if implicit_project => Scope::Report,
            _ if implicit_project => Scope::Project,
            Self::Personal => Scope::CurrentUser,
            _ => Scope::Global,
        }
    }
}

pub fn plugin_upload(route: &str) -> bool {
    route == "vendor-plugins/import"
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scope_depends_on_method_and_selection_not_command_names() {
        let scope =
            |method, route, project| Profile::resolve(method, route, "host").scope(route, project);
        assert_eq!(
            scope("GET", "account/preferences", false),
            Scope::CurrentUser
        );
        assert_eq!(scope("PATCH", "account/preferences", false), Scope::Global);
        assert_eq!(scope("GET", "stats/projects", false), Scope::GlobalReport);
        assert_eq!(scope("GET", "stats/overview", true), Scope::Report);
        assert_eq!(scope("GET", "api-keys", true), Scope::Project);
        assert_eq!(scope("GET", "observations/contents", false), Scope::Global);
    }
}
