//! 客户端有损回传上一轮输出时，严格历史只能匹配到更早的节点。只有确认回传的就是某个已提交
//! 节点的回答，会话身份与原子状态才从那个节点继承；拿不准一律沿用严格父节点。
use super::*;
use crate::storage::{
    MemoryStorage, PromptAdmission, SqliteStorage, Storage, pg18::Pg18DomainStore,
};

// 清空所有已创建的准入记录，同时保持截止时间可转换为 PostgreSQL TIMESTAMPTZ。
const PRUNE_ALL_MS: i64 = chrono::DateTime::<chrono::Utc>::MAX_UTC.timestamp_millis();

struct Lab {
    chain: GenerationChain,
    plugins: crate::plugin::PluginStore,
    admissions: Arc<dyn crate::storage::PromptAdmissionStore>,
    /// 原子状态所在的数据库；内存后端没有。
    sql: Option<Sql>,
}

#[derive(Clone)]
enum Sql {
    Sqlite(sqlx::SqlitePool),
    Postgres(sqlx::PgPool),
}

impl Sql {
    fn turns(&self) -> crate::turn_chain::SqlTurnChainStore {
        match self {
            Self::Sqlite(pool) => {
                crate::turn_chain::SqlTurnChainStore::sqlite(pool.clone(), retention())
            }
            Self::Postgres(pool) => {
                crate::turn_chain::SqlTurnChainStore::postgres(pool.clone(), retention())
            }
        }
    }

    async fn execute(&self, sql: &'static str, id: &str) -> u64 {
        macro_rules! execute {
            ($pool:expr) => {{
                let mut tx = $pool.begin_write().await.unwrap();
                let changed = sqlx::query(sql).bind(id).execute(&mut *tx).await.unwrap();
                tx.commit().await.unwrap();
                changed.rows_affected()
            }};
        }
        match self {
            Self::Sqlite(pool) => execute!(pool),
            Self::Postgres(pool) => execute!(pool),
        }
    }

    /// 某次准入留下的全部 checkpoint 的子请求计数。
    async fn fork_counts(&self, admission: &str) -> Vec<i64> {
        macro_rules! counts {
            ($pool:expr) => {
                sqlx::query_scalar("SELECT fork_count FROM vendor_atomic_checkpoints WHERE admission_id=$1 ORDER BY fork_count")
                    .bind(admission)
                    .fetch_all($pool)
                    .await
                    .unwrap()
            };
        }
        match self {
            Self::Sqlite(pool) => counts!(pool),
            Self::Postgres(pool) => counts!(pool),
        }
    }
}

struct Client<'a> {
    lab: &'a Lab,
    owner: Principal,
}

/// 一次已准入请求的可观察身份。
#[derive(Clone, Debug)]
struct Admitted {
    graph_parent: Option<String>,
    admission: PromptAdmission,
    turn_index: u64,
    branched: bool,
    window: VirtualWindow,
    logical_turn: LogicalTurn,
    /// 本轮新输入在执行历史中的起点；历史里展开过引用时没有。
    item_gap: Option<u64>,
}

struct Delivered {
    node: String,
    seen: Admitted,
    /// 客户端实际收到、可原样回传的输出。
    output: Vec<AiItem>,
}

fn retention() -> crate::history_retention::HistoryRetention {
    crate::history_retention::HistoryRetention::for_tests()
}

fn cache() -> crate::runtime_cache::RuntimeCache {
    crate::runtime_cache::RuntimeCache::local(16 * 1024 * 1024)
}

fn lab(storage: &dyn Storage, sql: Sql) -> Lab {
    lab_with(storage, storage.prompt_admissions(), sql)
}

fn lab_with(
    storage: &dyn Storage,
    admissions: Arc<dyn crate::storage::PromptAdmissionStore>,
    sql: Sql,
) -> Lab {
    let plugins = storage.vendor_plugins().clone();
    Lab {
        chain: GenerationChain::from_sql_turn_chain(
            Arc::new(sql.turns()),
            None,
            cache(),
            retention(),
        )
        .with_prompt_admissions(admissions.clone())
        .with_atomic_state(plugins.clone()),
        plugins,
        admissions,
        sql: Some(sql),
    }
}

async fn sqlite_lab() -> Lab {
    let pool = crate::test_support::migrated_sqlite_pool().await.unwrap();
    lab(&SqliteStorage::from_pool(pool.clone()), Sql::Sqlite(pool))
}

/// 与正式内存部署一致：历史仍在进程内 SQLite，准入与原子状态在内存。
async fn memory_lab() -> Lab {
    let pool = crate::test_support::migrated_sqlite_pool().await.unwrap();
    let storage = MemoryStorage::new(vec![], vec![], vec![]);
    storage
        .vendor_plugins()
        .attach_atomic_history_pool(pool.clone(), storage.prompt_admissions().as_ref())
        .await
        .unwrap();
    Lab {
        sql: None,
        ..lab(&storage, Sql::Sqlite(pool))
    }
}

fn tool_call(id: &str, name: &str, arguments: &str) -> ToolCall {
    ToolCall {
        id: id.into(),
        name: name.into(),
        arguments: arguments.into(),
        format: Default::default(),
    }
}

fn answer(turn: usize) -> AiResponse {
    let mut response = AiResponse::new(format!("upstream-{turn}"), "model");
    response.items.push(AiItem::reasoning(
        vec![format!("summary of turn {turn}")],
        Vec::new(),
        Some(format!("cipher-{turn}")),
    ));
    response.push_tool_call(tool_call(
        &format!("call-{turn}"),
        "read",
        &format!("{{\"turn\":{turn}}}"),
    ));
    response
}

