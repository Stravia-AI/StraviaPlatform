//! 只为当前读取模式公开的资源根生成入口，路径与问题仍由 StraviaRead 解析。
use super::{ResolvedTool, Value, call, json, parameter};

pub(super) fn shortcuts(entries: &mut Vec<Value>, tool: &ResolvedTool, wait: Option<&Value>) {
    let properties = &tool.input_schema["properties"];
    let roots = &properties["path"]["x-stravia-roots"];
    let body = &properties["body"]["properties"];
    if body.get("question").is_none() {
        return;
    }
    if let Some(path) = roots["search"].as_str() {
        let mut question = parameter("question", "positional", "Search text.", true);
        question["field"] = json!("body.question");
        let mut args = vec![question];
        if body.get("allowed_domains").is_some() {
            let mut domain = parameter(
                "domain",
                "strings",
                "Limit sources to this domain. Repeat to allow more domains.",
                false,
            );
            domain["field"] = json!("body.allowed_domains");
            args.push(domain);
        }
        args.extend(wait.cloned());
        let mut entry = call(
            "search",
            "Search the web for a report with sources. Use read with pagination.next_path to continue the report.",
            Some(&tool.exposed_name),
            args,
        );
        entry["action"]["fixed"] = json!({"path":path});
        entries.push(entry);
    }
    if let Some(path) = roots["history"].as_str() {
        let mut query = parameter(
            "query",
            "positional",
            "Find conversations matching all words. Quote phrases within the query.",
            false,
        );
        query["field"] = json!("body.question");
        let mut entry = call(
            "history",
            "List or search conversations in this project. Use read with a returned path to browse a chain, transcript or next page.",
            Some(&tool.exposed_name),
            vec![query],
        );
        entry["action"]["fixed"] = json!({"path":path});
        entries.push(entry);
    }
}
