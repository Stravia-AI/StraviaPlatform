//! 后台任务只通过 StraviaRead 查询；不接受原工具参数作为查询请求。
use super::{
    Api, CallResult, Credentials, Error, INVALID, Preferences, READ, Result, Value, files::Call,
};
use std::io::{self, Write};
use std::time::Duration;

const PREFIX: &str = "stravia://tool-executions/";

/// 快捷和通用调用共用的有界等待选项，省略时只交付引用。
#[derive(Default)]
pub(crate) struct Wait {
    pub(super) seconds: Option<u32>,
}

/// 只识别任务引用，具体 ID 及可见性由实例校验。
pub(super) fn is_reference(path: &str) -> bool {
    path.strip_prefix(PREFIX).is_some_and(|id| {
        !id.is_empty()
            && !id.contains(['/', ':'])
            && !id.chars().any(|ch| ch.is_control() || ch.is_whitespace())
    })
}

impl Call {
    /// 只有 StraviaRead 的任务路径属于查询，动态工具的同名参数不改变调用语义。
    pub(crate) fn task_path(&self, name: Option<&str>) -> Option<&str> {
        reference(&self.arguments).filter(|_| name == Some(READ))
    }

    /// 工具同步窗口长于普通身份查询；已有任务按等待秒数预留传输时间。
    pub(crate) fn timeout(&self, name: Option<&str>) -> Duration {
        let wait = if self.task_path(name).is_some() {
            self.arguments["body"]["wait"].as_u64().unwrap_or_default()
        } else {
            0
        };
        Duration::from_secs(wait.clamp(60, 900) + 15)
    }
}

/// 启动时已授权的身份、项目和能力快照；长调用期间不持有本地凭据锁。
pub(super) struct Session<'a> {
    pub api: &'a Api,
    pub credentials: &'a Credentials,
    pub user: &'a str,
    pub project: &'a str,
    pub preferences: &'a Preferences,
}

impl Session<'_> {
    /// 续期后只按已交付的引用查询原任务或获取下载授权，绝不重发原工具参数。
    pub(super) async fn retrieve(
        &self,
        path: &str,
        wait: Option<u32>,
        interrupt: &mut (impl Future<Output = io::Result<()>> + Unpin),
    ) -> Result<CallResult> {
        let arguments = match wait {
            Some(seconds) => serde_json::json!({"path":path,"body":{"wait":seconds}}),
            None => serde_json::json!({"path":format!("{path}:download")}),
        };
        let call = Call {
            arguments,
            files: Vec::new(),
        };
        // 换发可能已消费旧凭据，先完成本地保存，再处理期间收到的中断。
        let token = self
            .credentials
            .retrieval_token(self.api, self.user, self.project)
            .await?;
        send(self, &token, READ, call, Some(path), interrupt).await
    }
}

impl Wait {
    /// 原工具只调用一次。只有已交付引用才允许生成独立的等待请求，不携带原参数。
    pub(super) async fn call(
        self,
        session: &Session<'_>,
        name: &str,
        mut call: Call,
        interrupt: &mut (impl Future<Output = io::Result<()>> + Unpin),
    ) -> Result<CallResult> {
        let Session {
            credentials,
            project,
            preferences,
            ..
        } = *session;
        let query = call.task_path(Some(name)).map(str::to_owned);
        if (query.is_some() || self.seconds.is_some()) && !preferences.task_queries_enabled() {
            return Err(Error::ToolDisabled);
        }
        if query.is_some()
            && let Some(seconds) = self.seconds
        {
            let body = &mut call.arguments["body"];
            if body.get("wait").is_some() {
                return Err(Error::Usage("Use either --wait or body.wait, not both."));
            }
            body["wait"] = Value::from(seconds);
        }
        let mut response = send(
            session,
            &credentials.access_token,
            name,
            call,
            query.as_deref(),
            interrupt,
        )
        .await?;
        if let Some(path) = query {
            self.check(&response, &path)?;
        } else if !response.is_error
            && let Some(path) = reference(&response.structured_content)
        {
            if !matches!(
                response.structured_content["status"].as_str(),
                Some("pending" | "running")
            ) {
                return Err(INVALID);
            }
            if let Some(seconds) = self.seconds {
                eprintln!(
                    "Task received in project {}: {path}",
                    project.escape_debug()
                );
                let snapshot = session.retrieve(path, Some(seconds), interrupt).await?;
                self.check(&snapshot, path)?;
                response.structured_content = snapshot.structured_content;
                response.content = snapshot.content;
            }
        }
        Ok(response)
    }

    fn check(&self, response: &CallResult, path: &str) -> Result<()> {
        let task = &response.structured_content;
        if response.is_error {
            return Err(Error::ToolFailed(format!(
                "{}: Task unavailable in project {}. Check the project and retention period.",
                task["error"]["code"]
                    .as_str()
                    .unwrap_or("query_failed")
                    .escape_debug(),
                response.project_id.escape_debug()
            )));
        }
        if task["path"] != path {
            return Err(INVALID);
        }
        match task["status"].as_str() {
            Some("pending" | "running") if self.seconds.is_some() => Err(Error::ToolFailed(
                format!("Wait timed out. Query the same task later: {path}"),
            )),
            Some("pending" | "running") => Ok(()),
            Some("completed") if task.get("result").is_some() => Ok(()),
            Some(status @ ("failed" | "interrupted")) => {
                let reason = task["error"]["code"].as_str().unwrap_or("execution_error");
                Err(Error::ToolFailed(format!(
                    "Task {path} {status}: {}",
                    reason.escape_debug()
                )))
            }
            _ => Err(INVALID),
        }
    }
}

async fn send(
    session: &Session<'_>,
    token: &str,
    name: &str,
    call: Call,
    query: Option<&str>,
    interrupt: &mut (impl Future<Output = io::Result<()>> + Unpin),
) -> Result<CallResult> {
    let Session {
        api,
        project,
        preferences,
        ..
    } = *session;
    // 首次轮询会同步暂存 stdin；在它返回前保留系统的 Ctrl+C 行为。
    let response: CallResult = tokio::select! {
        biased;
        result = api.tools(token, project, Some(name), Some(call), preferences) => result?,
        signal = interrupt => {
            signal.map_err(|_| Error::Failed("Cannot listen for interruption."))?;
            return Err(match query {
                Some(path) => Error::ToolFailed(format!("Wait interrupted. Query the same task later: {path}")),
                None => Error::Failed("Interrupted. Tool outcome unknown. No task reference received. Do not resubmit automatically."),
            });
        }
    };
    if response.project_id != project || response.name != name {
        return Err(INVALID);
    }
    Ok(response)
}

fn reference(data: &Value) -> Option<&str> {
    data["path"].as_str().filter(|path| is_reference(path))
}

/// 文本先交付状态与可复制引用；完成后的正文仍走原工具的文本输出。
pub(super) fn write_status<'a>(
    out: &mut dyn Write,
    data: &'a Value,
) -> io::Result<Option<&'a Value>> {
    if let Some(path) = reference(data) {
        writeln!(
            out,
            "Task ({}): {path}",
            data["status"].as_str().unwrap_or_default()
        )?;
        return Ok(data.get("result"));
    }
    Ok(Some(data))
}
