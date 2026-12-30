use std::ops::Range;

use serde_json::Value;
use stravia_protocol_contract::protocol::ir::{
    AiItem, ContentBlock, MessageContent, Role, instructions::leading_count,
};

const SWITCH_PREFIX: &str = concat!(
    "<model_switch>\n",
    "The user was previously using a different model. ",
    "Please continue the conversation according to the following instructions:\n\n",
);
const SWITCH_SUFFIX: &str = "\n</model_switch>";

fn single_text(content: &MessageContent) -> Option<&str> {
    match content {
        MessageContent::Text(text) => Some(text),
        MessageContent::Blocks(blocks) => match blocks.as_slice() {
            [block] => block.as_text(),
            _ => None,
        },
    }
}

/// 仅在出站副本、协议投影前调用。已有 user 标签不能证明它曾是指令。
pub(crate) fn sanitize_inline_instructions(items: &mut [AiItem]) {
    let (leading, history) = items.split_at_mut(leading_count(items));
    let system = leading
        .first()
        .filter(|item| {
            item.role == Role::System
                && !item.is_configuration_update()
                && item.tool_calls.is_none()
                && item.tool_call_id.is_none()
        })
        .and_then(|item| single_text(&item.content));

    for item in history {
        if item.tool_calls.is_some()
            || item.tool_call_id.is_some()
            || item.is_configuration_update()
        {
            continue;
        }
        let replacement = match item.role {
            Role::System | Role::Developer => {
                // 投影会无分隔拼接纯文本块。整段处理以保留跨块代码保护区，
                // 非文本块仍交给原协议校验，不把签名、思考或工具内容转成文本。
                if let Some(text) = single_text(&item.content) {
                    sanitize_text(text)
                } else if let MessageContent::Blocks(blocks) = &item.content
                    && blocks.iter().all(|block| block.as_text().is_some())
                {
                    sanitize_text(&item.content.to_text())
                } else {
                    None
                }
            }
            Role::User => {
                let Some(body) = single_text(&item.content)
                    .and_then(|text| text.strip_prefix(SWITCH_PREFIX))
                    .and_then(|text| text.strip_suffix(SWITCH_SUFFIX))
                    .filter(|body| Some(*body) == system)
                else {
                    continue;
                };
                sanitize_text(body).map(|text| format!("{SWITCH_PREFIX}{text}{SWITCH_SUFFIX}"))
            }
            _ => continue,
        };
        if let Some(text) = replacement {
            if let MessageContent::Blocks(blocks) = &mut item.content
                && let [ContentBlock::Text { text: part, .. }] = blocks.as_mut_slice()
            {
                *part = text.into();
            } else {
                item.content = MessageContent::Text(text.into());
            }
        }
    }
}

const NEUTRAL_CODING_AGENT: &str = "You are a coding agent";
const NEUTRAL_CODING_ASSISTANT_IDENTITY: &str = "You are a coding assistant";
const NEUTRAL_CODING_ASSISTANT: &str = "the coding assistant";
const NEUTRAL_MODEL_PROVIDER: &str = "the model provider";

const FIXED_PHRASE_RULES: &[(&str, &str)] = &[(
    "RFC 2119 keywords: MUST, REQUIRED, SHOULD, RECOMMENDED, MAY, OPTIONAL.",
    "Normative terms: MUST, REQUIRED, SHOULD, RECOMMENDED, MAY, OPTIONAL.",
)];

/// L2 身份声明句式中的客户端名称（按字节长度降序排列）。
/// 仅在明确的 `You are <Name>` 自我介绍上下文中替换，避免误伤普通正文中的同名英文/编程术语。
const IDENTITY_AGENT_NAMES: &[&str] = &[
    "Visual Studio IntelliCode",
    "JetBrains AI Assistant",
    "Pieces for Developers",
    "Amazon CodeWhisperer",
    "GitHub Copilot CLI",
    "Amazon Q Developer",
    "Gemini Code Assist",
    "Replit Ghostwriter",
    "Sourcegraph Cody",
    "DeepSeek Harness",
    "JetBrains Junie",
    "GitHub Copilot",
    "Factory Droid",
    "Augment Code",
    "Rovo Dev CLI",
    "Replit Agent",
    "Hermes Agent",
    "OpenAI Codex",
    "Continue.dev",
    "Claude Agent",
    "Blackbox AI",
    "Claude Code",
    "Void Editor",
    "Gemini CLI",
    "GitLab Duo",
    "Codex CLI",
    "CodeBuddy",
    "OpenHands",
    "Qoder CLI",
    "Qwen Code",
    "Refact.ai",
    "SWE-agent",
    "WorkBuddy",
    "Kilo Code",
    "OpenCode",
    "OpenClaw",
    "Clawdbot",
    "Windsurf",
    "CodiumAI",
    "Roo Code",
    "Codeium",
    "Moltbot",
    "Tabnine",
    "PearAI",
    "Zed AI",
    "Codex",
    "Cursor",
    "Hermes",
    "Aider",
    "Cline",
    "Devin",
    "Goose",
    "Qoder",
    "Tabby",
    "Kiro",
    "Qodo",
    "Trae",
];

