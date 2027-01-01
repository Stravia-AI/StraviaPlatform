use crate::{Error, Identity, Result, browser::Login, credentials::Credentials};
use reqwest::{Client, RequestBuilder, Response, StatusCode};
use std::time::Duration;
use url::Url;

mod device;

pub(super) struct Api {
    client: Client,
    origin: Url,
}

#[derive(serde::Deserialize)]
#[serde(rename_all = "lowercase")]
enum Mode {
    Desktop,
    Server,
}

#[derive(serde::Deserialize)]
struct AuthState {
    mode: Mode,
}

#[derive(serde::Deserialize)]
struct Token {
    token_type: String,
    access_token: String,
    refresh_token: String,
    device_id: String,
    expires_in: u64,
}

impl Api {
    pub(super) fn new(instance: &str) -> Result<Self> {
        let url = Url::parse(instance).map_err(|_| Error::Failed("Invalid instance URL."))?;
        if !matches!(url.scheme(), "http" | "https")
            || !url.username().is_empty()
            || url.password().is_some()
            || url.path() != "/"
            || url.query().is_some()
            || url.fragment().is_some()
        {
            return Err(Error::Failed(
                "Use an HTTP(S) origin without credentials, path, query or fragment.",
            ));
        }
        let loopback = match url.host() {
            Some(url::Host::Ipv4(ip)) => ip.is_loopback(),
            Some(url::Host::Ipv6(ip)) => ip.is_loopback(),
            Some(url::Host::Domain(name)) => name.eq_ignore_ascii_case("localhost"),
            None => false,
        };
        if url.scheme() == "http" && !loopback {
            eprintln!(
                "warning: Non-loopback HTTP is unencrypted. Others may read or modify your authorization and administrative requests. Use HTTPS on untrusted networks."
            );
        }
        rustls::crypto::CryptoProvider::get_default()
            .is_none()
            .then(|| rustls::crypto::aws_lc_rs::default_provider().install_default())
            .transpose()
            .map_err(|_| Error::Failed("Cannot initialize TLS."))?;
        let mut builder = Client::builder()
            .timeout(crate::timeout(None).unwrap_or(Duration::from_secs(60)))
            .redirect(reqwest::redirect::Policy::none())
            .retry(reqwest::retry::never());
        // hyper-util 0.1.22 只把 NO_PROXY=* 放入域名匹配器，会漏掉 127.0.0.1 等 IP 字面量。
        if proxy_bypassed_for_all() {
            builder = builder.no_proxy();
        }
        let client = builder
            .build()
            .map_err(|_| Error::Failed("Cannot initialize HTTP client."))?;
        Ok(Self {
            client,
            origin: url,
        })
    }

    async fn request(request: RequestBuilder) -> Result<Response> {
        request
            .send()
            .await
            .map_err(|_| Error::Failed("Cannot reach the Stravia instance. Check the address and make sure Server or Desktop is running."))
    }

    fn checked(response: Response) -> Result<Response> {
        match response.status() {
            StatusCode::UNAUTHORIZED => Err(Error::LoginRequired),
            StatusCode::FORBIDDEN => Err(Error::Denied),
            status if status.is_success() => Ok(response),
            _ => Err(Error::Failed("Instance rejected the request.")),
        }
    }

    async fn send(request: RequestBuilder) -> Result<Response> {
        Self::checked(Self::request(request).await?)
    }

    async fn json<T: serde::de::DeserializeOwned>(request: RequestBuilder) -> Result<T> {
        Self::decode(Self::send(request).await?).await
    }

    /// 对 OAuth 和管理成功响应使用同一解压后字节上限，不回显原始响应。
    pub(super) async fn decode<T: serde::de::DeserializeOwned>(response: Response) -> Result<T> {
        Self::decode_bounded(response, 4 * 1024 * 1024).await
    }
    pub(super) async fn decode_bounded<T: serde::de::DeserializeOwned>(
        mut response: Response,
        max: usize,
    ) -> Result<T> {
        let mut body = Vec::new();
        let invalid = || Error::Failed("Invalid response from the Stravia instance.");
        while let Some(chunk) = response.chunk().await.map_err(|_| invalid())? {
            if body.len() + chunk.len() > max {
                return Err(invalid());
            }
            body.extend_from_slice(&chunk);
        }
        serde_json::from_slice(&body).map_err(|_| invalid())
    }

