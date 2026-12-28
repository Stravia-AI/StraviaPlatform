//! 组合工具的唯一派发入口。执行方只持有名称和身份；授权和实际请求留在推理运行中。
mod bindings;
mod history;
mod session;
#[cfg(test)]
mod tests;

pub(crate) use history::{Receipts, carrier, is_candidate, project};
pub(crate) use session::{CompositionError, Delivery, Driver, resume};

use crate::{Gateway, hook::PlatformToolRegistry};
use parking_lot::{Mutex, RwLock};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    sync::{Arc, LazyLock},
};
use stravia_runtime_contract::{
    CancellationToken, Principal,
    hook::{
        GenerateExposureScope, PlatformToolError, ReadExposureScope, SessionContext,
        ToolExecutionContext, ToolId,
    },
    protocol::ir::{AiRequest, ToolResultContentKind},
};
use tokio::sync::{mpsc, oneshot};

/// 一次子调用。id 在本次父执行中唯一；name 和 identity 必须来自同一轮的 tools。
#[derive(Debug, Clone, serde::Serialize)]
pub struct ChildToolCall {
    pub id: String,
    pub name: String,
    pub identity: String,
    pub arguments: Value,
}

/// 按输入顺序返回；is_error 表示明确失败，不从 value 的文本内容推断。
#[derive(Debug, Clone, PartialEq, serde::Serialize)]
pub struct ChildToolResult {
    pub id: String,
    pub is_error: bool,
    pub value: Value,
    /// 首次实际派发（或拒绝派发）所在请求，不是回执请求。
    pub request_id: String,
    /// 从实际派发到终态的单调时钟时长，包含等待回执。
    pub duration_ms: i64,
    /// 原工具明确提供的审批分类；无审批信号时不猜测。
    pub approval: Option<String>,
}

/// 在继续派发前消费已经终结的结果。结果只借用至回调完成，不因错误重试。
#[async_trait::async_trait]
pub trait ChildProgress: Send + Sync {
    /// 每次只包含新完成的子调用；返回错误中止本次宿主回调。
    async fn complete(&self, results: &[ChildToolResult]) -> Result<(), PlatformToolError>;
}

/// 只在当前组合执行有效；跨请求更新的是当轮能力，绝不累加授权。
#[async_trait::async_trait]
pub trait ChildToolHost: Send + Sync {
    /// 当轮最终暴露名到不可解释身份的映射，不包含任何组合入口。
    fn tools(&self) -> BTreeMap<String, String>;
    /// 当前驱动请求的日志标识，不能当作准入或历史保留依据。
    fn request_id(&self) -> String;
    /// 发起执行的真实对话标识。
    fn conversation_id(&self) -> String;
    /// 发起执行的历史准入记录标识。
    fn admission_id(&self) -> String;
    /// 提交一次，不重试。域错误逐项返回；重复 ID、取消或父执行结束导致整批失败。
    async fn call(
        &self,
        calls: Vec<ChildToolCall>,
    ) -> Result<Vec<ChildToolResult>, PlatformToolError>;
    /// 与 call 相同，另在每次子工具终结或整批回执确认时通知观察者。
    async fn call_observed(
        &self,
        calls: Vec<ChildToolCall>,
        progress: Arc<dyn ChildProgress>,
    ) -> Result<Vec<ChildToolResult>, PlatformToolError> {
        let results = self.call(calls).await?;
        progress.complete(&results).await?;
        Ok(results)
    }
}

tokio::task_local!(static HOST: Arc<dyn ChildToolHost>);

/// 仅组合工具的 execute 可取得本次入口，派生任务与子工具不继承它。
pub fn current() -> Option<Arc<dyn ChildToolHost>> {
    HOST.try_with(Arc::clone).ok()
}

pub(crate) async fn scope<F: Future>(host: Arc<dyn ChildToolHost>, work: F) -> F::Output {
    HOST.scope(host, work).await
}

