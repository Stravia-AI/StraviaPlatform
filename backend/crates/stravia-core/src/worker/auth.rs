use std::sync::Arc;

use stravia_worker_contract::{
    DeploymentMode, ENROLLMENT_TOKEN_PREFIX, EnrollRequest, EnrollResponse, InstanceId,
    SIDECAR_BOOTSTRAP_PREFIX, WORKER_CREDENTIAL_PREFIX, WorkerAdminState, WorkerId,
};

use crate::storage::DynStorage;
use crate::worker::bootstrap::SidecarBootstrapManager;
use crate::worker::crypto::parse_worker_credential;
use crate::worker::types::WorkerRecord;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WorkerAuthKind {
    Credential { key_id: String },
    SidecarBootstrap,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuthenticatedWorker {
    pub worker: WorkerRecord,
    pub auth_kind: WorkerAuthKind,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum WorkerAuthError {
    #[error("{message}")]
    BadRequest { code: &'static str, message: String },
    #[error("{message}")]
    Unauthorized { code: &'static str, message: String },
    #[error("{message}")]
    Forbidden { code: &'static str, message: String },
    #[error("{message}")]
    Internal { code: &'static str, message: String },
}

impl WorkerAuthError {
    pub const fn code(&self) -> &'static str {
        match self {
            Self::BadRequest { code, .. }
            | Self::Unauthorized { code, .. }
            | Self::Forbidden { code, .. }
            | Self::Internal { code, .. } => code,
        }
    }

    pub fn message(&self) -> &str {
        match self {
            Self::BadRequest { message, .. }
            | Self::Unauthorized { message, .. }
            | Self::Forbidden { message, .. }
            | Self::Internal { message, .. } => message,
        }
    }
}

fn is_forbidden_query_key(key: &str) -> bool {
    let lower = key.trim().to_ascii_lowercase();
    matches!(
        lower.as_str(),
        "token"
            | "credential"
            | "credentials"
            | "worker_credential"
            | "enrollment_token"
            | "access_token"
            | "auth"
            | "authorization"
            | "bearer"
            | "key"
            | "api_key"
            | "secret"
            | "swk"
            | "swe"
            | "swb"
    ) || lower.ends_with("_token")
        || lower.ends_with("_credential")
        || lower.ends_with("_secret")
}

fn has_secret_prefix(value: &str) -> bool {
    let trimmed = value.trim();
    trimmed.starts_with(ENROLLMENT_TOKEN_PREFIX)
        || trimmed.starts_with(WORKER_CREDENTIAL_PREFIX)
        || trimmed.starts_with(SIDECAR_BOOTSTRAP_PREFIX)
}

/// Returns `true` if a URL query string attempts to pass any worker credential or token.
pub fn query_contains_forbidden_credential(query: Option<&str>) -> bool {
    let Some(query) = query else {
        return false;
    };
    if query.is_empty() {
        return false;
    }
    for (k, v) in url::form_urlencoded::parse(query.as_bytes()) {
        if is_forbidden_query_key(&k) || has_secret_prefix(&v) {
            return true;
        }
    }
    for pair in query.split('&') {
        let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
        if is_forbidden_query_key(k) || has_secret_prefix(v) {
            return true;
        }
    }
    false
}

/// Extract a single `Authorization: Bearer <token>` header without exposing plaintext tokens in errors.
pub fn parse_bearer_header<'a>(
    header_values: impl IntoIterator<Item = &'a str>,
) -> Result<&'a str, WorkerAuthError> {
    let mut iter = header_values.into_iter();
    let Some(raw) = iter.next() else {
        return Err(WorkerAuthError::Unauthorized {
            code: "missing_authorization",
            message: "Missing Authorization: Bearer header".to_owned(),
        });
    };
    if iter.next().is_some() {
        return Err(WorkerAuthError::Unauthorized {
            code: "ambiguous_authorization",
            message: "Multiple Authorization headers are not permitted".to_owned(),
        });
    }
    let trimmed = raw.trim();
    let Some(prefix) = trimmed.get(..7) else {
        return Err(WorkerAuthError::Unauthorized {
            code: "invalid_authorization_scheme",
            message: "Authorization header must use Bearer scheme".to_owned(),
        });
    };
    if !prefix.eq_ignore_ascii_case("bearer ") {
        return Err(WorkerAuthError::Unauthorized {
            code: "invalid_authorization_scheme",
            message: "Authorization header must use Bearer scheme".to_owned(),
        });
    }
    let token = trimmed[7..].trim();
    if token.is_empty()
        || token
            .chars()
            .any(|ch| ch.is_whitespace() || ch.is_control())
    {
        return Err(WorkerAuthError::Unauthorized {
            code: "malformed_bearer_token",
            message: "Malformed Bearer token".to_owned(),
        });
    }
    Ok(token)
}

fn is_valid_enrollment_token_format(raw: &str) -> bool {
    let Some(suffix) = raw.strip_prefix(ENROLLMENT_TOKEN_PREFIX) else {
        return false;
    };
    !suffix.is_empty()
        && !suffix
            .chars()
            .any(|ch| ch.is_whitespace() || ch.is_control())
}

/// Transport-agnostic Worker authentication and one-time enrollment service.
#[derive(Clone)]
pub struct WorkerAuthService {
    storage: DynStorage,
    instance_id: Arc<str>,
    bootstrap: SidecarBootstrapManager,
}

impl WorkerAuthService {
    pub fn new(
        storage: DynStorage,
        instance_id: Arc<str>,
        bootstrap: SidecarBootstrapManager,
    ) -> Self {
        Self {
            storage,
            instance_id,
            bootstrap,
        }
    }

    pub fn instance_id(&self) -> &str {
        &self.instance_id
    }

    pub fn bootstrap(&self) -> &SidecarBootstrapManager {
        &self.bootstrap
    }

    /// Atomically exchange a one-time `swe_<token>` enrollment token for a long-lived
    /// `swk_<key_id>.<secret>` worker credential.
    pub async fn enroll_worker(
        &self,
        bearer_token: &str,
        request: Option<&EnrollRequest>,
    ) -> Result<EnrollResponse, WorkerAuthError> {
        self.enroll_worker_at(bearer_token, request, chrono::Utc::now().timestamp_millis())
            .await
    }

    pub async fn enroll_worker_at(
        &self,
        bearer_token: &str,
        request: Option<&EnrollRequest>,
        now_ms: i64,
    ) -> Result<EnrollResponse, WorkerAuthError> {
        if !is_valid_enrollment_token_format(bearer_token) {
            return Err(WorkerAuthError::Unauthorized {
                code: "invalid_enrollment_token",
                message: "Enrollment requires a valid swe_ bearer token".to_owned(),
            });
        }
        if let Some(req) = request
            && req.worker_software_version.trim().is_empty()
        {
            return Err(WorkerAuthError::BadRequest {
                code: "invalid_enroll_request",
                message: "worker_software_version must not be empty".to_owned(),
            });
        }

        let consumed = self
            .storage
            .workers()
            .consume_enrollment_token(bearer_token, now_ms)
            .await
            .map_err(|error| {
                let text = error.to_string();
                if text.contains("worker is disabled") {
                    WorkerAuthError::Forbidden {
                        code: "worker_disabled",
                        message: "Worker is disabled by administrator".to_owned(),
                    }
                } else {
                    tracing::error!(error = ?error, "worker enrollment storage failure");
                    WorkerAuthError::Internal {
                        code: "enrollment_failed",
                        message: "Worker enrollment failed".to_owned(),
                    }
                }
            })?;

        let Some(consumed) = consumed else {
            return Err(WorkerAuthError::Unauthorized {
                code: "enrollment_token_invalid_or_expired",
                message: "Enrollment token is invalid, expired, revoked, or already consumed"
                    .to_owned(),
            });
        };

        Ok(EnrollResponse {
            worker_id: WorkerId::new(consumed.worker.id),
            instance_id: InstanceId::new(self.instance_id.as_ref()),
            worker_credential: consumed.credential.credential,
            credential_key_id: Some(consumed.credential.record.key_id),
        })
    }

    /// Authenticate a worker control/data-plane bearer token (`swk_<key_id>.<secret>` or
    /// `swb_<bootstrap>`), rejecting invalid credentials with Unauthorized and revoked nodes
    /// with Forbidden.
    pub async fn authenticate_worker_bearer(
        &self,
        bearer_token: &str,
    ) -> Result<AuthenticatedWorker, WorkerAuthError> {
        self.authenticate_worker_bearer_at(bearer_token, chrono::Utc::now().timestamp_millis())
            .await
    }

    pub async fn authenticate_worker_bearer_at(
        &self,
        bearer_token: &str,
        now_ms: i64,
    ) -> Result<AuthenticatedWorker, WorkerAuthError> {
        if bearer_token.starts_with(WORKER_CREDENTIAL_PREFIX) {
            if parse_worker_credential(bearer_token).is_none() {
                return Err(WorkerAuthError::Unauthorized {
                    code: "malformed_worker_credential",
                    message: "Malformed worker credential".to_owned(),
                });
            }
            let verified = self
                .storage
                .workers()
                .verify_worker_credential(bearer_token, now_ms, true)
                .await
                .map_err(|error| {
                    tracing::error!(error = ?error, "worker credential verification failed");
                    WorkerAuthError::Internal {
                        code: "worker_auth_failed",
                        message: "Worker credential verification failed".to_owned(),
                    }
                })?;
            let Some(verified) = verified else {
                return Err(WorkerAuthError::Unauthorized {
                    code: "invalid_worker_credential",
                    message: "Worker credential is invalid, expired, or revoked".to_owned(),
                });
            };
            if verified.worker.admin_state == WorkerAdminState::Revoked {
                return Err(WorkerAuthError::Forbidden {
                    code: "worker_revoked",
                    message: "Worker credentials have been revoked".to_owned(),
                });
            }
            return Ok(AuthenticatedWorker {
                worker: verified.worker,
                auth_kind: WorkerAuthKind::Credential {
                    key_id: verified.credential.key_id,
                },
            });
        }

        if bearer_token.starts_with(SIDECAR_BOOTSTRAP_PREFIX) {
            let Some(worker_id) = self.bootstrap.verify(bearer_token) else {
                return Err(WorkerAuthError::Unauthorized {
                    code: "invalid_sidecar_bootstrap",
                    message: "Sidecar bootstrap token is invalid".to_owned(),
                });
            };
            let worker = self
                .storage
                .workers()
                .get_worker(&worker_id)
                .await
                .map_err(|error| {
                    tracing::error!(worker_id = %worker_id, error = ?error, "failed loading sidecar worker");
                    WorkerAuthError::Internal {
                        code: "worker_auth_failed",
                        message: "Worker credential verification failed".to_owned(),
                    }
                })?;
            let Some(worker) = worker else {
                return Err(WorkerAuthError::Unauthorized {
                    code: "worker_not_found",
                    message: "Managed sidecar worker not found".to_owned(),
                });
            };
            if worker.deployment_mode != DeploymentMode::ManagedSidecar {
                return Err(WorkerAuthError::Forbidden {
                    code: "sidecar_bootstrap_mode_mismatch",
                    message:
                        "Sidecar bootstrap token can only authenticate a managed_sidecar worker"
                            .to_owned(),
                });
            }
            if worker.admin_state == WorkerAdminState::Revoked {
                return Err(WorkerAuthError::Forbidden {
                    code: "worker_revoked",
                    message: "Worker credentials have been revoked".to_owned(),
                });
            }
            return Ok(AuthenticatedWorker {
                worker,
                auth_kind: WorkerAuthKind::SidecarBootstrap,
            });
        }

        Err(WorkerAuthError::Unauthorized {
            code: "invalid_worker_credential",
            message: "Unsupported worker bearer credential".to_owned(),
        })
    }
}
