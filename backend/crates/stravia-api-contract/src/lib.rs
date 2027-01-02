//! 静态操作契约。动态工具只登记发现入口，具体工具由运行时目录提供。
pub mod cli_schema;
pub mod credential_text;
mod diagnostic_operation;
mod observation_operation;
pub mod observation_output;
pub mod operation;
pub mod plugin_output;
pub mod public_errors;
mod request_origin;
pub mod rule_identity;
pub mod web_output;
pub mod worker_redaction;
pub use request_origin::{AdminOriginContext, RequestOrigin, RequestProvenance, RequestSource};

/// 能力快照中的公开权限标签，不是凭据赋值或授权依据。
pub mod session_permission {
    pub const PLATFORM_MANAGE: &str = "platform:manage";
    pub const PROJECT_WRITE: &str = "project:write";
    pub const PROVIDER_MANAGE: &str = "provider:manage";
    pub const OBSERVATION_READ: &str = "observation:read";
    pub const API_KEY_READ: &str = "api_key:read";
    pub const OWN_API_KEY_READ: &str = "own_api_key:read";

    pub fn is_public(label: &str) -> bool {
        matches!(
            label,
            PLATFORM_MANAGE
                | PROJECT_WRITE
                | PROVIDER_MANAGE
                | OBSERVATION_READ
                | API_KEY_READ
                | OWN_API_KEY_READ
        )
    }
}

pub mod receipt;
pub use receipt::public_setting_key;

#[cfg(feature = "openapi")]
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use serde_json::Value;
#[cfg(feature = "openapi")]
use serde_json::json;
#[cfg(feature = "openapi")]
use std::collections::{BTreeMap, BTreeSet};
#[cfg(feature = "openapi")]
use utoipa::{ToSchema, openapi::OpenApi};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[cfg_attr(feature = "openapi", derive(ToSchema))]
#[serde(rename_all = "snake_case")]
pub enum Guard {
    Direct,
    Confirm,
    StepUpApproval,
    ChannelOnly,
}

#[derive(Clone, Copy, Debug, Serialize)]
#[cfg_attr(feature = "openapi", derive(ToSchema))]
#[serde(rename_all = "snake_case")]
pub enum Idempotency {
    None,
    Idempotent,
    RequestKey,
}

#[derive(Clone, Copy, Debug, Serialize)]
#[cfg_attr(feature = "openapi", derive(ToSchema))]
#[serde(rename_all = "snake_case")]
pub enum Action {
    Read,
    Write,
    Delete,
    ManageSecurity,
}

#[derive(Clone, Copy, Debug, Serialize)]
#[cfg_attr(feature = "openapi", derive(ToSchema))]
pub struct Permission {
    pub resource: &'static str,
    pub action: Action,
}

#[derive(Clone, Copy, Debug, Serialize)]
#[cfg_attr(feature = "openapi", derive(ToSchema))]
pub struct CandidateSource {
    pub parameter: &'static str,
    pub operation_id: &'static str,
    pub pointer: &'static str,
}

#[derive(Clone, Copy, Debug, Serialize)]
pub struct OperationMeta {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub timeout_hint_secs: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub response_mode: Option<&'static str>,
    pub operation_id: &'static str,
    pub command: &'static [&'static str],
    pub permissions: &'static [Permission],
    pub guard: Guard,
    pub secret_output: bool,
    pub idempotency: Idempotency,
    pub dry_run: bool,
    pub sources: &'static [CandidateSource],
}

/// CLI 明文读取必须单独审批，不能用日常确认代替。
pub const API_KEY_REVEAL: OperationMeta = OperationMeta {
    timeout_hint_secs: None,
    response_mode: None,
    operation_id: "api_key_reveal",
    command: &["api-key", "reveal"],
    permissions: &[Permission {
        resource: "api_key",
        action: Action::ManageSecurity,
    }],
    guard: Guard::StepUpApproval,
    secret_output: true,
    idempotency: Idempotency::None,
    dry_run: false,
    sources: &[],
};

#[derive(Clone, Copy, Debug, Serialize)]
#[cfg_attr(feature = "openapi", derive(ToSchema))]
#[cfg_attr(feature = "openapi", schema(as = TaskSpec))]
pub struct ExecutableTask {
    pub command: &'static [&'static str],
    pub operations: &'static [&'static str],
}

/// 入口是供人查阅的定位信息，不是 operationId 或 CLI 命令。
#[derive(Clone, Copy, Debug, Serialize)]
pub struct ChannelGuide {
    pub channel: &'static str,
    pub entries: &'static [&'static str],
    pub reason: &'static str,
    pub continuation: &'static str,
}