    /// 管理请求固定在登录源和 API 前缀内；资源 ID 永远只占一个路径段。
    pub(super) fn admin_request<'a>(
        &self,
        method: reqwest::Method,
        path: &[&str],
        query: impl Iterator<Item = (&'a str, &'a str)>,
    ) -> Result<(RequestBuilder, Url)> {
        if path.is_empty()
            || path.iter().any(|s| {
                s.trim().is_empty() || matches!(*s, "." | "..") || s.chars().any(char::is_control)
            })
        {
            return Err(Error::Usage("Expected a non-empty resource ID."));
        }
        let mut url = self.endpoint("/api/v1");
        url.path_segments_mut()
            .map_err(|_| Error::Failed("Invalid instance URL."))?
            .extend(path);
        for (key, value) in query {
            url.query_pairs_mut().append_pair(key, value);
        }
        Ok((self.client.request(method, url.clone()), url))
    }

    pub(super) async fn control(
        &self,
        request: RequestBuilder,
        token: &str,
    ) -> Result<serde_json::Value> {
        Self::json(request.bearer_auth(token)).await
    }

    pub(super) async fn issue_key(
        &self,
        request: RequestBuilder,
        token: &str,
    ) -> Result<serde_json::Value> {
        let incomplete = || {
            Error::Management(
                5,
                "Key issuance not confirmed. Inspect project API keys.".into(),
            )
        };
        let response = Self::request(request.bearer_auth(token))
            .await
            .map_err(|_| incomplete())?;
        if response.status() == StatusCode::CONFLICT {
            return Err(Error::Management(5, "Key issuance conflict. Check for an existing 'Stravia CLI workspace' key. Use --with-key via stdin or --no-key to keep OAuth; no key was replaced.".into()));
        }
        Self::decode(Self::checked(response).map_err(|_| incomplete())?)
            .await
            .map_err(|_| incomplete())
    }

    fn endpoint(&self, path: &str) -> Url {
        let mut url = self.origin.clone();
        url.set_path(path);
        url
    }

    // 命令发现、工具说明和调用必须指向同一作用域。名称是单个路径段，作用域仅作查询值。
    fn tool_url(
        &self,
        project: &str,
        endpoint: &str,
        name: Option<&str>,
        preferences: &crate::tools::Preferences,
    ) -> Result<Url> {
        if project.trim().is_empty() || matches!(project, "." | "..") {
            return Err(Error::ProjectDenied);
        }
        let mut url = self.endpoint("/api/v1/cli/projects");
        {
            let mut path = url.path_segments_mut().expect("HTTP(S) instance");
            path.extend([project, endpoint]);
            if let Some(name) = name {
                if name.trim().is_empty() || matches!(name, "." | "..") {
                    return Err(Error::Usage("Invalid tool name."));
                }
                path.push(name);
            }
        }
        if let Some(scope) = &preferences.scope {
            url.query_pairs_mut().append_pair("scope", scope);
        }
        Ok(url)
    }

    // URL 包含 origin、项目、scope、schema 选择；令牌摘要隔离同用户的不同授权和轮换。
    async fn catalog<T: serde::de::DeserializeOwned>(
        &self,
        url: Url,
        token: &str,
        disabled: &[&str],
    ) -> Result<T> {
        use crate::credentials::{self, Locked};
        use sha2::{Digest, Sha256};
        #[derive(serde::Serialize, serde::Deserialize)]
        struct Cache {
            fingerprint: String,
            etag: String,
            doc: serde_json::Value,
        }
        let bucket = serde_json::to_vec(&(url.as_str(), token, disabled, crate::profiles::name()))
            .map_err(|_| crate::catalog::INVALID)?;
        use base64::Engine;
        // 固定槽位限制轮换授权和逐项查询产生的文件数。碰撞只淘汰旧项，不复用其 ETag。
        let digest = Sha256::digest(bucket);
        let name = format!("catalog-slot-{:02x}.json", digest[0]);
        let fingerprint = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(digest);
        let dir = credentials::directory()?;
        let path = dir.join(&name);
        let cache =
            if credentials::check(&dir, true).is_ok() && credentials::check(&path, false).is_ok() {
                std::fs::File::open(&path)
                    .ok()
                    .and_then(|f| serde_json::from_reader::<_, Cache>(f).ok())
                    .filter(|entry| entry.fingerprint == fingerprint)
            } else {
                None
            };
        let project_tools = url.path().starts_with("/api/v1/cli/projects/");
        let project_catalog =
            !project_tools && url.query_pairs().any(|(key, _)| key == "project_id");
        let mut request = self.client.get(url).bearer_auth(token);
        for cap in disabled {
            request = request.header("X-Stravia-Disabled-Capabilities", *cap);
        }
        if let Some(c) = &cache {
            request = request.header(reqwest::header::IF_NONE_MATCH, &c.etag);
        }
        let response = Self::request(request).await?;
        let status = response.status();
        if status == StatusCode::NOT_MODIFIED {
            return serde_json::from_value(cache.ok_or(crate::catalog::INVALID)?.doc)
                .map_err(|_| crate::catalog::INVALID);
        }
        if status.is_client_error() {
            let body = Self::decode::<serde_json::Value>(response)
                .await
                .unwrap_or_default();
            if project_tools {
                return Err(Self::tool_error(status, body));
            }
            if status == StatusCode::BAD_REQUEST && body.is_null() {
                return Err(Error::Remote(
                    2,
                    serde_json::json!({"code":"unsupported_catalog_query","message":"Instance rejected catalog query."}),
                ));
            }
            if status == StatusCode::NOT_FOUND
                && matches!(
                    body["code"].as_str(),
                    Some("operation_not_found" | "schema_not_found")
                )
            {
                let suggestion = body["params"]["did_you_mean"]
                    .as_str()
                    .filter(|s| crate::catalog::segment(s));
                return Err(Error::Remote(
                    2,
                    serde_json::json!({"code":body["code"],"message":"Unknown operation or schema. Run stravia commands --search WORD.","did_you_mean":suggestion}),
                ));
            }
            if project_catalog
                && let Some(error) = crate::admin::project_rejection(status, &body, true)
            {
                return Err(error);
            }
            return Err(crate::admin::http_error(status, body, false));
        }
        let response = Self::checked(response)?;
        let etag = response
            .headers()
            .get(reqwest::header::ETAG)
            .and_then(|v| v.to_str().ok())
            .map(str::to_owned);
        let doc = Self::decode::<serde_json::Value>(response).await?;
        let result = serde_json::from_value(doc.clone()).map_err(|_| crate::catalog::INVALID)?;
        if let Some(etag) = etag
            && Locked::acquire()
                .and_then(|lock| {
                    lock.write(
                        &name,
                        &Cache {
                            fingerprint,
                            etag,
                            doc,
                        },
                    )
                })
                .is_err()
        {
            eprintln!("Warning: cannot save the optional CLI catalog cache.");
        }
        Ok(result)
    }
    pub(super) async fn skills(
        &self,
        token: &str,
        project: &str,
        slug: Option<&str>,
    ) -> Result<Option<stravia_web_access_contract::skills::SystemSkillDirectory>> {
        let preferences = crate::tools::Preferences::new(Default::default(), vec![], None);
        let mut url = self.tool_url(project, "skills", None, &preferences)?;
        if let Some(slug) = slug {
            url.query_pairs_mut().append_pair("slug", slug);
        }
        Self::json(self.client.get(url).bearer_auth(token)).await
    }

    pub(super) async fn verify_key(&self, token: &str, project: &str) -> Result<()> {
        let preferences = crate::tools::Preferences::new(Default::default(), vec![], None);
        let doc: serde_json::Value = self.commands(token, project, &preferences).await?;
        if doc["project_id"] != project || doc["version"] != 2 {
            return Err(Error::ProjectDenied);
        }
        Ok(())
    }
    pub(super) async fn management<T: serde::de::DeserializeOwned>(
        &self,
        token: &str,
        project: Option<&str>,
        global: bool,
        query: &[(&str, &str)],
    ) -> Result<T> {
        let mut url = self.endpoint("/api/v1/cli/v2/catalog");
        if global {
            url.query_pairs_mut().append_pair("global", "true");
        } else if let Some(id) = project {
            url.query_pairs_mut().append_pair("project_id", id);
        }
        if !query
            .iter()
            .any(|(k, _)| matches!(*k, "operation" | "command" | "schemas"))
        {
            url.query_pairs_mut().append_pair("schemas", "none");
        }
        url.query_pairs_mut().extend_pairs(query);
        self.catalog(url, token, &[]).await
    }

    fn tool_error(status: StatusCode, body: serde_json::Value) -> Error {
        let error = crate::admin::http_error(status, body, false);
        let exit = match status {
            StatusCode::BAD_REQUEST => 2,
            StatusCode::UNAUTHORIZED => 3,
            StatusCode::NOT_FOUND | StatusCode::FORBIDDEN => 4,
            _ => return error,
        };
        match error {
            Error::Remote(_, fields) => Error::Remote(exit, fields),
            _ if exit == 4 => Error::Denied,
            _ => error,
        }
    }

    pub(super) async fn commands<T: serde::de::DeserializeOwned>(
        &self,
        token: &str,
        id: &str,
        preferences: &crate::tools::Preferences,
    ) -> Result<T> {
        let url = self.tool_url(id, "commands", None, preferences)?;
        self.catalog(
            url,
            token,
            &preferences.disabled_capabilities().collect::<Vec<_>>(),
        )
        .await
    }

    /// 在线查询项目目录或指定工具；有参数时提交一次 JSON 或附件调用，不重试或跟随重定向。
    /// 按关闭的读取能力裁剪说明和参数；不向实例传递其他本机配置。
    pub(super) async fn tools<T: serde::de::DeserializeOwned>(
        &self,
        token: &str,
        project: &str,
        name: Option<&str>,
        call: Option<crate::tools::files::Call>,
        preferences: &crate::tools::Preferences,
    ) -> Result<T> {
        let url = self.tool_url(project, "tools", name, preferences)?;
        // 只有提交到网络之后才可能结果未知。本地文件预检仍报告原始失败。
        let transfer_failure = call.as_ref().map(|call| {
            if call.task_path(name).is_some() {
                "Task query failed. Query the same reference again; do not resubmit the tool."
            } else if !call.files.is_empty() {
                "File read or transfer failed. Tool outcome unknown. No task reference received. Do not resubmit automatically."
            } else {
                "Tool outcome unknown. No task reference received. Do not resubmit automatically."
            }
        });
        let interrupted = |error| transfer_failure.map(Error::Failed).unwrap_or(error);
        let mut request = if let Some(call) = call {
            let timeout =
                crate::timeout(preferences.timeout_hint_secs).unwrap_or_else(|| call.timeout(name));
            call.apply(self.client.post(url))?.timeout(timeout)
        } else {
            self.client.get(url)
        };
        for capability in preferences.disabled_capabilities() {
            request = request.header("X-Stravia-Disabled-Capabilities", capability);
        }
        let response = Self::request(request.bearer_auth(token))
            .await
            .map_err(interrupted)?;
        if response.status().is_client_error() {
            let status = response.status();
            let body = Self::decode::<serde_json::Value>(response)
                .await
                .unwrap_or_default();
            if body["code"].is_string() && body["message"].is_string() {
                return Err(Self::tool_error(status, body));
            }
            return Err(match status {
                StatusCode::BAD_REQUEST => {
                    Error::Usage("Invalid tool arguments. Check `stravia tools describe`.")
                }
                StatusCode::UNAUTHORIZED => Error::LoginRequired,
                StatusCode::NOT_FOUND | StatusCode::FORBIDDEN => Error::Denied,
                StatusCode::TOO_MANY_REQUESTS => {
                    Error::Failed("Tool spending or rate limit reached.")
                }
                _ => Error::Failed("Instance rejected the tool request."),
            });
        }
        match response.status() {
            status if status.is_server_error() => {
                Err(interrupted(Error::Failed("Tool service unavailable.")))
            }
            _ => Self::decode(Self::checked(response)?)
                .await
                .map_err(interrupted),
        }
    }

    /// 仅用于已校验的签名链接。取件地址本身即授权，不附 OAuth、不跟随重定向，不回显 URL。
    pub(super) async fn download(&self, url: Url) -> Result<Response> {
        let response = self
            .client
            .get(url)
            .header(reqwest::header::ACCEPT_ENCODING, "identity")
            .timeout(crate::timeout(None).unwrap_or(Duration::from_secs(75)))
            .send()
            .await
            .map_err(|_| Error::Failed("Cannot reach the download service."))?;
        match response.status() {
            StatusCode::OK => Ok(response),
            StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN => Err(Error::Denied),
            _ => Err(Error::Failed("Download unavailable or expired.")),
        }
    }

    /// 三种批准方式共用同一对凭据；响应不完整时保留原登录。
    pub(super) async fn login(
        &self,
        login: &Login,
        ui: crate::login_ui::LoginUi,
    ) -> Result<Credentials> {
        let state: AuthState =
            Self::json(self.client.get(self.endpoint("/api/v1/auth/state"))).await?;
        let desktop = matches!(state.mode, Mode::Desktop);
        let token = if login.device {
            if desktop {
                return Err(Error::Failed(
                    "Open Stravia Desktop and run `stravia login` without --device.",
                ));
            }
            self.device_token(crate::login_timeout(), ui).await?
        } else {
            let exchange = login
                .authorize(self.origin.clone(), desktop.then_some(self), ui)
                .await?;
            let response = Self::request(
                self.client
                    .post(self.endpoint("/api/v1/cli/token"))
                    .form(&exchange),
            )
            .await?;
            if response.status() == StatusCode::BAD_REQUEST {
                return Err(Error::Failed(
                    "Authorization expired or invalid. Run `stravia login` again.",
                ));
            }
            Self::decode(Self::checked(response)?).await?
        };
        self.credentials(token)
    }

    fn credentials(&self, token: Token) -> Result<Credentials> {
        if !token.token_type.eq_ignore_ascii_case("Bearer")
            || token.access_token.is_empty()
            || token.refresh_token.is_empty()
            || token.device_id.is_empty()
            || token.expires_in == 0
        {
            return Err(Error::Failed("Instance returned invalid credentials."));
        }
        Ok(Credentials {
            project_key: false,
            instance: self.origin.origin().ascii_serialization(),
            access_token: token.access_token,
            refresh_token: token.refresh_token,
            device_id: token.device_id,
        })
    }

    /// 只消费一次续期凭据。仅明确失效触发本机清理，网关错误和非契约响应不能撤销登录。
    pub(super) async fn refresh(&self, current: &Credentials) -> Result<Credentials> {
        let response = Self::request(self.client.post(self.endpoint("/api/v1/cli/token")).form(&[
            ("client_id", crate::browser::CLIENT),
            ("grant_type", "refresh_token"),
            ("refresh_token", current.refresh_token.as_str()),
        ]))
        .await?;
        let next = self.credentials(Self::session_response(response, true).await?)?;
        if next.device_id != current.device_id {
            return Err(Error::Failed(
                "Session renewal returned a different device.",
            ));
        }
        Ok(next)
    }

    /// 等待 Desktop 主窗口的决定。只读取原请求的回跳，不访问返回的地址。
    pub(super) async fn desktop_approval(
        &self,
        params: serde_json::Value,
        wait: u32,
    ) -> Result<String> {
        #[derive(serde::Deserialize)]
        struct Approval {
            redirect_uri: String,
        }
        let response = self
            .client
            .post(self.endpoint("/api/v1/cli/desktop/authorize"))
            .json(&params)
            .timeout(Duration::from_secs(wait.into()))
            .send()
            .await
            .map_err(|error| {
                if error.is_timeout() {
                    Error::Failed("Desktop authorization timed out.")
                } else {
                    Error::Failed("Cannot reach Stravia Desktop. Check that the app is running.")
                }
            })?;
        match response.status() {
            StatusCode::CONFLICT => Err(Error::Failed(
                "Another login is awaiting approval in Stravia Desktop.",
            )),
            StatusCode::GONE => Err(Error::Failed("Desktop authorization expired.")),
            StatusCode::SERVICE_UNAVAILABLE => {
                Err(Error::Failed("Stravia Desktop is unavailable."))
            }
            _ => Ok(Self::decode::<Approval>(Self::checked(response)?)
                .await?
                .redirect_uri),
        }
    }

    pub(super) async fn logout(&self, token: &str) -> Result<()> {
        let response = Self::send(
            self.client
                .post(self.endpoint("/api/v1/cli/logout"))
                .bearer_auth(token),
        )
        .await?;
        if response.status() != StatusCode::NO_CONTENT {
            return Err(Error::Failed("Instance did not confirm logout."));
        }
        Ok(())
    }

    // 中间代理的同名状态码不能触发轮换或删除凭据。invalid_grant 只对换发请求有效。
    async fn session_response<T: serde::de::DeserializeOwned>(
        response: Response,
        refreshing: bool,
    ) -> Result<T> {
        let status = response.status();
        if status == StatusCode::UNAUTHORIZED || refreshing && status == StatusCode::BAD_REQUEST {
            #[derive(serde::Deserialize)]
            struct Failure {
                error: String,
            }
            let failure: Failure = Self::decode(response).await?;
            return Err(match (status, failure.error.as_str()) {
                (StatusCode::BAD_REQUEST, "invalid_grant")
                | (StatusCode::UNAUTHORIZED, "invalid_token") => Error::LoginRequired,
                _ => Error::Failed("Instance rejected the session request."),
            });
        }
        Self::decode(Self::checked(response)?).await
    }

    /// 用访问凭据只读查询身份。只有明确的 invalid_token 才需要续期。
    pub(super) async fn identity(&self, token: &str) -> Result<Identity> {
        let response = Self::request(
            self.client
                .get(self.endpoint("/api/v1/cli/me"))
                .bearer_auth(token),
        )
        .await?;
        Self::session_response(response, false).await
    }
}

fn proxy_bypassed_for_all() -> bool {
    let raw = std::env::var("NO_PROXY")
        .or_else(|_| std::env::var("no_proxy"))
        .ok();
    raw.as_deref()
        .is_some_and(|list| list.split(',').any(|entry| entry.trim() == "*"))
}