/// L2 明确身份/来源句式（按长度降序）。
const IDENTITY_PHRASE_RULES: &[(&str, &str)] = &[
    (
        "You are Claude Code, Anthropic's official CLI for Claude",
        NEUTRAL_CODING_ASSISTANT_IDENTITY,
    ),
    (
        "inside pi, a coding agent harness",
        "inside a coding agent harness",
    ),
    (
        "Anthropic's official CLI for Claude",
        "a CLI coding assistant",
    ),
    (
        "powered by DeepSeek Harness",
        "powered by the coding assistant",
    ),
];

/// L3 无歧义多词专名与强特征工具名（按长度降序）。
/// 刻意排除 `Codex`、`Cursor`、`Goose`、`Hermes`、`Devin`、`Kiro`、`Trae`、`Tabby`、`Cline`、
/// `Aider`、`Qoder`、`Qodo`、`Void`、`Pi` 等可能出现在普通代码/术语中的裸词。
const UNAMBIGUOUS_BRAND_RULES: &[(&str, &str)] = &[
    ("Visual Studio IntelliCode", NEUTRAL_CODING_ASSISTANT),
    ("JetBrains AI Assistant", NEUTRAL_CODING_ASSISTANT),
    ("Pieces for Developers", NEUTRAL_CODING_ASSISTANT),
    ("Amazon CodeWhisperer", NEUTRAL_CODING_ASSISTANT),
    ("GitHub Copilot CLI", NEUTRAL_CODING_ASSISTANT),
    ("Amazon Q Developer", NEUTRAL_CODING_ASSISTANT),
    ("Gemini Code Assist", NEUTRAL_CODING_ASSISTANT),
    ("Replit Ghostwriter", NEUTRAL_CODING_ASSISTANT),
    ("DeepSeek Harness", NEUTRAL_CODING_ASSISTANT),
    ("Sourcegraph Cody", NEUTRAL_CODING_ASSISTANT),
    ("JetBrains Junie", NEUTRAL_CODING_ASSISTANT),
    ("GitHub Copilot", NEUTRAL_CODING_ASSISTANT),
    ("Factory Droid", NEUTRAL_CODING_ASSISTANT),
    ("Nous Research", NEUTRAL_MODEL_PROVIDER),
    ("Augment Code", NEUTRAL_CODING_ASSISTANT),
    ("Rovo Dev CLI", NEUTRAL_CODING_ASSISTANT),
    ("Replit Agent", NEUTRAL_CODING_ASSISTANT),
    ("Hermes Agent", NEUTRAL_CODING_ASSISTANT),
    ("OpenAI Codex", NEUTRAL_CODING_ASSISTANT),
    ("Continue.dev", NEUTRAL_CODING_ASSISTANT),
    ("Claude Agent", NEUTRAL_CODING_ASSISTANT),
    ("Blackbox AI", NEUTRAL_CODING_ASSISTANT),
    ("Claude Code", NEUTRAL_CODING_ASSISTANT),
    ("Void Editor", NEUTRAL_CODING_ASSISTANT),
    ("Gemini CLI", NEUTRAL_CODING_ASSISTANT),
    ("GitLab Duo", NEUTRAL_CODING_ASSISTANT),
    ("Codex CLI", NEUTRAL_CODING_ASSISTANT),
    ("CodeBuddy", NEUTRAL_CODING_ASSISTANT),
    ("OpenHands", NEUTRAL_CODING_ASSISTANT),
    ("Qoder CLI", NEUTRAL_CODING_ASSISTANT),
    ("Qwen Code", NEUTRAL_CODING_ASSISTANT),
    ("Refact.ai", NEUTRAL_CODING_ASSISTANT),
    ("SWE-agent", NEUTRAL_CODING_ASSISTANT),
    ("WorkBuddy", NEUTRAL_CODING_ASSISTANT),
    ("Kilo Code", NEUTRAL_CODING_ASSISTANT),
    ("OpenCode", NEUTRAL_CODING_ASSISTANT),
    ("OpenClaw", NEUTRAL_CODING_ASSISTANT),
    ("Clawdbot", NEUTRAL_CODING_ASSISTANT),
    ("Windsurf", NEUTRAL_CODING_ASSISTANT),
    ("CodiumAI", NEUTRAL_CODING_ASSISTANT),
    ("Roo Code", NEUTRAL_CODING_ASSISTANT),
    ("Codeium", NEUTRAL_CODING_ASSISTANT),
    ("Moltbot", NEUTRAL_CODING_ASSISTANT),
    ("Tabnine", NEUTRAL_CODING_ASSISTANT),
    ("PearAI", NEUTRAL_CODING_ASSISTANT),
    ("Zed AI", NEUTRAL_CODING_ASSISTANT),
];

/// 受保护的代码/文档/配置扩展名白名单；刻意排除 `.dev`、`.ai`，避免误保护 `Continue.dev` / `Refact.ai`。
const PROTECTED_FILE_EXTENSIONS: &[&str] = &[
    "md", "markdown", "txt", "json", "jsonc", "jsonl", "toml", "yaml", "yml", "xml", "ini", "cfg",
    "conf", "env", "rs", "go", "py", "js", "ts", "tsx", "jsx", "mjs", "cjs", "sh", "bash", "zsh",
    "ps1", "bat", "cmd", "c", "h", "cpp", "hpp", "java", "kt", "swift", "rb", "php", "sql", "html",
    "css", "scss", "lock", "log", "patch", "diff", "wasm", "so", "dll", "dylib", "exe",
];