/// 推理、正文加两个并行工具调用。
fn mixed_answer() -> AiResponse {
    let mut response = AiResponse::new("upstream-mixed", "model");
    response.items.push(AiItem::reasoning(
        vec!["plan both reads".into()],
        Vec::new(),
        Some("cipher-mixed".into()),
    ));
    response.push_output_text("I will read both files.");
    response.push_tool_call(tool_call("call-a", "read", r#"{"path":"a"}"#));
    response.push_tool_call(tool_call("call-b", "read", r#"{"path":"b"}"#));
    response
}

/// 推理加一段文本。
fn text_answer(text: &str) -> AiResponse {
    let mut response = AiResponse::new("upstream-text", "model");
    response.items.push(AiItem::reasoning(
        vec!["plan".into()],
        Vec::new(),
        Some("cipher-text".into()),
    ));
    response.push_output_text(text);
    response
}

/// 在 `answer` 之前再加若干段推理，只影响节点的总长度。
fn answer_after_reasoning(turn: usize, steps: usize) -> AiResponse {
    let mut response = answer(turn);
    for step in 0..steps {
        response.items.insert(
            0,
            AiItem::reasoning(vec![format!("step {step}")], Vec::new(), None),
        );
    }
    response
}

fn tool_output(turn: usize, text: &str) -> AiItem {
    AiItem::function_call_output(format!("call-{turn}"), serde_json::json!(text))
}

/// 第三方网关常见的有损回传：推理密文、摘要与交付 ID 丢失，工具调用保留。
fn lossy(output: &[AiItem]) -> Vec<AiItem> {
    let mut dropped = false;
    let items = output
        .iter()
        .cloned()
        .map(|mut item| {
            item.meta = None;
            if let MessageContent::Blocks(blocks) = &mut item.content {
                for block in blocks {
                    if let ContentBlock::Reasoning {
                        summary,
                        encrypted_content,
                        ..
                    } = block
                    {
                        summary.clear();
                        dropped |= encrypted_content.take().is_some();
                    }
                }
            }
            item
        })
        .collect();
    assert!(dropped, "fixture must actually lose the protected payload");
    items
}

/// 部分客户端根本不回传推理；推理与正文同在一项时只留下其余内容。
fn without_reasoning(output: &[AiItem]) -> Vec<AiItem> {
    let mut dropped = false;
    let items = output
        .iter()
        .cloned()
        .filter_map(|mut item| {
            item.meta = None;
            if let MessageContent::Blocks(blocks) = &mut item.content {
                let before = blocks.len();
                blocks.retain(|block| {
                    !matches!(
                        block,
                        ContentBlock::Reasoning { .. } | ContentBlock::Thinking { .. }
                    )
                });
                dropped |= blocks.len() < before;
                if blocks.is_empty() && item.tool_calls.is_none() {
                    return None;
                }
            }
            Some(item)
        })
        .collect();
    assert!(dropped, "fixture must actually lose the reasoning");
    items
}

fn joined(parts: &[&[AiItem]]) -> Vec<AiItem> {
    parts.concat()
}

impl Lab {
    fn client(&self, owner: &str) -> Client<'_> {
        Client {
            lab: self,
            owner: principal(owner),
        }
    }
}

impl Client<'_> {
    async fn admit(&self, request: AiRequest) -> (GenerationChainWrite, Admitted) {
        let mut write = self
            .lab
            .chain
            .begin(self.owner.clone(), request)
            .await
            .unwrap();
        write.admit_user_prompt().await.unwrap();
        let seen = self.observe(&write).await;
        (write, seen)
    }

    async fn observe(&self, write: &GenerationChainWrite) -> Admitted {
        let cursor = self
            .lab
            .plugins
            .register_model_turn(
                &write.atomic_conversation_context().unwrap(),
                write.id(),
                "provider",
                None,
            )
            .await
            .unwrap();
        Admitted {
            graph_parent: write.parent_id().map(str::to_owned),
            admission: write.prompt_admission.clone().unwrap(),
            turn_index: cursor.index,
            branched: cursor.lineage_branched,
            window: write.virtual_window().unwrap(),
            logical_turn: write.logical_turn().unwrap(),
            item_gap: write
                .history_boundary_candidate()
                .map(|boundary| boundary.source_item_gap),
        }
    }

    async fn deliver(&self, history: Vec<AiItem>, turn: usize) -> Delivered {
        let (write, seen) = self.admit(responses_request(history)).await;
        self.commit(write, seen, turn).await
    }

    async fn commit(&self, write: GenerationChainWrite, seen: Admitted, turn: usize) -> Delivered {
        self.commit_response(write, seen, answer(turn)).await
    }

    async fn commit_response(
        &self,
        mut write: GenerationChainWrite,
        seen: Admitted,
        mut response: AiResponse,
    ) -> Delivered {
        assert!(write.stage(&mut response, &generation_source(), None));
        write.persist().await.unwrap();
        let node = write.id().to_owned();
        let stored = self
            .lab
            .chain
            .store
            .materialize_generation(&self.owner, &TurnNodeId::new(&node))
            .await
            .unwrap();
        let split = stored.client_items.len() - stored.last_client_output_len;
        Delivered {
            node,
            seen,
            output: owned_items(&stored.client_items[split..]),
        }
    }

    /// 请求 1 原样回传、请求 2 已准入但还没有回答。
    async fn second_admitted(&self) -> (Delivered, GenerationChainWrite, Admitted, Vec<AiItem>) {
        let first_input = vec![user_message("inspect the repository")];
        let first = self.deliver(first_input.clone(), 1).await;
        let second_input = joined(&[&first_input, &first.output, &[tool_output(1, "one")]]);
        let (write, seen) = self.admit(responses_request(second_input.clone())).await;
        (first, write, seen, second_input)
    }

    /// 请求 1 原样回传、请求 2 已交付：返回两轮结果与「请求 2 的输入」。
    async fn two_turns(&self) -> (Delivered, Delivered, Vec<AiItem>) {
        self.two_turns_answering(answer(2)).await
    }

    async fn two_turns_answering(
        &self,
        response: AiResponse,
    ) -> (Delivered, Delivered, Vec<AiItem>) {
        let (first, write, seen, second_input) = self.second_admitted().await;
        let second = self.commit_response(write, seen, response).await;
        assert_eq!(second.seen.graph_parent.as_deref(), Some(&*first.node));
        assert!(!second.seen.branched);
        (first, second, second_input)
    }

    /// 推进一次开始请求，直到它确实在等 `delivered` 的节点提交；丢弃返回值即取消。
    async fn begin_until_waiting(
        &self,
        history: Vec<AiItem>,
        delivered: &GenerationChainWrite,
    ) -> PendingBegin<'_> {
        let fence = delivered.commit_fence.clone().unwrap();
        let mut begin: PendingBegin<'_> = Box::pin(
            self.lab
                .chain
                .begin(self.owner.clone(), responses_request(history)),
        );
        loop {
            assert!(
                futures::poll!(&mut begin).is_pending(),
                "the continuation must wait for the delivered generation to commit"
            );
            if fence.waiters() > 0 {
                return begin;
            }
            tokio::time::sleep(std::time::Duration::from_millis(1)).await;
        }
    }

    /// 开始请求，并确认它没有等待 `pending` 的提交。
    async fn begin_without_waiting(
        &self,
        request: AiRequest,
        pending: &GenerationChainWrite,
    ) -> GenerationChainWrite {
        let fence = pending.commit_fence.clone().unwrap();
        let mut begin: PendingBegin<'_> =
            Box::pin(self.lab.chain.begin(self.owner.clone(), request));
        loop {
            if let std::task::Poll::Ready(write) = futures::poll!(&mut begin) {
                return write.unwrap();
            }
            assert_eq!(
                fence.waiters(),
                0,
                "an unrelated commit must not delay this"
            );
            tokio::time::sleep(std::time::Duration::from_millis(1)).await;
        }
    }
}

type PendingBegin<'a> =
    std::pin::Pin<Box<dyn Future<Output = Result<GenerationChainWrite, BeginError>> + 'a>>;

/// 请求 2 的输入、客户端回传的回答，再加本轮工具结果。
fn replay(input: &[AiItem], output: &[AiItem], result: &str) -> Vec<AiItem> {
    joined(&[input, output, &[tool_output(2, result)]])
}

/// 工具续接不产生新用户输入：除准入自身外，会话、用户轮与窗口都延续 `source`。
fn assert_continues(next: &Admitted, source: &Admitted) {
    assert_eq!(
        (next.admission.parent_id.as_deref(), next.branched),
        (Some(&*source.admission.id), false),
        "(admission parent, branched)"
    );
    assert_eq!(next.turn_index, source.turn_index + 1);
    assert_same_turn(next, source);
}

fn assert_same_turn(next: &Admitted, source: &Admitted) {
    assert_eq!(next.window, source.window);
    assert_eq!(next.logical_turn, source.logical_turn);
    for (next, source) in [
        (
            &next.admission.conversation_id,
            &source.admission.conversation_id,
        ),
        (
            next.admission.user_prompt_id.as_ref().unwrap(),
            source.admission.user_prompt_id.as_ref().unwrap(),
        ),
    ] {
        assert_eq!(next, source);
    }
    assert_eq!(next.admission.ordinal, source.admission.ordinal);
    assert_eq!(
        next.admission.user_turn_index,
        source.admission.user_turn_index
    );
}

/// 保持严格节点的既有行为：从 `first` 的 checkpoint 接出第二个子请求。
fn assert_falls_back(next: &Admitted, first: &Delivered) {
    assert_eq!(next.graph_parent.as_deref(), Some(&*first.node));
    assert_eq!(
        next.admission.parent_id.as_deref(),
        Some(&*first.seen.admission.id)
    );
    assert!(next.branched);
    assert_eq!(next.turn_index, first.seen.turn_index + 1);
}

async fn leading_developer_survives_full_and_lossy_replay(lab: &Lab) {
    for omit in [false, true] {
        let client = lab.client(if omit {
            "developer-lossy"
        } else {
            "developer-full"
        });
        let mut history = vec![
            AiItem {
                role: Role::Developer,
                ..user_message("d")
            },
            user_message("u"),
        ];
        let first = client.deliver(history.clone(), 1).await;
        history.extend(first.output);
        history.push(tool_output(1, "1"));
        let second = client.deliver(history.clone(), 2).await;
        assert_eq!(second.seen.graph_parent.as_ref(), Some(&first.node));
        history.extend(if omit {
            lossy(&second.output)
        } else {
            second.output
        });
        history.push(tool_output(2, "2"));
        let third = client.deliver(history, 3).await;
        assert_eq!(
            third.seen.graph_parent.as_ref(),
            Some(if omit { &first.node } else { &second.node })
        );
        assert_continues(&third.seen, &second.seen);
    }
}

async fn one_lossy_round_follows_nearest_admission(lab: &Lab) {
    let client = lab.client("one-lossy-round");
    let (first, second, second_input) = client.two_turns().await;
    let mut history = joined(&[
        &second_input,
        &lossy(&second.output),
        &[tool_output(2, "two")],
    ]);
    let third = client.deliver(history.clone(), 3).await;
    // 历史图仍以客户端实际提交的内容为准，只有严格匹配的节点能当父节点。
    assert_eq!(third.seen.graph_parent.as_deref(), Some(&*first.node));
    assert_continues(&third.seen, &second.seen);
    // 回答已经核对为请求 2 的输出，本轮新输入与原样回传一样从它之后起算。
    assert_eq!(
        third.seen.item_gap,
        Some((second_input.len() + second.output.len()) as u64)
    );

    history.extend(third.output.clone());
    history.push(tool_output(3, "three"));
    let fourth = client.deliver(history.clone(), 4).await;
    assert_eq!(fourth.seen.graph_parent.as_deref(), Some(&*third.node));
    assert_continues(&fourth.seen, &third.seen);

    // 同一段历史里再次有损，仍以最近的准入为准。
    history.extend(lossy(&fourth.output));
    history.push(tool_output(4, "four"));
    let fifth = client.deliver(history, 5).await;
    assert_eq!(fifth.seen.graph_parent.as_deref(), Some(&*third.node));
    assert_continues(&fifth.seen, &fourth.seen);
}

async fn every_lossy_round_is_linear(lab: &Lab) {
    let client = lab.client("every-lossy-round");
    let mut history = vec![user_message("inspect the repository")];
    let mut previous = client.deliver(history.clone(), 1).await;
    for turn in 2..=4 {
        history.extend(lossy(&previous.output));
        history.push(tool_output(turn - 1, "next"));
        let next = client.deliver(history.clone(), turn).await;
        assert_eq!(next.seen.graph_parent, None);
        assert_continues(&next.seen, &previous.seen);
        previous = next;
    }
}

