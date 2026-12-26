//! 历史回看：把同一项目的交互链路作为只读文件树提供给 StraviaRead。
//! 调用方校验项目正文或 API Key 回看权限；Observation 按交互发生时的项目归属筛选成员。
//! 读取者和来源主体的凭据映射只用于脱敏，不授予跨主体还原权限。

pub mod index;
mod page;
pub mod render;
mod search_render;
mod search_store;
mod search_text;
#[cfg(test)]
mod tests;

use std::collections::HashMap;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use stravia_credential_protection::{KnownSecrets, store::MappingStore};
use stravia_runtime_contract::redaction::RedactionError;
use stravia_runtime_contract::{Principal, hook::PlatformToolError};
use stravia_web_access_contract::read_path::{HISTORY_ROOT, HistoryNode, HistoryPath};

use crate::interaction_observation::{
    InteractionObservation, ObservationEvent, RecallInteraction, RecallScope,
};
use page::{
    ChunkMark, FileCursor, Offer, Page, PageError, Position, invalid_cursor, outside, stale_cursor,
};
use render::{Transcript, TranscriptState};

/// 历史游标的编码字符上限，不包括路径与选择器前缀。
pub const CURSOR_LIMIT: usize = 8192;
/// CLI 的链接验签、位置校验均采用同一条不透露归属的提示。
pub const CLI_INVALID_PAGE: &str = "The page link is no longer valid, so this page cannot be continued. Read the original path again, or run the search again; nothing is rerun automatically.";
/// 生成下一页失败不同于传入了无效的链接。
pub const CLI_PAGE_TOO_LONG: &str =
    "The next page link exceeds its length limit, so paging cannot continue from this page.";

const UNAVAILABLE: &str =
    "History entry unavailable: it does not exist, has expired, or was cleared.";
const CHAIN_PAGE: usize = 50;
const MEMBER_PAGE: usize = 100;
const EVENT_BATCH: usize = 200;

/// 读取已授权项目的历史路径，搜索时排除当前交互。无读取者 Key 时所有来源均跨主体脱敏。
/// 返回一页内容；路径、存储或凭据映射读取失败时返回工具错误，不输出未脱敏内容。
pub async fn read(
    observation: &InteractionObservation,
    mappings: &dyn MappingStore,
    retention: &crate::history_retention::HistoryRetention,
    principal: &Principal,
    project_id: &str,
    path: HistoryPath,
    current_interaction: Option<&str>,
) -> Result<Value, PlatformToolError> {
    read_page(
        observation,
        mappings,
        retention,
        principal,
        project_id,
        path,
        Delivery::Plain(current_interaction),
    )
    .await
}

type Seal<'a> = dyn Fn(&str, &mut Vec<u8>) -> Result<(), PlatformToolError> + Sync + 'a;

enum Delivery<'a> {
    Plain(Option<&'a str>),
    Cli(&'a Seal<'a>),
}

/// 为已核对正文权限和入站游标的 CLI 主体读取一页，项目只取自该主体。
/// 仅在存在后页时将规范地址和序列化位置交给 `seal` 追加认证信息；失败不交付部分结果。
pub async fn read_cli(
    observation: &InteractionObservation,
    mappings: &dyn MappingStore,
    retention: &crate::history_retention::HistoryRetention,
    principal: &Principal,
    path: HistoryPath,
    seal: impl Fn(&str, &mut Vec<u8>) -> Result<(), PlatformToolError> + Sync + Send,
) -> Result<Value, PlatformToolError> {
    let (_, project_id) = principal.cli_identity().ok_or_else(unavailable)?;
    read_page(
        observation,
        mappings,
        retention,
        principal,
        project_id,
        path,
        Delivery::Cli(&seal),
    )
    .await
}

async fn read_page(
    observation: &InteractionObservation,
    mappings: &dyn MappingStore,
    retention: &crate::history_retention::HistoryRetention,
    principal: &Principal,
    project_id: &str,
    path: HistoryPath,
    delivery: Delivery<'_>,
) -> Result<Value, PlatformToolError> {
    let (current_interaction, seal) = match delivery {
        Delivery::Plain(current) => (current, None),
        Delivery::Cli(seal) => (None, Some(seal)),
    };
    let secrets = KnownSecrets::load(mappings, principal)
        .await
        .map_err(mapping_error)?;
    Recall {
        observation,
        reader: principal.api_key_id(),
        mappings,
        secrets,
        retention_days: retention.days(),
        seal,
        current_interaction,
        active_since: chrono::Utc::now()
            .timestamp_millis()
            .saturating_sub(retention.window_millis()),
    }
    .read(project_id, &path)
    .await
    .map_err(|error| error.into_tool_error(principal.cli_identity().is_some()))
}

