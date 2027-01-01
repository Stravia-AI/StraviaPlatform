//! CE 静态管理命令覆盖率的分母外任务。只发布入口指引，不据此挂载路由或授权。
//! StraviaPlatformEE 的接管入口 /takeover/{token}、浏览器组件 iris-remote 和工具
//! StraviaBrowser（ADR-0102、ADR-0107），以及独立仓 StraviaConsole 均不计入 CE。
use stravia_api_contract::{ChannelGuide, TaskSpec};

const fn guide(
    channel: &'static str,
    entries: &'static [&'static str],
    reason: &'static str,
    continuation: &'static str,
) -> TaskSpec {
    TaskSpec::ChannelOnly(ChannelGuide {
        channel,
        entries,
        reason,
        continuation,
    })
}

pub(super) const TASKS: &[TaskSpec] = &[
    guide(
        "setup",
        &[
            "GET /api/v1/auth/state",
            "POST /api/v1/setup/claim",
            "POST /api/v1/setup/test",
            "POST /api/v1/setup/complete",
        ],
        "Initial setup precedes CLI authorization.",
        "Open the setup page, claim the instance and test the database. Reload setup state before resuming an interrupted setup.",
    ),
    guide(
        "console_session",
        &[
            "POST /api/v1/auth/login",
            "POST /api/v1/auth/refresh",
            "POST /api/v1/auth/logout",
            "PUT /api/v1/auth/credentials",
        ],
        "Console sessions and credentials are separate from CLI grants.",
        "Manage credentials in the console. Sign in again if the session expires.",
    ),
    guide(
        "startup",
        &["GET /api/v1/startup", "GET /api/v1/startup/events"],
        "The management service may not be ready yet.",
        "Follow startup progress in the browser. Reload the snapshot after a disconnect and check server logs on failure.",
    ),
    guide(
        "probe",
        &["GET /healthz", "GET /readyz"],
        "Deployment probes run independently of management sessions.",
        "Check the service and startup logs. Wait for readiness before sending traffic.",
    ),
    guide(
        "cli_devices",
        &["GET /api/v1/cli/devices", "DELETE /api/v1/cli/devices/{id}"],
        "Device revocation uses the console identity.",
        "Review devices in the console, revoke unwanted access and run stravia login on trusted devices as needed.",
    ),
    guide(
        "cli_oauth",
        &[
            "GET /api/v1/cli/authorize",
            "POST /api/v1/cli/authorize",
            "POST /api/v1/cli/token",
            "GET /api/v1/cli/me",
            "POST /api/v1/cli/logout",
        ],
        "These endpoints establish, inspect or end the CLI session itself.",
        "For Server, run stravia login and confirm in the browser. Check stravia status after sign-in and use stravia logout to disconnect.",
    ),
    guide(
        "cli_browser_callback",
        &["GET /callback"],
        "The CLI process temporarily listens on loopback for browser sign-in. This is neither a server management route nor a vendor OAuth listener.",
        "Keep the initiating terminal open. If the browser cannot reach it, paste the full callback URL only into that terminal when prompted. Restart login if it expires.",
    ),
    guide(
        "cli_desktop_approval",
        &["POST /api/v1/cli/desktop/authorize"],
        "Desktop accepts only loopback requests without an Origin header. This sign-in flow is separate from Server browser and device authorization.",
        "Open Desktop and run stravia login locally without --device. Compare the codes in Desktop and the terminal before approving. Restart login if it times out.",
    ),
    guide(
        "cli_device_flow",
        &[
            "POST /api/v1/cli/device/code",
            "POST /api/v1/cli/device/verify",
            "POST /api/v1/cli/device/authorize",
            "POST /api/v1/cli/device/token",
        ],
        "Headless sign-in needs a separate device for consent.",
        "Run stravia login --device, verify the code on a trusted device and approve. Start again if the code expires.",
    ),
    guide(
        "cli_approval",
        &[
            "POST /api/v1/cli/v2/approvals",
            "GET /api/v1/cli/v2/approvals/{id}/status",
            "GET /api/v1/cli/v2/approvals/pending",
            "GET /api/v1/cli/v2/approvals/{id}",
            "POST /api/v1/cli/v2/approvals/{id}",
        ],
        "A requesting CLI cannot approve its own operation.",
        "Review the request in the console or Desktop. Return to the initiating terminal; request fresh approval after expiry.",
    ),
    guide(
        "cli_catalog",
        &["GET /api/v1/cli/v2/catalog"],
        "Discovery is not a management command or a permission grant.",
        "Check the signed-in user and project, then refresh with stravia commands.",
    ),
    guide(
        "desktop_ipc",
        &[
            "get_desktop_startup_state",
            "get_legacy_backup_notice",
            "delete_legacy_backup",
            "export_migration_report",
            "restart_desktop",
            "exit_desktop",
            "open_desktop_logs",
        ],
        "Only Desktop controls its process.",
        "Check startup state and logs in Desktop. Resolve the reported error and restart the app.",
    ),
    guide(
        "desktop_ipc",
        &[
            "get_admin_session",
            "get_cli_approval",
            "decide_cli_approval",
        ],
        "Local session access and consent belong to the Desktop user.",
        "Open Desktop, verify the pending request and decide there. Restart sign-in if it expired.",
    ),
    guide(
        "desktop_ipc",
        &["reset_provider_allowance"],
        "This action uses the Desktop provider allowance control.",
        "Review the provider in Desktop and refresh its allowance state before retrying a reset.",
    ),
    guide(
        "desktop_ipc",
        &[
            "get_server_port",
            "get_desktop_port_state",
            "set_desktop_fixed_port",
            "recheck_desktop_fixed_port",
            "set_desktop_external_access",
        ],
        "The local listener and exposure settings belong to Desktop.",
        "Review network settings in Desktop, resolve any port conflict and recheck the effective address before reconnecting.",
    ),
    guide(
        "desktop_ipc",
        &[
            "get_desktop_client_settings",
            "set_desktop_launch_at_login",
            "set_desktop_silent_start",
            "set_desktop_locale",
        ],
        "These preferences affect the local user session.",
        "Change preferences in Desktop and reopen settings to verify the saved values.",
    ),
    guide(
        "desktop_ipc",
        &["plan_connect_client", "apply_connect_client"],
        "Only Desktop can resolve and update the local client configuration.",
        "Preview changes in Desktop before applying. If interrupted, inspect the client configuration and preview again.",
    ),
    guide(
        "desktop_ipc",
        &[
            "get_desktop_update_state",
            "download_product_update",
            "install_product_update",
        ],
        "Desktop owns product installation and restart.",
        "Check the installed version and update state in Desktop before resuming download or installation.",
    ),
    guide(
        "desktop_ipc",
        &[
            "get_desktop_worker_state",
            "enable_desktop_worker",
            "disable_desktop_worker",
            "restart_desktop_worker",
        ],
        "Switching between a local worker and a remote worker is non-atomic. Remote-to-remote switch cannot control Desktop.",
        "First stop the local worker in Desktop or run worker disable for the remote worker. This only disables and disconnects a remote worker; it does not stop its process. Verify the slot is free before enabling the local target in Desktop or running worker activate for the remote target. Activation does not start the remote process or guarantee reconnection. Check the service on its host and verify the worker is online. On failure, check both states and logs, stop or disable the target and confirm the slot is free before restoring the original worker through its own channel.",
    ),
    guide(
        "desktop_ipc",
        &[
            "pick_desktop_worker_path",
            "open_desktop_worker_logs",
            "migrate_desktop_worker_runtime_root",
            "purge_desktop_worker_storage",
        ],
        "Local worker storage and file dialogs require access to the Desktop host.",
        "Check paths and logs in Desktop. Back up data before migration or purge; inspect the active root after interruption and do not repeat a purge blindly.",
    ),
    guide(
        "desktop_ipc",
        &[
            "check_desktop_worker_core_update",
            "install_desktop_worker_core_update",
            "import_desktop_worker_offline_package",
        ],
        "Desktop maintains its local worker runtime.",
        "Check the installed core and logs in Desktop, then use the update or offline import flow for the intended version.",
    ),
    guide(
        "server_terminal",
        &["stravia-server recover-admin"],
        "Credential recovery requires local server configuration and revokes sessions.",
        "Stop the instance using the same data directory first. Run stravia-server --data-dir <root> --config <path> recover-admin with the instance's data directory and configuration file. Resolve any preflight errors and complete recovery in the terminal. Restart the instance, then sign in again.",
    ),
    guide(
        "vendor_oauth_listener",
        &[
            "GET policy.path",
            "GET policy.cancel_path",
            "POST policy.cancel_path",
        ],
        "The browser returns to a session-specific listener; cancellation is optional.",
        "Finish authorization in the browser and check the provider session. If the listener expires, restart authorization without sharing the callback URL.",
    ),
    guide(
        "inference",
        &[
            "POST /v1/chat/completions",
            "POST /v1/responses",
            "GET /v1/responses",
            "POST /v1/messages",
            "POST /v1beta/models/{model_action}",
            "GET /v1/models",
            "GET /codex/models",
            "GET /omp/models",
            "GET /antigravity/models",
            "POST /v1/audio/speech",
            "POST /v1/audio/transcriptions",
            "POST /v1/images/generations",
            "POST /v1/images/edits",
            "POST /v1/embeddings",
            "POST /v1/rerank",
            "POST /v1/web/search",
        ],
        "Model clients use data-plane credentials and protocols, including the Responses WebSocket, not CLI grants.",
        "Use the model client and check its endpoint, permissions and usage before resubmitting a potentially billable request.",
    ),
    guide(
        "artifacts",
        &["POST /v1/artifacts", "GET /v1/artifacts/downloads/{token}"],
        "Artifact uploads and downloads use data-plane access grants.",
        "Resume in the originating client. Obtain a fresh grant if expired and keep download links private.",
    ),
    guide(
        "worker_protocol",
        &[
            "POST /worker/v1/enroll",
            "GET /worker/v1/ws",
            "GET /worker/v1/streams/{stream_token}",
            "GET /worker/v1/transfers/{token}",
            "PUT /worker/v1/transfers/{token}",
        ],
        "Enrollment, control and stream WebSockets and file transfers belong to the worker runtime.",
        "Check worker logs, credentials and connectivity. Reconnect through the worker; request new enrollment if credentials are invalid.",
    ),
    guide(
        "dynamic_tools",
        &[
            "GET /api/v1/cli/projects/{project}/commands",
            "GET /api/v1/cli/projects/{project}/skills",
            "GET /api/v1/cli/projects/{project}/tools",
            "GET /api/v1/cli/projects/{project}/tools/{name}",
            "POST /api/v1/cli/projects/{project}/tools/{name}",
        ],
        "Available tools and schemas depend on the live project and scope.",
        "Select the project and scope, refresh stravia commands and inspect the tool before calling it. Check an existing task reference before resubmitting.",
    ),
];
