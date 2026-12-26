//! HTTP 仅交接登录申请；只有主 WebView 能查看用户与项目、决定是否签发授权码。
use std::{
    net::SocketAddr,
    sync::Arc,
    time::{Duration, UNIX_EPOCH},
};

use axum::{
    Json, Router,
    extract::{ConnectInfo, DefaultBodyLimit, State},
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse, Response},
    routing::post,
};
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use serde_json::json;
use stravia_admin::identity::{
    AdminAuth, AdminAuthProvider, AdminAuthorizer, SingleAdminAuthProvider, SingleAdminAuthorizer,
    cli::{AuthorizationRequest, CliAuth, CliProject},
};
use stravia_core::Gateway;
use stravia_server::{MountedHttpRoutes, desktop_cli_router};
use tauri::{AppHandle, Emitter, EventTarget, Manager};
use tokio::{sync::oneshot, time::Instant};
use uuid::Uuid;

use crate::commands::NativeAdminSession;

const APPROVAL_WINDOW: Duration = Duration::from_secs(180);
const APPROVAL_CHANGED: &str = "cli-approval-changed";

/// 事件仅用于唤醒主窗口；审批详情和决定仍通过原生管理会话读取和提交。
pub(crate) async fn notify_step_up(
    State(app): State<AppHandle>,
    method: axum::http::Method,
    axum::extract::OriginalUri(uri): axum::extract::OriginalUri,
    response: Response,
) -> Response {
    if method == axum::http::Method::POST
        && uri.path() == "/api/v1/cli/v2/approvals"
        && response.status().is_success()
        && let Err(error) = app.emit_to(
            EventTarget::webview_window("main"),
            "cli-step-up-changed",
            (),
        )
    {
        tracing::warn!(%error,"failed to notify desktop about step-up request");
    }
    response
}

struct Pending {
    id: Uuid,
    request: AuthorizationRequest,
    deadline: Instant,
    reply: oneshot::Sender<url::Url>,
}

#[derive(Default)]
struct Inbox {
    pending: Option<Pending>,
    closed: bool,
}

pub(crate) struct Approvals {
    auth: CliAuth,
    inbox: Mutex<Inbox>,
}

impl Approvals {
    /// 在排空 HTTP 前结束等待中的申请，不撤销已交付的 CLI 授权。
    pub(crate) fn shutdown(&self) {
        let mut inbox = self.inbox.lock();
        inbox.closed = true;
        inbox.pending = None;
    }
}

/// 安装 Desktop 的独立交接入口；不注册 Server 浏览器批准路由。
pub(crate) fn install<R: tauri::Runtime>(
    app: &AppHandle<R>,
    gateway: &Gateway,
    admin: AdminAuth,
    mut extensions: MountedHttpRoutes,
) -> anyhow::Result<MountedHttpRoutes> {
    let provider: Arc<dyn AdminAuthProvider> = extensions
        .admin_auth_provider
        .take()
        .unwrap_or_else(|| Arc::new(SingleAdminAuthProvider::new(admin)));
    let authorizer: Arc<dyn AdminAuthorizer> = extensions
        .admin_authorizer
        .take()
        .unwrap_or_else(|| Arc::new(SingleAdminAuthorizer));
    let auth = CliAuth::new(
        gateway.storage.clone(),
        provider.clone(),
        authorizer.clone(),
    );
    let routes = Router::new()
        .route("/cli/desktop/authorize", post(request_approval::<R>))
        .layer(DefaultBodyLimit::max(4096))
        .with_state(app.clone())
        .merge(desktop_cli_router(auth.clone()))
        .with_state(());
    anyhow::ensure!(
        app.manage(Approvals {
            auth,
            inbox: Mutex::default()
        }),
        "CLI approvals already installed"
    );
    let routes = match extensions.extra_public_routes.take() {
        Some(extra) => routes.merge(extra),
        None => routes,
    };
    Ok(extensions
        .with_admin_auth_provider(provider)
        .with_admin_authorizer(authorizer)
        .with_extra_public_routes(routes))
}

// HTTP 断开或等待超时也要释放名额。过期页面不能批准后来的申请。
struct Waiting<'a, R: tauri::Runtime> {
    app: &'a AppHandle<R>,
    id: Uuid,
}

impl<R: tauri::Runtime> Drop for Waiting<'_, R> {
    fn drop(&mut self) {
        let approvals = self.app.state::<Approvals>();
        let removed = approvals.inbox.lock().pending.take_if(|p| p.id == self.id);
        if removed.is_some()
            && let Err(error) = self.app.emit_to(
                EventTarget::webview_window("main"),
                APPROVAL_CHANGED,
                self.id,
            )
        {
            tracing::debug!(%error, "failed to dismiss desktop CLI approval");
        }
    }
}