fn mapping_error(error: RedactionError) -> PlatformToolError {
    tracing::warn!(error = %error, "history recall could not load credential mappings");
    PlatformToolError::new("History Recall could not load credential mappings")
}

fn unavailable() -> PlatformToolError {
    PlatformToolError::new(UNAVAILABLE)
}

fn storage(error: anyhow::Error) -> PlatformToolError {
    tracing::warn!(error = %format!("{error:#}"), "history recall storage read failed");
    PlatformToolError::new("History Recall could not read stored history")
}

/// 目录游标：上一页最后一行的键集位置。
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct DirectoryCursor {
    v: u8,
    path: String,
    at: i64,
    id: String,
}

/// 检索游标绑定路径、原查询和上一页的排序键。
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct SearchPageCursor {
    v: u8,
    kind: String,
    path: String,
    query: String,
    exclude: Option<String>,
    score: i32,
    at: i64,
    id: String,
}

struct Recall<'a> {
    observation: &'a InteractionObservation,
    reader: Option<&'a str>,
    mappings: &'a dyn MappingStore,
    secrets: KnownSecrets,
    retention_days: u32,
    seal: Option<&'a Seal<'a>>,
    /// 发起检索的 Interaction；来自准入时的内存归属，由执行上下文传入。
    current_interaction: Option<&'a str>,
    /// 最近活动时间严格大于它的 Interaction 才在回看窗口内，与到期清理互补。
    active_since: i64,
}

