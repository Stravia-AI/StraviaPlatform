//! 日常管理唯一注册点：一份路径、方法、作用域和处理器同时生成白名单路由与命令。
use super::*;
use serde_json::{Value, json};

use cli::parameter as param;

fn input() -> Value {
    param(
        "input",
        "input",
        "Read a JSON object from FILE or - for stdin (requires --yes).",
        true,
    )
}

fn command(path: &str, about: &str, args: Vec<Value>) -> Value {
    json!({"path":path,"about":about,"args":args})
}

/// 创建实例启动后不变的管理声明。项目选择不授予权限，执行仍逐请求通过 authorize。
pub(super) fn register() -> (Router<Gateway>, Vec<Value>) {
    let mut routes = Router::new();
    let mut entries = Vec::new();
    macro_rules! register {
        ($kind:literal, $route:expr, $method:ident($handler:path), $($cmd:expr),+ $(,)?) => {{
            let route: &str=$route;
            let handler=resource($kind,$method($handler));
            routes=routes.route(route,handler);
            $(
                let mut entry=$cmd;
                entry["method"]=json!(stringify!($method).to_ascii_uppercase());
                entry["path_template"]=json!(format!("/cli/admin{route}"));
                entry["scope"]=json!("current_user");
                entries.push(entry);
            )+
        }};
    }

    register!(
        "user_quota",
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
        "/user-quota/spend/reset",
        post(money::reset_user_spend),
        command("quota reset-spend", "Clear only your spent amount.", vec![])
    );
    register!(
        "user_quota",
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
        "/user-quota/rpm",
        put(put_user_rpm),
        command(
            "quota set-rpm",
            "Set a positive rpm_limit or null for unlimited.",
            vec![input()]
        )
    );

    (routes, entries)
}