type Active = HashMap<String, (Principal, CancellationToken)>;
static ACTIVE: LazyLock<Mutex<Active>> = LazyLock::new(Default::default);

/// 终止该主体所有在途组合，包括已交付而待回传的执行；不撤销已持久交接的子任务。
pub fn cancel_principal(principal: &Principal) {
    for (owner, token) in ACTIVE.lock().values() {
        if owner == principal {
            token.cancel();
        }
    }
}

struct View {
    tools: BTreeMap<String, String>,
    request_id: String,
}

pub(crate) struct Plan {
    view: Arc<View>,
    registry: PlatformToolRegistry,
    platform: HashMap<String, ToolId>,
    context: ToolExecutionContext,
    project: String,
    parallel: bool,
}

impl Plan {
    pub(crate) fn new(
        request: &AiRequest,
        registry: &PlatformToolRegistry,
        platform: &HashMap<String, ToolId>,
        feedback: Option<&str>,
        session: &SessionContext,
        read_scope: ReadExposureScope,
        generate_scope: GenerateExposureScope,
    ) -> Self {
        let mut tools = BTreeMap::new();
        for spec in request.tools.iter().flatten() {
            if Some(spec.name.as_str()) == feedback {
                continue;
            }
            let identity = match platform.get(&spec.name) {
                Some(id) if registry.is_composite(id) => continue,
                Some(id) => format!("platform:{id}"),
                None => {
                    // 客户端协议没有单独的工具主键；完整声明变化不得沿用旧引用。
                    let digest =
                        Sha256::digest(serde_json::to_vec(spec).expect("JSON tool declaration"));
                    format!(
                        "client:{}",
                        stravia_runtime_contract::protocol::ir::canonical::hash_hex(&digest.into())
                    )
                }
            };
            tools.insert(spec.name.clone(), identity);
        }
        Self {
            view: Arc::new(View {
                tools,
                request_id: session.request_id.clone(),
            }),
            registry: registry.clone(),
            platform: platform.clone(),
            project: session.project_id.clone(),
            parallel: request.parallel_tool_calls != Some(false),
            context: ToolExecutionContext {
                request_id: session.request_id.clone(),
                run_id: session.run_id.clone(),
                tool_call_id: None,
                interaction_id: session.interaction_id.clone(),
                principal: session.principal.clone(),
                read_scope,
                generate_scope,
                cancellation: session.cancellation.clone(),
                progress: None,
            },
        }
    }

    pub(crate) fn with_private_tools(mut self, private: &HashMap<String, ToolId>) -> Self {
        if !private.is_empty() {
            let view = Arc::get_mut(&mut self.view).expect("unshared child plan");
            for (name, id) in private {
                view.tools.insert(name.clone(), format!("platform:{id}"));
            }
        }
        self
    }

    async fn authorized(&self, gateway: &Gateway) -> bool {
        crate::proxy::security::Security::new(gateway.storage.auth())
            .authorize_child(gateway, &self.context.principal, &self.project)
            .await
            .is_ok()
    }
}

fn interrupted() -> PlatformToolError {
    PlatformToolError::new("Tool composition interrupted; external outcome may be unknown")
}

// 只计编码字节，不额外分配一份大载荷。外层传输仍对封装后的整帧做最终校验。
struct Budget(usize);

impl Default for Budget {
    fn default() -> Self {
        Self(stravia_worker_contract::MAX_CONTROL_FRAME_BYTES)
    }
}
impl std::io::Write for Budget {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0 = self
            .0
            .checked_sub(bytes.len())
            .ok_or(std::io::ErrorKind::FileTooLarge)?;
        Ok(bytes.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}
impl Budget {
    fn charge(&mut self, item: &impl serde::Serialize) -> Result<(), PlatformToolError> {
        serde_json::to_writer(self, item).map_err(|_| PlatformToolError::new("payload_too_large"))
    }
}

struct Work {
    calls: std::collections::VecDeque<ChildToolCall>,
    results: Vec<ChildToolResult>,
    budget: Budget,
    progress: Option<Arc<dyn ChildProgress>>,
    reply: oneshot::Sender<Result<Vec<ChildToolResult>, PlatformToolError>>,
}

impl Work {
    async fn notify(&self, start: usize) -> Result<(), PlatformToolError> {
        if let Some(progress) = &self.progress {
            progress.complete(&self.results[start..]).await?;
        }
        Ok(())
    }