impl Recall<'_> {
    async fn additional_secrets(
        &self,
        source: &Principal,
    ) -> Result<Option<KnownSecrets>, PlatformToolError> {
        if self.reader.is_some() && source.api_key_id() == self.reader {
            return Ok(None);
        }
        self.secrets
            .with_source(self.mappings, source)
            .await
            .map(Some)
            .map_err(mapping_error)
    }

    /// 每次读取只缓存当页实际渲染的来源，不枚举项目中的其他 Key。
    async fn source_secrets<'s>(
        &'s self,
        cache: &'s mut HashMap<Principal, KnownSecrets>,
        source: &Principal,
    ) -> Result<&'s KnownSecrets, PlatformToolError> {
        if !cache.contains_key(source) {
            let Some(secrets) = self.additional_secrets(source).await? else {
                return Ok(&self.secrets);
            };
            cache.insert(source.clone(), secrets);
        }
        Ok(&cache[source])
    }

    async fn read(&self, project_id: &str, path: &HistoryPath) -> Result<Value, PageError> {
        let scope = self.observation.recall(project_id, self.active_since);
        let address = path.node.address();
        let search_cursor = match &path.cursor {
            Some(encoded) => {
                let value: Value = page::decode(encoded)?;
                if value.get("kind").and_then(Value::as_str) == Some("search") {
                    let cursor: SearchPageCursor = page::decode(encoded)?;
                    if cursor.v != 1 || cursor.path != address || path.question.is_some() {
                        return Err(invalid_cursor());
                    }
                    Some(cursor)
                } else {
                    None
                }
            }
            None => None,
        };
        if path.question.is_some() || search_cursor.is_some() {
            return self
                .search(scope, project_id, &address, path, search_cursor)
                .await;
        }
        match &path.node {
            HistoryNode::Root => self.root(scope, &address, path).await,
            HistoryNode::Chain { root_id } => self.chain(scope, &address, path, root_id).await,
            HistoryNode::Transcript {
                root_id,
                interaction_id,
            } => {
                let interaction = self.interaction(scope, root_id, interaction_id).await?;
                self.transcript(&address, path, &interaction).await
            }
            HistoryNode::Tool {
                root_id,
                interaction_id,
                index,
            } => {
                let interaction = self.interaction(scope, root_id, interaction_id).await?;
                self.tool(&address, path, &interaction, *index).await
            }
        }
    }

    async fn search(
        &self,
        scope: RecallScope<'_>,
        project_id: &str,
        address: &str,
        path: &HistoryPath,
        cursor: Option<SearchPageCursor>,
    ) -> Result<Value, PageError> {
        use search_store::SearchScope;
        let search_scope = match &path.node {
            HistoryNode::Root => SearchScope::Root,
            HistoryNode::Chain { root_id } => {
                scope
                    .members(root_id, None, 1)
                    .await
                    .map_err(storage)?
                    .ok_or_else(unavailable)?;
                SearchScope::Chain(root_id)
            }
            HistoryNode::Transcript {
                root_id,
                interaction_id,
            } => {
                self.interaction(scope, root_id, interaction_id).await?;
                SearchScope::Interaction(root_id, interaction_id)
            }
            HistoryNode::Tool { .. } => return Err(invalid_cursor()),
        };
        let question = cursor
            .as_ref()
            .map(|c| c.query.as_str())
            .or(path.question.as_deref())
            .ok_or_else(invalid_cursor)?;
        let query = search_text::parse_query(question).map_err(PlatformToolError::new)?;
        let after = cursor.as_ref().map(|c| (c.score, c.at, c.id.clone()));
        let mut excluded: Vec<&str> = Vec::new();
        if let Some(id) = cursor.as_ref().and_then(|c| c.exclude.as_deref()) {
            excluded.push(id);
        }
        if let Some(id) = self.current_interaction
            && !excluded.contains(&id)
        {
            excluded.push(id);
        }
        let original_exclude = cursor
            .as_ref()
            .map(|c| c.exclude.clone())
            .unwrap_or_else(|| self.current_interaction.map(str::to_owned));
        let results = search_store::search(
            self.observation,
            project_id,
            self.active_since,
            search_scope,
            &query,
            after,
            &excluded,
        )
        .await
        .map_err(storage)?;
        let retention = render::plural(u64::from(self.retention_days), "day", "days");
        let index_state = if results.unindexed == 0 {
            "index current".to_owned()
        } else {
            format!(
                "index {} pending",
                render::plural(results.unindexed as u64, "interaction", "interactions")
            )
        };
        let mut content = format!(
            "# Search results for {:?} in {address} · {index_state} · retention {retention}\n",
            self.secrets.replace(question)
        );
        let mut limitations = vec![format!("Retention: {retention}.")];
        if results.unindexed > 0 {
            let subject = render::plural(results.unindexed as u64, "interaction", "interactions");
            let verb = if results.unindexed == 1 { "is" } else { "are" };
            limitations.push(format!("{subject} in scope {verb} not fully indexed."));
        }
        if !results.truncated_terms.is_empty() {
            let terms = results
                .truncated_terms
                .iter()
                .map(|term| self.secrets.replace(term).into_owned())
                .collect::<Vec<_>>()
                .join(", ");
            limitations.push(format!(
                "Query terms reached the {}-interaction limit: {terms}.",
                search_store::TERM_INTERACTION_LIMIT
            ));
        }
        if results
            .interactions
            .iter()
            .any(|hit| hit.has_observation_gap)
        {
            limitations.push("Some matching interactions have observation gaps.".to_owned());
        }
        if query.terms.iter().any(|term| term.prefix) {
            limitations.push(
                "A single CJK character is matched as a word prefix and may miss results."
                    .to_owned(),
            );
        }
        let ids = results
            .interactions
            .iter()
            .map(|hit| hit.id.clone())
            .collect::<Vec<_>>();
        let previews = scope.previews(&ids).await.map_err(storage)?;
        let mut sources = HashMap::new();
        let mut oversized_line = false;
        let mut removed = false;
        let mut number = 0;
        for hit in &results.interactions {
            // 检索之后该轮可能被清除历史或移出保留期；跳过并在 limitations 说明，整页不因此失败。
            let Some(interaction) = scope
                .interaction(&hit.root_id, &hit.id)
                .await
                .map_err(storage)?
            else {
                removed = true;
                continue;
            };
            number += 1;
            let transcript = format!("{HISTORY_ROOT}{}/{}", hit.root_id, hit.id);
            let secrets = self
                .source_secrets(&mut sources, interaction.principal())
                .await?;
            let preview = render::preview(previews.get(&hit.id).map(String::as_str), secrets);
            content.push_str(&format!(
                "{number}. {transcript} · {} · {preview}\n",
                render::timestamp(interaction.started_at())
            ));
            let rendered = self
                .render_hits(&interaction, &hit.segments, &query, secrets)
                .await?;
            for (segment, rendered_hit) in rendered {
                oversized_line |= rendered_hit.after_first_page;
                let role = render::role_name(segment.role_weight);
                content.push_str(&format!(
                    "  {} · {role} · {}\n",
                    rendered_hit.location, rendered_hit.snippet
                ));
            }
        }
        if oversized_line {
            limitations.push(
                "Some hits occur after the first page of an oversized line; follow next_path when reading the hit."
                    .to_owned(),
            );
        }
        if removed {
            limitations.push(
                "Some matching interactions were removed after the search ran and are not listed."
                    .to_owned(),
            );
        }
        if results.interactions.is_empty() {
            limitations.push(
                "No hits does not mean the history does not exist; check the retention window and indexing lag, try different terms, or adjust the scope."
                    .to_owned(),
            );
        }
        let next = if results.has_more {
            let last = results.interactions.last().ok_or_else(invalid_cursor)?;
            Some(page::encode(
                address,
                self.seal,
                &SearchPageCursor {
                    v: 1,
                    kind: "search".to_owned(),
                    path: address.to_owned(),
                    query: question.to_owned(),
                    exclude: original_exclude,
                    score: last.score,
                    at: last.latest_hit_at,
                    id: last.id.clone(),
                },
            )?)
        } else {
            None
        };
        let mut output = page::output(address, content, None, next);
        output["limitations"] = json!(limitations);
        Ok(output)
    }

    async fn interaction<'s>(
        &self,
        scope: RecallScope<'s>,
        root_id: &str,
        interaction_id: &str,
    ) -> Result<RecallInteraction<'s>, PlatformToolError> {
        scope
            .interaction(root_id, interaction_id)
            .await
            .map_err(storage)?
            .ok_or_else(unavailable)
    }

    fn directory_after(
        address: &str,
        path: &HistoryPath,
    ) -> Result<Option<(i64, String)>, PageError> {
        let Some(encoded) = &path.cursor else {
            return Ok(None);
        };
        let cursor: DirectoryCursor = page::decode(encoded)?;
        if cursor.v != 1 || cursor.path != address {
            return Err(invalid_cursor());
        }
        Ok(Some((cursor.at, cursor.id)))
    }

    fn directory_next(
        &self,
        address: &str,
        last: Option<(i64, &str)>,
    ) -> Result<Option<String>, PageError> {
        last.map(|(at, id)| {
            page::encode(
                address,
                self.seal,
                &DirectoryCursor {
                    v: 1,
                    path: address.to_owned(),
                    at,
                    id: id.to_owned(),
                },
            )
        })
        .transpose()
    }

    async fn root(
        &self,
        scope: RecallScope<'_>,
        address: &str,
        path: &HistoryPath,
    ) -> Result<Value, PageError> {
        let after = Self::directory_after(address, path)?;
        let listing = scope
            .chains(after.as_ref(), CHAIN_PAGE)
            .await
            .map_err(storage)?;
        let heads: Vec<String> = listing
            .chains
            .iter()
            .map(|chain| chain.head_id.clone())
            .collect();
        let previews = scope.previews(&heads).await.map_err(storage)?;
        let mut content = render::root_header(listing.total, self.retention_days);
        content.push('\n');
        let mut sources = HashMap::new();
        for chain in &listing.chains {
            let secrets = self.source_secrets(&mut sources, &chain.principal).await?;
            let preview =
                render::preview(previews.get(&chain.head_id).map(String::as_str), secrets);
            content.push_str(&render::chain_line(chain, &preview, secrets));
            content.push('\n');
        }
        let next = self.directory_next(
            address,
            listing
                .chains
                .last()
                .filter(|_| listing.has_more)
                .map(|chain| (chain.last_active_at, chain.latest_id.as_str())),
        )?;
        Ok(page::output(address, content, None, next))
    }

    async fn chain(
        &self,
        scope: RecallScope<'_>,
        address: &str,
        path: &HistoryPath,
        root_id: &str,
    ) -> Result<Value, PageError> {
        let after = Self::directory_after(address, path)?;
        let listing = scope
            .members(root_id, after.as_ref(), MEMBER_PAGE)
            .await
            .map_err(storage)?
            .ok_or_else(unavailable)?;
        let ids: Vec<String> = listing
            .members
            .iter()
            .map(|member| member.id.clone())
            .collect();
        let previews = scope.previews(&ids).await.map_err(storage)?;
        let mut content = render::chain_header(root_id, listing.total, listing.started_at);
        content.push('\n');
        // 分叉标记看上一行；新页的上一行就是游标里上一页的最后一行。
        let mut previous = after.as_ref().map(|(_, id)| id.as_str());
        let mut sources = HashMap::new();
        for member in &listing.members {
            let secrets = self.source_secrets(&mut sources, &member.principal).await?;
            let preview = render::preview(previews.get(&member.id).map(String::as_str), secrets);
            content.push_str(&render::member_line(
                root_id, member, previous, &preview, secrets,
            ));
            content.push('\n');
            previous = Some(&member.id);
        }
        let next = self.directory_next(
            address,
            listing
                .members
                .last()
                .filter(|_| listing.has_more)
                .map(|member| (member.started_at, member.id.as_str())),
        )?;
        Ok(page::output(address, content, None, next))
    }

    async fn tool(
        &self,
        address: &str,
        path: &HistoryPath,
        interaction: &RecallInteraction<'_>,
        index: u32,
    ) -> Result<Value, PageError> {
        let tool = interaction
            .tool(index)
            .await
            .map_err(storage)?
            .ok_or_else(unavailable)?;
        let additional = self.additional_secrets(interaction.principal()).await?;
        let secrets = additional.as_ref().unwrap_or(&self.secrets);
        let lines = render::tool_file(interaction, index, &tool, secrets);
        let total = lines.len() as u64;
        let position = match &path.cursor {
            Some(encoded) => {
                let cursor: FileCursor = page::decode(encoded)?;
                if cursor.v != 1 || cursor.path != address || cursor.chunk.is_some() {
                    return Err(invalid_cursor());
                }
                cursor.position.validate()?;
                if cursor.position.line > total {
                    return Err(stale_cursor());
                }
                cursor.position
            }
            None => {
                let position = Position::start(page::resolve(path.lines.as_deref(), Some(total))?);
                if position.last_start() > total {
                    return Err(outside().into());
                }
                position
            }
        };
        let mut page = Page::new(position);
        let (resume_line, resume_offset) = page.resume_at();
        let skip = usize::try_from(resume_line.saturating_sub(1)).unwrap_or(usize::MAX);
        for (number, line) in (resume_line..).zip(lines.iter().skip(skip)) {
            let from = if number == resume_line {
                resume_offset
            } else {
                0
            };
            if let Offer::Finished = page.offer(number, line, from)? {
                break;
            }
        }
        let (content, ranges, next) = page.finish();
        let next = next
            .map(|position| {
                page::encode(
                    address,
                    self.seal,
                    &FileCursor {
                        v: 1,
                        path: address.to_owned(),
                        position,
                        chunk: None,
                    },
                )
            })
            .transpose()?;
        Ok(page::output(address, content, Some(ranges), next))
    }

    async fn transcript(
        &self,
        address: &str,
        path: &HistoryPath,
        interaction: &RecallInteraction<'_>,
    ) -> Result<Value, PageError> {
        let additional = self.additional_secrets(interaction.principal()).await?;
        let secrets = additional.as_ref().unwrap_or(&self.secrets);
        let transcript = Transcript::new(interaction, secrets);
        let (position, mark, check_through) = match &path.cursor {
            Some(encoded) => {
                let cursor: FileCursor = page::decode(encoded)?;
                let mark = match cursor.chunk {
                    Some(mark) if cursor.v == 1 && cursor.path == address => mark,
                    _ => return Err(invalid_cursor()),
                };
                cursor.position.validate()?;
                mark.validate(interaction, cursor.position.line)?;
                (cursor.position, mark, 0)
            }
            None => {
                let total = if page::needs_total(path.lines.as_deref()) {
                    Some(self.count_lines(transcript, interaction).await?)
                } else {
                    None
                };
                let position = Position::start(page::resolve(path.lines.as_deref(), total)?);
                let check_through = position.last_start();
                (position, ChunkMark::header(), check_through)
            }
        };
        let mut walker = self.walker(transcript, interaction, &mark).await?;
        let mut page = Page::new(position);
        let (resume_line, resume_offset) = page.resume_at();
        let mut stopped_in = None;
        let mut last_line = 0;
        while let Some(chunk) = walker.next().await? {
            last_line = chunk.mark.line + chunk.lines.len() as u64 - 1;
            if !page.finished() && last_line >= resume_line {
                for (number, line) in (chunk.mark.line..).zip(&chunk.lines) {
                    if number < resume_line {
                        continue;
                    }
                    let from = if number == resume_line {
                        resume_offset
                    } else {
                        0
                    };
                    if let Offer::Finished = page.offer(number, line, from)? {
                        stopped_in = Some(chunk.mark.clone());
                        break;
                    }
                }
            }
            // 初次读取要确认每个选择的起点都在转录内，页满后仍只数行到最后一个起点。
            if page.finished() && last_line >= check_through {
                break;
            }
        }
        if last_line < check_through {
            return Err(outside().into());
        }
        if last_line < resume_line {
            return Err(stale_cursor());
        }
        let (content, ranges, next) = page.finish();
        let next = match (next, stopped_in) {
            (Some(position), Some(chunk)) => Some(page::encode(
                address,
                self.seal,
                &FileCursor {
                    v: 1,
                    path: address.to_owned(),
                    position,
                    chunk: Some(chunk),
                },
            )?),
            _ => None,
        };
        Ok(page::output(address, content, Some(ranges), next))
    }

    /// `:-K` 需要总行数：完整渲染一遍只计数。
    async fn count_lines<'w>(
        &self,
        transcript: Transcript<'w>,
        interaction: &'w RecallInteraction<'w>,
    ) -> Result<u64, PageError> {
        let mut walker = self
            .walker(transcript, interaction, &ChunkMark::header())
            .await?;
        let mut total = 0;
        while let Some(chunk) = walker.next().await? {
            total += chunk.lines.len() as u64;
        }
        Ok(total)
    }

    /// 从游标记录的块开始渲染：工具编号由此前的工具开始事件重建，上一个 Run 取自游标。
    async fn walker<'w>(
        &self,
        transcript: Transcript<'w>,
        interaction: &'w RecallInteraction<'w>,
        mark: &ChunkMark,
    ) -> Result<Walker<'w>, PageError> {
        let Some(event) = mark.event else {
            return Ok(Walker {
                interaction,
                transcript,
                state: TranscriptState::default(),
                next_line: 1,
                header_pending: true,
                after: i64::MIN,
                expect_first: None,
                buffer: Vec::new().into_iter(),
                exhausted: false,
            });
        };
        let tool_ids = interaction.tool_ids(event).await.map_err(storage)?;
        if tool_ids.len() != mark.tools as usize {
            return Err(stale_cursor());
        }
        Ok(Walker {
            interaction,
            transcript,
            state: TranscriptState::resume(tool_ids, mark.run.clone()),
            next_line: mark.line,
            header_pending: false,
            after: event.saturating_sub(1),
            expect_first: Some(event),
            buffer: Vec::new().into_iter(),
            exhausted: false,
        })
    }
}

