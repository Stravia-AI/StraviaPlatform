/// 数据隔离主体，不授予推理或模型访问权。不同入口使用互不相交的命名空间。
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct DataPrincipal {
    id: String,
    cli_project: Option<String>,
}

impl DataPrincipal {
    /// 从已授权的稳定用户 ID 和目标项目构造，不依赖设备或登录代次。
    pub fn cli(user_id: String, project_id: String) -> Self {
        Self {
            id: user_id,
            cli_project: Some(project_id),
        }
    }

    /// 解析受信存储中的 CLI 数据身份，保留字节分帧；仅用于数据访问，绝不构造执行主体。
    pub fn from_cli_key(value: &str) -> Option<Self> {
        let (length, rest) = value.strip_prefix("cli:")?.split_once(':')?;
        let (user, project) = rest.split_at_checked(length.parse().ok()?)?;
        let project = project.strip_prefix(':')?;
        if user.is_empty() || project.is_empty() {
            return None;
        }
        Some(Self::cli(user.to_owned(), project.to_owned()))
    }

    /// 仅用于私有数据的存取；用户字节长度分帧，避免含分隔符的 ID 碰撞。
    pub fn continuation_key(&self) -> String {
        match &self.cli_project {
            Some(project) => format!("cli:{}:{}:{project}", self.id.len(), self.id),
            None => continuation_key_for(&self.id),
        }
    }
}

/// 已认证的执行主体，可作为数据主体；反向转换不成立。只有 Key 能发起模型入口请求。
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Principal(DataPrincipal);

impl std::ops::Deref for Principal {
    type Target = DataPrincipal;

    fn deref(&self) -> &DataPrincipal {
        &self.0
    }
}

impl Principal {
    pub fn new(api_key_id: impl Into<String>) -> Self {
        let api_key_id = api_key_id.into();
        assert!(
            !api_key_id.is_empty() && api_key_id != "anonymous",
            "Principal requires an authenticated API key identity"
        );
        Self(DataPrincipal {
            id: api_key_id,
            cli_project: None,
        })
    }

    /// 仅由已验证 OAuth 和当前项目访问权的工具入口构造，不从数据引用恢复授权。
    pub fn cli(user_id: String, project_id: String) -> Self {
        assert!(!user_id.is_empty() && !project_id.is_empty());
        Self(DataPrincipal::cli(user_id, project_id))
    }

    /// 返回真实的 Key ID；CLI 没有密钥，不能进入 Key 专属路径。
    pub fn api_key_id(&self) -> Option<&str> {
        self.0.cli_project.is_none().then_some(&self.0.id)
    }

    /// 返回 CLI 的稳定用户 ID 及授权项目 ID；Key 不继承个人所有者的 CLI 权限。
    pub fn cli_identity(&self) -> Option<(&str, &str)> {
        self.0
            .cli_project
            .as_deref()
            .map(|project| (self.0.id.as_str(), project))
    }
}

/// API key id 对应的续接键（`api-key:<id>`）。
///
/// 内容存储 scope、Turn Chain 与 History Marker 都用它作为 Principal 的唯一身份串。
/// 只持有 id 字符串的调用方（如 Observation 的 `interaction_observations.principal`，
/// 可能是不满足 `Principal::new` 断言的 `anonymous`）通过本函数取同一个键，
/// 不再各自拼接前缀。
pub fn continuation_key_for(api_key_id: &str) -> String {
    format!("api-key:{api_key_id}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cli_execution_cannot_claim_a_key_with_the_same_id_or_another_project() {
        let cli = Principal::cli("a:b".into(), "c".into());
        assert_eq!(cli.api_key_id(), None);
        assert_eq!(cli.cli_identity(), Some(("a:b", "c")));
        let key = Principal::new("a:b");
        assert_eq!(key.api_key_id(), Some("a:b"));
        assert_eq!(key.cli_identity(), None);
        assert_ne!(cli.continuation_key(), key.continuation_key());
        assert_ne!(
            cli.continuation_key(),
            Principal::cli("a".into(), "b:c".into()).continuation_key()
        );
    }
}