async fn second_continuation_from_lossy_point_is_branched(lab: &Lab) {
    // 两个续聊都有损；或其中一个原样回传。任何顺序都记在请求 2 的同一个 checkpoint 上。
    for (name, first_is_lossy, second_is_lossy) in [
        ("lossy-lossy", true, true),
        ("exact-lossy", false, true),
        ("lossy-exact", true, false),
    ] {
        let client = lab.client(name);
        let (_, second, second_input) = client.two_turns().await;
        let replay = |is_lossy: bool, result: &str| {
            let output = if is_lossy {
                lossy(&second.output)
            } else {
                second.output.clone()
            };
            joined(&[&second_input, &output, &[tool_output(2, result)]])
        };
        let left = client.deliver(replay(first_is_lossy, "left"), 3).await;
        assert_continues(&left.seen, &second.seen);
        let right = client.deliver(replay(second_is_lossy, "right"), 4).await;
        assert!(right.seen.branched, "{name}");
        assert_eq!(
            right.seen.admission.parent_id.as_deref(),
            Some(&*second.seen.admission.id),
            "{name}"
        );
        assert_eq!(right.seen.turn_index, second.seen.turn_index + 1);
        assert_same_turn(&right.seen, &second.seen);
        let third = client.deliver(replay(true, "third"), 5).await;
        assert!(third.seen.branched, "{name}");
        if let Some(sql) = &lab.sql {
            assert_eq!(
                sql.fork_counts(&second.seen.admission.id).await,
                match sql {
                    Sql::Postgres(_) => [2], // PG18 的父行在首次分叉后饱和。
                    Sql::Sqlite(_) => [3],
                },
                "the third continuation must preserve the committed fork state"
            );
        }
    }
}

async fn rewritten_prompt_is_branched(lab: &Lab) {
    let client = lab.client("rewritten-prompt");
    let first_input = vec![user_message("inspect the repository")];
    let first = client.deliver(first_input.clone(), 1).await;
    let ask = |text: &str| joined(&[&first_input, &first.output, &[user_message(text)]]);
    let second = client.deliver(ask("summarize"), 2).await;
    assert!(!second.seen.branched);
    let fork = client.deliver(ask("compare instead"), 3).await;
    assert_falls_back(&fork.seen, &first);
}

/// 节点与最近准入之间有新用户输入、本轮只带工具结果：用户轮身份必须来自最近准入。
async fn user_prompt_between_node_and_admission_keeps_its_identity(lab: &Lab) {
    let client = lab.client("prompt-between");
    let first_input = vec![user_message("inspect the repository")];
    let first = client.deliver(first_input.clone(), 1).await;
    let second_input = joined(&[
        &first_input,
        &first.output,
        &[tool_output(1, "one"), user_message("now fix it")],
    ]);
    let second = client.deliver(second_input.clone(), 2).await;
    assert_eq!(second.seen.admission.ordinal, 2);
    assert_ne!(second.seen.logical_turn, first.seen.logical_turn);
    let third = client
        .deliver(
            joined(&[
                &second_input,
                &lossy(&second.output),
                &[tool_output(2, "two")],
            ]),
            3,
        )
        .await;
    assert_eq!(third.seen.graph_parent.as_deref(), Some(&*first.node));
    assert_continues(&third.seen, &second.seen);

    // 之后的新用户输入各推进一次；客户端自行补写的问答也算新输入。
    let fourth = client
        .deliver(
            joined(&[
                &second_input,
                &lossy(&second.output),
                &[tool_output(2, "two")],
                &lossy(&third.output),
                &[
                    tool_output(3, "three"),
                    user_message("note"),
                    AiItem::output_text("noted"),
                    user_message("ship it"),
                ],
            ]),
            4,
        )
        .await;
    assert_eq!(
        fourth.seen.admission.parent_id.as_deref(),
        Some(&*third.seen.admission.id)
    );
    assert_eq!(fourth.seen.admission.ordinal, 4);
    assert_eq!(fourth.seen.admission.user_turn_index, Some(4));
    assert_ne!(fourth.seen.logical_turn, third.seen.logical_turn);
    assert!(!fourth.seen.branched);
}

/// 继承的 checkpoint 携带的历史边界必须仍能投影到本次执行历史。
async fn inherited_boundaries_still_project(lab: &Lab) {
    let client = lab.client("boundary-projection");
    let first_input = vec![user_message("inspect the repository")];
    let (first, seen) = client.admit(responses_request(first_input.clone())).await;
    let first_boundary = first.history_boundary_candidate().unwrap();
    let first = client.commit(first, seen, 1).await;
    let second_input = joined(&[&first_input, &first.output, &[tool_output(1, "one")]]);
    let (second, seen) = client.admit(responses_request(second_input.clone())).await;
    let second_boundary = second.history_boundary_candidate().unwrap();
    let second = client.commit(second, seen, 2).await;
    let (third, _) = client
        .admit(responses_request(joined(&[
            &second_input,
            &lossy(&second.output),
            &[tool_output(2, "two")],
        ])))
        .await;
    let current = third.history_boundary_candidate().unwrap();
    let map = project_history_boundaries(
        third.request(),
        &current,
        &[first_boundary, second_boundary],
    )
    .expect("inherited boundaries stay provable");
    assert_eq!(
        map.boundaries
            .iter()
            .map(|boundary| boundary.item_index)
            .collect::<Vec<_>>(),
        [
            0,
            second_input.len() - 1,
            second_input.len() + second.output.len()
        ]
    );
}

/// 推理可以丢密文、改摘要或整项缺失；其余内容必须逐项、按序、完整地出现。
async fn answers_are_compared_apart_from_lost_reasoning(lab: &Lab) {
    type Edit = fn(&mut Vec<AiItem>);
    let edits: [(&str, bool, Edit); 11] = [
        ("cipher-and-summary-lost", true, |_| {}),
        ("reasoning-dropped", true, |output| {
            output.remove(0);
        }),
        ("summary-rewritten", true, |output| {
            output[0] = AiItem::reasoning(
                vec!["rewritten".into()],
                vec![],
                Some("cipher-mixed".into()),
            );
        }),
        ("missing-text", false, |output| {
            output.remove(1);
        }),
        ("missing-call", false, |output| {
            output.remove(3);
        }),
        ("reordered-calls", false, |output| output.swap(2, 3)),
        ("other-call-arguments", false, |output| {
            output[3].function_call_mut().unwrap().arguments = r#"{"path":"c"}"#.into();
        }),
        ("extra-text", false, |output| {
            output.push(AiItem::output_text("Both files are gone."));
        }),
        ("all-replaced", false, |output| {
            *output = vec![AiItem::output_text("I deleted the repository instead.")];
        }),
        // 不能换成别的回答的密文，也不能多出推理。
        ("foreign-cipher", false, |output| {
            output[0] = AiItem::reasoning(vec![], vec![], Some("cipher-of-another-answer".into()));
        }),
        ("extra-reasoning", false, |output| {
            output.insert(1, AiItem::reasoning(vec!["more".into()], vec![], None));
        }),
    ];
    for (name, follows, edit) in edits {
        let client = lab.client(name);
        let (first, second, second_input) = client.two_turns_answering(mixed_answer()).await;
        let mut output = lossy(&second.output);
        assert_eq!(output.len(), 4);
        edit(&mut output);
        let mut history = joined(&[&second_input, &output]);
        for id in ["call-a", "call-b"] {
            history.push(AiItem::function_call_output(id, serde_json::json!("body")));
        }
        eprintln!("replayed answer: {name}");
        let (_, next) = client.admit(responses_request(history)).await;
        if follows {
            assert_eq!(next.graph_parent.as_deref(), Some(&*first.node));
            assert_continues(&next, &second.seen);
            assert_eq!(
                next.item_gap,
                Some((second_input.len() + output.len()) as u64)
            );
        } else {
            assert_falls_back(&next, &first);
        }
    }
}

/// 推理与正文同在一项的协议，按去掉推理后的内容核对。
async fn single_item_answers_are_compared_without_their_reasoning(lab: &Lab) {
    for protocol in [
        OPENAI_COMPATIBLE_CHAT_COMPLETIONS_V1,
        ANTHROPIC_MESSAGES_2023_06_01,
    ] {
        let client = lab.client(protocol.name);
        let request = |history: &[AiItem]| {
            let mut request = AiRequest::new("model", history.to_vec());
            request.meta.source_protocol = Some(protocol);
            request
        };
        let mut history = vec![user_message("inspect the repository")];
        let mut rounds: Vec<Delivered> = Vec::new();
        for turn in 1..=4 {
            let (write, seen) = client.admit(request(&history)).await;
            let mut response = AiResponse::new(format!("upstream-{turn}"), "model");
            response.push_reasoning(
                format!("thinking {turn}"),
                Some(format!("signature-{turn}")),
            );
            response.push_output_text(format!("step {turn}"));
            response.push_tool_call(tool_call(&format!("call-{turn}"), "read", "{}"));
            let round = client.commit_response(write, seen, response).await;
            assert_eq!(round.output.len(), 1, "one assistant item");
            history.extend(if turn == 1 {
                round.output.clone()
            } else {
                without_reasoning(&round.output)
            });
            history.push(tool_output(turn, "next"));
            rounds.push(round);
        }
        for turn in 1..4 {
            assert_continues(&rounds[turn].seen, &rounds[turn - 1].seen);
        }
        assert_eq!(
            rounds[3].seen.graph_parent.as_deref(),
            Some(&*rounds[0].node)
        );
    }
}