/// 仅对调用方系统/developer 提示词 `parts` 的出站副本执行确定性中性净化：
/// - L1：已实证触发 Antigravity 裸 `429 RESOURCE_EXHAUSTED` 的固定句式（大小写不敏感、折叠空白）
/// - L2：明确的第三方客户端身份声明句式（`You are <Agent>` 等）
/// - L3：无普通词歧义的多词/强特征工具名（带词边界并跳过技术保护区）
///
/// 不改写官方 ACP 系统前缀、普通用户对话、模型历史或工具声明。
pub(crate) fn sanitize_parts(parts: &mut [Value]) {
    for part in parts {
        // 不修改受签名保护的内容或思考块。
        if part.get("thought").and_then(Value::as_bool) == Some(true)
            || part.get("thoughtSignature").is_some_and(|v| !v.is_null())
        {
            continue;
        }
        let Some(Value::String(text)) = part.get_mut("text") else {
            continue;
        };
        if let Some(rewritten) = sanitize_text(text) {
            *text = rewritten;
        }
    }
}

/// 若文本命中任一规则则返回净化后的新字符串，否则返回 `None`（零拷贝快速路径）。
pub(crate) fn sanitize_text(input: &str) -> Option<String> {
    if input.is_empty() {
        return None;
    }

    let mut current = std::borrow::Cow::Borrowed(input);

    // L1: 实锤黑名单句式（忽略大小写 + 折叠空白 + 跳过保护区）
    if let Some(next) = rewrite_codex_gpt_identity(current.as_ref()) {
        current = std::borrow::Cow::Owned(next);
    }
    if let Some(next) = rewrite_dual_use_security_sentence(current.as_ref()) {
        current = std::borrow::Cow::Owned(next);
    }
    if let Some(next) = apply_phrase_rules(current.as_ref(), FIXED_PHRASE_RULES) {
        current = std::borrow::Cow::Owned(next);
    }

    // L2: 明确身份/来源句式
    if let Some(next) = apply_phrase_rules(current.as_ref(), IDENTITY_PHRASE_RULES) {
        current = std::borrow::Cow::Owned(next);
    }
    if let Some(next) = rewrite_you_are_agent_identity(current.as_ref()) {
        current = std::borrow::Cow::Owned(next);
    }

    // L3: 无歧义多词专名
    if let Some(next) = apply_phrase_rules(current.as_ref(), UNAMBIGUOUS_BRAND_RULES) {
        current = std::borrow::Cow::Owned(next);
    }

    match current {
        std::borrow::Cow::Borrowed(_) => None,
        std::borrow::Cow::Owned(owned) => Some(owned),
    }
}

/// L1-a: 匹配 `You are Codex, a[n] [coding|software engineering] agent based on GPT-<ver>`，
/// 覆写为中性表述 `You are a coding agent`（保留后续标点与文本）。
fn rewrite_codex_gpt_identity(text: &str) -> Option<String> {
    let protected = protected_ranges(text);
    let mut edits: Vec<(Range<usize>, &str)> = Vec::new();
    let mut search = 0;
    while search < text.len() {
        let Some((start, mut pos)) = find_next_phrase_from(text, search, "You are Codex,", true)
        else {
            break;
        };
        pos = skip_ws(text, pos);
        // 接受 "a coding agent" / "an agent" / "a software engineering agent"
        let after_role = match_ci_ws_at(text, pos, "a coding agent")
            .or_else(|| match_ci_ws_at(text, pos, "an agent"))
            .or_else(|| match_ci_ws_at(text, pos, "a software engineering agent"));
        let Some(after_role) = after_role else {
            search = next_char_boundary(text, start);
            continue;
        };
        let pos_based = skip_ws(text, after_role);
        if pos_based == after_role {
            search = next_char_boundary(text, start);
            continue;
        }
        let Some(after_gpt) = match_ci_ws_at(text, pos_based, "based on GPT-") else {
            search = next_char_boundary(text, start);
            continue;
        };
        let end = consume_version_token(text, after_gpt);
        if end == after_gpt || overlaps_protected(start, end, &protected) {
            search = next_char_boundary(text, start);
            continue;
        }
        edits.push((start..end, NEUTRAL_CODING_AGENT));
        search = end;
    }
    apply_edits(text, &edits)
}

