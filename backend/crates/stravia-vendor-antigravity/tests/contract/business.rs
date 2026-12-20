use super::*;
use stravia_runtime_contract::protocol::ir::request::{AiItem, AiRequest, MessageContent, Role};
use stravia_vendor_runtime::RuntimeError;
use stravia_vendor_sdk::net::{Options, Request};

static SAMPLE: LazyLock<Value> = LazyLock::new(|| {
    serde_json::from_str(include_str!("../fixtures/antigravity-business.json")).unwrap()
});
static USAGE: LazyLock<Value> = LazyLock::new(|| {
    serde_json::from_str(include_str!("../fixtures/antigravity-business-usage.json")).unwrap()
});
const LICENSE: &str = "/v1beta:fetchLicenses";
pub(super) const STREAM_PATH: &str =
    "/v1beta/projects/team/locations/us-central1:streamGenerateContent";
const TIER: &str = "ws-gemini-teams-premium-tier";

fn unbound_provider() -> ProviderSnapshot {
    let mut p = provider();
    p.channel = "business".into();
    p.base_url = "https://businessaicode.googleapis.com".into();
    p.options.insert("api_backend".into(), json!("ccpa"));
    p
}

pub(super) fn bound_provider() -> ProviderSnapshot {
    let mut p = unbound_provider();
    p.credentials = BTreeMap::from([
        ("access_token".into(), json!("test-5")),
        ("project_id".into(), json!("team")),
        ("location".into(), json!("us-central1")),
        ("user_tier".into(), json!(TIER)),
    ]);
    p
}

pub(super) fn assert_wire(url: &url::Url, request: &Request, options: &Options) {
    assert!(
        options
            .iter()
            .any(|pair| pair == ("shape", "plugin:antigravity"))
    );
    assert!(options.iter().any(|pair| pair == ("http.version", "http1")));
    assert_eq!(url.scheme(), "https");
    let aux = &SAMPLE["auxiliary_headers"];
    let header = |name| std::str::from_utf8(request.headers.get(name).unwrap()).unwrap();
    assert_eq!(header("Authorization"), "Bearer test-5");
    let expected = if url.path() == LICENSE {
        assert_eq!(url.host_str(), Some("businessaicode.googleapis.com"));
        assert_eq!(request.method, "GET");
        assert!(url.query().is_none() && request.body.is_empty());
        &aux["license"]
    } else {
        assert_eq!(
            url.host_str(),
            Some("us-central1-businessaicode.googleapis.com")
        );
        assert_eq!(header("X-Goog-User-Project"), "team");
        let rpc = url
            .path()
            .strip_prefix("/v1beta/projects/team/locations/us-central1:")
            .unwrap();
        if request.method == "GET" {
            assert!(matches!(rpc, "fetchConfig" | "fetchQuotaStatus"));
            assert_eq!(url.query().unwrap(), format!("entitlement.userTier={TIER}"));
            assert!(request.body.is_empty());
            &USAGE["h1"]["headers"]
        } else {
            assert_eq!(request.method, "POST");
            let body: Value = serde_json::from_slice(&request.body).unwrap();
            for key in [
                "project",
                "request",
                "sessionId",
                "model",
                "userAgent",
                "requestType",
                "requestId",
            ] {
                assert!(body.get(key).is_none(), "unexpected personal field {key}");
            }
            assert_eq!(body["entitlement"], json!({"userTier":TIER}));
            assert_eq!(body["generationConfig"]["responseMimeType"], "");
            if rpc == "streamGenerateContent" {
                assert_eq!(url.query(), Some("alt=sse"));
                let trajectory = header("X-Aicode-Trajectory-Id");
                uuid::Uuid::parse_str(trajectory).unwrap();
                let prompt = header("X-Aicode-Prompt-Id");
                assert_eq!(prompt.len(), 32);
                assert!(
                    prompt
                        .bytes()
                        .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
                );
                assert!(header("X-Aicode-Request-Id").starts_with(&format!("{trajectory}-")));
                &SAMPLE["h1"]["headers"]
            } else {
                assert_eq!(rpc, "generateContent");
                assert!(url.query().is_none() && body.get("labels").is_none());
                if body["generationConfig"].get("imageConfig").is_some() {
                    assert!(header("X-Aicode-Request-Id").starts_with("image_gen/"));
                    &aux["image"]
                } else {
                    &aux["search"]
                }
            }
        }
    };
    let mut actual = request.headers.iter();
    for expected in expected.as_array().unwrap() {
        let field = actual.next().unwrap();
        assert_eq!(field.name, expected["name"]);
        if url.path() == LICENSE && field.name == "User-Agent" {
            assert_eq!(
                field.bytes,
                b"antigravity/cli/1.6.1 (aidev_client; os_type=linux; arch=amd64; cl=1048171266)"
            );
        } else if expected["value"] != "<redacted>" {
            assert_eq!(field.bytes, expected["value"].as_str().unwrap().as_bytes());
        }
    }
    assert!(actual.next().is_none());
}