#[derive(Deserialize)]
struct Login {
    #[serde(flatten)]
    request: AuthorizationRequest,
    expires_at: Option<u64>,
}

fn expired() -> Response {
    (StatusCode::GONE, Json(json!({"error": "expired_token"}))).into_response()
}

async fn request_approval<R: tauri::Runtime>(
    State(app): State<AppHandle<R>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Json(Login {
        request,
        expires_at,
    }): Json<Login>,
) -> Response {
    if !peer.ip().is_loopback() || headers.contains_key(header::ORIGIN) {
        return StatusCode::FORBIDDEN.into_response();
    }
    if request.confirmation_hint().is_err() {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"error": "invalid_request"})),
        )
            .into_response();
    }
    let approvals = app.state::<Approvals>();
    let id = Uuid::new_v4();
    // 终端可以指定更早的截止时间；接收后用单调时钟，避免系统时钟回拨延长等待。
    let mut window = APPROVAL_WINDOW;
    if let Some(seconds) = expires_at {
        let Ok(now) = UNIX_EPOCH.elapsed() else {
            return StatusCode::SERVICE_UNAVAILABLE.into_response();
        };
        window = window.min(Duration::from_secs(seconds).saturating_sub(now));
        if window.is_zero() {
            return expired();
        }
    }
    let deadline = Instant::now() + window;
    let (reply, receiver) = oneshot::channel();
    {
        let mut inbox = approvals.inbox.lock();
        if inbox.closed {
            return StatusCode::SERVICE_UNAVAILABLE.into_response();
        }
        if inbox.pending.is_some() {
            return (
                StatusCode::CONFLICT,
                Json(json!({"error": "approval_pending"})),
            )
                .into_response();
        }
        inbox.pending = Some(Pending {
            id,
            request,
            deadline,
            reply,
        });
    }
    let _waiting = Waiting { app: &app, id };
    if let Err(error) = app.emit_to(EventTarget::webview_window("main"), APPROVAL_CHANGED, ()) {
        tracing::warn!(%error, "failed to notify desktop about CLI request");
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    }
    match tokio::time::timeout_at(deadline, receiver).await {
        Ok(Ok(uri)) => (
            [(header::CACHE_CONTROL, "no-store")],
            Json(json!({"redirect_uri": uri.as_str()})),
        )
            .into_response(),
        Ok(Err(_)) => StatusCode::SERVICE_UNAVAILABLE.into_response(),
        Err(_) => expired(),
    }
}

#[derive(Serialize)]
pub(crate) struct Prompt {
    id: Uuid,
    hint: String,
    user: String,
    projects: Vec<CliProject>,
}

/// 仅向主窗口交付当前申请的核对信息，不返回回跳地址、凭据或会话 ID。
#[tauri::command]
pub(crate) async fn get_cli_approval(
    webview: tauri::WebviewWindow,
    approvals: tauri::State<'_, Approvals>,
    session: tauri::State<'_, NativeAdminSession>,
) -> Result<Option<Prompt>, &'static str> {
    if webview.label() != "main" {
        return Err("access_denied");
    }
    let (id, hint) = {
        let inbox = approvals.inbox.lock();
        let Some(pending) = &inbox.pending else {
            return Ok(None);
        };
        (
            pending.id,
            pending
                .request
                .confirmation_hint()
                .map_err(|_| "invalid_request")?
                .to_owned(),
        )
    };
    let user = session.principal().await.map_err(|_| "unauthorized")?;
    let projects = approvals
        .auth
        .accessible_projects(&user)
        .await
        .map_err(|_| "unavailable")?;
    if !approvals
        .inbox
        .lock()
        .pending
        .as_ref()
        .is_some_and(|p| p.id == id && p.deadline > Instant::now())
    {
        return Ok(None);
    }
    Ok(Some(Prompt {
        id,
        hint,
        user: user.username.unwrap_or(user.user_id),
        projects,
    }))
}

/// 只处理指定的未过期申请一次；用当前原生身份重新校验项目，结果只交还申请方。
#[tauri::command]
pub(crate) async fn decide_cli_approval(
    webview: tauri::WebviewWindow,
    approvals: tauri::State<'_, Approvals>,
    session: tauri::State<'_, NativeAdminSession>,
    id: Uuid,
    approved: bool,
    project_id: Option<String>,
) -> Result<(), &'static str> {
    if webview.label() != "main" {
        return Err("access_denied");
    }
    let user = session.principal().await.map_err(|_| "unauthorized")?;
    let pending = approvals
        .inbox
        .lock()
        .pending
        .take_if(|p| p.id == id && p.deadline > Instant::now() && !p.reply.is_closed())
        .ok_or("expired_token")?;
    let uri = approvals
        .auth
        .decide(&user, pending.request, approved, project_id)
        .await
        .map_err(|_| "access_denied")?;
    pending.reply.send(uri).map_err(|_| "expired_token")
}
