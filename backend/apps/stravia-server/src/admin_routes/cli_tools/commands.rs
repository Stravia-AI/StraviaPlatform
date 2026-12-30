//! 从本次授权解析出的工具和输入模式生成快捷命令；不可见工具不能留下快捷入口。
use super::{ResolvedTool, Value, json};

use crate::admin_routes::cli::parameter;

mod agent;
mod generate;
mod read;

/// 提示描述默认交付方式；带 wait 的任务查询仍按用户指定的等待时间延长。
pub(super) fn delivery(entry: &mut Value, tool: Option<&ResolvedTool>) {
    let asynchronous = tool.is_some_and(|t| {
        t.exposed_name == "StraviaGenerate" || t.exposed_name.starts_with("agent_")
    });
    let default = if tool.is_none() && entry["action"]["kind"] != "call" {
        15
    } else {
        75
    };
    entry["timeout_hint_secs"] = json!(tool.and_then(|t| t.timeout_hint_secs).unwrap_or(default));
    entry["response_mode"] = json!(if asynchronous { "async_task" } else { "json" });
}

fn call(path: &str, about: &str, tool: Option<&str>, args: Vec<Value>) -> Value {
    json!({"path":path,"about":about,"action":{"kind":"call","tool":tool},"args":args})
}

/// 生成项目声明，不返回本地文件名、凭据或目标地址。通用工具描述由工具本身实时提供。
pub(super) fn catalog(project: &str, tools: Vec<ResolvedTool>) -> Value {
    let name = parameter("name", "positional", "Tool name from tools list.", true);
    // 所有工具的等待都要通过当前授权的 StraviaRead 查询已交接的任务。
    let read = tools.iter().find(|tool| {
        tool.exposed_name == "StraviaRead" && tool.input_schema["properties"].get("path").is_some()
    });
    let wait = read
        .and_then(|tool| tool.input_schema["properties"]["body"]["properties"].get("wait"))
        .map(|_| {
            parameter(
                "wait",
                "wait",
                "Wait for the original task without resubmitting it (default 120 seconds).",
                false,
            )
        });
    let mut output = parameter(
        "output",
        "output",
        "Download an artifact to a new local file. Never overwrite an existing path.",
        false,
    );
    let mut call_args = vec![
        name.clone(),
        parameter("args", "json", "JSON object, or - for stdin.", true),
        parameter(
            "file",
            "files",
            "Attach /pointer=path or /pointer=- to a null slot. Up to 16 files, 100 MiB each, 400 MiB total.",
            false,
        ),
    ];
    call_args.extend(wait.clone());
    if read.is_some() {
        call_args.push(output.clone());
    }
    let mut entries = vec![
        json!({"path":"tools list","about":"List tools available in the selected project.","action":{"kind":"list"}}),
        json!({"path":"tools describe","about":"Show a tool's live description and JSON schemas.","action":{"kind":"describe"},"args":[name]}),
        call(
            "tools call",
            "Call a tool with parameters from tools describe NAME. Strings never open local files.",
            None,
            call_args,
        ),
    ];
    if let Some(tool) = tools
        .iter()
        .find(|tool| tool.exposed_name == "StraviaGenerate")
    {
        generate::append(&mut entries, tool, wait.as_ref(), read.map(|_| &output));
    }
    entries.extend(
        tools
            .iter()
            .filter_map(|tool| agent::shortcut(tool, wait.as_ref())),
    );
    if let Some(tool) = read {
        let name = tool.exposed_name.as_str();
        let properties = &tool.input_schema["properties"];
        let mut file = parameter(
            "file",
            "file",
            "Send a local text, Office, image or audio file instead of a path.",
            false,
        );
        file["field"] = json!("path");
        let mut args = vec![
            parameter(
                "path",
                "stdin",
                "Remote reference, read_path, next_path or - for stdin text. Ordinary paths are not opened.",
                false,
            ),
            file,
            parameter(
                "range",
                "range",
                "Line selector: N, N-M, N+K, -K or comma-separated ranges.",
                false,
            ),
            output.clone(),
        ];
        args.extend(wait.clone());
        let body = &properties["body"]["properties"];
        read::shortcuts(&mut entries, tool, wait.as_ref());
        if body.get("question").is_some() {
            let mut question = parameter(
                "question",
                "option",
                "Set body.question for paths that support it (see above).",
                false,
            );
            question["field"] = json!("body.question");
            args.push(question);
        }
        entries.push(call(
            "read",
            tool.description
                .as_deref()
                .unwrap_or("Read a remote reference or explicit file."),
            Some(name),
            args,
        ));
        let mut reference = parameter(
            "reference",
            "positional",
            "Artifact reference in this project.",
            true,
        );
        reference["field"] = json!("path");
        output["required"] = json!(true);
        entries.push(call(
            "download",
            "Download an artifact or text snapshot without invoking a model.",
            Some(name),
            vec![reference, output.clone()],
        ));
        if let Some(wait) = wait {
            entries.push(call(
                "tasks",
                "Query a task in its original project without resubmitting it.",
                Some(name),
                vec![
                    parameter(
                        "path",
                        "task",
                        "Complete stravia://tool-executions/<id> reference.",
                        true,
                    ),
                    wait,
                ],
            ));
        }
    }
    for entry in &mut entries {
        let tool = entry["action"]["tool"]
            .as_str()
            .and_then(|name| tools.iter().find(|t| t.exposed_name == name));
        // 通用 tools call 的目标在解析位置参数时才确定，只下发显式覆盖值。
        if entry["action"]["kind"] == "call" && entry["action"]["tool"].is_null() {
            for t in &tools {
                if let Some(seconds) = t.timeout_hint_secs {
                    entry["action"]["tool_timeouts"][&t.exposed_name] = json!(seconds);
                }
            }
        }
        delivery(entry, tool);
    }
    json!({"version":2,"project_id":project,"commands":entries})
}