    fn push(&mut self, result: ChildToolResult) -> Result<(), PlatformToolError> {
        self.budget.0 = self
            .budget
            .0
            .checked_sub(if self.results.is_empty() { 2 } else { 1 })
            .ok_or_else(|| PlatformToolError::new("payload_too_large"))?;
        self.budget.charge(&result)?;
        self.results.push(result);
        Ok(())
    }
}

struct Host {
    view: Arc<RwLock<Arc<View>>>,
    admission: String,
    conversation: String,
    sent: Mutex<(HashSet<String>, Budget)>,
    result_limit: usize,
    cancellation: CancellationToken,
    work: mpsc::Sender<Work>,
}

#[async_trait::async_trait]
impl ChildToolHost for Host {
    fn request_id(&self) -> String {
        self.view.read().request_id.clone()
    }
    fn admission_id(&self) -> String {
        self.admission.clone()
    }
    fn conversation_id(&self) -> String {
        self.conversation.clone()
    }
    fn tools(&self) -> BTreeMap<String, String> {
        self.view.read().tools.clone()
    }
    async fn call(
        &self,
        calls: Vec<ChildToolCall>,
    ) -> Result<Vec<ChildToolResult>, PlatformToolError> {
        self.submit(calls, None).await
    }
    async fn call_observed(
        &self,
        calls: Vec<ChildToolCall>,
        progress: Arc<dyn ChildProgress>,
    ) -> Result<Vec<ChildToolResult>, PlatformToolError> {
        self.submit(calls, Some(progress)).await
    }
}

impl Host {
    async fn submit(
        &self,
        calls: Vec<ChildToolCall>,
        progress: Option<Arc<dyn ChildProgress>>,
    ) -> Result<Vec<ChildToolResult>, PlatformToolError> {
        Budget(self.result_limit).charge(&calls)?;
        let (reply, result) = oneshot::channel();
        let pending = async {
            let permit = self.work.reserve().await.map_err(|_| interrupted())?;
            {
                let mut sent = self.sent.lock();
                for call in &calls {
                    sent.1.charge(&call.id)?;
                    if call.id.is_empty() || !sent.0.insert(call.id.clone()) {
                        return Err(PlatformToolError::new("Invalid or duplicate child call ID"));
                    }
                }
            }
            permit.send(Work {
                results: Vec::new(),
                budget: Budget(self.result_limit),
                progress,
                calls: calls.into(),
                reply,
            });
            result.await.map_err(|_| interrupted())?
        };
        tokio::select! { biased;
            _ = self.cancellation.cancelled() => Err(interrupted()),
            result = pending => result,
        }
    }
}

fn child_value(value: Value, kind: Option<ToolResultContentKind>) -> Value {
    if kind != Some(ToolResultContentKind::ContentBlocks) {
        return value;
    }
    let Value::Array(mut blocks) = value else {
        return value;
    };
    if let Some(raw) = blocks
        .iter_mut()
        .find(|block| block["type"] == "unknown" && block.get("raw").is_some())
    {
        return raw["raw"].take();
    }
    if !blocks.is_empty()
        && blocks
            .iter()
            .all(|b| b["type"] == "text" && b["text"].is_string())
    {
        return Value::String(blocks.iter().filter_map(|b| b["text"].as_str()).collect());
    }
    Value::Array(blocks)
}
