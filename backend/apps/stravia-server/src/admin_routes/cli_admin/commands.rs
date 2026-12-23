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
pub(super) fn register() -> (Router<Gateway>, Vec<Value>) {
    let mut routes = Router::new();
    let mut global = Router::new();
    let mut entries = Vec::new();
    // 保持 /global 子路由的 nest 语义，授权策略看到的仍是原控制台路径。
    macro_rules! register {
        ($kind:literal, $scope:ident, $route:expr, $method:ident($handler:path), $($cmd:expr),+ $(,)?) => {{
            let route: &str=$route;
            let scope=Scope::$scope;
            let handler=resource($kind,scope,$method($handler));
            routes=routes.route(route,handler);
            let scope=match scope {
                Scope::Global => "global",
                Scope::CurrentUser => "current_user",
                Scope::Query => "query",
            };
            $(
                let mut entry=$cmd;
                entry["method"]=json!(stringify!($method).to_ascii_uppercase());
                entry["path_template"]=json!(format!("/cli/admin{route}"));
                entry["scope"]=json!(scope);
                entries.push(entry);
            )+
        }};
    }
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
            entries.push(json!({"path":concat!("logs ",$name),"about":$help,"args":$args,"method":"GET","path_template":format!("/cli/admin{route}"),"scope":"report"}));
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
    entries.push(json!({"path":"usage","about":"Inspect usage. Do not add totals from different views. Time bounds must align to 15 minutes.","args":args,"method":"GET","path_template":"/cli/admin/stats/{view}","scope":"report"}));
    (routes.nest("/global", global), entries)
}