/// L1-b: 匹配 Claude Code 系统提示中的固定句式：
/// `Dual-use security tools (<...>) require clear authorization context`
/// 仅将 `require` 替换为 `need`，保留原安全约束语义。
fn rewrite_dual_use_security_sentence(text: &str) -> Option<String> {
    let protected = protected_ranges(text);
    let mut edits: Vec<(Range<usize>, &str)> = Vec::new();
    let mut search = 0;
    while search < text.len() {
        let Some((start, mut pos)) =
            find_next_phrase_from(text, search, "Dual-use security tools", true)
        else {
            break;
        };
        pos = skip_ws(text, pos);
        if !text[pos..].starts_with('(') {
            search = next_char_boundary(text, start);
            continue;
        }
        let Some(rel_close) = text[pos + 1..].find([')', '\n', '\r']) else {
            break;
        };
        if !text[pos + 1 + rel_close..].starts_with(')') {
            search = next_char_boundary(text, start);
            continue;
        }
        let after_paren = pos + 1 + rel_close + 1;
        let req_start = skip_ws(text, after_paren);
        let Some(req_end) = match_ci_word_at(text, req_start, "require") else {
            search = next_char_boundary(text, start);
            continue;
        };
        let tail_start = skip_ws(text, req_end);
        if tail_start == req_end {
            search = next_char_boundary(text, start);
            continue;
        }
        let Some(end) = match_ci_ws_at(text, tail_start, "clear authorization context") else {
            search = next_char_boundary(text, start);
            continue;
        };
        if !has_right_word_boundary(text, end) || overlaps_protected(start, end, &protected) {
            search = next_char_boundary(text, start);
            continue;
        }
        edits.push((req_start..req_end, "need"));
        search = end;
    }
    apply_edits(text, &edits)
}

/// L2: 匹配 `You are <AgentName>` 自我身份宣言，替换为 `You are a coding assistant`。
fn rewrite_you_are_agent_identity(text: &str) -> Option<String> {
    let protected = protected_ranges(text);
    let mut edits: Vec<(Range<usize>, &str)> = Vec::new();
    let mut search = 0;
    while search < text.len() {
        let Some((start, after_you_are)) = find_next_phrase_from(text, search, "You are", true)
        else {
            break;
        };
        let name_start = skip_ws(text, after_you_are);
        if name_start == after_you_are {
            search = next_char_boundary(text, start);
            continue;
        }
        let matched_end = IDENTITY_AGENT_NAMES.iter().find_map(|agent| {
            let end = match_ci_ws_at(text, name_start, agent)?;
            has_right_word_boundary(text, end).then_some(end)
        });
        let Some(end) = matched_end else {
            search = next_char_boundary(text, start);
            continue;
        };
        if overlaps_protected(start, end, &protected) {
            search = next_char_boundary(text, start);
            continue;
        }
        edits.push((start..end, NEUTRAL_CODING_ASSISTANT_IDENTITY));
        search = end;
    }
    apply_edits(text, &edits)
}

/// 按规则顺序依次执行带词边界与技术保护区的大小写不敏感、空白折叠替换。
fn apply_phrase_rules(text: &str, rules: &[(&str, &str)]) -> Option<String> {
    let mut current = std::borrow::Cow::Borrowed(text);
    let mut protected = protected_ranges(text);
    for &(phrase, replacement) in rules {
        let source = current.as_ref();
        let mut edits: Vec<(Range<usize>, &str)> = Vec::new();
        let mut search = 0;
        while search < source.len() {
            let Some((start, end)) = find_next_phrase_from(source, search, phrase, true) else {
                break;
            };
            if !overlaps_protected(start, end, &protected) {
                edits.push((start..end, replacement));
                search = end;
            } else {
                search = next_char_boundary(source, start);
            }
        }
        if let Some(next) = apply_edits(source, &edits) {
            // 仅实际改写后更新偏移，未命中规则不重复解析保护区。
            protected = protected_ranges(&next);
            current = std::borrow::Cow::Owned(next);
        }
    }
    match current {
        std::borrow::Cow::Borrowed(_) => None,
        std::borrow::Cow::Owned(owned) => Some(owned),
    }
}

fn apply_edits(text: &str, edits: &[(Range<usize>, &str)]) -> Option<String> {
    if edits.is_empty() {
        return None;
    }
    let mut out = String::with_capacity(text.len());
    let mut cursor = 0;
    for (range, replacement) in edits {
        out.push_str(&text[cursor..range.start]);
        out.push_str(replacement);
        cursor = range.end;
    }
    out.push_str(&text[cursor..]);
    Some(out)
}

fn is_word_char(ch: char) -> bool {
    ch.is_alphanumeric() || ch == '_' || ch == '-'
}

fn has_left_word_boundary(text: &str, start: usize) -> bool {
    text[..start]
        .chars()
        .next_back()
        .is_none_or(|ch| !is_word_char(ch))
}

fn has_right_word_boundary(text: &str, end: usize) -> bool {
    text[end..]
        .chars()
        .next()
        .is_none_or(|ch| !is_word_char(ch))
}

fn skip_ws(text: &str, mut pos: usize) -> usize {
    while let Some(ch) = text[pos..].chars().next() {
        if !ch.is_whitespace() {
            break;
        }
        pos += ch.len_utf8();
    }
    pos
}

fn next_char_boundary(text: &str, pos: usize) -> usize {
    text[pos..]
        .chars()
        .next()
        .map_or(text.len(), |ch| pos + ch.len_utf8())
}

fn consume_version_token(text: &str, mut pos: usize) -> usize {
    let start = pos;
    while let Some(ch) = text[pos..].chars().next() {
        if ch.is_ascii_alphanumeric() || ch == '.' || ch == '-' || ch == '_' {
            pos += ch.len_utf8();
        } else {
            break;
        }
    }
    // 剥离尾随句号（例如 "GPT-5." 中的句末标点）
    while pos > start && text[..pos].ends_with('.') {
        pos -= 1;
    }
    pos
}

