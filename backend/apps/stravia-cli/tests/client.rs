//! 独立 HOME 与回环实例；验证真正的进程退出码、缓存及工具/管理请求边界。
use axum::{
    Json, Router,
    http::{HeaderMap, StatusCode, Uri},
    response::IntoResponse,
};
use serde_json::{Value, json};
use std::sync::{Arc, Mutex};

#[tokio::test]
async fn discovery_and_binding() {
    let home = tempfile::tempdir().unwrap();
    let listener = tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
        .await
        .unwrap();
    let instance = format!("http://{}", listener.local_addr().unwrap());
    let requests = Arc::new(Mutex::new(Vec::new()));
    let log = requests.clone();
    let management_only = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let restricted = management_only.clone();
    let router = Router::new().fallback(move |uri: Uri, headers: HeaderMap| {
        let log = log.clone();
        let restricted = restricted.load(std::sync::atomic::Ordering::Relaxed);
        async move {
            let cached = headers.contains_key("if-none-match");
            let mut requests = log.lock().unwrap();
            if uri.path() == "/api/v1/api-keys" && requests.iter().any(|(url,_): &(String,bool)| url.starts_with("/api/v1/api-keys")) { return StatusCode::CONFLICT.into_response(); }
            requests.push((uri.to_string(), cached));
            if restricted {
                match uri.path() {
                    "/api/v1/cli/projects/demo/skills" | "/api/v1/cli/projects/demo/commands" => return (StatusCode::FORBIDDEN,Json(json!({"code":"denied"}))).into_response(),
                    "/api/v1/cli/v2/catalog" => {
                        assert_eq!(uri.query(),Some("project_id=demo&schemas=none"));
                        return Json(json!({"version":2,"commands":[],"items":[{"path":"stats overview","summary":"Overview"},{"path":"stats series","summary":"Series"}]})).into_response();
                    }
                    _=>()
                }
            }
            if cached { return StatusCode::NOT_MODIFIED.into_response(); }
            let mut body = match uri.path() {
                "/api/v1/cli/me" => json!({"user":{"id":"user"},"default_project_id":"demo","projects":[{"id":"demo","name":"Demo"}]}),
                "/api/v1/cli/projects/demo/commands" => json!({"version":2,"project_id":"demo","commands":[
                    {"path":"tools list","about":"List","action":{"kind":"list"}},
                    {"path":"search","about":"Search","action":{"kind":"call","tool":"MockSearch"},"timeout_hint_secs":60}
                ]}),
                "/api/v1/cli/projects/demo/tools" => json!({"project_id":"demo","tools":[]}),
                "/api/v1/cli/projects/demo/tools/MockSearch" => json!({"project_id":"demo","name":"MockSearch","is_error":false,"structured_content":{"ok":true},"content":[]}),
                "/api/v1/cli/v2/catalog" if uri.query().unwrap_or_default().contains("operation=project_create&section=response") => return StatusCode::BAD_REQUEST.into_response(),
                "/api/v1/cli/v2/catalog" if uri.query().unwrap_or_default().contains("operation=project_creat&") => return (StatusCode::NOT_FOUND,Json(json!({"code":"operation_not_found","message":"Operation not found.","params":{"did_you_mean":"project_create"}}))).into_response(),
                "/api/v1/example" => return ([("content-type", "application/x-example")], b"\xff\x00private".as_slice()).into_response(),
                "/api/v1/image" => return ([("content-type", "image/png")], b"\xff\x00private".as_slice()).into_response(),
                "/api/v1/cli/v2/catalog" => json!({
                    "version":2,"commands":[{
                        "command_path":["project","create"],"operation_id":"project_create",
                        "method":"POST","path_template":"/projects","guard":"confirm",
                        "permissions":[{"resource":"project","action":"write"}],
                        "secret_output":false,"cli_auth_supported":true,"params":[],
                        "request_schema":{"$ref":"#/components/schemas/New"},"request_body_required":true
                    },{
                        "command_path":["example"],"operation_id":"example","method":"GET","path_template":"/example",
                        "guard":"direct","permissions":[{"action":"read"}],"secret_output":false,"cli_auth_supported":true,
                        "params":[],"response_mode":"binary","timeout_hint_secs":130
                    },{
                        "command_path":["image"],"operation_id":"image","method":"GET","path_template":"/image",
                        "guard":"direct","permissions":[{"action":"read"}],"secret_output":false,"cli_auth_supported":true,"params":[]
                    },{
                        "command_path":["grant"],"operation_id":"grant","method":"POST","path_template":"/grant",
                        "guard":"confirm","permissions":[{"action":"write"}],"secret_output":true,"cli_auth_supported":true,
                        "params":[],"request_schema":{"type":"string"},"request_body_required":true
                    }],
                    "components":{"schemas":{"New":{"properties":{"name":{"type":"string"}}},"Extra":"x".repeat(20000)}}
                }),
                "/api/v1/api-keys" => json!({"data":{"id":"id","project_id":"demo","key":format!("{:032x}",rand::random::<u128>())}}),
                _ => return StatusCode::NOT_FOUND.into_response(),
            };
            if uri.path() == "/api/v1/cli/v2/catalog" {
                let query = uri.query().unwrap_or_default();
                if query.contains("command=project&view=paths") {
                    body = json!({"version":2,"commands":[],"paths":["project create"]});
                } else if query.ends_with("command=project+create") {
                    body = json!({"version":2,"commands":[body["commands"][0]]});
                }
                if query.contains("command=project") { assert!(body.to_string().len() < 5000); }
            }
            ([("etag", "\"test\"")], Json(body)).into_response()
        }
    });
    let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    let dir = home.path().join(".stravia-cli");
    std::fs::create_dir(&dir).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
    }
    let mut file = tempfile::NamedTempFile::new_in(&dir).unwrap();
    serde_json::to_writer(&mut file,&json!({"instance":instance,"access_token":format!("{:032x}",rand::random::<u128>()),"device_id":"test"})).unwrap();
    file.persist(dir.join("credentials.json")).unwrap();
    let cli = async |args: &[&str], code: i32| {
        let out = tokio::process::Command::new(env!("CARGO_BIN_EXE_stravia"))
            .env_remove("STRAVIA_PROFILE")
            .env_remove("STRAVIA_API_KEY")
            .env_remove("DBUS_SESSION_BUS_ADDRESS")
            .env("NO_PROXY", "*")
            .env("HOME", home.path())
            .env("USERPROFILE", home.path())
            .current_dir(home.path())
            .args(args)
            .output()
            .await
            .unwrap();
        assert_eq!(
            out.status.code(),
            Some(code),
            "{args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        if code == 0 {
            assert!(out.stderr.is_empty());
            if out.stdout.is_empty() {
                Value::Null
            } else {
                serde_json::from_slice(&out.stdout).unwrap()
            }
        } else {
            assert!(out.stdout.is_empty());
            serde_json::from_slice(&out.stderr).unwrap()
        }
    };
    management_only.store(true, std::sync::atomic::Ordering::Relaxed);
    let skills = cli(&["skills", "list"], 0).await;
    assert_eq!(skills.as_array().unwrap().len(), 1);
    assert_eq!(skills[0]["slug"], "stravia-cli-stats");
    for args in [&[][..], &["--help"], &["help"]] {
        let out = tokio::process::Command::new(env!("CARGO_BIN_EXE_stravia"))
            .env_remove("STRAVIA_PROFILE")
            .env_remove("STRAVIA_API_KEY")
            .env_remove("DBUS_SESSION_BUS_ADDRESS")
            .env("NO_PROXY", "*")
            .env("HOME", home.path())
            .env("USERPROFILE", home.path())
            .current_dir(home.path())
            .args(args)
            .output()
            .await
            .unwrap();
        assert!(out.status.success() && out.stderr.is_empty());
        let help = String::from_utf8(out.stdout).unwrap();
        assert!(help.contains("stravia-cli-stats"));
        assert_eq!(help.matches("stravia-cli-").count(), 1);
    }
    management_only.store(false, std::sync::atomic::Ordering::Relaxed);
    requests.lock().unwrap().clear();
    let unbound = tokio::process::Command::new(env!("CARGO_BIN_EXE_stravia"))
        .env_remove("STRAVIA_PROFILE")
        .env(
            "STRAVIA_API_KEY",
            format!("{:032x}", rand::random::<u128>()),
        )
        .env("STRAVIA_INSTANCE", &instance)
        .env("HOME", home.path())
        .env("USERPROFILE", home.path())
        .current_dir(home.path())
        .args(["tools", "list"])
        .output()
        .await
        .unwrap();
    assert_eq!(unbound.status.code(), Some(4));
    let error: Value = serde_json::from_slice(&unbound.stderr).unwrap();
    assert_eq!(error["code"], "project_required");
    assert_eq!(error["suggested_cmd"], "stravia init");
    assert!(requests.lock().unwrap().is_empty());
    cli(&["init"], 2).await;
    let unconfirmed = cli(&["init", "--project", "demo", "--create-key"], 2).await;
    assert!(unconfirmed["message"].as_str().unwrap().contains("--yes"));
    cli(&["read", "disabled"], 4).await;
    cli(&["init", "--project", "demo", "--no-key"], 0).await;
    let index_path = dir.join("profiles.json");
    let original = std::fs::read(&index_path).unwrap();
    let mut changed: Value = serde_json::from_slice(&original).unwrap();
    changed["bindings"][0]["instance"] = json!("http://127.0.0.1:1");
    std::fs::write(&index_path, changed.to_string()).unwrap();
    let stale = cli(&["status", "--profile", "default"], 2).await;
    assert!(
        stale["message"]
            .as_str()
            .unwrap()
            .contains("changed instance")
    );
    std::fs::write(&index_path, original).unwrap();
    cli(&["tools", "list"], 0).await;
    assert_eq!(cli(&["search"], 0).await["structured_content"]["ok"], true);
    assert_eq!(cli(&["tools", "list", "--quiet"], 0).await, Value::Null);
    assert!(
        !requests
            .lock()
            .unwrap()
            .iter()
            .any(|(url, _)| url.contains("/v2/catalog"))
    );
    assert!(
        requests
            .lock()
            .unwrap()
            .iter()
            .any(|(url, cached)| url.ends_with("/commands") && *cached)
    );
    let before = requests.lock().unwrap().len();
    for args in [
        vec!["commands", "--project", "missing"],
        vec!["describe", "project", "create", "--project", "missing"],
        vec!["stats", "overview", "--project", "missing"],
    ] {
        let rejected = cli(&args, 4).await;
        assert_eq!(rejected["code"], "project_access_denied");
        assert_eq!(rejected["suggested_cmd"], "stravia project list");
    }
    assert!(
        !requests.lock().unwrap()[before..]
            .iter()
            .any(|(path, _)| path.contains("/catalog"))
    );
    let groups = cli(&["commands"], 0).await;
    assert_eq!(groups["groups"]["project"]["count"], 1);
    assert!(groups.to_string().len() < 3000);
    let page = cli(&["commands", "--limit", "1"], 0).await;
    assert_eq!(page["next_cursor"], 1);
    let next = cli(&["commands", "--limit", "1", "--cursor", "1"], 0).await;
    assert_ne!(next["commands"], page["commands"]);
    let list = cli(&["commands", "--limit", "1", "--search", "create"], 0).await;
    assert_eq!(
        list["commands"],
        json!([{"path":"project create","summary":"project_create"}])
    );
    let op = cli(&["describe", "project", "create", "--global"], 0).await;
    assert!(op.to_string().len() < 15000);
    assert_eq!(op["operation_id"], "project_create");
    assert!(
        requests
            .lock()
            .unwrap()
            .iter()
            .any(|(url, _)| url.contains("global=true")
                && url.contains("operation=project+create&section=skeleton"))
    );
    assert_eq!(op["params"][0]["name"], "name");
    assert!(op.get("components").is_none());
    let request = cli(&["describe", "project_create", "--schema", "request"], 0).await;
    assert_eq!(
        request["components"]["schemas"].as_object().unwrap().len(),
        1
    );
    let response = cli(&["describe", "project_create", "--schema", "response"], 0).await;
    assert!(
        response["components"]["schemas"]
            .as_object()
            .unwrap()
            .is_empty()
    );
    let named = cli(&["describe", "project_create", "--schema", "New"], 0).await;
    assert_eq!(named["schema"]["properties"]["name"]["type"], "string");
    cli(&["describe", "project_create", "--schema", "Extra"], 2).await;
    let before = requests.lock().unwrap().len();
    let err = cli(&["describe", "project_creat"], 2).await;
    assert_eq!(err["code"], "operation_not_found");
    assert_eq!(err["did_you_mean"], "project_create");
    assert_eq!(
        requests.lock().unwrap()[before..]
            .iter()
            .filter(|(u, _)| u.contains("/catalog"))
            .map(|(u, _)| u.as_str())
            .collect::<Vec<_>>(),
        ["/api/v1/cli/v2/catalog?project_id=demo&operation=project_creat&section=skeleton"]
    );
    assert_eq!(
        cli(&["describe", "project_create", "--skeleton"], 0).await["params"][0]["name"],
        "name"
    );
    cli(&["describe", "project"], 2).await;
    let bad = cli(&["projec", "create", "--json"], 2).await;
    assert_eq!(bad["did_you_mean"], "project");
    let before = requests.lock().unwrap().len();
    cli(&["project", "creat"], 2).await;
    assert_eq!(
        requests.lock().unwrap()[before..]
            .iter()
            .filter(|(url, _)| url.contains("/catalog"))
            .map(|(url, _)| url.as_str())
            .collect::<Vec<_>>(),
        ["/api/v1/cli/v2/catalog?project_id=demo&command=project&view=paths"]
    );
    let cold = requests.lock().unwrap().len();
    let dry = cli(
        &[
            "project",
            "create",
            "--body",
            "{\"name\":\"test\"}",
            "--dry-run",
            "--fields",
            "body.name",
        ],
        0,
    )
    .await;
    assert_eq!(dry, json!({"body":{"name":"test"}}));
    assert_eq!(
        requests.lock().unwrap()[cold..]
            .iter()
            .filter(|(url, _)| url.contains("/catalog"))
            .map(|(url, cached)| (url.as_str(), *cached))
            .collect::<Vec<_>>(),
        [
            (
                "/api/v1/cli/v2/catalog?project_id=demo&command=project&view=paths",
                true
            ),
            (
                "/api/v1/cli/v2/catalog?project_id=demo&command=project+create",
                false
            )
        ]
    );
    let preview = cli(
        &[
            "project",
            "create",
            "--body",
            r#"{"secrets":{"CUSTOM_ENV":"sample"},"name":"visible"}"#,
            "--dry-run",
        ],
        0,
    )
    .await;
    assert_eq!(
        preview["body"],
        json!({"secrets":"[redacted]","name":"visible"})
    );
    let preview = cli(&["grant", "--body", r#""sample string""#, "--dry-run"], 0).await;
    assert_eq!(preview["body"], "[redacted]");
    let err = cli(
        &[
            "grant",
            "--body",
            r#""sample string""#,
            "--yes",
            "--output",
            "grant.json",
        ],
        2,
    )
    .await;
    assert!(err["message"].as_str().unwrap().contains("--to-file"));
    assert!(
        !requests
            .lock()
            .unwrap()
            .iter()
            .any(|(url, _)| url.starts_with("/api/v1/grant"))
    );
    assert!(!home.path().join("grant.json").exists());
    for command in ["example", "image"] {
        let summary = cli(&[command], 0).await;
        assert_eq!(summary["bytes"], 9);
        assert!(summary["hint"].as_str().unwrap().contains("--output"));
        assert!(!summary.to_string().contains("private\""));
        let name = format!("{command}.bin");
        assert_eq!(cli(&[command, "--output", &name], 0).await["saved"], true);
        cli(&[command, "--output", &name], 1).await;
        assert_eq!(
            std::fs::read(home.path().join(name)).unwrap(),
            b"\xff\x00private"
        );
    }
    let bound = cli(&["init", "--project", "demo", "--create-key", "--yes"], 0).await;
    assert_eq!(bound["key_id"], "id");
    assert!(
        bound["key_scope"]
            .as_str()
            .unwrap()
            .contains("not restricted to tools")
    );
    let conflict = cli(
        &[
            "init",
            "--profile",
            "default",
            "--project",
            "demo",
            "--create-key",
            "--yes",
        ],
        5,
    )
    .await;
    assert!(conflict["message"].as_str().unwrap().contains("--with-key"));
    let mismatch = tokio::process::Command::new(env!("CARGO_BIN_EXE_stravia"))
        .current_dir(home.path())
        .env("HOME", home.path())
        .env("USERPROFILE", home.path())
        .env(
            "STRAVIA_API_KEY",
            format!("{:032x}", rand::random::<u128>()),
        )
        .env("STRAVIA_INSTANCE", "http://127.0.0.1:1")
        .arg("status")
        .output()
        .await
        .unwrap();
    assert_eq!(mismatch.status.code(), Some(2));
    let status = cli(&["auth", "status"], 0).await;
    assert_eq!(status["identity"], "project_api_key");
    assert_eq!(status["key_id"], "id");
    assert!(!status.to_string().contains("access_token"));
    assert_eq!(
        cli(&["status", "--profile", "default"], 0).await["identity"],
        "oauth"
    );
    let before = requests.lock().unwrap().len();
    cli(&["tools", "list", "--project", "other"], 4).await;
    assert_eq!(before, requests.lock().unwrap().len());
    let alias = status["profile"].as_str().unwrap();
    cli(&["auth", "switch", alias], 0).await;
    cli(&["auth", "logout", "--profile", alias], 0).await;
    assert_eq!(
        serde_json::from_slice::<Value>(&std::fs::read(index_path).unwrap()).unwrap()["bindings"],
        json!([])
    );
    #[cfg(unix)]
    for entry in std::fs::read_dir(dir).unwrap() {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            entry.unwrap().metadata().unwrap().permissions().mode() & 0o777,
            0o600
        );
    }
    let restricted = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(restricted.path().join(".stravia-cli/session.lock")).unwrap();
    let out = tokio::process::Command::new(env!("CARGO_BIN_EXE_stravia"))
        .current_dir(restricted.path())
        .env("HOME", restricted.path())
        .env("USERPROFILE", restricted.path())
        .env(
            "STRAVIA_API_KEY",
            format!("{:032x}", rand::random::<u128>()),
        )
        .env("STRAVIA_INSTANCE", &instance)
        .args(["tools", "list", "--project", "demo"])
        .output()
        .await
        .unwrap();
    assert!(out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("optional CLI catalog cache"));
    assert_eq!(
        serde_json::from_slice::<Value>(&out.stdout).unwrap()["tools"],
        json!([])
    );
    server.abort();
}
