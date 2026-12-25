//! 运行时管理员 OpenAPI 3.1.0 规范与自托管交互式文档（Swagger UI）。
//!
//! 文档内容直接来自已装配的 `RegisteredOperations`（与 `operations::documents()` 的 `admin` 文档同源），
//! 静态资源通过 `utoipa-swagger-ui` 的 `vendored` 特性离线内嵌，不引用任何外链 CDN。

use std::io::Read as _;
use std::sync::Arc;

use axum::Json;
use axum::Router;
use axum::body::Body;
use axum::extract::{Path, Request, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Redirect, Response};
use axum::routing::get;
use bytes::Bytes;
use flate2::read::GzDecoder;
use stravia_admin::identity::cli::{CliAuth, CliError};
use stravia_admin::identity::{AdminAction, AdminResourceRef};

use crate::AdminMode;
use crate::http_auth::{AdminHttpState, auth_error, bearer_token, require_admin};

pub(in crate::admin_routes) const FIXED_PATHS: &[&str] =
    &["/openapi.json", "/docs", "/docs/", "/docs/{*rest}"];

const DOCS_HTML_CSP: &str = "default-src 'none'; script-src 'self'; style-src 'self' 'unsafe-inline'; img-src 'self' data:; font-src 'self' data:; connect-src 'self'; frame-ancestors 'none'; base-uri 'self'; form-action 'self'";

#[derive(Clone)]
struct OpenApiDocsState {
    spec_json: Arc<Bytes>,
    swagger_config: Arc<utoipa_swagger_ui::Config<'static>>,
}

#[derive(Clone)]
struct DocsAuthState {
    http: AdminHttpState,
    cli: CliAuth,
}

pub(in crate::admin_routes) fn router(
    spec_json: Arc<Bytes>,
    auth: Option<(AdminHttpState, CliAuth)>,
) -> Router {
    let swagger_config = Arc::new(
        utoipa_swagger_ui::Config::new(["../openapi.json"])
            .validator_url("none")
            .with_credentials(true)
            .use_base_layout(),
    );
    let state = OpenApiDocsState {
        spec_json,
        swagger_config,
    };

    let router = Router::new()
        .route("/openapi.json", get(serve_openapi_json))
        .route("/docs", get(redirect_to_docs_slash))
        .route("/docs/", get(serve_docs_index))
        .route("/docs/{*rest}", get(serve_docs_asset))
        .with_state(state);

    match auth {
        Some((http, cli)) => router.layer(middleware::from_fn_with_state(
            DocsAuthState { http, cli },
            authorize_docs,
        )),
        None => router,
    }
}

/// 统一接入现有管理员鉴权：Server Cookie、CLI OAuth Bearer 与 Desktop Bearer。
async fn authorize_docs(
    State(auth): State<DocsAuthState>,
    mut request: Request,
    next: Next,
) -> Response {
    if !request.headers().contains_key(header::AUTHORIZATION) {
        return require_admin(State(auth.http), request, next).await;
    }

    if request
        .headers()
        .get_all(header::AUTHORIZATION)
        .iter()
        .count()
        != 1
    {
        return auth_error(StatusCode::UNAUTHORIZED, "unauthorized");
    }

    let Some(token) = bearer_token(request.headers()) else {
        return auth_error(StatusCode::UNAUTHORIZED, "unauthorized");
    };

    match auth.cli.authenticate(token).await {
        Ok(grant) => {
            let resource = AdminResourceRef::new("http_route", Some(request.uri().path()));
            if let Err(denied) = auth
                .http
                .authorizer
                .authorize(&grant.user, AdminAction::Read, &resource)
                .await
            {
                return (
                    StatusCode::FORBIDDEN,
                    [(header::CACHE_CONTROL, HeaderValue::from_static("no-store"))],
                    Json(serde_json::json!({
                        "error": {
                            "code": denied.code,
                            "message": denied.message
                        }
                    })),
                )
                    .into_response();
            }
            request.extensions_mut().insert(grant.user);
            next.run(request).await
        }
        Err(CliError::Forbidden) => auth_error(StatusCode::FORBIDDEN, "forbidden"),
        Err(CliError::Unauthorized) if auth.http.mode == AdminMode::Desktop => {
            require_admin(State(auth.http), request, next).await
        }
        Err(CliError::Unavailable(_)) => {
            auth_error(StatusCode::SERVICE_UNAVAILABLE, "auth_unavailable")
        }
        Err(_) => auth_error(StatusCode::UNAUTHORIZED, "unauthorized"),
    }
}