#[derive(Clone, Copy, Debug)]
pub enum TaskSpec {
    Executable(ExecutableTask),
    ChannelOnly(ChannelGuide),
}

impl TaskSpec {
    pub fn executable(&self) -> Option<&ExecutableTask> {
        match self {
            Self::Executable(task) => Some(task),
            Self::ChannelOnly(_) => None,
        }
    }
}

#[derive(Debug, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(ToSchema))]
pub struct OffsetPage<T> {
    pub items: Vec<T>,
    pub total: u64,
}

#[derive(Debug, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(ToSchema))]
pub struct CursorPage<T> {
    pub items: Vec<T>,
    pub next_cursor: Option<String>,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(ToSchema))]
#[serde(rename_all = "snake_case")]
pub enum CommitState {
    None,
    Partial,
    Committed,
    Unknown,
}

#[derive(Debug, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(ToSchema))]
pub struct ErrorEnvelope {
    pub code: String,
    pub message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub field: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub params: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub blockers: Option<Vec<Value>>,
    pub commit_state: CommitState,
    pub retryable: bool,
}

impl ErrorEnvelope {
    pub fn new(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            code: code.into(),
            message: message.into(),
            field: None,
            params: None,
            blockers: None,
            commit_state: CommitState::None,
            retryable: false,
        }
    }

    pub fn internal_error(commit_state: CommitState) -> Self {
        Self {
            commit_state,
            ..Self::new("INTERNAL_ERROR", "Internal server error.")
        }
    }
}

#[cfg(feature = "openapi")]
pub struct StraviaExtensionModifier<'a> {
    pub operations: &'a [OperationMeta],
    pub tasks: &'a [TaskSpec],
}

#[cfg(feature = "openapi")]
impl StraviaExtensionModifier<'_> {
    pub fn apply(&self, doc: &mut OpenApi) -> Result<()> {
        let mut by_id = BTreeMap::new();
        for op in self.operations {
            let id = op.operation_id;
            ensure!(
                !id.trim().is_empty() && by_id.insert(id, op).is_none(),
                "invalid or duplicate operation_id: {id}"
            );
            ensure!(
                !op.permissions.is_empty()
                    && op.permissions.iter().all(|p| !p.resource.trim().is_empty()),
                "empty permission: {id}"
            );
            if id == "reveal" || id.ends_with("_reveal") || op.command.last() == Some(&"reveal") {
                ensure!(
                    op.guard == Guard::StepUpApproval && op.secret_output,
                    "unsafe reveal: {id}"
                );
            }
        }
        let mut commands = BTreeSet::new();
        for command in self.operations.iter().map(|o| o.command).chain(
            self.tasks
                .iter()
                .filter_map(TaskSpec::executable)
                .map(|t| t.command),
        ) {
            ensure!(
                !command.is_empty()
                    && command
                        .iter()
                        .all(|s| !s.is_empty() && !s.contains(char::is_whitespace))
                    && commands.insert(command),
                "invalid or duplicate command: {command:?}"
            );
        }
        for (a, b) in commands.iter().zip(commands.iter().skip(1)) {
            ensure!(
                !b.starts_with(a),
                "command prefix conflict: {a:?} and {b:?}"
            );
        }
        let mut executable = Vec::new();
        let mut guides = Vec::new();
        let mut entries = BTreeSet::new();
        for task in self.tasks {
            match task {
                TaskSpec::Executable(task) => {
                    ensure!(
                        !task.operations.is_empty()
                            && task.operations.iter().all(|id| by_id
                                .get(id)
                                .is_some_and(|op| op.guard != Guard::ChannelOnly)),
                        "invalid task: {:?}",
                        task.command
                    );
                    executable.push(task);
                }
                TaskSpec::ChannelOnly(guide) => {
                    ensure!(
                        !guide.channel.trim().is_empty()
                            && !guide.reason.trim().is_empty()
                            && !guide.continuation.trim().is_empty()
                            && !guide.entries.is_empty()
                            && guide.entries.iter().all(|entry| !entry.trim().is_empty()
                                && entries.insert((guide.channel, entry))),
                        "invalid or duplicate channel entry: {guide:?}"
                    );
                    guides.push(guide);
                }
            }
        }
        let mut getters = BTreeSet::new();
        for item in doc.paths.paths.values() {
            if let Some(id) = item.get.as_ref().and_then(|op| op.operation_id.as_deref()) {
                getters.insert(id);
            }
        }
        for source in self.operations.iter().flat_map(|op| op.sources) {
            ensure!(
                by_id.contains_key(source.operation_id)
                    && getters.contains(source.operation_id)
                    && !source.parameter.is_empty()
                    && !source.parameter.contains('/')
                    && !source.parameter.contains(char::is_whitespace)
                    && source
                        .pointer
                        .strip_prefix('/')
                        .is_some_and(|path| path.split('/').all(|part| {
                            !part.trim().is_empty()
                                && part
                                    .match_indices('~')
                                    .all(|(index, _)| part[index + 1..].starts_with(['0', '1']))
                        })),
                "invalid candidate source: {source:?}"
            );
        }
        for item in doc.paths.paths.values_mut() {
            ensure!(
                item.query.is_none() && item.additional_operations.is_empty(),
                "OpenAPI 3.2 methods cannot be published under 3.1"
            );
            for operation in [
                &mut item.get,
                &mut item.post,
                &mut item.put,
                &mut item.patch,
                &mut item.delete,
                &mut item.head,
                &mut item.options,
                &mut item.trace,
            ]
            .into_iter()
            .flatten()
            {
                let id = operation
                    .operation_id
                    .as_deref()
                    .context("missing operationId")?;
                let meta = by_id
                    .remove(id)
                    .with_context(|| format!("duplicate or unregistered operationId: {id}"))?;
                for source in meta.sources {
                    let parameters = operation
                        .parameters
                        .iter()
                        .chain(item.parameters.iter())
                        .flatten();
                    ensure!(
                        parameters.into_iter().any(|param| {
                            use utoipa::openapi::RefOr;
                            let resolved = match param {
                                RefOr::T(param) => Some(param),
                                RefOr::Ref(reference) => reference
                                    .ref_location
                                    .strip_prefix("#/components/parameters/")
                                    .and_then(|key| doc.components.as_ref()?.parameters.get(key))
                                    .and_then(|param| match param {
                                        RefOr::T(param) => Some(param),
                                        RefOr::Ref(_) => None,
                                    }),
                            };
                            resolved.is_some_and(|param| param.name == source.parameter)
                        }),
                        "invalid candidate source: unknown parameter {} on {id}",
                        source.parameter
                    );
                }
                let extensions = operation.extensions.get_or_insert_default();
                let Value::Object(fields) = serde_json::to_value(meta)? else {
                    anyhow::bail!("invalid operation metadata: {id}");
                };
                for (key, value) in fields {
                    extensions.insert(format!("x-stravia-{}", key.replace('_', "-")), value);
                }
            }
        }
        ensure!(
            by_id.is_empty(),
            "missing OpenAPI operations: {:?}",
            by_id.keys()
        );
        let extensions = doc.extensions.get_or_insert_default();
        extensions.insert("x-stravia-tasks".into(), json!(executable));
        extensions.insert("x-stravia-channel-only".into(), json!(guides));
        Ok(())
    }
}