/// 同一输入重试过：客户端回传的是哪一次的回答，就从哪一次继承。
async fn retried_input_follows_the_replayed_answer(lab: &Lab) {
    let client = lab.client("retried-input");
    let (_, second, second_input) = client.two_turns().await;
    client.admit(responses_request(second_input.clone())).await;
    let retried = client.deliver(second_input.clone(), 9).await;
    assert!(retried.seen.branched);

    let next = client
        .deliver(replay(&second_input, &lossy(&second.output), "two"), 3)
        .await;
    assert_continues(&next.seen, &second.seen);
    let mut history = joined(&[&second_input, &lossy(&retried.output)]);
    history.push(tool_output(9, "nine"));
    let next = client.deliver(history, 4).await;
    assert_continues(&next.seen, &retried.seen);
}

async fn unproven_continuations_keep_strict_parent(lab: &Lab) {
    // 同一输入得到两次可见内容完全相同的回答：分不清回传的是哪一次。
    let client = lab.client("ambiguous-answer");
    let (first, second, second_input) = client.two_turns().await;
    client.deliver(second_input.clone(), 2).await;
    let next = client
        .deliver(replay(&second_input, &lossy(&second.output), "two"), 3)
        .await;
    assert_falls_back(&next.seen, &first);

    // 显式续接只认指定的父节点。
    let client = lab.client("explicit-parent");
    let (first, second, _) = client.two_turns().await;
    let mut explicit = responses_request(joined(&[
        &[tool_output(1, "one")],
        &lossy(&second.output),
        &[tool_output(2, "two")],
    ]));
    crate::router::stamp_previous_response_id(&mut explicit, &first.node);
    let (_, next) = client.admit(explicit).await;
    assert_falls_back(&next, &first);

    // 历史含压缩项时，被替换的窗口不能由普通前缀证明。
    let client = lab.client("compacted-history");
    let (first, second, second_input) = client.two_turns().await;
    let compaction = stravia_protocol_codec::codec::open_responses::decoder::decode_input_item(
        &serde_json::json!({"type": "compaction", "id": "state", "encrypted_content": "opaque"}),
    )
    .unwrap()
    .unwrap();
    let (_, next) = client
        .admit(responses_request(joined(&[
            &second_input,
            &lossy(&second.output),
            &[compaction, tool_output(2, "two")],
        ])))
        .await;
    assert_falls_back(&next, &first);
}

/// 内联压缩每轮都带控制参数；窗口尚未替换时也保持压缩请求原有的来源证明。
async fn inline_compaction_requests_keep_strict_parent(lab: &Lab) {
    let client = lab.client("inline-compaction");
    let mut history = vec![user_message("inspect the repository")];
    let mut rounds: Vec<Delivered> = Vec::new();
    for turn in 1..=3 {
        let mut request = responses_request(history.clone());
        request.parameters.compaction =
            Some(stravia_runtime_contract::protocol::ir::CompactionControl {
                threshold_tokens: Some(2000),
            });
        assert!(stravia_protocol_codec::codec::compaction::native_compaction_requested(&request));
        let mut write = lab
            .chain
            .begin_native_compaction(client.owner.clone(), request)
            .await
            .unwrap();
        write.admit_user_prompt().await.unwrap();
        let seen = client.observe(&write).await;
        let round = client.commit(write, seen, turn).await;
        history.extend(if turn == 1 {
            round.output.clone()
        } else {
            lossy(&round.output)
        });
        history.push(tool_output(turn, "next"));
        rounds.push(round);
    }
    assert_falls_back(&rounds[2].seen, &rounds[0]);
}

/// 另一个 Principal 的同一段历史不提供任何证明，只沿用自己的严格父节点。
async fn other_principals_never_share_state(lab: &Lab) {
    let owner = lab.client("nearer-owner");
    let (_, second, second_input) = owner.two_turns().await;
    let history = replay(&second_input, &lossy(&second.output), "two");

    let neighbor = lab.client("nearer-neighbor");
    let own = neighbor
        .deliver(vec![user_message("inspect the repository")], 1)
        .await;
    let (_, seen) = neighbor.admit(responses_request(history.clone())).await;
    assert_eq!(seen.graph_parent.as_deref(), Some(&*own.node));
    assert_continues(&seen, &own.seen);

    // 归属方自己的续聊不受影响，仍是请求 2 的第一个子请求。
    let next = owner.deliver(history, 3).await;
    assert_continues(&next.seen, &second.seen);
}

/// 最近一次续聊没有得到回答：原样重发或追加新消息，都从最后收到的回答接出，算它的又一个子请求。
async fn unanswered_continuation_forks_from_the_last_answer(lab: &Lab) {
    let client = lab.client("unanswered-continuation");
    let (first, second, second_input) = client.two_turns().await;
    let mut history = replay(&second_input, &lossy(&second.output), "two");
    let (_, sent) = client.admit(responses_request(history.clone())).await;
    assert_continues(&sent, &second.seen);
    let (_, resent) = client.admit(responses_request(history.clone())).await;
    assert_same_turn(&resent, &second.seen);
    history.push(user_message("try another way"));
    let (_, extended) = client.admit(responses_request(history)).await;
    assert_eq!(
        extended.admission.ordinal,
        second.seen.admission.ordinal + 1
    );
    for next in [resent, extended] {
        assert_eq!(next.graph_parent.as_deref(), Some(&*first.node));
        assert_eq!(
            next.admission.parent_id.as_deref(),
            Some(&*second.seen.admission.id)
        );
        assert!(next.branched);
    }
}

/// 并发的首次续聊里恰好一个线性。
async fn concurrent_continuations_never_share_one_session(lab: &Lab) {
    let client = lab.client("concurrent-continuations");
    let (_, second, second_input) = client.two_turns().await;
    let output = lossy(&second.output);
    let begin = |result: &str| {
        lab.chain.begin(
            client.owner.clone(),
            responses_request(replay(&second_input, &output, result)),
        )
    };
    let (left, right) = tokio::join!(begin("left"), begin("right"));
    let (mut left, mut right) = (left.unwrap(), right.unwrap());
    let (left_admitted, right_admitted) =
        tokio::join!(left.admit_user_prompt(), right.admit_user_prompt());
    left_admitted.unwrap();
    right_admitted.unwrap();
    let seen = [client.observe(&left).await, client.observe(&right).await];
    assert_eq!(seen.iter().filter(|seen| !seen.branched).count(), 1);
    for seen in &seen {
        assert_eq!(
            seen.admission.parent_id.as_deref(),
            Some(&*second.seen.admission.id)
        );
    }
}

/// 请求 2 还没有回答时无从核对。节点在交付之后才提交：紧接着到达的有损续聊等它提交，再沿用
/// 它的 checkpoint。
async fn continuation_waits_for_the_delivered_commit(lab: &Lab) {
    let client = lab.client("commit-in-flight");
    let (first, mut second, second_seen, second_input) = client.second_admitted().await;
    let output = lossy(&answer(2).items);
    let (_, early) = client
        .admit(responses_request(replay(&second_input, &output, "early")))
        .await;
    assert_falls_back(&early, &first);

    assert!(second.stage(&mut answer(2), &generation_source(), None));
    let waiting = client
        .begin_until_waiting(replay(&second_input, &output, "left"), &second)
        .await;
    second.persist().await.unwrap();
    let mut third = waiting.await.unwrap();
    third.admit_user_prompt().await.unwrap();
    assert_continues(&client.observe(&third).await, &second_seen);
}

/// 等待期间记录被清理、随后交付又被撤回：请求照常完成，沿用严格父节点。
async fn sweep_while_waiting_never_fails_the_request(lab: &Lab) {
    let client = lab.client("swept-while-waiting");
    let (first, mut second, _, second_input) = client.second_admitted().await;
    assert!(second.stage(&mut answer(2), &generation_source(), None));
    let waiting = client
        .begin_until_waiting(
            replay(&second_input, &lossy(&answer(2).items), "left"),
            &second,
        )
        .await;
    lab.admissions.prune_before(PRUNE_ALL_MS).await.unwrap();
    drop(second);
    let mut third = waiting.await.unwrap();
    third.admit_user_prompt().await.unwrap();
    let third = client.observe(&third).await;
    assert_eq!(third.graph_parent.as_deref(), Some(&*first.node));
    assert!(third.branched);
    assert_same_turn(&third, &first.seen);
}

/// 等待提交时不占用历史锁，请求取消后立即放弃等待。
async fn waiting_holds_no_lock_and_ends_with_the_request(lab: &Lab) {
    let client = lab.client("cancelled-wait");
    let (_, mut second, second_seen, second_input) = client.second_admitted().await;
    assert!(second.stage(&mut answer(2), &generation_source(), None));
    let output = lossy(&answer(2).items);
    let waiting = client
        .begin_until_waiting(replay(&second_input, &output, "left"), &second)
        .await;
    if let Some(lock) = lab.admissions.memory_history_lock() {
        assert!(lock.try_write().is_ok(), "clearing history must not wait");
    }
    drop(waiting);
    assert_eq!(second.commit_fence.as_ref().unwrap().waiters(), 0);
    second.persist().await.unwrap();
    // 被取消的请求没有留下子请求计数。
    let next = client
        .deliver(replay(&second_input, &output, "left"), 3)
        .await;
    assert_continues(&next.seen, &second_seen);
}

