//! 浏览器和 Desktop 共用一次性挑战和回跳校验；校验串始终留在发起登录的进程中。
use crate::{Error, Result, api::Api};
use axum::{
    Router,
    extract::Query,
    http::{HeaderMap, Method, StatusCode},
    routing::get,
};
use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use sha2::{Digest, Sha256};
use std::{
    io::{self, IsTerminal},
    process::Stdio,
    time::Duration,
};
use tokio::{net::TcpListener, process::Command, sync::watch};
use url::Url;

pub(super) mod paste;

pub(super) const CLIENT: &str = "stravia-cli";
pub(super) const DEFAULT_INSTANCE: &str = "http://127.0.0.1:23471";

#[derive(clap::Args)]
pub(super) struct Login {
    /// Stravia HTTP(S) origin, including the port if needed.
    #[arg(long, default_value = DEFAULT_INSTANCE)]
    pub(super) instance: String,
    /// Print the authorization URL without opening a browser. In a terminal, paste the full callback URL to finish remotely.
    #[arg(long)]
    no_browser: bool,
    /// Sign in to Server on another device with a one-time code instead of a callback URL.
    #[arg(long, conflicts_with = "no_browser")]
    pub(super) device: bool,
    /// Read an existing project API key from stdin or a hidden prompt.
    #[arg(long,alias="api-key-stdin",conflicts_with_all=["no_browser","device"])]
    pub(super) with_key: bool,
}

#[derive(serde::Serialize)]
pub(super) struct Exchange {
    client_id: &'static str,
    grant_type: &'static str,
    code: String,
    code_verifier: String,
    redirect_uri: String,
}

#[derive(serde::Deserialize)]
struct Callback {
    state: String,
    code: Option<String>,
    error: Option<String>,
}

impl Callback {
    fn outcome(self, expected_state: &str) -> Option<Result<String>> {
        if self.state != expected_state {
            return None;
        }
        match (self.code, self.error.as_deref()) {
            (Some(code), None)
                if code.len() == 43
                    && code
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b"-_".contains(&b)) =>
            {
                Some(Ok(code))
            }
            (None, Some("access_denied")) => Some(Err(Error::Denied)),
            _ => None,
        }
    }
}

fn parse_callback(callback: &str, redirect_uri: &str, state: &str) -> Option<Result<String>> {
    if callback.contains('#')
        || callback.split_once('?').map(|(base, _)| base) != Some(redirect_uri)
    {
        return None;
    }
    let uri = callback.parse().ok()?;
    let Query(query) = Query::<Callback>::try_from_uri(&uri).ok()?;
    query.outcome(state)
}

// 回跳和手动输入共用一个完成点。无效请求不占用它，拒绝授权则结束登录。
fn complete(sender: &watch::Sender<Option<Result<String>>>, outcome: Result<String>) -> bool {
    sender.send_if_modified(|slot| {
        if slot.is_some() {
            return false;
        }
        *slot = Some(outcome);
        true
    })
}

fn nonce() -> String {
    let mut bytes = [0; 32];
    rand::fill(&mut bytes);
    URL_SAFE_NO_PAD.encode(bytes)
}

async fn launch(url: &Url) -> bool {
    #[cfg(target_os = "macos")]
    let mut command = Command::new("/usr/bin/open");
    #[cfg(target_os = "linux")]
    let mut command = Command::new("xdg-open");
    #[cfg(windows)]
    let mut command = {
        let Some(root) = std::env::var_os("SystemRoot") else {
            return false;
        };
        let mut cmd = Command::new(std::path::PathBuf::from(root).join("System32/rundll32.exe"));
        cmd.arg("url.dll,FileProtocolHandler");
        cmd
    };
    command
        .arg(url.as_str())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .await
        .is_ok_and(|status| status.success())
}