#[cfg(all(test, feature = "openapi"))]
mod tests {
    use super::*;
    use utoipa::openapi::path::{HttpMethod, OperationBuilder, PathItem};

    #[test]
    fn channel_guides_neither_require_nor_create_operations() -> Result<()> {
        let guide = ChannelGuide {
            channel: "desktop",
            entries: &["restart_desktop"],
            reason: "Local process",
            continuation: "Use Desktop",
        };
        let apply = |tasks: &[TaskSpec]| -> Result<Value> {
            let mut doc = OpenApi::default();
            StraviaExtensionModifier {
                operations: &[],
                tasks,
            }
            .apply(&mut doc)?;
            Ok(json!(doc))
        };
        let only = TaskSpec::ChannelOnly(guide);
        let doc = apply(&[only])?;
        assert_eq!(doc["paths"], json!({}));
        assert_eq!(doc["x-stravia-tasks"], json!([]));
        assert_eq!(doc["x-stravia-channel-only"], json!([guide]));
        assert!(apply(&[only, only]).is_err());
        assert!(
            apply(&[TaskSpec::ChannelOnly(ChannelGuide {
                continuation: " ",
                ..guide
            })])
            .is_err()
        );
        for operations in [&[][..], &["restart_desktop"][..]] {
            assert!(
                apply(&[
                    only,
                    TaskSpec::Executable(ExecutableTask {
                        command: &["restart"],
                        operations
                    })
                ])
                .is_err()
            );
        }
        Ok(())
    }

    #[test]
    fn key_disclosure_metadata_requires_security_management() {
        let value = json!(API_KEY_REVEAL);
        assert_eq!(value.get("guard"), Some(&json!("step_up_approval")));
        assert_eq!(value.get("secret_output"), Some(&json!(true)));
        assert_eq!(
            value.pointer("/permissions/0/action"),
            Some(&json!("manage_security"))
        );
    }