/// 查到节点之后、写入之前它的 checkpoint 被回收：撤销继承，完整地按严格父节点重算。
async fn state_swept_before_admission_falls_back_to_strict_parent(lab: &Lab) {
    let sql = lab.sql.as_ref().unwrap();
    let client = lab.client("swept-checkpoint");
    let (first, second, second_input) = client.two_turns().await;
    let mut third = lab
        .chain
        .begin(
            client.owner.clone(),
            responses_request(replay(&second_input, &lossy(&second.output), "two")),
        )
        .await
        .unwrap();
    let removed = sql
        .execute(
            "DELETE FROM vendor_atomic_checkpoints WHERE admission_id=$1",
            &second.seen.admission.id,
        )
        .await;
    assert_eq!(removed, 1);
    third.admit_user_prompt().await.unwrap();
    let seen = client.observe(&third).await;
    assert_falls_back(&seen, &first);
    assert_same_turn(&seen, &first.seen);
    // 重算后的请求照常提交，后续原样续聊保持线性。
    let third = client.commit(third, seen, 3).await;
    let mut history = replay(&second_input, &lossy(&second.output), "two");
    history.extend(third.output.clone());
    history.push(tool_output(3, "three"));
    let fourth = client.deliver(history, 4).await;
    assert_continues(&fourth.seen, &third.seen);
}

/// 准入记录过期但节点仍在：与原样回传一致，由节点自带的不可变证明继承。
async fn swept_admission_is_reanchored_by_its_node(lab: &Lab) {
    let client = lab.client("swept-admission");
    let (first, second, second_input) = client.two_turns().await;
    lab.admissions.prune_before(PRUNE_ALL_MS).await.unwrap();
    let next = client
        .deliver(replay(&second_input, &lossy(&second.output), "two"), 3)
        .await;
    assert_eq!(next.seen.graph_parent.as_deref(), Some(&*first.node));
    assert_eq!(next.seen.admission.parent_id, None);
    assert!(!next.seen.branched);
    assert_eq!(next.seen.turn_index, second.seen.turn_index + 1);
    assert_same_turn(&next.seen, &second.seen);
}

/// 未展开的引用占位项；它与空的用户消息有相同的规范化内容。
fn item_reference(id: &str) -> AiItem {
    AiItem {
        meta: Some(
            stravia_runtime_contract::protocol::ir::AiItemMetadata::boxed(
                serde_json::json!({"__open_responses_item_reference": id}),
            ),
        ),
        ..user_message("")
    }
}

/// 引用在执行前才展开，占位项看不出实际内容：两侧任何一处出现引用都不采用。
async fn item_references_keep_strict_parent(lab: &Lab) {
    let client = lab.client("item-references");
    let (write, seen) = client
        .admit(responses_request(vec![user_message("other topic")]))
        .await;
    // 交付 ID 由响应 ID 派生，引用要能找回这个节点。
    let mut response = AiResponse::new(write.id().to_owned(), "model");
    response.push_output_text("choose blue");
    let saved = client.commit_response(write, seen, response).await;
    let reference = item_reference(saved.output[0].id_ref().unwrap());

    // 回答之后以引用补了一条助手消息。
    let (first, second, second_input) = client.two_turns().await;
    let mut output = lossy(&second.output);
    output.push(reference.clone());
    let (write, next) = client
        .admit(responses_request(replay(&second_input, &output, "two")))
        .await;
    assert!(
        write
            .request()
            .items
            .iter()
            .any(|item| item.role == Role::Assistant && item.content.to_text() == "choose blue")
    );
    assert_falls_back(&next, &first);

    // 请求 2 的输入带引用，回传时换成规范化内容相同的空消息。
    let first_input = vec![user_message("pick a color")];
    let first = client.deliver(first_input.clone(), 1).await;
    let input = |choice: AiItem| {
        joined(&[
            &first_input,
            &first.output,
            &[tool_output(1, "one"), choice, user_message("apply it")],
        ])
    };
    let second = client.deliver(input(reference), 2).await;
    assert!(!second.seen.branched);
    let history = replay(&input(user_message("")), &lossy(&second.output), "two");
    let (_, next) = client.admit(responses_request(history)).await;
    assert_falls_back(&next, &first);
}

/// 去掉推理后仍有别的语义（角色、扩展字段、附件）的项必须核对，不能随推理一起略过。
async fn reasoning_items_with_other_semantics_keep_strict_parent(lab: &Lab) {
    let extension = ProtocolTransform::global()
        .bind(
            OPEN_RESPONSES_2026_04_24,
            OPENAI_COMPATIBLE_CHAT_COMPLETIONS_V1,
        )
        .unwrap()
        .decode_request(serde_json::json!({"model": "model", "input": [
            {"type": "reasoning", "summary": [], "custom_field": {"text": "other payload"}}
        ]}))
        .unwrap()
        .items
        .remove(0);
    let mut attachment = AiItem::reasoning(Vec::new(), Vec::new(), None);
    attachment.meta = Some(
        stravia_runtime_contract::protocol::ir::AiItemMetadata::boxed(
            serde_json::json!({"__stravia_artifact_references": [{"id": "other-document"}]}),
        ),
    );
    let user = AiItem {
        role: Role::User,
        content: MessageContent::Blocks(vec![ContentBlock::Thinking {
            thinking: "user input".into(),
            signature: None,
        }]),
        ..AiItem::output_text("")
    };
    for (name, item) in [
        ("extension-field", extension),
        ("attachment", attachment),
        ("user-role", user),
    ] {
        let client = lab.client(name);
        let (first, second, second_input) = client.two_turns().await;
        let mut output = lossy(&second.output);
        assert!(!items_equal(
            std::slice::from_ref(&item),
            std::slice::from_ref(&output[0])
        ));
        output[0] = item;
        eprintln!("reasoning item: {name}");
        let next = client
            .deliver(replay(&second_input, &output, "two"), 3)
            .await;
        assert_falls_back(&next.seen, &first);
    }
}

/// 已经严格命中节点的请求，不等内容相近的待提交兄弟；没有严格父节点的请求也不等。
async fn only_lossy_replays_of_a_child_wait_for_its_commit(lab: &Lab) {
    let client = lab.client("exact-match");
    let mut delivered = AiResponse::new("upstream-2", "model");
    delivered.push_output_text("OK");
    let (_, exact, second_input) = client.two_turns_answering(delivered).await;
    let (mut sibling, _) = client.admit(responses_request(second_input.clone())).await;
    assert!(sibling.stage(&mut text_answer("OK"), &generation_source(), None));
    // 不带交付 ID，只能按内容发现。
    let request = responses_request(joined(&[
        &second_input,
        &[AiItem::output_text("OK"), user_message("go on")],
    ]));
    let next = client.begin_without_waiting(request, &sibling).await;
    assert_eq!(next.parent_id(), Some(&*exact.node));

    let client = lab.client("no-strict-parent");
    let input = vec![user_message("inspect the repository")];
    let (mut pending, _) = client.admit(responses_request(input.clone())).await;
    let mut staged = answer(2);
    assert!(pending.stage(&mut staged, &generation_source(), None));
    let request = responses_request(replay(&input, &lossy(&staged.items), "two"));
    let next = client.begin_without_waiting(request, &pending).await;
    assert_eq!(next.parent_id(), None);
}

fn gemini(contents: &[serde_json::Value]) -> AiRequest {
    stravia_protocol_codec::codec::google::gemini::decoder::GoogleDecoder
        .decode_with_model(serde_json::json!({"contents": contents}), "model", true)
        .unwrap()
}

/// Gemini 的同一段思考可以合并或拆开回传，入库后内容相同：两种写法的节点一视同仁。
async fn split_thoughts_do_not_hide_a_child(lab: &Lab) {
    let text =
        |role: &str, text: &str| serde_json::json!({"role": role, "parts": [{"text": text}]});
    let thought = |text: &str| serde_json::json!({"text": text, "thought": true});
    let [merged, split] = [
        vec![thought("first second")],
        vec![thought("first "), thought("second")],
    ]
    .map(|mut parts| {
        parts.push(serde_json::json!({"text": "ready"}));
        serde_json::json!({"role": "model", "parts": parts})
    });
    for (name, tail, other_answer) in [
        // 同一输入得到相同的回答：分不清回传的是哪一次。
        ("same-input", vec![], "OK"),
        // 拆开的那个输入更长、回答对不上：不能改用输入较短的节点。
        (
            "longer-input",
            vec![text("model", "OK"), text("user", "more")],
            "another answer",
        ),
    ] {
        let client = lab.client(name);
        let input = |thoughts: &serde_json::Value, tail: &[serde_json::Value]| {
            let mut contents = vec![text("user", "question")];
            contents.extend([thoughts.clone(), text("user", "continue")]);
            contents.extend_from_slice(tail);
            contents
        };
        let (write, seen) = client.admit(gemini(&input(&merged, &[])[..1])).await;
        let mut response = AiResponse::new("upstream-1", "model");
        response.items = vec![
            AiItem::thinking("first second", None),
            AiItem::output_text("ready"),
        ];
        let first = client.commit_response(write, seen, response).await;
        let mut digests = Vec::new();
        for (contents, answer) in [
            (input(&merged, &[]), "OK"),
            (input(&split, &tail), other_answer),
        ] {
            let (write, seen) = client.admit(gemini(&contents)).await;
            assert_eq!(seen.graph_parent.as_deref(), Some(&*first.node), "{name}");
            digests.push(seen.admission.prefix_digest.clone());
            client
                .commit_response(write, seen, text_answer(answer))
                .await;
        }
        assert_ne!(
            digests[0], digests[1],
            "the admitted inputs were written differently"
        );
        let mut contents = input(&merged, &tail);
        contents.extend([text("model", "OK"), text("user", "next")]);
        let (_, next) = client.admit(gemini(&contents)).await;
        eprintln!("split thoughts: {name}");
        assert_falls_back(&next, &first);
    }
}

