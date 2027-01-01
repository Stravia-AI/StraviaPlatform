//! CLI 技能目录。列表只返回元数据，按 slug 读取时才携带 UTF-8 文件。
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

#[derive(Clone, Debug, Serialize, Deserialize, Default)]
pub struct SystemSkillDirectory {
    pub skills: Vec<SkillCliMeta>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub files: BTreeMap<String, String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SkillCliMeta {
    pub slug: String,
    pub description: String,
    /// 必须同时可见的命令路径；project 表示已授权当前项目目录。
    pub required_scopes: Vec<String>,
    pub auth_kind: SkillAuthKind,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum SkillAuthKind {
    Project,
    #[serde(rename = "oauth")]
    OAuth,
}
