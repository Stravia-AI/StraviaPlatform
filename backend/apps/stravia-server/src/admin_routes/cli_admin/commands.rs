//! 日常管理唯一注册点：一份路径、方法、作用域和处理器同时生成白名单路由与命令。
use super::*;
use serde_json::{Value, json};

use cli::parameter as param;

fn id() -> Value {
    param("id", "positional", "Explicit resource ID.", true)
}

fn input() -> Value {
    param(
        "input",
        "input",
        "Read a JSON object from FILE or - for stdin (requires --yes).",
        true,
    )
}

fn option(name: &str, help: &str) -> Value {
    let mut value = param(name, "option", help, false);
    value["field"] = json!(name.replace('-', "_"));
    value
}

fn window() -> Vec<Value> {
    let mut start = option("start-at", "Inclusive start in Unix milliseconds.");
    let mut end = option("end-at", "Exclusive end in Unix milliseconds.");
    start["requires"] = json!("end-at");
    end["requires"] = json!("start-at");
    vec![start, end]
}

fn page() -> Vec<Value> {
    let mut args = window();
    args.push(option("limit", "Maximum entries in a page."));
    args.push(option(
        "cursor",
        "Continue from next_cursor with the same filters.",
    ));
    args
}

fn command(path: &str, about: &str, args: Vec<Value>) -> Value {
    json!({"path":path,"about":about,"args":args})
}