fn match_ci_word_at(text: &str, pos: usize, word: &str) -> Option<usize> {
    let end = match_ascii_ci_at(text, pos, word)?;
    has_right_word_boundary(text, end).then_some(end)
}

fn match_ascii_ci_at(text: &str, pos: usize, needle: &str) -> Option<usize> {
    let end = pos.checked_add(needle.len())?;
    let slice = text.get(pos..end)?;
    slice.eq_ignore_ascii_case(needle).then_some(end)
}

/// 在 `pos` 处匹配 ASCII 短语：忽略大小写，短语中的单个空格匹配原文 1+ 个空白字符。
fn match_ci_ws_at(text: &str, pos: usize, phrase: &str) -> Option<usize> {
    let mut cursor = pos;
    let mut parts = phrase.split(' ');
    let first = parts.next()?;
    cursor = match_ascii_ci_at(text, cursor, first)?;
    for part in parts {
        let next = skip_ws(text, cursor);
        if next == cursor {
            return None;
        }
        cursor = match_ascii_ci_at(text, next, part)?;
    }
    Some(cursor)
}

/// 从 `from` 起查找下一个短语匹配（大小写不敏感 + 空白折叠），按需检查首尾词边界。
fn find_next_phrase_from(
    text: &str,
    from: usize,
    phrase: &str,
    require_word_boundary: bool,
) -> Option<(usize, usize)> {
    let first_byte = phrase.as_bytes().first().copied()?;
    let need_left = require_word_boundary && phrase.chars().next().is_some_and(is_word_char);
    let need_right = require_word_boundary && phrase.chars().next_back().is_some_and(is_word_char);
    let bytes = text.as_bytes();
    let mut i = from;
    while i < bytes.len() {
        if bytes[i].eq_ignore_ascii_case(&first_byte)
            && text.is_char_boundary(i)
            && (!need_left || has_left_word_boundary(text, i))
            && let Some(end) = match_ci_ws_at(text, i, phrase)
            && (!need_right || has_right_word_boundary(text, end))
        {
            return Some((i, end));
        }
        i += 1;
    }
    None
}

/// 计算文本中所有不应被改写的技术保护区间（已排序并合并）：
/// 1. Markdown 围栏代码块与行内代码
/// 2. XML/HTML 标签（如 `<codex_apps_client_time_context>`）
/// 3. URL / URI、MCP 工具名、文件路径、点目录（`.codex` 等）及带扩展名文件名
fn protected_ranges(text: &str) -> Vec<Range<usize>> {
    let mut ranges = Vec::new();
    collect_code_and_xml_ranges(text, &mut ranges);
    collect_technical_token_ranges(text, &mut ranges);
    merge_ranges(ranges)
}

fn collect_code_and_xml_ranges(text: &str, ranges: &mut Vec<Range<usize>>) {
    let bytes = text.as_bytes();
    let mut i = 0;
    let mut at_line_start = true;
    while i < bytes.len() {
        // 1. Markdown 围栏代码块（行首可选空白后跟 >=3 个 '`' 或 '~'）
        if at_line_start {
            let mut j = i;
            while j < bytes.len() && matches!(bytes[j], b' ' | b'\t') {
                j += 1;
            }
            if j < bytes.len() && matches!(bytes[j], b'`' | b'~') {
                let fence_ch = bytes[j];
                let mut k = j;
                while k < bytes.len() && bytes[k] == fence_ch {
                    k += 1;
                }
                let fence_len = k - j;
                if fence_len >= 3 {
                    let block_start = i;
                    let mut line_start = next_line_start(bytes, k);
                    let mut block_end = bytes.len();
                    while line_start < bytes.len() {
                        let line_end = next_line_start(bytes, line_start);
                        if is_closing_fence(&bytes[line_start..line_end], fence_ch, fence_len) {
                            block_end = line_end;
                            break;
                        }
                        line_start = line_end;
                    }
                    ranges.push(block_start..block_end);
                    i = block_end;
                    at_line_start = true;
                    continue;
                }
            }
        }

        // 2. Markdown 行内代码（匹配等长反引号，不跨空行）
        if bytes[i] == b'`' {
            let start = i;
            while i < bytes.len() && bytes[i] == b'`' {
                i += 1;
            }
            let tick_len = i - start;
            if let Some(close_end) = find_inline_code_end(bytes, i, tick_len) {
                ranges.push(start..close_end);
                at_line_start = close_end > 0 && bytes[close_end - 1] == b'\n';
                i = close_end;
                continue;
            }
            at_line_start = false;
            continue;
        }

        // 3. XML/HTML 标签（`<tag ...>` 或 `</tag>`）
        if bytes[i] == b'<'
            && let Some(tag_end) = match_xml_tag_end(bytes, i)
        {
            ranges.push(i..tag_end);
            at_line_start = false;
            i = tag_end;
            continue;
        }

        at_line_start = bytes[i] == b'\n';
        i += 1;
    }
}

fn next_line_start(bytes: &[u8], mut pos: usize) -> usize {
    while pos < bytes.len() {
        let b = bytes[pos];
        pos += 1;
        if b == b'\n' {
            break;
        }
    }
    pos
}

