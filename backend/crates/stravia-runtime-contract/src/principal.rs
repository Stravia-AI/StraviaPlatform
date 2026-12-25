//! `[RESERVED — Phase 2+ 实施前零运行期写入/UI/回调]` 结构化主体隔离作用域契约。
//!
//! 严禁业务层手拼字符串（例如 `"{project}:{user}"`）作为存储、去重或限流键；
//! 必须统一经由 [`PrincipalScope::canonical_storage_key`] 使用长度分帧定界编码派生。

use serde::{Deserialize, Serialize};

/// 默认租户标识符。
pub const DEFAULT_TENANT_ID: &str = "default";

/// `[RESERVED — Phase 2+ 实施前零运行期写入/UI/回调]`
/// 结构化多租户 / 多项目 / 外部终端用户隔离作用域。
///
/// `contents` 去重（`content_scopes.principal`）、`artifacts.principal`、
/// `history_markers.principal` 以及 `rpm_window_counters`（`scope = 4/5`）/
/// `spend_ledgers`（`owner_kind = 4/5`）均须按此作用域隔离，杜绝跨项目或跨用户
/// 去重侧信道泄漏，且禁止外部终端用户落入无边界的全局 `user_id` 维度。
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct PrincipalScope {
    /// 租户标识符（默认 `"default"`）。
    pub tenant_id: String,
    /// 上下文隔离边界（默认 `project_id`，专业版可按用户池绑定配置覆写为 `pool_id`）。
    pub context_scope_id: String,
    /// 外部终端用户 ID；开发者 / 后台操作员直连为 `None`。
    pub end_user_id: Option<String>,
}

impl PrincipalScope {
    /// 创建单租户项目级作用域（默认 `tenant_id = "default"`）。
    pub fn for_project(project_id: impl Into<String>, end_user_id: Option<String>) -> Option<Self> {
        Self::new(DEFAULT_TENANT_ID, project_id, end_user_id)
    }

    /// 构造经非空裁剪校验的 [`PrincipalScope`]；若必填维度或 `Some(end_user_id)` 为空白则返回 `None`。
    pub fn new(
        tenant_id: impl Into<String>,
        context_scope_id: impl Into<String>,
        end_user_id: Option<String>,
    ) -> Option<Self> {
        let tenant_id = tenant_id.into();
        let context_scope_id = context_scope_id.into();
        if tenant_id.trim().is_empty() || context_scope_id.trim().is_empty() {
            return None;
        }
        if let Some(ref uid) = end_user_id
            && uid.trim().is_empty()
        {
            return None;
        }
        Some(Self {
            tenant_id,
            context_scope_id,
            end_user_id,
        })
    }

    /// 生成无歧义字节长度分帧定界编码的规范隔离键。
    ///
    /// 编码格式：
    /// - 无外部用户：`ps:v1:<t_len>:<tenant_id>:<c_len>:<context_scope_id>:none`
    /// - 含外部用户：`ps:v1:<t_len>:<tenant_id>:<c_len>:<context_scope_id>:u:<u_len>:<end_user_id>`
    pub fn canonical_storage_key(&self) -> String {
        match &self.end_user_id {
            Some(uid) => format!(
                "ps:v1:{}:{}:{}:{}:u:{}:{}",
                self.tenant_id.len(),
                self.tenant_id,
                self.context_scope_id.len(),
                self.context_scope_id,
                uid.len(),
                uid
            ),
            None => format!(
                "ps:v1:{}:{}:{}:{}:none",
                self.tenant_id.len(),
                self.tenant_id,
                self.context_scope_id.len(),
                self.context_scope_id
            ),
        }
    }

    /// 反向解析由 [`Self::canonical_storage_key`] 生成的规范隔离键。
    pub fn parse_canonical_storage_key(raw: &str) -> Option<Self> {
        fn take_framed(input: &str) -> Option<(&str, &str)> {
            let (len_str, rest) = input.split_once(':')?;
            let len: usize = len_str.parse().ok()?;
            let (value, tail) = rest.split_at_checked(len)?;
            Some((value, tail))
        }

        let rest = raw.strip_prefix("ps:v1:")?;
        let (tenant_id, rest) = take_framed(rest)?;
        let rest = rest.strip_prefix(':')?;
        let (context_scope_id, rest) = take_framed(rest)?;
        if rest == ":none" {
            return Self::new(tenant_id, context_scope_id, None);
        }
        let rest = rest.strip_prefix(":u:")?;
        let (end_user_id, tail) = take_framed(rest)?;
        if !tail.is_empty() {
            return None;
        }
        Self::new(tenant_id, context_scope_id, Some(end_user_id.to_owned()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn canonical_storage_key_prevents_delimiter_collisions_and_round_trips() {
        let a = PrincipalScope::new("t:1", "p:2", Some("u:3".into())).expect("valid");
        let b = PrincipalScope::new("t", "1:p:2", Some("u:3".into())).expect("valid");
        let c = PrincipalScope::new("t:1", "p:2:u:3", None).expect("valid");

        let ka = a.canonical_storage_key();
        let kb = b.canonical_storage_key();
        let kc = c.canonical_storage_key();
        assert_ne!(ka, kb);
        assert_ne!(ka, kc);
        assert_ne!(kb, kc);

        assert_eq!(PrincipalScope::parse_canonical_storage_key(&ka), Some(a));
        assert_eq!(PrincipalScope::parse_canonical_storage_key(&kb), Some(b));
        assert_eq!(PrincipalScope::parse_canonical_storage_key(&kc), Some(c));
    }

    #[test]
    fn rejects_blank_dimensions() {
        assert!(PrincipalScope::new(" ", "proj", None).is_none());
        assert!(PrincipalScope::new("default", "", None).is_none());
        assert!(PrincipalScope::new("default", "proj", Some("   ".into())).is_none());
    }
}