/// 转录的一个渲染块（头部或一个事件）及其起点。
struct Chunk {
    mark: ChunkMark,
    lines: Vec<String>,
    event: Option<ObservationEvent>,
}

/// 按事件序号分批读取并渲染转录；不渲染的事件不产生块。
struct Walker<'w> {
    interaction: &'w RecallInteraction<'w>,
    transcript: Transcript<'w>,
    state: TranscriptState,
    next_line: u64,
    header_pending: bool,
    after: i64,
    /// 续读时第一个事件必须是游标记录的事件，否则游标已失效。
    expect_first: Option<i64>,
    buffer: std::vec::IntoIter<ObservationEvent>,
    exhausted: bool,
}

impl Walker<'_> {
    async fn next(&mut self) -> Result<Option<Chunk>, PageError> {
        if self.header_pending {
            self.header_pending = false;
            return Ok(Some(self.chunk(None, self.transcript.header())));
        }
        loop {
            let Some(event) = self.buffer.next() else {
                if self.exhausted {
                    return match self.expect_first {
                        Some(_) => Err(stale_cursor()),
                        None => Ok(None),
                    };
                }
                let batch = self
                    .interaction
                    .events(self.after, EVENT_BATCH)
                    .await
                    .map_err(storage)?;
                self.exhausted = batch.len() < EVENT_BATCH;
                self.buffer = batch.into_iter();
                continue;
            };
            self.after = event.sequence;
            if let Some(expected) = self.expect_first.take()
                && event.sequence != expected
            {
                return Err(stale_cursor());
            }
            let before = (self.state.allocated(), self.state.run().map(str::to_owned));
            let lines = self.transcript.event(&mut self.state, &event);
            if lines.is_empty() {
                continue;
            }
            let mut chunk = self.chunk(Some(event.sequence), lines);
            (chunk.mark.tools, chunk.mark.run) = before;
            chunk.event = Some(event);
            return Ok(Some(chunk));
        }
    }

    fn chunk(&mut self, event: Option<i64>, lines: Vec<String>) -> Chunk {
        let mark = ChunkMark {
            event,
            line: self.next_line,
            tools: 0,
            run: None,
        };
        self.next_line += lines.len() as u64;
        Chunk {
            mark,
            lines,
            event: None,
        }
    }
}