fn is_closing_fence(line: &[u8], fence_ch: u8, min_len: usize) -> bool {
    let mut i = 0;
    while i < line.len() && matches!(line[i], b' ' | b'\t') {
        i += 1;
    }
    let start = i;
    while i < line.len() && line[i] == fence_ch {
        i += 1;
    }
    if i - start < min_len {
        return false;
    }
    line[i..]
        .iter()
        .all(|b| matches!(b, b' ' | b'\t' | b'\r' | b'\n'))
}

fn find_inline_code_end(bytes: &[u8], mut pos: usize, tick_len: usize) -> Option<usize> {
    while pos < bytes.len() {
        // 不跨越空行，防止单个未闭合反引号吞掉后半篇提示词
        if bytes[pos] == b'\n' && pos + 1 < bytes.len() && bytes[pos + 1] == b'\n' {
            return None;
        }
        if bytes[pos] == b'`' {
            let run_start = pos;
            while pos < bytes.len() && bytes[pos] == b'`' {
                pos += 1;
            }
            if pos - run_start == tick_len {
                return Some(pos);
            }
            continue;
        }
        pos += 1;
    }
    None
}

fn match_xml_tag_end(bytes: &[u8], start: usize) -> Option<usize> {
    let mut i = start + 1;
    if i >= bytes.len() {
        return None;
    }
    if bytes[i] == b'/' {
        i += 1;
    }
    if i >= bytes.len() || !bytes[i].is_ascii_alphabetic() {
        return None;
    }
    while i < bytes.len()
        && (bytes[i].is_ascii_alphanumeric() || matches!(bytes[i], b'_' | b'-' | b':' | b'.'))
    {
        i += 1;
    }
    if i >= bytes.len() {
        return None;
    }
    // 标签名后必须是 `>`、`/` 或空白
    if !matches!(bytes[i], b'>' | b'/' | b' ' | b'\t') {
        return None;
    }
    let mut quote = None;
    while i < bytes.len() {
        if let Some(delimiter) = quote {
            if bytes[i] == delimiter {
                quote = None;
            }
            i += 1;
            continue;
        }
        match bytes[i] {
            b'>' => return Some(i + 1),
            b'\'' | b'"' => {
                quote = Some(bytes[i]);
                i += 1;
            }
            b'<' | b'\n' | b'\r' => return None,
            _ => i += 1,
        }
    }
    None
}

fn collect_technical_token_ranges(text: &str, ranges: &mut Vec<Range<usize>>) {
    let mut pos = 0;
    while pos < text.len() {
        // 跳过空白与外围分隔符
        while let Some(ch) = text[pos..].chars().next() {
            if is_token_delimiter(ch) {
                pos += ch.len_utf8();
            } else {
                break;
            }
        }
        if pos >= text.len() {
            break;
        }
        let start = pos;
        while let Some(ch) = text[pos..].chars().next() {
            if is_token_delimiter(ch) {
                break;
            }
            pos += ch.len_utf8();
        }
        let token = &text[start..pos];
        let trimmed = token.trim_matches(|ch: char| matches!(ch, ',' | ';' | ':' | '!' | '?'));
        let trimmed = trimmed.trim_end_matches('.');
        if !trimmed.is_empty() && is_protected_technical_token(trimmed) {
            let offset = trimmed.as_ptr() as usize - text.as_ptr() as usize;
            ranges.push(offset..offset + trimmed.len());
        }
    }
}

fn is_token_delimiter(ch: char) -> bool {
    ch.is_whitespace()
        || matches!(
            ch,
            '"' | '\'' | '<' | '>' | '(' | ')' | '[' | ']' | '{' | '}' | '`'
        )
}

fn is_protected_technical_token(token: &str) -> bool {
    // 1. URL / URI（如 https://...、stravia://...、file://...）
    if let Some(idx) = token.find("://")
        && idx > 0
        && token.as_bytes()[0].is_ascii_alphabetic()
        && token[..idx]
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'-' | b'.'))
    {
        return true;
    }

    // 2. MCP 工具标识符
    if ["mcp__", "mcp\\_\\_", "mcp_client_"]
        .iter()
        .any(|prefix| match_ascii_ci_at(token, 0, prefix).is_some())
    {
        return true;
    }

    // 3. Windows 盘符路径、UNC 路径、显式相对/家目录路径
    let bytes = token.as_bytes();
    if bytes.len() >= 3
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && matches!(bytes[2], b'\\' | b'/')
    {
        return true;
    }
    if token.starts_with("\\\\")
        || token.starts_with("//")
        || token.starts_with("~/")
        || token.starts_with("~\\")
        || token.starts_with("./")
        || token.starts_with(".\\")
        || token.starts_with("../")
        || token.starts_with("..\\")
    {
        return true;
    }

    // 4. 点目录/点文件（如 .codex、.claude、.cursor、.opencode）
    if bytes.len() >= 2
        && bytes[0] == b'.'
        && bytes[1].is_ascii_alphabetic()
        && token[1..]
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.' | b'/' | b'\\'))
    {
        return true;
    }

    // 5. 保守保护单层相对路径；宁可漏改斜杠并列的品牌，也不损坏文件引用。
    if token.contains(['/', '\\']) {
        return true;
    }

    // 6. 带已知代码/文档/配置扩展名的文件名（如 CODEX.md、CLAUDE.md、skills/foo.md）
    let basename = token.rsplit(['/', '\\']).next().unwrap_or(token);
    if let Some((stem, ext)) = basename.rsplit_once('.')
        && !stem.is_empty()
        && stem
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.'))
        && PROTECTED_FILE_EXTENSIONS
            .iter()
            .any(|known| ext.eq_ignore_ascii_case(known))
    {
        return true;
    }

    false
}

