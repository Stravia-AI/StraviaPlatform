//! 宿主按当前主体和项目授权技能；目录和每次实际读取均需检查，不能信任发现结果。
use super::{AuthorizedTools, ToolContext, ToolError};
use async_trait::async_trait;
use stravia_runtime_contract::{
    Principal,
    hook::{PlatformToolError, PlatformToolOutput, ToolExecutionContext},
};
pub use stravia_web_access_contract::{
    read_path::SkillPath,
    skills::{SkillAuthKind, SkillCliMeta, SystemSkillDirectory},
};

/// 入口按本次请求的目标项目计算，不从客户端参数或上一次发现结果恢复。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct OAuthSkillAccess {
    pub has_execute_tools: bool,
    pub is_instance_admin: bool,
    pub authorized_scopes: std::collections::BTreeSet<&'static str>,
}

/// 项目凭据不承载任何管理权限。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SkillCallerAccess<'a> {
    ApiKey,
    OAuth(&'a OAuthSkillAccess),
}

#[async_trait]
pub trait SkillReadProvider: Send + Sync {
    /// 仅用于说明展示，不授予读取权限。
    async fn available(&self, principal: &Principal, access: SkillCallerAccess<'_>) -> bool;
    async fn read(
        &self,
        context: &ToolExecutionContext,
        access: SkillCallerAccess<'_>,
        target: SkillPath,
    ) -> Result<PlatformToolOutput, PlatformToolError>;
}

#[async_trait]
pub trait SkillCatalogProvider: Send + Sync {
    /// None 请求可见索引；Some 仅返回该技能及其文件。不可见和不存在均返回空目录。
    async fn catalog(
        &self,
        context: &ToolContext,
        access: SkillCallerAccess<'_>,
        slug: Option<&str>,
    ) -> Result<SystemSkillDirectory, ToolError>;
}

impl AuthorizedTools {
    /// 只有未安装提供者时返回 None；已安装但无权限时不回退到内置目录。
    pub async fn skills(
        &self,
        slug: Option<&str>,
    ) -> Result<Option<SystemSkillDirectory>, ToolError> {
        self.check_principal().await?;
        if slug.is_some_and(|s| !stravia_web_access_contract::read_path::valid_skill_slug(s)) {
            return Err(ToolError::new("invalid_input", "Invalid skill slug"));
        }
        let Some(provider) = &self.gateway.skill_catalog_provider else {
            return Ok(None);
        };
        let mut directory = provider
            .catalog(&self.context, self.context.skill_access(), slug)
            .await?;
        // 不把 OAuth 专用元数据或文件交给项目凭据；目录响应不承载正文。
        directory.skills.retain(|meta| {
            (!matches!(self.context.subject, super::ToolSubject::ApiKey(_))
                || meta.auth_kind == SkillAuthKind::Project)
                && slug.is_none_or(|requested| meta.slug == requested)
        });
        if slug.is_none() || directory.skills.len() != 1 {
            directory.files.clear();
        }
        Ok(Some(directory))
    }
}