impl Login {
    /// 仅在所选实例报告 Desktop 模式时提交原生批准，其余使用浏览器回跳。
    pub(super) async fn authorize(
        &self,
        mut url: Url,
        desktop: Option<&Api>,
        ui: crate::login_ui::LoginUi,
    ) -> Result<Exchange> {
        let listener = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
            .await
            .map_err(|_| Error::Failed("Cannot listen for browser approval."))?;
        let host = listener
            .local_addr()
            .map_err(|_| Error::Failed("Cannot read callback address."))?
            .to_string();
        let redirect_uri = format!("http://{host}/callback");
        let state = nonce();
        let code_verifier = nonce();
        let challenge = URL_SAFE_NO_PAD.encode(Sha256::digest(&code_verifier));
        let params = [
            ("client_id", CLIENT),
            ("response_type", "code"),
            ("redirect_uri", &redirect_uri),
            ("state", &state),
            ("code_challenge_method", "S256"),
            ("code_challenge", &challenge),
        ];
        let code = if let Some(api) = desktop {
            eprintln!(
                "Check this code in Stravia Desktop before approving:\nCode: {}",
                &challenge[..8]
            );
            let callback = api
                .desktop_approval(serde_json::Value::from_iter(params), crate::login_timeout())
                .await?;
            parse_callback(&callback, &redirect_uri, &state)
                .ok_or(Error::Failed("Invalid Stravia Desktop callback."))??
        } else {
            url.set_path("/cli/authorize");
            url.query_pairs_mut().extend_pairs(params);
            self.browser_callback(url, listener, host, &redirect_uri, state, ui)
                .await?
        };
        Ok(Exchange {
            client_id: CLIENT,
            grant_type: "authorization_code",
            code,
            code_verifier,
            redirect_uri,
        })
    }

    async fn browser_callback(
        &self,
        url: Url,
        listener: TcpListener,
        host: String,
        redirect_uri: &str,
        state: String,
        ui: crate::login_ui::LoginUi,
    ) -> Result<String> {
        let (result, mut done) = watch::channel(None);
        let sender = result.clone();
        let expected_state = state.clone();
        let app =
            Router::new().route(
                "/callback",
                get(
                    move |method: Method,
                          headers: HeaderMap,
                          query: Result<
                        Query<Callback>,
                        axum::extract::rejection::QueryRejection,
                    >| async move {
                        let Query(query) = query.map_err(|_| StatusCode::BAD_REQUEST)?;
                        if method != Method::GET
                            || headers.get("host").is_none_or(|h| h != host.as_str())
                        {
                            return Err(StatusCode::BAD_REQUEST);
                        }
                        let outcome = query.outcome(&state).ok_or(StatusCode::BAD_REQUEST)?;
                        if !complete(&sender, outcome) {
                            return Err(StatusCode::CONFLICT);
                        }
                        Ok((
                            [
                                ("Cache-Control", "no-store"),
                                ("Referrer-Policy", "no-referrer"),
                            ],
                            "Return to the Stravia CLI to see the result. You can close this tab.",
                        ))
                    },
                ),
            );
        ui.instructions(&url, None);
        let manual = async {
            if !self.no_browser {
                if launch(&url).await {
                    return ui.waiting(std::future::pending()).await;
                }
                ui.warning("Cannot open the browser. Open the link above manually.");
            }
            if io::stdin().is_terminal() {
                if let Some(outcome) = paste::read(redirect_uri, &expected_state, ui).await {
                    complete(&result, outcome);
                }
            } else {
                let origin = url.origin().ascii_serialization();
                let instance = if origin == DEFAULT_INSTANCE {
                    String::new()
                } else {
                    format!(" --instance {origin}")
                };
                eprintln!(
                    "Open the URL on this machine or use `stravia login --device{instance}` on a remote host."
                );
                ui.waiting(std::future::pending::<()>()).await;
            }
        };
        let server = axum::serve(listener, app).with_graceful_shutdown(async move {
            let _ = done.changed().await;
        });
        let failed = || Error::Failed("Browser callback failed.");
        let wait = async {
            let mut server = std::pin::pin!(std::future::IntoFuture::into_future(server));
            let mut accepted = result.subscribe();
            tokio::select! {
                biased;
                // 一旦回跳胜出就恢复终端，不等 HTTP 连接全部关闭。
                _ = accepted.changed() => (),
                response = &mut server => return response,
                () = manual => (),
            }
            server.await
        };
        tokio::time::timeout(Duration::from_secs(crate::login_timeout().into()), wait)
            .await
            .map_err(|_| {
                Error::Failed("Browser authorization timed out. Run `stravia login` again.")
            })?
            .map_err(|_| failed())?;
        result.send_replace(None).ok_or_else(failed)?
    }
}