    #[test]
    fn candidates_require_a_get_a_target_parameter_and_valid_escapes() {
        use utoipa::openapi::path::Parameter;
        let apply = |method, sources| {
            let mut doc = OpenApi::default();
            doc.paths.paths.insert(
                "/keys".into(),
                PathItem::new(
                    method,
                    OperationBuilder::new().operation_id(Some("keys")).build(),
                ),
            );
            doc.paths.paths.insert(
                "/key".into(),
                PathItem::new(
                    HttpMethod::Post,
                    OperationBuilder::new()
                        .operation_id(Some(API_KEY_REVEAL.operation_id))
                        .parameter(Parameter::new("id"))
                        .build(),
                ),
            );

            StraviaExtensionModifier {
                operations: &[
                    OperationMeta {
                        operation_id: "keys",
                        command: &["keys"],
                        ..API_KEY_REVEAL
                    },
                    OperationMeta {
                        sources,
                        ..API_KEY_REVEAL
                    },
                ],
                tasks: &[],
            }
            .apply(&mut doc)
        };
        macro_rules! source {
            ($parameter:literal, $pointer:literal) => {
                &[CandidateSource {
                    parameter: $parameter,
                    operation_id: "keys",
                    pointer: $pointer,
                }][..]
            };
        }
        assert!(apply(HttpMethod::Get, source!("id", "/a~0b~1c")).is_ok());
        for (method, sources) in [
            (HttpMethod::Post, source!("id", "/items")),
            (HttpMethod::Get, source!("missing", "/items")),
            (HttpMethod::Get, source!("id", "/~2")),
            (HttpMethod::Get, source!("id", "/a~")),
        ] {
            assert!(
                apply(method, sources)
                    .unwrap_err()
                    .to_string()
                    .contains("invalid candidate source")
            );
        }
    }

    #[test]
    fn rejects_ambiguous_commands_missing_permissions_and_unprotected_secrets() -> Result<()> {
        let mut doc = OpenApi::default();
        doc.paths.paths.insert(
            "/key".into(),
            PathItem::new(
                HttpMethod::Post,
                OperationBuilder::new()
                    .operation_id(Some(API_KEY_REVEAL.operation_id))
                    .build(),
            ),
        );
        let apply = |ops: &[OperationMeta], doc: &mut OpenApi| {
            StraviaExtensionModifier {
                operations: ops,
                tasks: &[],
            }
            .apply(doc)
        };
        for op in [
            OperationMeta {
                permissions: &[],
                ..API_KEY_REVEAL
            },
            OperationMeta {
                guard: Guard::Confirm,
                ..API_KEY_REVEAL
            },
            OperationMeta {
                secret_output: false,
                ..API_KEY_REVEAL
            },
        ] {
            assert!(apply(&[op], &mut doc).is_err());
        }
        assert!(
            apply(&[API_KEY_REVEAL, API_KEY_REVEAL], &mut doc)
                .unwrap_err()
                .to_string()
                .contains("duplicate operation_id")
        );
        let parent = OperationMeta {
            operation_id: "parent",
            command: &["api-key"],
            ..API_KEY_REVEAL
        };
        assert!(
            apply(&[API_KEY_REVEAL, parent], &mut doc)
                .unwrap_err()
                .to_string()
                .contains("prefix conflict")
        );
        for sources in [
            &[CandidateSource {
                parameter: "  ",
                operation_id: "api_key_reveal",
                pointer: "/items",
            }][..],
            &[CandidateSource {
                parameter: "id",
                operation_id: "api_key_reveal",
                pointer: "/",
            }][..],
            &[CandidateSource {
                parameter: "id",
                operation_id: "api_key_reveal",
                pointer: "items",
            }][..],
        ] {
            let invalid = OperationMeta {
                sources,
                ..API_KEY_REVEAL
            };
            assert!(
                apply(&[invalid], &mut doc)
                    .unwrap_err()
                    .to_string()
                    .contains("invalid candidate source")
            );
        }
        let hidden = OperationMeta {
            operation_id: "hidden",
            command: &["hidden"],
            guard: Guard::ChannelOnly,
            ..API_KEY_REVEAL
        };
        let err = StraviaExtensionModifier {
            operations: &[hidden],
            tasks: &[TaskSpec::Executable(ExecutableTask {
                command: &["run"],
                operations: &["hidden"],
            })],
        }
        .apply(&mut doc)
        .unwrap_err();
        assert!(err.to_string().contains("invalid task"));
        apply(&[API_KEY_REVEAL], &mut doc)?;
        let op = &json!(doc)["paths"]["/key"]["post"];
        assert_eq!(op["x-stravia-guard"], "step_up_approval");
        assert_eq!(op["x-stravia-secret-output"], true);
        Ok(())
    }
}