async fn serve_openapi_json(State(state): State<OpenApiDocsState>) -> Response {
    let mut response = Response::new(Body::from(state.spec_json.as_ref().clone()));
    let headers = response.headers_mut();
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/json; charset=utf-8"),
    );
    apply_common_security_headers(headers);
    response
}

async fn redirect_to_docs_slash() -> Response {
    // 相对重定向保留反向代理可能挂载的路径前缀（如 `/prefix/api/v1/docs` -> `/prefix/api/v1/docs/`）。
    let mut response = Redirect::to("docs/").into_response();
    apply_common_security_headers(response.headers_mut());
    response
}

async fn serve_docs_index(
    State(state): State<OpenApiDocsState>,
    request_headers: HeaderMap,
) -> Response {
    serve_swagger_asset("", &state, &request_headers)
}

async fn serve_docs_asset(
    State(state): State<OpenApiDocsState>,
    Path(rest): Path<String>,
    request_headers: HeaderMap,
) -> Response {
    serve_swagger_asset(&rest, &state, &request_headers)
}

fn serve_swagger_asset(
    tail: &str,
    state: &OpenApiDocsState,
    request_headers: &HeaderMap,
) -> Response {
    let file = match utoipa_swagger_ui::serve(tail, state.swagger_config.clone()) {
        Ok(Some(file)) => file,
        Ok(None) => {
            let mut response = StatusCode::NOT_FOUND.into_response();
            apply_common_security_headers(response.headers_mut());
            return response;
        }
        Err(error) => {
            tracing::warn!(%error, asset = tail, "failed to serve embedded Swagger UI asset");
            let mut response = StatusCode::INTERNAL_SERVER_ERROR.into_response();
            apply_common_security_headers(response.headers_mut());
            return response;
        }
    };

    let content_type = HeaderValue::from_str(&file.content_type)
        .unwrap_or_else(|_| HeaderValue::from_static("application/octet-stream"));
    let is_html = tail.is_empty() || tail == "/" || tail.ends_with(".html");

    let (body, content_encoded_gzip) = if file.gzpipped {
        if accepts_gzip(request_headers) {
            (Body::from(file.bytes.into_owned()), true)
        } else {
            let mut decoder = GzDecoder::new(file.bytes.as_ref());
            let mut plain = Vec::new();
            if let Err(error) = decoder.read_to_end(&mut plain) {
                tracing::warn!(%error, asset = tail, "failed to decompress Swagger UI asset");
                let mut response = StatusCode::INTERNAL_SERVER_ERROR.into_response();
                apply_common_security_headers(response.headers_mut());
                return response;
            }
            (Body::from(plain), false)
        }
    } else {
        (Body::from(file.bytes.into_owned()), false)
    };

    let mut response = Response::new(body);
    let headers = response.headers_mut();
    headers.insert(header::CONTENT_TYPE, content_type);
    if file.gzpipped {
        headers.insert(header::VARY, HeaderValue::from_static("Accept-Encoding"));
        if content_encoded_gzip {
            headers.insert(header::CONTENT_ENCODING, HeaderValue::from_static("gzip"));
        }
    }
    apply_common_security_headers(headers);
    if is_html {
        headers.insert(header::X_FRAME_OPTIONS, HeaderValue::from_static("DENY"));
        headers.insert(
            header::CONTENT_SECURITY_POLICY,
            HeaderValue::from_static(DOCS_HTML_CSP),
        );
    }
    response
}

fn apply_common_security_headers(headers: &mut HeaderMap) {
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    headers.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    headers.insert(
        header::REFERRER_POLICY,
        HeaderValue::from_static("no-referrer"),
    );
}

