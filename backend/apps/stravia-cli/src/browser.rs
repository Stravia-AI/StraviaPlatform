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
    process::{Command, Stdio},
    time::Duration,
};
use tokio::{net::TcpListener, sync::watch};
use url::Url;

pub(super) const CLIENT: &str = "stravia-cli";

#[derive(clap::Args)]
pub(super) struct Login {
    /// Stravia HTTP(S) origin, including the port if needed.
    #[arg(long, default_value = "http://127.0.0.1:23471")]
    pub(super) instance: String,
    /// Print the URL on stderr without launching a browser. Open it on this machine.
    #[arg(long)]
    no_browser: bool,
    /// Sign in to Server using a short code in a browser on another device.
    #[arg(long, conflicts_with = "no_browser")]
    pub(super) device: bool,
    /// Seconds to wait for approval.
    #[arg(long, default_value_t = 300, value_parser = clap::value_parser!(u32).range(1..))]
    pub(super) timeout: u32,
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
            (Some(code), None) if !code.is_empty() => Some(Ok(code)),
            (None, Some("access_denied")) => Some(Err(Error::Denied)),
            _ => None,
        }
    }
}

fn desktop_callback(callback: &str, redirect_uri: &str, state: &str) -> Result<String> {
    let invalid = || Error::Failed("Invalid Stravia Desktop callback.");
    if callback.contains('#')
        || callback.split_once('?').map(|(base, _)| base) != Some(redirect_uri)
    {
        return Err(invalid());
    }
    let uri = callback.parse().map_err(|_| invalid())?;
    let Query(query) = Query::<Callback>::try_from_uri(&uri).map_err(|_| invalid())?;
    query.outcome(state).ok_or_else(invalid)?
}

fn nonce() -> String {
    let mut bytes = [0; 32];
    rand::fill(&mut bytes);
    URL_SAFE_NO_PAD.encode(bytes)
}

fn launch(url: &Url) {
    #[cfg(target_os = "macos")]
    let mut command = Command::new("/usr/bin/open");
    #[cfg(target_os = "linux")]
    let mut command = Command::new("xdg-open");
    #[cfg(windows)]
    let mut command = {
        let Some(root) = std::env::var_os("SystemRoot") else {
            eprintln!("warning: Cannot locate the browser launcher. Open the URL above manually.");
            return;
        };
        let mut cmd = Command::new(std::path::PathBuf::from(root).join("System32/rundll32.exe"));
        cmd.arg("url.dll,FileProtocolHandler");
        cmd
    };
    if command
        .arg(url.as_str())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .is_err()
    {
        eprintln!("warning: Cannot open the browser. Open the URL above manually.");
    }
}

impl Login {
    /// 仅在所选实例报告 Desktop 模式时提交原生批准，其余使用浏览器回跳。
    pub(super) async fn authorize(&self, mut url: Url, desktop: Option<&Api>) -> Result<Exchange> {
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
                .desktop_approval(serde_json::Value::from_iter(params), self.timeout)
                .await?;
            desktop_callback(&callback, &redirect_uri, &state)?
        } else {
            url.set_path("/cli/authorize");
            url.query_pairs_mut().extend_pairs(params);
            self.browser_callback(url, listener, host, state).await?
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
        state: String,
    ) -> Result<String> {
        let (result, mut done) = watch::channel(None);
        let sender = result.clone();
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
                        // 只有首个匹配的回跳能结束等待；无效请求不消耗本次登录。
                        if !sender.send_if_modified(|slot| {
                            if slot.is_some() {
                                return false;
                            }
                            *slot = Some(outcome);
                            true
                        }) {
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
        eprintln!("Open this URL on this machine to authorize Stravia CLI:\n{url}");
        if !self.no_browser {
            launch(&url);
        }
        let server = axum::serve(listener, app).with_graceful_shutdown(async move {
            let _ = done.changed().await;
        });
        let failed = || Error::Failed("Browser callback failed.");
        tokio::time::timeout(Duration::from_secs(self.timeout.into()), server)
            .await
            .map_err(|_| {
                Error::Failed("Browser authorization timed out. Run `stravia login` again.")
            })?
            .map_err(|_| failed())?;
        result.send_replace(None).ok_or_else(failed)?
    }
}