/// 创建实例启动后不变的管理声明。项目选择不授予权限，执行仍逐请求通过 authorize。
pub(super) fn register() -> (Router<Gateway>, Value) {
    let mut routes = Router::new();
    let mut global = Router::new();
    let mut entries = Vec::new();
    // 保持 /global 子路由的 nest 语义，授权策略看到的仍是原控制台路径。
    macro_rules! register {
        ($kind:literal, $scope:ident, $route:expr, $method:ident($handler:path), $($cmd:expr),+ $(,)?) => {{
            let route: &str=$route;
            let scope=Scope::$scope;
            let handler=resource($kind,scope,$method($handler));
            if let Some(inner)=route.strip_prefix("/global") {
                global=global.route(inner,handler);
            } else {
                routes=routes.route(route,handler);
            }
            let scope=match scope {
                Scope::Global => "global",
                Scope::CurrentUser => "current_user",
                Scope::Query => "query",
                Scope::Project if stringify!($method)!="get" && $kind=="project" => "global",
                Scope::Project => "project",
            };
            $(
                let mut entry=$cmd;
                entry["action"]=json!({"kind":"admin","method":stringify!($method).to_ascii_uppercase(),"route":&route[1..],"scope":scope});
                entries.push(entry);
            )+
        }};
    }
    register!(
        "project",
        Global,
        "/projects",
        get(list_projects_handler),
        command(
            "project list",
            "List all projects (global; ignores directory configuration).",
            vec![]
        )
    );
    register!(
        "project",
        Global,
        "/projects",
        post(create_project_handler),
        command(
            "project create",
            "Create a project globally. Input: {\"name\":\"Example\"} plus optional settings.",
            vec![input()]
        )
    );
    register!(
        "project",
        Project,
        "/projects/{id}",
        get(get_project_handler),
        command("project get", "Inspect the selected project.", vec![])
    );
    register!(
        "project",
        Project,
        "/projects/{id}",
        put(update_project_handler),
        command(
            "project update",
            "Edit a project by ID. Supply only fields to change.",
            vec![id(), input()]
        )
    );
    register!(
        "project",
        Project,
        "/projects/{id}",
        delete(delete_project_handler),
        command(
            "project delete",
            "Delete an empty, non-default project by ID.",
            vec![id()]
        )
    );
    register!(
        "project",
        Project,
        "/projects/{id}/spend/reset",
        post(reset_project_spend_handler),
        command(
            "project reset-spend",
            "Reset project spend without resetting users or keys.",
            vec![id()]
        )
    );
    register!(
        "project_model",
        Project,
        "/projects/{id}/models",
        get(project_models_handler),
        command(
            "capability models",
            "List routes available in this project.",
            vec![]
        )
    );
    register!(
        "project_feature",
        Project,
        "/projects/{id}/effective-config",
        get(get_project_effective_config_handler),
        command(
            "capability get",
            "Show inherited defaults, project overrides and effective settings.",
            vec![]
        )
    );
    let mut features = vec![];
    macro_rules! feature {
        ($name:literal,$handler:ident) => {{
            routes = routes.route(
                concat!("/projects/{id}/features/", $name),
                resource("project_feature", Scope::Project, put($handler)),
            );
            features.push($name);
        }};
    }
    feature!("web-search", update_project_web_search_override_handler);
    feature!("web-fetch", update_project_web_fetch_override_handler);
    feature!(
        "media-understanding/image",
        update_project_media_understanding_image_override_handler
    );
    feature!(
        "media-understanding/audio",
        update_project_media_understanding_audio_override_handler
    );
    feature!(
        "media-generation/image",
        update_project_media_generation_image_override_handler
    );
    feature!(
        "media-generation/speech",
        update_project_media_generation_speech_override_handler
    );
    feature!(
        "reversible-redaction",
        update_project_reversible_redaction_override_handler
    );
    let mut feature = param("feature", "positional", "Capability to change.", true);
    feature["choices"] = json!(features);
    entries.push(json!({"path":"capability set","about":"Set one project override or restore inheritance with {\"mode\":\"inherit\"}.","args":[feature,input()],"action":{"kind":"admin","method":"PUT","route":"projects/{id}/features/{feature}","scope":"project"}}));

    register!(
        "api_key",
        Query,
        "/api-keys",
        get(list_api_keys_handler),
        command(
            "key list",
            "List keys and ownership without secrets.",
            vec![]
        )
    );
    let mut create = input();
    create["exclude"] = json!(["ownership", "owner_user_id", "project_id"]);
    let mut shared = param(
        "shared",
        "switch",
        "Create a shared project key instead (requires security management permission).",
        false,
    );
    shared["field"] = json!("ownership");
    shared["choices"] = json!(["personal", "shared"]);
    register!(
        "api_key",
        Query,
        "/api-keys",
        post(create_api_key_handler),
        command(
            "key create",
            "Create a personal key by default. Do not supply ownership or project in the input.",
            vec![
                create,
                shared,
                param(
                    "show-key",
                    "show_key",
                    "Include the new secret in stdout once. Keep output private.",
                    false
                )
            ]
        )
    );
    register!(
        "api_key",
        Query,
        "/api-keys/{id}",
        get(get_api_key_handler),
        command(
            "key get",
            "Inspect a key without revealing its secret.",
            vec![id()]
        )
    );
    let mut edit = input();
    edit["exclude"] = json!(["key", "project_id", "owner_user_id", "ownership"]);
    let mut rotate = input();
    rotate["only"] = json!("key");
    register!(
        "api_key",
        Query,
        "/api-keys/{id}",
        put(cli_update_api_key_handler),
        command(
            "key update",
            "Edit key settings. Use rotate or rebind for secret or project changes.",
            vec![id(), edit]
        ),
        command(
            "key rotate",
            "Replace the secret by ID. Input must contain only the new key string.",
            vec![id(), rotate]
        )
    );
    register!(
        "api_key",
        Query,
        "/api-keys/{id}",
        delete(delete_api_key_handler),
        command(
            "key delete",
            "Delete a key in the selected project.",
            vec![id()]
        )
    );
    register!(
        "api_key",
        Query,
        "/api-keys/{id}/spend/reset",
        post(reset_api_key_spend_handler),
        command(
            "key reset-spend",
            "Reset only this key's spend.",
            vec![id()]
        )
    );
    let mut destination = param("to-project", "option", "Destination project ID.", true);
    destination["field"] = json!("project_id");
    register!(
        "api_key",
        Global,
        "/global/api-keys/{id}",
        put(cli_update_api_key_handler),
        command(
            "key rebind",
            "Move a key globally by ID. Changing project revokes history recall, not ownership.",
            vec![id(), destination]
        )
    );

    macro_rules! collection {
        ($name:literal,$route:literal,$list:ident,$get:ident,$create:ident,$update:ident,$delete:ident,$help:literal $(, $delete_help:literal)?) => {{
            register!(
                $name,
                Global,
                $route,
                get($list),
                command(
                    concat!($name, " list"),
                    concat!("List all records. ", $help),
                    vec![]
                )
            );
            register!(
                $name,
                Global,
                concat!($route, "/{id}"),
                get($get),
                command(
                    concat!($name, " get"),
                    concat!("Inspect a record. ", $help),
                    vec![id()]
                )
            );
            register!(
                $name,
                Global,
                $route,
                post($create),
                command(
                    concat!($name, " create"),
                    concat!("Create from console API JSON. ", $help),
                    vec![input()]
                )
            );
            register!(
                $name,
                Global,
                concat!($route, "/{id}"),
                put($update),
                command(
                    concat!($name, " update"),
                    concat!("Change specified fields. ", $help),
                    vec![id(), input()]
                )
            );
            register!(
                $name,
                Global,
                concat!($route, "/{id}"),
                delete($delete),
                command(
                    concat!($name, " delete"),
                    concat!("Delete by ID. ", $help $(, " ", $delete_help)?),
                    vec![id()]
                )
            );
        }};
    }
    collection!(
        "provider",
        "/providers",
        list_providers,
        get_provider_handler,
        create_provider_handler,
        update_provider_handler,
        delete_provider_handler,
        "Use provider ID.",
        "Deleting a provider removes its targets. If no enabled targets remain on an affected route, the route and its disabled targets are also deleted. If a platform feature uses that route, unbind it before deleting the provider."
    );
    collection!(
        "route",
        "/models",
        list_models_handler,
        get_model_handler,
        create_model_handler,
        update_model_handler,
        delete_model_handler,
        "Use the client-facing model_id, not the record ID."
    );
    register!(
        "provider_model",
        Global,
        "/providers/{id}/models",
        get(cli_provider_models),
        command(
            "provider models",
            "List upstream models saved for this provider.",
            vec![id()]
        )
    );
    register!(
        "provider_model",
        Global,
        "/providers/{id}/models",
        post(create_provider_model_handler),
        command(
            "provider add-model",
            "Register an upstream model with model_id and metadata.",
            vec![id(), input()]
        )
    );
    register!(
        "route",
        Global,
        "/models/{id}/target-statuses",
        get(get_model_target_statuses_handler),
        command(
            "route target-statuses",
            "Inspect current target availability by model_id.",
            vec![id()]
        )
    );
    register!(
        "status",
        Global,
        "/status",
        get(get_status),
        command(
            "runtime",
            "Show instance runtime status and version.",
            vec![]
        )
    );
    register!(
        "user_quota",
        CurrentUser,
        "/user-quota/spend",
        get(money::get_user_spend),
        command(
            "quota spend",
            "Show your spend, limit, remaining balance and reset schedule.",
            vec![]
        )
    );
    register!(
        "user_quota",
        CurrentUser,
        "/user-quota/spend",
        put(money::put_user_spend),
        command(
            "quota set-spend",
            "Change spend_limit or spend_reset_policy. A null limit removes the schedule.",
            vec![input()]
        )
    );
    register!(
        "user_quota",
        CurrentUser,
        "/user-quota/spend/reset",
        post(money::reset_user_spend),
        command("quota reset-spend", "Clear only your spent amount.", vec![])
    );
    register!(
        "user_quota",
        CurrentUser,
        "/user-quota/rpm",
        get(get_user_rpm),
        command(
            "quota rpm",
            "Show your cross-project requests per minute limit.",
            vec![]
        )
    );
    register!(
        "user_quota",
        CurrentUser,
        "/user-quota/rpm",
        put(put_user_rpm),
        command(
            "quota set-rpm",
            "Set a positive rpm_limit or null for unlimited.",
            vec![input()]
        )
    );

    // 只有真正按 project_id 过滤的读取接口才能同时注册到项目和全局两个范围。
    macro_rules! log {
        ($name:literal,$route:literal,$handler:ident,$help:literal,$args:expr) => {{
            let route=concat!("/observations/",$route);
            routes=routes.route(route,resource("observation",Scope::Query,get($handler)));
            global=global.route(route,resource("observation",Scope::Global,get($handler)));
            entries.push(json!({"path":concat!("logs ",$name),"about":$help,"args":$args,"action":{"kind":"admin","method":"GET","route":&route[1..],"scope":"report"}}));
        }};
    }
    log!(
        "interactions",
        "interactions",
        interaction_forest,
        "List interaction trees with usage source and project.",
        page()
    );
    log!(
        "interaction",
        "interactions/{id}",
        interaction_detail,
        "Read an interaction by ID.",
        vec![id()]
    );
    log!(
        "events",
        "interactions/{id}/events",
        interaction_events,
        "Read interaction events.",
        vec![
            id(),
            option("before-sequence", "Use older_events_cursor or next_cursor."),
            option("through-sequence", "Keep the same snapshot_sequence."),
            option("limit", "Maximum entries.")
        ]
    );
    log!(
        "contents",
        "contents",
        observation_contents,
        "Read visible log content.",
        vec![param(
            "ids",
            "positional",
            "Comma-separated content IDs.",
            true
        )]
    );
    log!(
        "rejections",
        "rejections",
        rejection_list,
        "List requests rejected before execution.",
        page()
    );
    log!(
        "rejection",
        "rejections/{id}",
        rejection_detail,
        "Read a rejection by ID.",
        vec![id()]
    );
    log!(
        "client-errors",
        "client-errors",
        client_error_list,
        "List client-visible failures and rejections.",
        page()
    );
    let mut kind = param("kind", "positional", "Error kind.", true);
    kind["choices"] = json!(["run", "rejection"]);
    log!(
        "client-error",
        "client-errors/{kind}/{id}",
        client_error_detail,
        "Read an error by kind and ID.",
        vec![kind, id()]
    );
    log!(
        "upstream-errors",
        "upstream-errors",
        upstream_error_list,
        "List failed upstream attempts including recovered failures.",
        page()
    );
    log!(
        "upstream-error",
        "upstream-errors/{id}",
        upstream_error_detail,
        "Read an upstream error by attempt ID.",
        vec![id()]
    );
    let mut views = vec![];
    let mut global_only = vec![];
    macro_rules! view {
        ($name:literal,$handler:ident,$project:literal) => {{
            let route = concat!("/stats/", $name);
            views.push($name);
            if $project {
                routes = routes.route(route, resource("stats", Scope::Query, get($handler)));
            } else {
                global_only.push($name);
            }
            global = global.route(route, resource("stats", Scope::Global, get($handler)));
        }};
    }
    view!("overview", stats_overview, true);
    view!("series", stats_series, true);
    view!("models", stats_by_model, true);
    view!("api-keys", stats_by_api_key, true);
    view!("sources", stats_by_source, true);
    view!("projects", stats_by_project, false);
    view!("providers", stats_by_provider, false);
    view!("workers", stats_by_worker, false);
    let mut view = param(
        "view",
        "positional",
        "Defaults to overview. Projects, providers and workers require --global.",
        false,
    );
    view["choices"] = json!(views);
    view["global_only"] = json!(global_only);
    let mut args = vec![view];
    args.extend(window());
    entries.push(json!({"path":"usage","about":"Inspect usage. Do not add totals from different views. Time bounds must align to 15 minutes.","args":args,"action":{"kind":"admin","method":"GET","route":"stats/{view}","scope":"report"}}));
    (
        routes.nest("/global", global),
        json!({"version":1,"commands":entries,"capabilities":cli_tools::CAPABILITIES}),
    )
}

// v1 命令仍读取 models 字段；只复用只读业务层，写入继续使用同一严格请求与错误处理。
async fn cli_provider_models(
    State(gw): State<Gateway>,
    Path(id): Path<String>,
) -> axum::response::Response {
    use stravia_admin::GatewayAdminExt;
    match gw.admin().list_provider_models(&id).await {
        Ok(models) => Json(json!({"data":models})).into_response(),
        Err(error) => provider_model_err(error),
    }
}