/// 同一段工具历史分别经 Gemini 与 Responses 提交：调用 ID 写法不同，入库后内容相同，仍分不清。
async fn tool_calls_from_another_protocol_do_not_hide_a_child(lab: &Lab) {
    use serde_json::json;
    let client = lab.client("mixed-protocols");
    let contents = [
        json!({"role": "user", "parts": [{"text": "read a file"}]}),
        json!({"role": "model", "parts": [{"functionCall": {"id": "raw_1", "name": "read", "args": {"file": "a"}}}]}),
        json!({"role": "user", "parts": [{"functionResponse": {"id": "raw_1", "name": "read", "response": {"result": "done"}}}]}),
    ];
    let (write, seen) = client.admit(gemini(&contents[..1])).await;
    let mut response = AiResponse::new("upstream-1", "model");
    response.push_tool_call(tool_call("raw_1", "read", r#"{"file":"a"}"#));
    let first = client.commit_response(write, seen, response).await;
    let native = gemini(&contents);
    let input = canonical_client_history_request(&native).items.clone();
    assert!(!items_equal(&native.items, &input));
    for request in [responses_request(input.clone()), native] {
        let (write, seen) = client.admit(request).await;
        assert_eq!(seen.graph_parent.as_deref(), Some(&*first.node));
        client.commit_response(write, seen, text_answer("OK")).await;
    }
    let history = joined(&[&input, &[AiItem::output_text("OK"), user_message("next")]]);
    let (_, next) = client.admit(responses_request(history)).await;
    assert_falls_back(&next, &first);
}

/// 每个场景在 SQLite 与内存后端各成一条测试，PostgreSQL 依次运行全部；`sql` 组要直接改库。
/// 场景单独装箱：未优化的构建里全部内联会撑爆测试线程的栈。
macro_rules! scenarios {
    (sql: [$($sql:ident),+ $(,)?], all: [$($scenario:ident),+ $(,)?]) => {
        mod sqlite {
            $(#[tokio::test]
            async fn $sql() {
                super::$sql(&super::sqlite_lab().await).await;
            })+
            $(#[tokio::test]
            async fn $scenario() {
                super::$scenario(&super::sqlite_lab().await).await;
            })+
        }
        mod memory {
            $(#[tokio::test]
            async fn $scenario() {
                super::$scenario(&super::memory_lab().await).await;
            })+
        }
        async fn every_scenario(lab: &Lab) {
            $(Box::pin($sql(lab)).await;)+
            $(Box::pin($scenario(lab)).await;)+
        }
    };
}

scenarios!(
    sql: [state_swept_before_admission_falls_back_to_strict_parent],
    all: [
        leading_developer_survives_full_and_lossy_replay,
        one_lossy_round_follows_nearest_admission,
        every_lossy_round_is_linear,
        second_continuation_from_lossy_point_is_branched,
        rewritten_prompt_is_branched,
        user_prompt_between_node_and_admission_keeps_its_identity,
        inherited_boundaries_still_project,
        answers_are_compared_apart_from_lost_reasoning,
        single_item_answers_are_compared_without_their_reasoning,
        retried_input_follows_the_replayed_answer,
        unproven_continuations_keep_strict_parent,
        inline_compaction_requests_keep_strict_parent,
        other_principals_never_share_state,
        unanswered_continuation_forks_from_the_last_answer,
        concurrent_continuations_never_share_one_session,
        continuation_waits_for_the_delivered_commit,
        item_references_keep_strict_parent,
        reasoning_items_with_other_semantics_keep_strict_parent,
        split_thoughts_do_not_hide_a_child,
        tool_calls_from_another_protocol_do_not_hide_a_child,
        only_lossy_replays_of_a_child_wait_for_its_commit,
        sweep_while_waiting_never_fails_the_request,
        waiting_holds_no_lock_and_ends_with_the_request,
        // 清空全部准入记录，必须最后运行。
        swept_admission_is_reanchored_by_its_node,
    ]
);

#[tokio::test]
#[ignore = "requires STRAVIA_TEST_POSTGRES_URL pointing to an isolated test PostgreSQL"]
async fn postgres_follows_the_same_nearest_admission_rules() -> anyhow::Result<()> {
    let url = std::env::var("STRAVIA_TEST_POSTGRES_URL")?;
    let isolated = stravia_core_test_support::Pg18V2TestDb::clone_from_admin_url(&url, &[]).await?;
    let storage = Pg18DomainStore::new(isolated.pool().clone());
    let sql = Sql::Postgres(sqlx::PgPool::from_native(isolated.pool().primary().clone()));
    let lab = lab(&storage, sql.clone());
    every_scenario(&lab).await;
    drop(lab);
    let (lab, admissions) = interrupted(&storage, sql);
    sweep_during_admission(&lab, &admissions).await;
    drop((lab, admissions));
    drop(storage);
    isolated.cleanup().await
}

/// 在准入读取父记录的瞬间插入一次历史清理，之后恢复正常。
struct InterruptedAdmissions {
    shared: bool,
    inner: Arc<dyn crate::storage::PromptAdmissionStore>,
    next: Mutex<Option<Interruption>>,
}

#[derive(Clone, Copy)]
enum Interruption {
    Sweep,
    Clear,
}

#[async_trait]
impl crate::storage::PromptAdmissionStore for InterruptedAdmissions {
    fn shares_sql_database(&self) -> bool {
        self.shared && self.inner.shares_sql_database()
    }
    async fn history_epoch(&self) -> anyhow::Result<i64> {
        self.inner.history_epoch().await
    }
    async fn insert_at_epoch(&self, admission: &PromptAdmission, epoch: i64) -> anyhow::Result<()> {
        self.inner.insert_at_epoch(admission, epoch).await
    }
    async fn get(&self, principal: &str, id: &str) -> anyhow::Result<Option<PromptAdmission>> {
        let found = self.inner.get(principal, id).await?;
        let next = self.next.lock().take();
        match next {
            Some(Interruption::Sweep) => {
                self.inner.prune_before(PRUNE_ALL_MS).await?;
            }
            Some(Interruption::Clear) => {
                self.inner.clear().await?;
            }
            None => {}
        }
        Ok(found)
    }
    async fn find_prefixes(
        &self,
        principal: &str,
        controls: &str,
        prefixes: &[(i64, String)],
    ) -> anyhow::Result<Vec<PromptAdmission>> {
        self.inner
            .find_prefixes(principal, controls, prefixes)
            .await
    }
    async fn prune_before(&self, cutoff_ms: i64) -> anyhow::Result<u64> {
        self.inner.prune_before(cutoff_ms).await
    }
    async fn purge_principal(&self, principal: &str) -> anyhow::Result<u64> {
        self.inner.purge_principal(principal).await
    }
    async fn clear(&self) -> anyhow::Result<u64> {
        self.inner.clear().await
    }
}

fn interrupted(storage: &dyn Storage, sql: Sql) -> (Lab, Arc<InterruptedAdmissions>) {
    let admissions = Arc::new(InterruptedAdmissions {
        shared: true,
        inner: storage.prompt_admissions(),
        next: Mutex::new(None),
    });
    (lab_with(storage, admissions.clone(), sql), admissions)
}

async fn interrupted_lab() -> (Lab, Arc<InterruptedAdmissions>) {
    let pool = crate::test_support::migrated_sqlite_pool().await.unwrap();
    interrupted(&SqliteStorage::from_pool(pool.clone()), Sql::Sqlite(pool))
}

/// 读到父准入之后、写入之前它被保留期清理：首次写入整体回滚，再按严格父节点重算一次。
async fn sweep_during_admission(lab: &Lab, admissions: &InterruptedAdmissions) {
    let client = lab.client("swept-during-admission");
    let (first, second, second_input) = client.two_turns().await;
    let mut third = lab
        .chain
        .begin(
            client.owner.clone(),
            responses_request(replay(&second_input, &lossy(&second.output), "two")),
        )
        .await
        .unwrap();
    *admissions.next.lock() = Some(Interruption::Sweep);
    third.admit_user_prompt().await.unwrap();
    assert!(admissions.next.lock().is_none());
    let seen = client.observe(&third).await;
    assert!(seen.branched);
    assert_eq!(seen.admission.parent_id, None);
    assert_eq!(seen.turn_index, first.seen.turn_index + 1);
    let sql = lab.sql.as_ref().unwrap();
    // 撤销的那次没有在请求 2 的 checkpoint 上留下子请求。
    assert_eq!(sql.fork_counts(&second.seen.admission.id).await, [0]);
}

#[tokio::test]
async fn replay_diagnostics_only_emit_decisions() {
    #[derive(Clone, Default)]
    struct Capture(Arc<Mutex<Vec<u8>>>);
    impl std::io::Write for Capture {
        fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
            self.0.lock().extend_from_slice(data);
            Ok(data.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let capture = Capture::default();
    let writer = capture.clone();
    let subscriber = tracing_subscriber::fmt()
        .with_writer(move || writer.clone())
        .without_time()
        .with_level(false)
        .with_target(false)
        .with_ansi(false)
        .with_env_filter("off,stravia_core::generation_chain::replay=debug,stravia_core::generation_chain::admission=debug")
        .finish();
    // tracing-core 的单订阅器快路径只看首次触发调用点的线程。并行用例可能
    // 在无订阅器的线程先触发并缓存 never；显式登记空分发器代表这些线程。
    let _other_threads = tracing::Dispatch::new(tracing::subscriber::NoSubscriber::default());
    let _guard = tracing::subscriber::set_default(subscriber);
    let lab = sqlite_lab().await;
    one_lossy_round_follows_nearest_admission(&lab).await;
    unproven_continuations_keep_strict_parent(&lab).await;
    let (lab, admissions) = interrupted_lab().await;
    sweep_during_admission(&lab, &admissions).await;
    let logs = String::from_utf8(capture.0.lock().clone()).unwrap();
    let events: Vec<_> = logs
        .lines()
        .filter(|line| line.contains("lossy_replay_"))
        .collect();
    assert!(
        events
            .iter()
            .any(|line| line.contains("lossy_replay_continued"))
    );
    assert!(events.iter().any(|line| line.contains("ambiguous")));
    assert!(events.iter().any(|line| line.contains("state_cleared")));
    // 严格白名单比搜索几个示例敏感值更强：不允许追加任意动态字段。
    assert!(events.iter().all(|line| matches!(
        *line,
        "using strict parent event=\"lossy_replay_fallback\" reason=\"state_cleared\""
            | "using strict parent event=\"lossy_replay_fallback\" reason=\"ambiguous\""
            | "using strict parent event=\"lossy_replay_fallback\" reason=\"explicit_parent\""
            | "using strict parent event=\"lossy_replay_fallback\" reason=\"compaction\""
            | "event=\"lossy_replay_continued\""
    )));
}

#[tokio::test]
async fn sweep_during_admission_recomputes_from_strict_parent() {
    let (lab, admissions) = interrupted_lab().await;
    sweep_during_admission(&lab, &admissions).await;
}

/// 清空历史使 epoch 前进：旧操作仍须拒绝，不能借重算跨代写入。
#[tokio::test]
async fn cleared_history_still_rejects_the_admission() {
    let (lab, admissions) = interrupted_lab().await;
    let client = lab.client("cleared-during-admission");
    let (first, second, second_input) = client.two_turns().await;
    let mut third = lab
        .chain
        .begin(
            client.owner.clone(),
            responses_request(replay(&second_input, &lossy(&second.output), "two")),
        )
        .await
        .unwrap();
    *admissions.next.lock() = Some(Interruption::Clear);
    assert!(third.admit_user_prompt().await.is_err());
    assert!(third.prompt_admission.is_none());
    let sql = lab.sql.as_ref().unwrap();
    assert_eq!(sql.fork_counts(&first.seen.admission.id).await, [1]);
    assert_eq!(sql.fork_counts(&second.seen.admission.id).await, [0]);
}

/// 内存准入分两步写入，清理要等进行中的准入结束，不能在两步之间删掉父记录。
#[tokio::test]
async fn memory_sweep_waits_for_running_admissions() {
    let lab = memory_lab().await;
    lab.client("memory-sweep").two_turns().await;
    let running = lab
        .admissions
        .memory_history_lock()
        .unwrap()
        .read_owned()
        .await;
    let mut sweep = Box::pin(lab.admissions.prune_before(PRUNE_ALL_MS));
    assert!(futures::poll!(&mut sweep).is_pending());
    drop(running);
    assert_eq!(sweep.await.unwrap(), 2);
}

#[tokio::test]
async fn memory_purge_and_clear_wait_for_running_admissions() {
    let lab = memory_lab().await;
    let client = lab.client("memory-purge");
    client.two_turns().await;
    let principal = client.owner.continuation_key();
    let running = lab
        .admissions
        .memory_history_lock()
        .unwrap()
        .read_owned()
        .await;
    let mut purge = Box::pin(lab.admissions.purge_principal(&principal));
    let mut clear = Box::pin(lab.admissions.clear());
    assert!(futures::poll!(&mut purge).is_pending());
    assert!(futures::poll!(&mut clear).is_pending());
    drop(running);
    assert_eq!(purge.await.unwrap(), 2);
    assert_eq!(clear.await.unwrap(), 0);
}

#[tokio::test]
async fn incompatible_admission_backend_is_rejected_before_fork() {
    let mut lab = sqlite_lab().await;
    let client = lab.client("mixed");
    let (_, second, input) = client.two_turns().await;
    let history = replay(&input, &lossy(&second.output), "2");
    let owner = client.owner.clone();
    let before = lab
        .sql
        .as_ref()
        .unwrap()
        .fork_counts(&second.seen.admission.id)
        .await;
    // 保持 epoch 和父记录一致，只撤销共享事务能力；若分步执行，读取后清理
    // 会让插入失败，此时父 checkpoint 的 fork_count 已经无法回滚。
    lab.chain.prompt_admissions = Some(Arc::new(InterruptedAdmissions {
        shared: false,
        inner: lab.admissions.clone(),
        next: Mutex::new(Some(Interruption::Sweep)),
    }));
    let mut write = lab
        .chain
        .begin(owner, responses_request(history))
        .await
        .unwrap();
    assert_eq!(
        write.admit_user_prompt().await.unwrap_err().to_string(),
        "incompatible atomic state and admission stores"
    );
    assert_eq!(
        lab.sql
            .as_ref()
            .unwrap()
            .fork_counts(&second.seen.admission.id)
            .await,
        before
    );
}

/// 列举子节点时存储出错，其余操作正常。
struct UnreadableChildren {
    inner: crate::turn_chain::SqlTurnChainStore,
    lookups: std::sync::atomic::AtomicUsize,
}

#[async_trait]
impl TurnChainStore for UnreadableChildren {
    async fn redaction_references(
        &self,
        principal: &Principal,
        id: &TurnNodeId,
    ) -> Result<Vec<String>, TurnUnavailable> {
        self.inner.redaction_references(principal, id).await
    }
    async fn materialize(
        &self,
        principal: &Principal,
        kind: TurnNodeKind,
        id: &TurnNodeId,
    ) -> Result<Vec<stravia_runtime_contract::turn_chain::TurnNode>, TurnUnavailable> {
        self.inner.materialize(principal, kind, id).await
    }
    async fn commit(&self, commit: TurnCommit) -> Result<TurnNodeId, TurnCommitError> {
        self.inner.commit(commit).await
    }
    async fn find_reusable_prefixes(
        &self,
        principal: &Principal,
        kind: TurnNodeKind,
        query: &ReusablePrefixQuery,
    ) -> Result<Vec<stravia_runtime_contract::turn_chain::ReusablePrefixCandidate>, TurnUnavailable>
    {
        self.inner
            .find_reusable_prefixes(principal, kind, query)
            .await
    }
    async fn list_child_prefixes(
        &self,
        _principal: &Principal,
        _kind: TurnNodeKind,
        _parent: &TurnNodeId,
        _controls_fingerprint: &str,
        _limit: usize,
    ) -> Result<Vec<stravia_runtime_contract::turn_chain::ReusablePrefixCandidate>, TurnUnavailable>
    {
        self.lookups
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Err(TurnUnavailable::Storage("injected lookup failure".into()))
    }
    async fn sweep_history(&self, now: i64) -> Result<u64, TurnUnavailable> {
        self.inner.sweep_history(now).await
    }
}

/// 新增的查询失败只是拿不到证明，不能让请求失败；普通续聊根本不查。
#[tokio::test]
async fn failed_lookup_keeps_strict_parent() {
    let lab = sqlite_lab().await;
    let store = Arc::new(UnreadableChildren {
        inner: lab.sql.as_ref().unwrap().turns(),
        lookups: std::sync::atomic::AtomicUsize::new(0),
    });
    let lab = Lab {
        chain: GenerationChain::from_turn_chain(store.clone(), None, cache(), retention())
            .with_prompt_admissions(lab.admissions.clone())
            .with_atomic_state(lab.plugins.clone()),
        ..lab
    };
    let client = lab.client("failed-lookup");
    let (first, second, second_input) = client.two_turns().await;
    assert_eq!(store.lookups.load(std::sync::atomic::Ordering::SeqCst), 0);
    let next = client
        .deliver(replay(&second_input, &lossy(&second.output), "two"), 3)
        .await;
    assert_eq!(store.lookups.load(std::sync::atomic::Ordering::SeqCst), 1);
    assert_falls_back(&next.seen, &first);
}

/// 启用原子状态之前提交的节点没有可继承的会话状态，不能因为它更近就采用。
#[tokio::test]
async fn node_without_atomic_checkpoint_keeps_strict_parent() {
    let lab = sqlite_lab().await;
    let client = lab.client("pre-atomic-node");
    let first_input = vec![user_message("inspect the repository")];
    let first = client.deliver(first_input.clone(), 1).await;
    let second_input = joined(&[&first_input, &first.output, &[tool_output(1, "one")]]);
    let mut legacy = GenerationChain::from_sql_turn_chain(
        Arc::new(lab.sql.as_ref().unwrap().turns()),
        None,
        cache(),
        retention(),
    )
    .with_prompt_admissions(lab.admissions.clone())
    .begin(
        client.owner.clone(),
        responses_request(second_input.clone()),
    )
    .await
    .unwrap();
    legacy.admit_user_prompt().await.unwrap();
    assert!(
        !legacy
            .prompt_admission
            .as_ref()
            .unwrap()
            .atomic_lineage_created
    );
    assert!(legacy.stage(&mut answer(2), &generation_source(), None));
    legacy.persist().await.unwrap();
    let next = client
        .deliver(replay(&second_input, &lossy(&answer(2).items), "two"), 3)
        .await;
    assert_eq!(next.seen.graph_parent.as_deref(), Some(&*first.node));
    assert_continues(&next.seen, &first.seen);
}

/// 没有原子状态时也不能把同一用户轮拆成两轮：身份继承与 checkpoint 无关。
#[tokio::test]
async fn identity_follows_nearest_admission_without_atomic_state() {
    let storage = MemoryStorage::new(vec![], vec![], vec![]);
    let chain = generation_chain()
        .await
        .with_prompt_admissions(storage.prompt_admissions());
    let owner = principal("no-atomic-state");
    let mut history = Vec::new();
    let mut writes: Vec<GenerationChainWrite> = Vec::new();
    for (turn, input) in [
        vec![user_message("inspect the repository")],
        vec![tool_output(1, "one"), user_message("now fix it")],
        vec![tool_output(2, "two")],
    ]
    .into_iter()
    .enumerate()
    {
        history.extend(input);
        let mut write = chain
            .begin(owner.clone(), responses_request(history.clone()))
            .await
            .unwrap();
        write.admit_user_prompt().await.unwrap();
        let mut response = answer(turn + 1);
        assert!(write.stage(&mut response, &generation_source(), None));
        write.persist().await.unwrap();
        let stored = chain
            .store
            .materialize_generation(&owner, &TurnNodeId::new(write.id()))
            .await
            .unwrap();
        let split = stored.client_items.len() - stored.last_client_output_len;
        let output = owned_items(&stored.client_items[split..]);
        history.extend(if turn == 1 { lossy(&output) } else { output });
        writes.push(write);
    }
    assert_eq!(writes[2].parent_id(), Some(writes[0].id()));
    let admission = writes[2].prompt_admission.as_ref().unwrap();
    assert_eq!(
        admission.parent_id.as_deref(),
        writes[1]
            .prompt_admission
            .as_ref()
            .map(|entry| entry.id.as_str())
    );
    assert_eq!(writes[2].logical_turn(), writes[1].logical_turn());
    assert_eq!(
        writes[2].user_prompt_metadata(),
        writes[1].user_prompt_metadata()
    );
}

/// 第一轮原样回传，之后每轮都有损：历史图父节点始终是第一轮，会话却必须一直线性。
/// 返回完整历史，以及每一轮的输入长度与结果。
async fn lossy_chain(
    client: &Client<'_>,
    rounds: usize,
    respond: fn(usize) -> AiResponse,
    lose: fn(&[AiItem]) -> Vec<AiItem>,
) -> (Vec<AiItem>, Vec<(usize, Delivered)>) {
    let mut history = vec![user_message("inspect the repository")];
    let mut chain: Vec<(usize, Delivered)> = Vec::new();
    for turn in 1..=rounds {
        let input_len = history.len();
        let (write, seen) = client.admit(responses_request(history.clone())).await;
        if let Some((_, previous)) = chain.last() {
            assert_eq!(seen.graph_parent.as_deref(), Some(&*chain[0].1.node));
            assert_continues(&seen, &previous.seen);
        }
        let round = client.commit_response(write, seen, respond(turn)).await;
        history.extend(if turn == 1 {
            round.output.clone()
        } else {
            lose(&round.output)
        });
        history.push(tool_output(turn, "next"));
        chain.push((input_len, round));
    }
    (history, chain)
}

/// 从中途另接一支：更长的兄弟不超过上限时，首个续聊是分叉，之后它自己保持线性；
/// 超过上限时无法确认，沿用严格父节点。
#[tokio::test]
async fn long_lossy_chain_stays_linear() {
    let lab = sqlite_lab().await;
    let client = lab.client("long-lossy-chain");
    let (history, chain) = lossy_chain(&client, 300, answer, lossy).await;
    // 换掉第 `turn` 轮回答之后的工具结果。
    let rewind = |turn: usize| {
        let mut history = history[..chain[turn].0].to_vec();
        *history.last_mut().unwrap() = tool_output(turn, "another result");
        history
    };

    let mut history = rewind(270);
    let mut previous = client.deliver(history.clone(), 301).await;
    assert!(previous.seen.branched);
    assert_eq!(
        previous.seen.admission.parent_id.as_deref(),
        Some(&*chain[269].1.seen.admission.id)
    );
    for turn in 302..=305 {
        history.extend(lossy(&previous.output));
        history.push(tool_output(turn - 1, "next"));
        let next = client.deliver(history.clone(), turn).await;
        assert_continues(&next.seen, &previous.seen);
        previous = next;
    }

    let (_, next) = client.admit(responses_request(rewind(150))).await;
    assert_falls_back(&next, &chain[0].1);
}

/// 每轮丢掉的推理比新增内容还多时，较早几轮的整段历史会比最近一轮的输入更长，仍以最近一轮为准。
#[tokio::test]
async fn reasoning_heavy_rounds_stay_linear() {
    let lab = sqlite_lab().await;
    let client = lab.client("reasoning-heavy");
    let respond = |turn| answer_after_reasoning(turn, 20);
    lossy_chain(&client, 30, respond, without_reasoning).await;
}

/// 在请求 2 的输入处另接 `count` 个不同的兄弟节点，每个的回答前有 `steps` 段推理。
async fn deliver_siblings(client: &Client<'_>, input: &[AiItem], count: usize, steps: usize) {
    for _ in 0..count {
        let mut sibling = input.to_vec();
        *sibling.last_mut().unwrap() = tool_output(1, &uuid::Uuid::new_v4().to_string());
        let (write, seen) = client.admit(responses_request(sibling)).await;
        client
            .commit_response(write, seen, answer_after_reasoning(3, steps))
            .await;
    }
}

/// 恰好核对得完时照常继承；再多一个，排在最后的回答就核对不到，沿用严格父节点。
#[tokio::test]
async fn children_beyond_the_limit_keep_strict_parent() {
    let lab = sqlite_lab().await;
    let client = lab.client("many-children");
    let (first, second, second_input) = client.two_turns().await;
    let history = replay(&second_input, &lossy(&second.output), "two");
    deliver_siblings(&client, &second_input, 63, 0).await;
    let (_, next) = client.admit(responses_request(history.clone())).await;
    assert_continues(&next, &second.seen);
    deliver_siblings(&client, &second_input, 1, 0).await;
    let (_, next) = client.admit(responses_request(history)).await;
    assert_falls_back(&next, &first);
}

/// 写入失败但继承的状态并未被清理：原样报错，不能悄悄改成从严格父节点分叉。
#[tokio::test]
async fn unrelated_storage_failure_is_reported() {
    let lab = sqlite_lab().await;
    let client = lab.client("storage-failure");
    let (first, second, second_input) = client.two_turns().await;
    let sql = lab.sql.as_ref().unwrap();
    let Sql::Sqlite(pool) = sql else {
        unreachable!()
    };
    let mut tx = pool.begin_write().await.unwrap();
    sqlx::query("CREATE TRIGGER refuse_fork BEFORE UPDATE OF fork_count ON vendor_atomic_checkpoints WHEN OLD.fork_count=0 BEGIN SELECT RAISE(ABORT, 'refused'); END")
        .execute(&mut *tx)
        .await
        .unwrap();
    tx.commit().await.unwrap();
    let mut next = lab
        .chain
        .begin(
            client.owner.clone(),
            responses_request(replay(&second_input, &lossy(&second.output), "two")),
        )
        .await
        .unwrap();
    assert!(next.admit_user_prompt().await.is_err());
    assert!(next.prompt_admission.is_none());
    assert_eq!(sql.fork_counts(&first.seen.admission.id).await, [1]);
    assert_eq!(sql.fork_counts(&second.seen.admission.id).await, [0]);
}

/// 子节点超过上限时，较短的重复回答可能没列出来：不能把核对到的那个当成唯一。
#[tokio::test]
async fn unlisted_duplicate_keeps_strict_parent() {
    let lab = sqlite_lab().await;
    let client = lab.client("unlisted-duplicate");
    let (first, second, second_input) = client
        .two_turns_answering(answer_after_reasoning(2, 9))
        .await;
    client.deliver(second_input.clone(), 2).await;
    deliver_siblings(&client, &second_input, 64, 4).await;
    let next = client
        .deliver(replay(&second_input, &lossy(&second.output), "two"), 3)
        .await;
    assert_falls_back(&next.seen, &first);
}