#[derive(Default)]
struct Account {
    calls: Mutex<Vec<String>>,
    visible: AtomicBool,
    forbidden: AtomicBool,
}

async fn upstream(
    State(state): State<Arc<Account>>,
    OriginalUri(uri): OriginalUri,
    headers: HeaderMap,
    body: Bytes,
) -> axum::response::Response {
    let rpc = uri.path().rsplit(':').next().unwrap();
    state.calls.lock().push(rpc.into());
    let json = match rpc {
        "/token" => {
            let form: BTreeMap<_, _> = url::form_urlencoded::parse(&body).into_owned().collect();
            let scope = &form["scope"];
            let count = scope.split_ascii_whitespace().count();
            assert!(!scope.contains("/auth/aicode"));
            match state
                .calls
                .lock()
                .iter()
                .filter(|s| s.as_str() == "/token")
                .count()
            {
                1 => {
                    assert_eq!(count, 2);
                    assert_eq!(form["code"], "code");
                }
                2 => {
                    assert_eq!(count, 3);
                    assert_eq!(form["refresh_token"], "refresh-2");
                }
                3 => {
                    assert_eq!(count, 5);
                    assert_eq!(form["refresh_token"], "refresh-2");
                }
                _ => {
                    assert_eq!(count, 5);
                    assert_eq!(form["refresh_token"], "refresh-5");
                }
            }
            json!({"access_token":format!("test-{count}"),"refresh_token":format!("refresh-{count}"),"scope":scope,"expires_in":3600})
        }
        "/oauth2/v2/userinfo" => {
            assert!(matches!(
                headers["authorization"].to_str().unwrap(),
                "Bearer test-3" | "Bearer test-5"
            ));
            json!({"id":"account","email":"member@example.invalid"})
        }
        "fetchLicenses" => json!({"licenses":[
            {"projectId":"other","userTier":"other-tier","location":"global"},
            {"projectId":"team","location":"us-central1","processingLocation":"us","userTier":TIER,"tierDisplayName":"Teams Premium","organizationDisplayName":"Team"}
        ]}),
        "fetchConfig" => json!({
            "availableExperiences":[
                {"name":"gemini-3-flash-low","model":{"modelProvider":"GOOGLE","outputTokenLimit":65536,"generationConfig":{"thinkingConfig":{"thinkingLevel":"LOW"}}},"surfaceConfig":{"clientModelEnumName":"MODEL_PLACEHOLDER_M669"}},
                {"name":"web","model":{}},{"name":"draw","model":{}}
            ],
            "agySurfaceConfig":{"agentExperiences":{"experienceNames":["gemini-3-flash-low"]},"webSearchExperiences":{"experienceNames":["web"]},"imageGenerationExperiences":{"experienceNames":["draw"]}},
            "experimentConfig":{"experimentFlags":[{"name":"enable-ge-baic-quota-visibility","boolValue":state.visible.load(Ordering::Relaxed)}]}
        }),
        "fetchQuotaStatus" => {
            json!({"description":"Quota", "groups":[{"displayName":"Team quota","description":"Shared", "buckets":[
                {"bucketId":"team","window":"5h","remainingFraction":0.0,"resetTime":"2027-01-01T00:00:00Z"},
                {"bucketId":"week","window":"weekly","displayName":"Weekly","description":"All members","remainingFraction":0.625},
                {"bucketId":"window","window":"daily","remainingAmount":"124"}
            ]}]})
        }
        "streamGenerateContent" => {
            if state.forbidden.load(Ordering::Relaxed) {
                return (StatusCode::FORBIDDEN,axum::Json(json!({"error":{"code":403,"status":"PERMISSION_DENIED","message":"ACCESS_TOKEN_SCOPE_INSUFFICIENT"}}))).into_response();
            }
            let request: Value = serde_json::from_slice(&body).unwrap();
            let pattern = &SAMPLE["body_pattern"];
            let keys = |v: &Value| {
                let mut keys = v.as_object().unwrap().keys().cloned().collect::<Vec<_>>();
                keys.sort();
                json!(keys)
            };
            assert_eq!(keys(&request), pattern["request_keys"]);
            assert_eq!(keys(&request["labels"]), pattern["label_keys"]);
            assert_eq!(request["aicode"]["experience"], pattern["experience"]);
            assert_eq!(
                request["labels"]["trajectory_source"],
                pattern["trajectory_source"]
            );
            assert_eq!(request["labels"]["model_enum"], pattern["model_enum"]);
            assert_eq!(request["labels"]["used_non_gemini_model"], "false");
            assert_eq!(request["labels"]["used_claude_conservative"], "false");
            assert_eq!(request["generationConfig"], pattern["generationConfig"]);
            let tools: Vec<_> = request["tools"][0]["functionDeclarations"]
                .as_array()
                .unwrap()
                .iter()
                .map(|f| &f["name"])
                .collect();
            assert_eq!(json!(tools), pattern["builtin_tool_names"]);
            return ([("content-type","text/event-stream")],"data: {\"candidates\":[{\"content\":{\"role\":\"model\",\"parts\":[{\"text\":\"OK\"}]},\"finishReason\":\"STOP\"}]}\n\n").into_response();
        }
        "generateContent" => {
            let request: Value = serde_json::from_slice(&body).unwrap();
            let part = match request["aicode"]["experience"].as_str().unwrap() {
                "draw" => {
                    assert_eq!(
                        request["generationConfig"]["imageConfig"],
                        json!({"aspectRatio":"1:1"})
                    );
                    json!({"inlineData":{"mimeType":"image/png","data":IMAGE_PNG}})
                }
                "web" => {
                    assert_eq!(request["tools"], json!([{"enterpriseWebSearch":{}}]));
                    json!({"text":"team answer"})
                }
                _ => panic!("wrong tool experience"),
            };
            json!({"candidates":[{"content":{"role":"model","parts":[part]},"finishReason":"STOP"}]})
        }
        _ => panic!("unexpected route {uri}"),
    };
    axum::Json(json).into_response()
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires task build:vendors:all"]
async fn business_authorizes_refreshes_probes_discovers_and_runs_only_bound_services() {
    let account = Arc::new(Account::default());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let services = Arc::new(Services {
        root: format!("http://{}", listener.local_addr().unwrap()),
        client: reqwest::Client::builder().no_proxy().build().unwrap(),
        state: Mutex::new(None),
        conversation: Arc::new(FixtureCell(Mutex::new(StateSnapshot {
            revision: 0,
            payload: None,
        }))),
        fail_conversation: AtomicBool::new(false),
        deltas: Mutex::new(Vec::new()),
    });
    let app = Router::new().fallback(upstream).with_state(account.clone());
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let (runtime, plugin) = load_plugin().await;
    let mut p = unbound_provider();
    let execute = |input| run(runtime, plugin, &services, input);
    let AuthResponse::Authorization { url, .. } = auth(
        runtime,
        plugin,
        &services,
        &p,
        AuthStep::Start {
            redirect_uri: String::new(),
            state: String::new(),
        },
    )
    .await
    else {
        panic!("expected authorization")
    };
    let query: BTreeMap<_, _> = url::Url::parse(&url)
        .unwrap()
        .query_pairs()
        .into_owned()
        .collect();
    for invalid in [
        "https://antigravity.google/oauth-callback?state=wrong&code=code",
        "https://example.invalid/oauth-callback?code=code",
        "https://antigravity.google/oauth-callback?state=a&state=b&code=code",
        "https://antigravity.google/oauth-callback?code=%GG",
        "https://antigravity.google/oauth-callback?code=%FF",
        "https://antigravity.google/oauth-callback?code=code#fragment",
    ] {
        assert!(
            execute(OperationInput::Auth {
                provider: p.clone(),
                request: AuthRequest {
                    step: AuthStep::ManualInput {
                        value: invalid.into()
                    }
                }
            })
            .await
            .is_err()
        );
    }
    assert!(account.calls.lock().is_empty());
    let AuthResponse::Choice(choice) = auth(
        runtime,
        plugin,
        &services,
        &p,
        AuthStep::ManualInput {
            value: format!(
                "https://antigravity.google/oauth-callback?code=code&state={}",
                query["state"]
            ),
        },
    )
    .await
    else {
        panic!("expected a license choice")
    };
    assert_eq!(choice.options.len(), 2);
    assert!(
        choice.options[1]
            .label
            .english_text()
            .contains("us-central1")
    );
    assert!(
        execute(OperationInput::Auth {
            provider: p.clone(),
            request: AuthRequest {
                step: AuthStep::ManualInput {
                    value: "injected".into()
                }
            }
        })
        .await
        .is_err()
    );
    let AuthResponse::Credentials { values, .. } = auth(
        runtime,
        plugin,
        &services,
        &p,
        AuthStep::ManualInput {
            value: choice.options[1].value.clone(),
        },
    )
    .await
    else {
        panic!("expected credentials")
    };
    p.credentials = values;
    let AuthResponse::Credentials { values, .. } =
        auth(runtime, plugin, &services, &p, AuthStep::Refresh).await
    else {
        panic!("expected refreshed credentials")
    };
    assert_eq!(values["project_id"], "team");
    assert_eq!(values["location"], "us-central1");
    assert_eq!(values["user_tier"], TIER);
    assert_eq!(values["organization_display_name"], "Team");
    p.credentials = values;
    let before = services.state.lock().clone();
    execute(OperationInput::ConnectionCheck {
        provider: p.clone(),
        request: stravia_vendor_sdk::ConnectionCheckRequest {},
    })
    .await
    .unwrap();
    assert_eq!(*services.state.lock(), before);
    assert_eq!(
        *account.calls.lock(),
        [
            "/token",
            "/token",
            "/oauth2/v2/userinfo",
            "/token",
            "/oauth2/v2/userinfo",
            "fetchLicenses",
            "/token",
            "fetchConfig"
        ]
    );
    let allowance = || OperationInput::Allowance {
        provider: p.clone(),
        request: AllowanceRequest {
            model: None,
            reset: None,
        },
    };
    assert!(matches!(
        execute(allowance()).await,
        Err(RuntimeError::Plugin {
            kind: ErrorKind::Unsupported,
            ..
        })
    ));
    assert!(!account.calls.lock().iter().any(|s| s == "fetchQuotaStatus"));
    account.visible.store(true, Ordering::Relaxed);
    let OperationOutput::Allowance(quota) = execute(allowance()).await.unwrap() else {
        panic!("quota")
    };
    let [zero, weekly, amount] = quota.allowances.as_slice() else {
        panic!("expected three organization windows")
    };
    assert!(quota.models.is_empty() && quota.billing.is_none());
    assert_eq!(zero.used_percent.as_deref(), Some("100"));
    assert_eq!(zero.resets_at_unix_ms, Some(1_798_761_600_000));
    assert_eq!(
        weekly.label,
        "Team quota / Weekly (weekly) · Quota · Shared · All members"
    );
    assert_eq!(weekly.used_percent.as_deref(), Some("37.5"));
    assert_eq!(amount.remaining.as_ref().unwrap().value, "124");
    assert!(amount.used_percent.is_none() && amount.limit.is_none());
    assert_eq!(quota.plan_label.as_deref(), Some("Teams Premium"));
    assert_eq!(
        quota.account_label.as_deref(),
        Some("member@example.invalid")
    );
    let OperationOutput::Discover(catalog) = execute(OperationInput::Discover {
        provider: p.clone(),
        request: DiscoverRequest::default(),
    })
    .await
    .unwrap() else {
        panic!("catalog")
    };
    let select = |cap: &str| {
        let model = catalog
            .models
            .iter()
            .find(|m| m.capabilities.iter().any(|c| c == cap))
            .unwrap();
        let mut p = p.clone();
        p.model = Some(model.id.clone());
        p.model_metadata = Some(stravia_vendor_sdk::ModelMetadata {
            selector: model.selector.clone(),
            extensions: model.metadata.clone(),
            ..Default::default()
        });
        p
    };
    let infer = || OperationInput::Infer {
        provider: select("infer"),
        request: AiRequest::new(
            "gemini-3-flash",
            vec![AiItem {
                role: Role::User,
                content: MessageContent::Text("Reply OK".to_owned().into()),
                tool_calls: None,
                tool_call_id: None,
                meta: None,
            }],
        ),
    };
    let OperationOutput::Infer(output) = execute(infer()).await.unwrap() else {
        panic!("infer")
    };
    assert_eq!(output.output_text(), "OK");
    let OperationOutput::Search(output) = execute(OperationInput::Search {
        provider: select("search"),
        request: stravia_vendor_sdk::SearchRequest {
            query: "query".into(),
            continuation: None,
            allowed_domains: vec![],
            language: None,
            max_sources: None,
        },
    })
    .await
    .unwrap() else {
        panic!("search")
    };
    assert_eq!(output.answer, "team answer");
    let OperationOutput::MediaImage(output) = execute(OperationInput::MediaImage {
        provider: select("media_image"),
        request: MediaImageRequest {
            prompt: "draw".into(),
            references: vec![],
            aspect_ratio: None,
            resolution: None,
            background: None,
        },
    })
    .await
    .unwrap() else {
        panic!("image")
    };
    assert_eq!(
        output.artifacts[0].bytes,
        base64::engine::general_purpose::STANDARD
            .decode(IMAGE_PNG)
            .unwrap()
    );
    account.forbidden.store(true, Ordering::Relaxed);
    account.calls.lock().clear();
    assert!(matches!(
        execute(infer()).await,
        Err(RuntimeError::Plugin {
            upstream_status: Some(403),
            ..
        })
    ));
    let mut missing = p;
    missing.credentials.remove("location");
    assert!(matches!(
        execute(OperationInput::Discover {
            provider: missing,
            request: DiscoverRequest::default()
        })
        .await,
        Err(RuntimeError::Plugin {
            kind: ErrorKind::Auth,
            ..
        })
    ));
    assert_eq!(*account.calls.lock(), ["streamGenerateContent"]);
    server.abort();
}