fn accepts_gzip(headers: &HeaderMap) -> bool {
    headers
        .get_all(header::ACCEPT_ENCODING)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(','))
        .any(|encoding| {
            let mut parts = encoding.split(';').map(str::trim);
            let Some(name) = parts.next() else {
                return false;
            };
            if !name.eq_ignore_ascii_case("gzip") && name != "*" {
                return false;
            }
            !parts.any(|param| {
                param
                    .strip_prefix("q=")
                    .or_else(|| param.strip_prefix("Q="))
                    .and_then(|q| q.trim().parse::<f32>().ok())
                    .is_some_and(|q| q <= 0.0)
            })
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::path::Path;
    use std::sync::Arc;

    use axum::body::to_bytes;
    use axum::http::Method;
    use serde_json::{from_value, json};
    use stravia_admin::identity::{
        AdminAuth, AdminAuthProvider, AdminAuthorizer, AdminPrincipal, AuthorizationDenied,
        SingleAdminAuthProvider, SingleAdminAuthorizer,
    };
    use stravia_core::Gateway;
    use stravia_core::config::GatewayConfig;
    use tower::ServiceExt as _;

    use crate::{AdminEntryPolicy, HttpAppConfig, HttpAppExtensions, build_http_app};

    async fn test_gateway(data_dir: &Path) -> Gateway {
        stravia_core::test_support::enable_shared_test_cache();
        Gateway::new(GatewayConfig {
            data_dir: data_dir.to_path_buf(),
            ..Default::default()
        })
        .await
        .expect("sqlite gateway")
    }

    fn build_server_app(
        gateway: Gateway,
        admin_auth: AdminAuth,
        admin_entry: AdminEntryPolicy,
        authorizer: Option<Arc<dyn AdminAuthorizer>>,
    ) -> Router {
        let extensions = HttpAppExtensions {
            admin_authorizer: authorizer,
            ..Default::default()
        };
        build_http_app(
            gateway,
            HttpAppConfig {
                admin_auth,
                admin_mode: AdminMode::Server,
                admin_entry,
                desktop_cors_origins: vec![],
                proxy_cors_origins: vec![],
                serve_embedded_webui: false,
                extensions,
            },
        )
    }

    fn build_desktop_app(gateway: Gateway, admin_auth: AdminAuth) -> Router {
        build_http_app(
            gateway,
            HttpAppConfig {
                admin_auth,
                admin_mode: AdminMode::Desktop,
                admin_entry: AdminEntryPolicy::default(),
                desktop_cors_origins: crate::desktop_origins(),
                proxy_cors_origins: vec![],
                serve_embedded_webui: false,
                extensions: HttpAppExtensions::default(),
            },
        )
    }

    struct DenyAllAuthorizer;

    #[async_trait::async_trait]
    impl AdminAuthorizer for DenyAllAuthorizer {
        async fn authorize(
            &self,
            _principal: &AdminPrincipal,
            _action: AdminAction,
            _resource: &AdminResourceRef<'_>,
        ) -> Result<(), AuthorizationDenied> {
            Err(AuthorizationDenied::forbidden("forbidden", "denied"))
        }
    }

    async fn response_bytes(response: Response) -> Vec<u8> {
        to_bytes(response.into_body(), 16 * 1024 * 1024)
            .await
            .expect("body")
            .to_vec()
    }

    fn request_get(uri: &str) -> axum::http::request::Builder {
        Request::builder()
            .method(Method::GET)
            .uri(uri)
            .header(header::HOST, "127.0.0.1:23471")
    }

    async fn issue_cli_oauth_token(
        gateway: &Gateway,
        admin_auth: AdminAuth,
        access_token: &str,
    ) -> String {
        let auth_provider: Arc<dyn AdminAuthProvider> =
            Arc::new(SingleAdminAuthProvider::new(admin_auth));
        let user = auth_provider
            .authenticate(access_token)
            .await
            .expect("principal");
        let cli = CliAuth::new(
            gateway.storage.clone(),
            auth_provider,
            Arc::new(SingleAdminAuthorizer),
        );
        let redirect = "http://127.0.0.1:8888/callback";
        let callback = cli
            .decide(
                &user,
                from_value(json!({
                    "client_id": "stravia-cli",
                    "response_type": "code",
                    "redirect_uri": redirect,
                    "state": "openapi-test",
                    "code_challenge_method": "S256",
                    "code_challenge": "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM"
                }))
                .expect("cli auth request"),
                true,
                Some("default".into()),
            )
            .await
            .expect("cli decide");
        let code = callback
            .query_pairs()
            .find(|(key, _)| key == "code")
            .expect("auth code")
            .1;
        cli.exchange(
            from_value(json!({
                "client_id": "stravia-cli",
                "grant_type": "authorization_code",
                "code": code,
                "redirect_uri": redirect,
                "code_verifier": "dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk"
            }))
            .expect("code exchange"),
        )
        .await
        .expect("exchange cli token")
        .access_token
    }

    #[tokio::test]
    async fn unauthenticated_requests_are_rejected_in_server_and_desktop_modes() {
        let dir = tempfile::tempdir().expect("tempdir");
        let gateway = test_gateway(dir.path()).await;
        let admin_auth = AdminAuth::new(gateway.storage.clone());
        admin_auth
            .create_admin("admin", "secret-pass-123")
            .await
            .expect("create admin");

        let server = build_server_app(
            gateway.clone(),
            admin_auth.clone(),
            AdminEntryPolicy::default(),
            None,
        );
        for path in [
            "/api/v1/openapi.json",
            "/api/v1/docs",
            "/api/v1/docs/",
            "/api/v1/docs/swagger-ui.css",
            "/api/v1/docs/swagger-initializer.js",
        ] {
            let response = server
                .clone()
                .oneshot(request_get(path).body(Body::empty()).unwrap())
                .await
                .unwrap();
            assert_eq!(
                response.status(),
                StatusCode::UNAUTHORIZED,
                "server unauthenticated {path} should be 401"
            );
        }

        let desktop = build_desktop_app(gateway, admin_auth);
        for path in ["/api/v1/openapi.json", "/api/v1/docs", "/api/v1/docs/"] {
            let response = desktop
                .clone()
                .oneshot(request_get(path).body(Body::empty()).unwrap())
                .await
                .unwrap();
            assert_eq!(
                response.status(),
                StatusCode::UNAUTHORIZED,
                "desktop unauthenticated {path} should be 401"
            );
        }
    }

    #[tokio::test]
    async fn server_cookie_serves_admin_openapi_31_and_self_hosted_docs_without_cdn() {
        let dir = tempfile::tempdir().expect("tempdir");
        let gateway = test_gateway(dir.path()).await;
        let admin_auth = AdminAuth::new(gateway.storage.clone());
        admin_auth
            .create_admin("admin", "secret-pass-123")
            .await
            .expect("create admin");
        let tokens = admin_auth
            .login("admin", "secret-pass-123")
            .await
            .expect("login");
        let cookie = format!("stravia_access={}", tokens.access_token);

        let app = build_server_app(gateway, admin_auth, AdminEntryPolicy::default(), None);

        // 1. OpenAPI 3.1.0 Admin JSON matches operations::documents(None)[0].1
        let spec_resp = app
            .clone()
            .oneshot(
                request_get("/api/v1/openapi.json")
                    .header(header::COOKIE, &cookie)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(spec_resp.status(), StatusCode::OK);
        assert_eq!(
            spec_resp.headers().get(header::CACHE_CONTROL).unwrap(),
            "no-store"
        );
        assert_eq!(
            spec_resp
                .headers()
                .get(header::X_CONTENT_TYPE_OPTIONS)
                .unwrap(),
            "nosniff"
        );
        let spec_body = response_bytes(spec_resp).await;
        let spec: serde_json::Value = serde_json::from_slice(&spec_body).expect("valid json");
        let expected_admin =
            serde_json::to_value(&crate::operations::documents(None).unwrap()[0].1)
                .expect("serialize expected admin doc");
        assert_eq!(spec, expected_admin);
        assert_eq!(spec["openapi"], "3.1.0");
        assert_eq!(spec["info"]["title"], "Stravia Admin");
        assert_eq!(spec["servers"][0]["url"], "/api/v1");
        let paths = spec["paths"].as_object().expect("paths object");
        assert!(paths.contains_key("/projects"));
        assert!(!paths.contains_key("/catalog/providers/{provider_id}/logo"));
        assert!(!paths.contains_key("/v1/chat/completions"));

        // 2. /api/v1/docs -> relative 303 redirect to docs/
        let redirect_resp = app
            .clone()
            .oneshot(
                request_get("/api/v1/docs")
                    .header(header::COOKIE, &cookie)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(redirect_resp.status(), StatusCode::SEE_OTHER);
        assert_eq!(
            redirect_resp.headers().get(header::LOCATION).unwrap(),
            "docs/"
        );

        // 3. /api/v1/docs/ serves self-hosted HTML with strict CSP and no external CDN URLs
        let html_resp = app
            .clone()
            .oneshot(
                request_get("/api/v1/docs/")
                    .header(header::COOKIE, &cookie)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(html_resp.status(), StatusCode::OK);
        assert_eq!(
            html_resp.headers().get(header::X_FRAME_OPTIONS).unwrap(),
            "DENY"
        );
        let csp = html_resp
            .headers()
            .get(header::CONTENT_SECURITY_POLICY)
            .unwrap()
            .to_str()
            .unwrap();
        assert!(csp.contains("default-src 'none'"));
        assert!(csp.contains("script-src 'self'"));
        assert!(csp.contains("connect-src 'self'"));
        let html = String::from_utf8(response_bytes(html_resp).await).expect("utf8 html");
        assert!(html.contains("swagger-ui"));
        assert!(
            !html.contains("http://") && !html.contains("https://"),
            "docs HTML must not reference external URLs: {html}"
        );

        // 4. swagger-initializer.js points to ../openapi.json with validator disabled and credentials enabled
        let init_resp = app
            .clone()
            .oneshot(
                request_get("/api/v1/docs/swagger-initializer.js")
                    .header(header::COOKIE, &cookie)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(init_resp.status(), StatusCode::OK);
        let init_js = String::from_utf8(response_bytes(init_resp).await).expect("utf8 js");
        assert!(init_js.contains("../openapi.json"));
        assert!(init_js.contains("\"validatorUrl\": \"none\""));
        assert!(init_js.contains("\"withCredentials\": true"));
        assert!(!init_js.contains("petstore.swagger.io"));
        assert!(!init_js.contains("http://") && !init_js.contains("https://"));

        // 5. Embedded CSS works both with and without Accept-Encoding: gzip
        let plain_css_resp = app
            .clone()
            .oneshot(
                request_get("/api/v1/docs/swagger-ui.css")
                    .header(header::COOKIE, &cookie)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(plain_css_resp.status(), StatusCode::OK);
        assert!(
            plain_css_resp
                .headers()
                .get(header::CONTENT_ENCODING)
                .is_none()
        );
        let plain_css =
            String::from_utf8(response_bytes(plain_css_resp).await).expect("plain css utf8");
        assert!(plain_css.contains(".swagger-ui"));

        let gzip_css_resp = app
            .clone()
            .oneshot(
                request_get("/api/v1/docs/swagger-ui.css")
                    .header(header::COOKIE, &cookie)
                    .header(header::ACCEPT_ENCODING, "gzip, deflate")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(gzip_css_resp.status(), StatusCode::OK);
        assert_eq!(
            gzip_css_resp
                .headers()
                .get(header::CONTENT_ENCODING)
                .unwrap(),
            "gzip"
        );
        let gz_bytes = response_bytes(gzip_css_resp).await;
        assert!(gz_bytes.starts_with(&[0x1f, 0x8b]));
    }

    #[tokio::test]
    async fn desktop_bearer_and_cli_oauth_tokens_and_entry_policy_and_authorizer_are_enforced() {
        let dir = tempfile::tempdir().expect("tempdir");
        let gateway = test_gateway(dir.path()).await;

        // Desktop Bearer succeeds
        let desktop_auth = AdminAuth::new(gateway.storage.clone());
        desktop_auth
            .ensure_native_admin()
            .await
            .expect("ensure native admin");
        let desktop_token = desktop_auth
            .login_native()
            .await
            .expect("login native")
            .access_token;
        let desktop_app = build_desktop_app(gateway.clone(), desktop_auth.clone());
        let desktop_resp = desktop_app
            .clone()
            .oneshot(
                request_get("/api/v1/openapi.json")
                    .header(header::AUTHORIZATION, format!("Bearer {desktop_token}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(desktop_resp.status(), StatusCode::OK);

        // Server CLI OAuth Bearer succeeds
        let cli_token = issue_cli_oauth_token(&gateway, desktop_auth.clone(), &desktop_token).await;

        let restricted_policy =
            AdminEntryPolicy::new(&["https://allowed.example".into()], &[]).expect("entry policy");
        let restricted_app = build_server_app(
            gateway.clone(),
            desktop_auth.clone(),
            restricted_policy,
            None,
        );
        let blocked_origin = restricted_app
            .oneshot(
                request_get("/api/v1/openapi.json")
                    .header(header::AUTHORIZATION, format!("Bearer {cli_token}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(blocked_origin.status(), StatusCode::FORBIDDEN);

        let server_app = build_server_app(
            gateway.clone(),
            desktop_auth.clone(),
            AdminEntryPolicy::default(),
            None,
        );
        let cli_resp = server_app
            .oneshot(
                request_get("/api/v1/openapi.json")
                    .header(header::AUTHORIZATION, format!("Bearer {cli_token}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(cli_resp.status(), StatusCode::OK);

        // Authorizer denial returns 403 for both cookie and CLI OAuth Bearer
        let denied_app = build_server_app(
            gateway,
            desktop_auth,
            AdminEntryPolicy::default(),
            Some(Arc::new(DenyAllAuthorizer)),
        );
        let denied_cookie = denied_app
            .clone()
            .oneshot(
                request_get("/api/v1/openapi.json")
                    .header(header::COOKIE, format!("stravia_access={desktop_token}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(denied_cookie.status(), StatusCode::FORBIDDEN);

        let denied_cli = denied_app
            .oneshot(
                request_get("/api/v1/docs/")
                    .header(header::AUTHORIZATION, format!("Bearer {cli_token}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(denied_cli.status(), StatusCode::FORBIDDEN);
    }

    #[tokio::test]
    async fn unknown_docs_assets_and_traversal_attempts_return_404_without_reading_outside_bundle()
    {
        let dir = tempfile::tempdir().expect("tempdir");
        let gateway = test_gateway(dir.path()).await;
        let admin_auth = AdminAuth::new(gateway.storage.clone());
        admin_auth
            .create_admin("admin", "secret-pass-123")
            .await
            .expect("create admin");
        let tokens = admin_auth
            .login("admin", "secret-pass-123")
            .await
            .expect("login");
        let cookie = format!("stravia_access={}", tokens.access_token);

        let app = build_server_app(gateway, admin_auth, AdminEntryPolicy::default(), None);

        // 未认证访问未知或穿越路径仍由鉴权拦截，不暴露资源存在性
        for path in [
            "/api/v1/docs/does-not-exist.js",
            "/api/v1/docs/%2e%2e/Cargo.toml",
        ] {
            let response = app
                .clone()
                .oneshot(request_get(path).body(Body::empty()).unwrap())
                .await
                .unwrap();
            assert_eq!(
                response.status(),
                StatusCode::UNAUTHORIZED,
                "unauthenticated {path} should be 401"
            );
        }

        // 已认证下，未知静态资源与各类路径穿越尝试均返回 404 且不读取宿主机文件
        for path in [
            "/api/v1/docs/does-not-exist.js",
            "/api/v1/docs/nested/unknown.css",
            "/api/v1/docs/..",
            "/api/v1/docs/../openapi.json",
            "/api/v1/docs/..%2Fopenapi.json",
            "/api/v1/docs/%2e%2e/Cargo.toml",
            "/api/v1/docs/%2e%2e%2f%2e%2e%2fetc/passwd",
            "/api/v1/docs/sub/../../Cargo.toml",
        ] {
            let response = app
                .clone()
                .oneshot(
                    request_get(path)
                        .header(header::COOKIE, &cookie)
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(
                response.status(),
                StatusCode::NOT_FOUND,
                "authenticated {path} should return 404"
            );
            assert_eq!(
                response.headers().get(header::CACHE_CONTROL).unwrap(),
                "no-store",
                "404 response for {path} must keep Cache-Control: no-store"
            );
            assert_eq!(
                response
                    .headers()
                    .get(header::X_CONTENT_TYPE_OPTIONS)
                    .unwrap(),
                "nosniff",
                "404 response for {path} must keep X-Content-Type-Options: nosniff"
            );
            assert_eq!(
                response.headers().get(header::REFERRER_POLICY).unwrap(),
                "no-referrer",
                "404 response for {path} must keep Referrer-Policy: no-referrer"
            );
            let body = response_bytes(response).await;
            assert!(
                body.is_empty(),
                "404 response for {path} must not leak file content"
            );
        }
    }
}
