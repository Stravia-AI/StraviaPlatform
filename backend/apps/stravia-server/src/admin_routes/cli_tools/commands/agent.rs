//! 只对已授权的公开 Agent 生成快捷命令；宿主扩展仍通过 tools 按原名调用。
use super::{ResolvedTool, Value, call, json, parameter};

pub(super) fn shortcut(tool: &ResolvedTool, wait: Option<&Value>) -> Option<Value> {
    let slug = tool.exposed_name.strip_prefix("agent_")?;
    // Agent slug 可含下划线或以数字开头；不符合命令段约束的仍能通过 tools call 调用。
    if slug.len() > 64
        || slug == "help"
        || !slug.as_bytes().first()?.is_ascii_lowercase()
        || !slug
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
    {
        return None;
    }
    let properties = &tool.input_schema["properties"];
    if properties["prompt"]["type"] != "string"
        || properties["artifacts"]["items"]["properties"]["path"]["type"] != "string"
    {
        return None;
    }
    let mut file = parameter(
        "file",
        "attachments",
        "Attach a local file or - for stdin text. Repeat for multiple files in order.",
        false,
    );
    file["field"] = json!("artifacts");
    file["member"] = json!("path");
    let mut args = vec![
        parameter("prompt", "positional", "Prompt for this turn.", true),
        file,
    ];
    if properties["previous_path"]["type"] == "string" {
        let mut previous = parameter(
            "previous-path",
            "option",
            "Continue this agent's turn in this project using its stravia://turns/ reference.",
            false,
        );
        previous["field"] = json!("previous_path");
        args.push(previous);
    }
    args.extend(wait.cloned());
    Some(call(
        &format!("agent {}", slug.replace('_', "-")),
        tool.description.as_deref().unwrap_or("Run a public agent."),
        Some(&tool.exposed_name),
        args,
    ))
}