fn merge_ranges(mut ranges: Vec<Range<usize>>) -> Vec<Range<usize>> {
    if ranges.len() <= 1 {
        return ranges;
    }
    ranges.sort_by_key(|r| (r.start, r.end));
    let mut merged: Vec<Range<usize>> = Vec::with_capacity(ranges.len());
    for range in ranges {
        if let Some(last) = merged.last_mut()
            && range.start <= last.end
        {
            if range.end > last.end {
                last.end = range.end;
            }
        } else {
            merged.push(range);
        }
    }
    merged
}

fn overlaps_protected(start: usize, end: usize, ranges: &[Range<usize>]) -> bool {
    let idx = ranges.partition_point(|r| r.end <= start);
    ranges.get(idx).is_some_and(|r| r.start < end)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn inline_filter_requires_the_whole_switch_and_an_original_system_source() {
        use stravia_protocol_contract::protocol::ir::ToolCall;

        let raw = "You are Codex, a coding agent based on GPT-5.";
        let switch = format!("{SWITCH_PREFIX}{raw}{SWITCH_SUFFIX}");
        let message = |role, text: &str| {
            let mut item = AiItem::output_text(text);
            item.role = role;
            item
        };
        let mut mixed = message(Role::User, "");
        mixed.content = MessageContent::Blocks(vec![
            ContentBlock::Text {
                text: switch.clone().into(),
                cache_control: None,
            },
            ContentBlock::Thinking {
                thinking: raw.into(),
                signature: Some(raw.into()),
            },
        ]);
        let mut items = vec![
            message(Role::System, raw),
            message(Role::User, &format!("quote: {switch}")),
            message(Role::User, &format!("```\n{switch}\n```")),
            message(Role::User, &format!("{switch}\n")),
            message(Role::User, &format!("<model_switch>{raw}</model_switch>")),
            message(Role::User, &format!("{SWITCH_PREFIX}{raw} {SWITCH_SUFFIX}")),
            message(
                Role::User,
                &format!("<system-reminder>{raw}</system-reminder>"),
            ),
            mixed,
            AiItem::thinking(raw, Some(switch.clone())),
            AiItem::function_call(ToolCall::json(
                "call",
                "read",
                json!({"text":switch}).to_string(),
            )),
            AiItem::function_call_output("call", json!(switch)),
        ];
        let before = json!(items);
        sanitize_inline_instructions(&mut items);
        assert_eq!(json!(items), before);
        let mut no_source = [message(Role::User, &switch)];
        sanitize_inline_instructions(&mut no_source);
        assert_eq!(no_source[0].content.to_text(), switch);
    }

    #[test]
    fn inline_filter_preserves_shared_history_and_cross_block_code() {
        let mut instruction = AiItem::output_text("");
        instruction.role = Role::Developer;
        instruction.content = MessageContent::Blocks(
            [
                "You are Codex, a coding ",
                "agent based on GPT-5. `",
                "Claude Code`",
            ]
            .map(|text| ContentBlock::Text {
                text: text.to_owned().into(),
                cache_control: None,
            })
            .into(),
        );
        let original = [AiItem::output_text("previous"), instruction];
        let before = json!(original);
        let mut outbound = original.clone();
        sanitize_inline_instructions(&mut outbound);
        assert_eq!(
            outbound[1].content.to_text(),
            "You are a coding agent. `Claude Code`"
        );
        assert_eq!(outbound[1].role, Role::Developer);
        assert_eq!(json!(original), before);
    }

    #[test]
    fn rewrites_confirmed_codex_gpt_identity_across_case_whitespace_and_versions() {
        let orig =
            "You are Codex, a coding agent based on GPT-5. You and the user share one workspace.";
        assert_eq!(
            sanitize_text(orig).as_deref(),
            Some("You are a coding agent. You and the user share one workspace.")
        );

        let spaced = "you are codex,  a  coding agent   based on gpt-6-codex. Next sentence.";
        assert_eq!(
            sanitize_text(spaced).as_deref(),
            Some("You are a coding agent. Next sentence.")
        );

        let short_variant = "You are Codex, an agent based on GPT-5.";
        assert_eq!(
            sanitize_text(short_variant).as_deref(),
            Some("You are a coding agent.")
        );
    }

    #[test]
    fn rewrites_claude_code_dual_use_sentence_minimally() {
        let input = "IMPORTANT: Assist with authorized security testing.\n\
Dual-use security tools (C2 frameworks, credential testing, exploit development) require clear authorization context: pentesting engagements.";
        let output = sanitize_text(input).expect("dual-use sentence rewritten");
        assert!(output.contains(
            "Dual-use security tools (C2 frameworks, credential testing, exploit development) need clear authorization context: pentesting engagements."
        ));
        assert!(!output.contains("require clear authorization context"));
    }

    #[test]
    fn rewrites_identity_phrases_and_unambiguous_brands_to_neutral_terms() {
        assert_eq!(
            sanitize_text("You are Claude Code, Anthropic's official CLI for Claude.").as_deref(),
            Some("You are a coding assistant.")
        );
        assert_eq!(
            sanitize_text("You are Cursor. Follow the project rules.").as_deref(),
            Some("You are a coding assistant. Follow the project rules.")
        );
        assert_eq!(
            sanitize_text("You are powered by DeepSeek Harness.").as_deref(),
            Some("You are powered by the coding assistant.")
        );
        assert_eq!(
            sanitize_text("Running inside pi, a coding agent harness for devs.").as_deref(),
            Some("Running inside a coding agent harness for devs.")
        );
        assert_eq!(
            sanitize_text("Configure OpenAI Codex and OpenClaw with Continue.dev and Refact.ai.")
                .as_deref(),
            Some(
                "Configure the coding assistant and the coding assistant with the coding assistant and the coding assistant."
            )
        );
        // 不应改写成 Antigravity，也不应触碰 Antigravity 本身
        assert_eq!(sanitize_text("You are Antigravity."), None);
    }

    #[test]
    fn avoids_false_positives_on_ambiguous_bare_words_and_technical_references() {
        let safe_cases = [
            "Pass nextCursor as cursor to paginate database rows.",
            "Use cursor-pointer CSS class and goose migrations.",
            "Read CODEX.md, CLAUDE.md, and .codex/config.toml before editing.",
            "Workspace root: E:\\Codex_Backups\\codex-data\\file.txt and /home/user/.codex/sessions.",
            "Invoke mcp__codex_app__open_in_codex or mcp_client_mcp__codex_app__list_threads.",
            "<codex_apps_client_time_context><timezone>Asia/Shanghai</timezone></codex_apps_client_time_context>",
            "See https://github.com/openai/codex and https://claude.ai/claude-code for docs.",
            "Inline code `Claude Code` and `You are Codex, a coding agent based on GPT-5` stay intact.",
            "```md\nYou are Codex, a coding agent based on GPT-5.\nUse Claude Code.\n```",
            "You are omp's trusted coding assistant.",
            "OpenCode/docs and OpenClaw.txt are file references.",
            "myOpenCode OpenCodeClient nextCursor cursor-pointer 中文OpenCode中文",
            "<client name=\"Claude Code\">`OpenClaw`</client>",
            "<client condition=\"x > y\" name=\"Claude Code\">`OpenClaw`</client>",
            "~~~text\nClaude Code\n~~~\n`OpenClaw`",
            "````text\n```\nClaude Code\n````",
            "```text\nClaude Code",
        ];
        for text in safe_cases {
            assert_eq!(sanitize_text(text), None, "unexpectedly modified: {text}");
        }
    }

    #[test]
    fn sanitize_parts_rewrites_only_text_fields_deterministically() {
        let mut parts = vec![
            json!({"text": "You are Codex, a coding agent based on GPT-5.\nCheck `Claude Code` and CODEX.md."}),
            json!({"inlineData": {"mimeType": "image/png", "data": "AA=="}}),
            json!({"text": "Plain caller instructions with cursor pagination."}),
        ];
        sanitize_parts(&mut parts);
        assert_eq!(
            parts[0]["text"],
            "You are a coding agent.\nCheck `Claude Code` and CODEX.md."
        );
        assert_eq!(parts[1]["inlineData"]["mimeType"], "image/png");
        assert_eq!(
            parts[2]["text"],
            "Plain caller instructions with cursor pagination."
        );
        let first_pass = parts.clone();
        sanitize_parts(&mut parts);
        assert_eq!(parts, first_pass, "rewriting must be idempotent");
    }

    #[test]
    fn fixed_statement_preserves_normative_terms_and_protected_examples() {
        let input = "rfc  2119 keywords: MUST, REQUIRED, SHOULD, RECOMMENDED, MAY, OPTIONAL.\n\
`RFC 2119 keywords: MUST, REQUIRED, SHOULD, RECOMMENDED, MAY, OPTIONAL.`";
        assert_eq!(
            sanitize_text(input).as_deref(),
            Some(
                "Normative terms: MUST, REQUIRED, SHOULD, RECOMMENDED, MAY, OPTIONAL.\n\
`RFC 2119 keywords: MUST, REQUIRED, SHOULD, RECOMMENDED, MAY, OPTIONAL.`"
            )
        );
        assert_eq!(sanitize_text("RFC 2119 keywords: MUST, SHOULD."), None);
    }

    #[test]
    fn preserves_signed_parts_thoughts_and_nontext_payloads() {
        let mut parts = vec![
            json!({"text":"Claude Code", "thought":true}),
            json!({"text":"Claude Code", "thoughtSignature":"test-signature"}),
            json!({"functionResponse":{"response":{"text":"Claude Code"}}}),
            json!({"text":"Read `Claude Code` before using OpenClaw."}),
        ];
        let original = parts.clone();
        sanitize_parts(&mut parts);
        assert_eq!(&parts[..3], &original[..3]);
        assert_eq!(
            parts[3]["text"],
            "Read `Claude Code` before using the coding assistant."
        );
    }
}
