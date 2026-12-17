//! Bundled Betterleaks offline credential detection.
//!
//! Each model-text field is one virtual source with an empty trusted path. File
//! rules and path filters are compiled and evaluated, never inferred from text.
//! File-only findings therefore cannot identify a secret in a model-text field.
//! Inline `gitleaks:allow` comments are not honored: model text is untrusted.
//! No decoding passes or network validation are performed. Component context
//! never crosses model-text field boundaries. Report-only confidence mutations
//! are evaluated but do not gate local protection.
#[path = "detection/cl100k.rs"]
mod cl100k;
#[path = "detection/expression.rs"]
mod expression;
#[path = "detection/pattern.rs"]
mod pattern;
#[path = "detection/user_rules.rs"]
mod user_rules;

pub use user_rules::CompiledCustomRules;

use super::RedactionError;
use aho_corasick::{AhoCorasick, AhoCorasickKind, MatchKind};
use expression::{Context, Program, WordList};
use pattern::Regex;
use serde::{Deserialize, Serialize};
use std::borrow::Cow;
use std::collections::{BTreeSet, HashMap, HashSet};
use std::sync::{Arc, OnceLock};

#[derive(Clone, Serialize)]
pub struct CredentialRuleCatalog {
    pub rules: Vec<CredentialRule>,
    pub prefilter: String,
    pub filter: String,
}

#[derive(Clone, Serialize)]
pub struct CredentialRule {
    pub id: String,
    pub name: String,
    pub target: String,
    pub description: String,
    pub regex: Option<String>,
    pub path: Option<String>,
    pub secret_group: usize,
    pub keywords: Vec<String>,
    pub filter: String,
    pub components: Vec<CredentialRuleComponent>,
    pub skip_report: bool,
    pub specificity: i64,
    pub confidence: String,
    /// 是否参与检测与出站替换；目录本身是静态的，由管理端按当前设置填写。
    pub enabled: bool,
}

#[derive(Clone, Deserialize, Serialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct CredentialRuleComponent {
    pub id: String,
    #[serde(default)]
    pub within: String,
    #[serde(default)]
    pub optional: bool,
}

#[derive(Serialize)]
pub struct CredentialMatch {
    pub rule_id: String,
    pub start: usize,
    pub end: usize,
    pub start_line: usize,
    pub start_column: usize,
    pub end_line: usize,
    pub end_column: usize,
}

/// 与「密钥匹配测试」同形的命中位置，另标记秘密字面值是否等于给定明文。
#[derive(Clone, Serialize)]
pub struct CredentialTextMatch {
    pub rule_id: String,
    pub start: usize,
    pub end: usize,
    pub start_line: usize,
    pub start_column: usize,
    pub end_line: usize,
    pub end_column: usize,
    pub hit: bool,
}

pub(super) struct DetectedCredential {
    pub secret: String,
    pub findings: Vec<DetectedFinding>,
}

pub(super) struct DetectedFinding {
    pub rule_id: String,
    pub source_index: usize,
    pub start: usize,
    pub end: usize,
}

fn detector() -> Result<&'static Detector> {
    static DETECTOR: OnceLock<Result<Detector>> = OnceLock::new();
    DETECTOR
        .get_or_init(Detector::new)
        .as_ref()
        .map_err(|error| *error)
}

fn load_snapshot() -> Result<Snapshot> {
    let raw = zstd::stream::decode_all(
        &include_bytes!(concat!(env!("OUT_DIR"), "/betterleaks.toml.zst"))[..],
    )
    .map_err(|_| RedactionError::Detection)?;
    let text = std::str::from_utf8(&raw).map_err(|_| RedactionError::Detection)?;
    let mut snapshot: Snapshot = toml::from_str(text).map_err(|_| RedactionError::Detection)?;
    if snapshot.title.is_empty()
        || snapshot.min_version.is_empty()
        || snapshot.betterleaks_min_version.is_empty()
    {
        return Err(RedactionError::Detection);
    }
    canonicalize_betterleaks(&mut snapshot);
    Ok(snapshot)
}

fn catalog_static() -> Result<&'static CredentialRuleCatalog> {
    static CATALOG: std::sync::LazyLock<Result<CredentialRuleCatalog>> =
        std::sync::LazyLock::new(|| {
            let snapshot = load_snapshot()?;
            let mut seen = HashSet::with_capacity(snapshot.rules.len());
            for rule in &snapshot.rules {
                if rule.id.is_empty()
                    || !seen.insert(rule.id.as_str())
                    || rule.description.is_empty()
                    || !matches!(rule.confidence.as_str(), "low" | "medium" | "high")
                {
                    return Err(RedactionError::Detection);
                }
            }
            Ok(CredentialRuleCatalog {
                prefilter: snapshot.prefilter,
                filter: snapshot.filter,
                rules: snapshot
                    .rules
                    .into_iter()
                    .map(|source| {
                        // 名称与检测对象直接来自规则身份，不维护第二份手工目录。
                        let name = source
                            .id
                            .split('-')
                            .map(|word| {
                                let mut chars = word.chars();
                                match chars.next() {
                                    Some(first) => {
                                        first.to_uppercase().collect::<String>() + chars.as_str()
                                    }
                                    None => String::new(),
                                }
                            })
                            .collect::<Vec<_>>()
                            .join(" ");
                        CredentialRule {
                            id: source.id,
                            target: name.clone(),
                            name,
                            description: source.description,
                            regex: source.regex,
                            path: source.path,
                            secret_group: source.secret_group,
                            keywords: source.keywords,
                            filter: source.filter,
                            components: source.components,
                            skip_report: source.skip_report,
                            specificity: source.specificity,
                            confidence: source.confidence,
                            enabled: true,
                        }
                    })
                    .collect(),
            })
        });
    CATALOG.as_ref().map_err(|error| *error)
}

/// 仅解析并规范化内置规则目录的 ID 集合，不编译正则、Aho-Corasick 或分词器；
/// 供启动迁移快速校验规则归因使用。
pub fn builtin_rule_ids() -> Result<Vec<String>> {
    static IDS: std::sync::LazyLock<Result<Vec<String>>> = std::sync::LazyLock::new(|| {
        let snapshot = load_snapshot()?;
        let mut seen = HashSet::with_capacity(snapshot.rules.len());
        let mut out = Vec::with_capacity(snapshot.rules.len());
        for rule in snapshot.rules {
            if rule.id.is_empty() || !seen.insert(rule.id.clone()) {
                return Err(RedactionError::Detection);
            }
            out.push(rule.id);
        }
        Ok(out)
    });
    IDS.as_ref().cloned().map_err(|error| *error)
}

/// 规则目录展示不触发正则引擎、Aho-Corasick 或分词器的编译。
pub async fn rule_catalog() -> Result<CredentialRuleCatalog> {
    tokio::task::spawn_blocking(|| Ok(catalog_static()?.clone()))
        .await
        .map_err(|_| RedactionError::Detection)?
}

/// 一次检测使用的规则集：全部内置规则减去被禁用的，加上已启用的自定义规则。
#[derive(Clone)]
pub(super) struct Rules {
    pub custom: Arc<CompiledCustomRules>,
    pub disabled: Arc<BTreeSet<String>>,
}

pub(super) async fn detect(texts: Vec<String>, rules: Rules) -> Result<Vec<DetectedCredential>> {
    tokio::task::spawn_blocking(move || {
        let texts: Vec<&str> = texts.iter().map(String::as_str).collect();
        detect_all(&texts, &rules)
    })
    .await
    .map_err(|_| RedactionError::Detection)?
}

/// 内置与自定义规则共用一份按秘密去重的结果；同一秘密的命中位置合并保留。
fn detect_all(texts: &[&str], rules: &Rules) -> Result<Vec<DetectedCredential>> {
    let mut credentials = detector()?.detect(texts, &rules.disabled)?;
    for extra in rules.custom.detect(texts) {
        match credentials
            .iter_mut()
            .find(|credential| credential.secret == extra.secret)
        {
            Some(existing) => existing.findings.extend(extra.findings),
            None => credentials.push(extra),
        }
    }
    Ok(credentials)
}

/// 与 `Detector::find` 使用同一套判定：已有脱敏标记是协议原子，不能再被命中。
fn reference_ranges(raw: &str) -> Vec<std::ops::Range<usize>> {
    raw.match_indices(super::marker::PREFIX)
        .filter_map(|(start, _)| {
            super::marker::reference_prefix(&raw[start..])
                .map(|reference| start..start + reference.len())
        })
        .collect()
}

pub(super) async fn test_text(text: String, rules: Rules) -> Result<Vec<CredentialMatch>> {
    tokio::task::spawn_blocking(move || {
        Ok(positioned(&text, &rules, None)?
            .into_iter()
            .map(|found| CredentialMatch {
                rule_id: found.rule_id,
                start: found.start,
                end: found.end,
                start_line: found.start_line,
                start_column: found.start_column,
                end_line: found.end_line,
                end_column: found.end_column,
            })
            .collect())
    })
    .await
    .map_err(|_| RedactionError::Detection)?
}

/// 只读定位一段文本中的命中；`secret` 给定时标记秘密字面值等于它的匹配。
pub(super) async fn locate_text(
    text: String,
    secret: Option<String>,
    rules: Rules,
) -> Result<Vec<CredentialTextMatch>> {
    tokio::task::spawn_blocking(move || positioned(&text, &rules, secret.as_deref()))
        .await
        .map_err(|_| RedactionError::Detection)?
}

fn positioned(text: &str, rules: &Rules, secret: Option<&str>) -> Result<Vec<CredentialTextMatch>> {
    let mut findings: Vec<_> = detect_all(&[text], rules)?
        .into_iter()
        .flat_map(|credential| {
            let hit = secret.is_some_and(|secret| credential.secret == secret);
            credential
                .findings
                .into_iter()
                .map(move |finding| (finding, hit))
        })
        .collect();
    findings
        .sort_by(|(a, _), (b, _)| (a.start, a.end, &a.rule_id).cmp(&(b.start, b.end, &b.rule_id)));
    let mut matches = Vec::with_capacity(findings.len());
    let mut previous_start = 0;
    let mut start_position = (0, 1, 1);
    for (finding, hit) in findings {
        // 按位置前进，避免大量重复命中时反复扫描整段输入前缀。
        start_position = advance_position(&text[previous_start..finding.start], start_position);
        previous_start = finding.start;
        let (start, start_line, start_column) = start_position;
        let (end, end_line, end_column) =
            advance_position(&text[finding.start..finding.end], start_position);
        matches.push(CredentialTextMatch {
            rule_id: finding.rule_id,
            start,
            end,
            start_line,
            start_column,
            end_line,
            end_column,
            hit,
        });
    }
    Ok(matches)
}

/// 从给定位置按 UTF-16 code unit 前进；只有 `\n` 换行，其余字符（含 `\r`）各占一列。
///
/// 偏移与行列的约定由检测器定义；管理与观测读取同一段文本时复用同一实现。
pub fn advance_position(
    text: &str,
    (mut offset, mut line, mut column): (usize, usize, usize),
) -> (usize, usize, usize) {
    for character in text.chars() {
        offset += character.len_utf16();
        if character == '\n' {
            line += 1;
            column = 1;
        } else {
            column += 1;
        }
    }
    (offset, line, column)
}

type Result<T, E = RedactionError> = std::result::Result<T, E>;

#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct Snapshot {
    title: String,
    min_version: String,
    betterleaks_min_version: String,
    prefilter: String,
    filter: String,
    rules: Vec<SourceRule>,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct SourceRule {
    id: String,
    description: String,
    #[serde(default)]
    regex: Option<String>,
    #[serde(default)]
    path: Option<String>,
    #[serde(default)]
    secret_group: usize,
    #[serde(default)]
    keywords: Vec<String>,
    #[serde(default)]
    filter: String,
    #[serde(default)]
    validate: String,
    #[serde(default)]
    components: Vec<CredentialRuleComponent>,
    #[serde(default)]
    skip_report: bool,
    #[serde(default = "default_specificity")]
    specificity: i64,
    confidence: String,
}
fn default_specificity() -> i64 {
    100
}

/// Only reviewed identities are candidates. Compare every parsed policy field,
/// including defaults and validation provenance, before removing an identity.
/// Keep the first upstream entry, preserving stable scan priority. This is not
/// regex equivalence.
fn canonicalize_betterleaks(snapshot: &mut Snapshot) {
    let duplicate = "bittrex-secret-key";
    let canonical = "bittrex-access-key";
    let Some(first) = snapshot.rules.iter().position(|rule| rule.id == canonical) else {
        return;
    };
    let Some(second) = snapshot.rules.iter().position(|rule| rule.id == duplicate) else {
        return;
    };
    let a = &snapshot.rules[first];
    let b = &snapshot.rules[second];
    if first >= second
        || a.description.is_empty()
        || b.description.is_empty()
        || a.regex != b.regex
        || a.path != b.path
        || a.secret_group != b.secret_group
        || a.keywords != b.keywords
        || a.filter != b.filter
        || a.validate != b.validate
        || a.components != b.components
        || a.skip_report != b.skip_report
        || a.specificity != b.specificity
        || a.confidence != b.confidence
    {
        return;
    }
    // A parent requiring both identities could have distinct multiplicity
    // semantics. Leave both intact rather than collapse that requirement.
    if snapshot.rules.iter().any(|rule| {
        rule.components.iter().any(|item| item.id == canonical)
            && rule.components.iter().any(|item| item.id == duplicate)
    }) {
        return;
    }
    snapshot.rules.remove(second);
    for rule in &mut snapshot.rules {
        for component in &mut rule.components {
            if component.id == duplicate {
                component.id = canonical.to_owned();
            }
        }
    }
}
struct Component {
    rule: usize,
    lines: Option<usize>,
    columns: Option<usize>,
    optional: bool,
}
struct ActiveRule {
    regex: Regex,
    filter: Program,
}

struct Rule {
    id: String,
    regex_source: Option<String>,
    path_source: Option<String>,
    filter_source: String,
    /// 按需编译单条规则的正则与过滤器：关键词从未命中的数百条规则不占用内存与冷启动 CPU。
    compiled: OnceLock<Result<Option<ActiveRule>>>,
    secret_group: usize,
    /// 小写关键词在 `Detector::keywords` 中的模式编号；任一出现于文本即需运行规则。
    keywords: Vec<usize>,
    components: Vec<Component>,
    skip_report: bool,
    specificity: i64,
}

impl Rule {
    fn compile_active(&self) -> Result<Option<&ActiveRule>> {
        self.compiled
            .get_or_init(|| {
                if let Some(path_source) = self.path_source.as_deref() {
                    let path = expression::regex(path_source)?;
                    if !path.is_match(b"") {
                        return Ok(None);
                    }
                }
                let Some(regex_source) = self.regex_source.as_deref() else {
                    return Ok(None);
                };
                let regex = expression::regex(regex_source)?;
                if self.secret_group >= regex.captures_len() {
                    return Err(RedactionError::Detection);
                }
                let filter = Program::compile(&self.filter_source)?;
                Ok(Some(ActiveRule { regex, filter }))
            })
            .as_ref()
            .map(Option::as_ref)
            .map_err(|error| *error)
    }
}

pub(super) struct Detector {
    rules: Vec<Rule>,
    order: Vec<usize>,
    /// 全部规则去重后的关键词；使用 ASCII 大小写不敏感匹配直接扫描原文，避免整段文本转小写分配。
    keywords: AhoCorasick,
    all_ascii_keywords: bool,
    prefilter_skips_all: bool,
    filter: Program,
    tokenizer: OnceLock<Result<cl100k::Cl100kTokenizer>>,
    words: OnceLock<WordList>,
}
#[derive(Clone)]
struct Finding<'a> {
    rule: usize,
    secret: &'a str,
    start: usize,
    end: usize,
    start_line: usize,
    end_line: usize,
    column: usize,
    end_column: usize,
}
struct Composite<'a> {
    primary: Finding<'a>,
    components: Vec<Finding<'a>>,
}

impl Detector {
    pub(super) fn new() -> Result<Self> {
        let snapshot = load_snapshot()?;
        let mut ids = HashMap::with_capacity(snapshot.rules.len());
        for (index, rule) in snapshot.rules.iter().enumerate() {
            if rule.id.is_empty() || ids.insert(rule.id.as_str(), index).is_some() {
                return Err(RedactionError::Detection);
            }
        }
        let mut rules = Vec::with_capacity(snapshot.rules.len());
        let mut keyword_ids: HashMap<String, usize> = HashMap::new();
        let mut keyword_patterns: Vec<String> = Vec::new();
        for source in &snapshot.rules {
            if source.description.is_empty()
                || !matches!(source.confidence.as_str(), "low" | "medium" | "high")
                || (source.regex.is_none() && source.path.is_none())
            {
                return Err(RedactionError::Detection);
            }
            let mut components = Vec::with_capacity(source.components.len());
            let mut component_ids = HashSet::new();
            for component in &source.components {
                let rule = *ids
                    .get(component.id.as_str())
                    .ok_or(RedactionError::Detection)?;
                if !component_ids.insert(rule) {
                    return Err(RedactionError::Detection);
                }
                let (lines, columns) = match component.within.as_str() {
                    "" => (None, None),
                    "5L" => (Some(4), None),
                    "8L" => (Some(7), None),
                    "10L" => (Some(9), None),
                    "20L" => (Some(19), None),
                    "30L" => (Some(29), None),
                    "7L,200C" => (Some(6), Some(200)),
                    _ => return Err(RedactionError::Detection),
                };
                components.push(Component {
                    rule,
                    lines,
                    columns,
                    optional: component.optional,
                });
            }
            // `validate` is deliberately retained in the verbatim asset but never
            // compiled: its network requests must not participate in local scanning.
            let _ = &source.validate;
            rules.push(Rule {
                id: source.id.clone(),
                regex_source: source.regex.clone(),
                path_source: source.path.clone(),
                filter_source: source.filter.clone(),
                compiled: OnceLock::new(),
                secret_group: source.secret_group,
                keywords: source
                    .keywords
                    .iter()
                    .map(|keyword| {
                        let next = keyword_patterns.len();
                        *keyword_ids
                            .entry(keyword.to_lowercase())
                            .or_insert_with_key(|keyword| {
                                keyword_patterns.push(keyword.clone());
                                next
                            })
                    })
                    .collect(),
                components,
                skip_report: source.skip_report,
                specificity: source.specificity,
            });
        }
        let mut order: Vec<usize> = (0..rules.len()).collect();
        order.sort_by_key(|index| std::cmp::Reverse(rules[*index].specificity));
        let all_ascii_keywords = keyword_patterns.iter().all(|keyword| keyword.is_ascii());
        // 重叠匹配才能报告互为前缀或子串的全部关键词，与逐个子串搜索的语义一致；
        // 启用 ASCII 大小写不敏感后可直接扫描原文。
        let keywords = AhoCorasick::builder()
            .ascii_case_insensitive(all_ascii_keywords)
            .match_kind(MatchKind::Standard)
            .kind(Some(AhoCorasickKind::DFA))
            .build(&keyword_patterns)
            .map_err(|_| RedactionError::Detection)?;
        let tokenizer = OnceLock::new();
        let words = OnceLock::new();
        // 模型文本字段的虚拟路径恒为空串，启动时评估一次全局路径预过滤后即可释放其正则。
        let prefilter_skips_all = {
            let prefilter = Program::compile(&snapshot.prefilter)?;
            let empty = Context {
                raw: "",
                secret: "",
                matched: "",
                start: 0,
                end: 0,
                line_start: 0,
                line_end: 0,
                line: "",
                tokenizer: &tokenizer,
                words: &words,
            };
            prefilter.evaluate(&empty)?
        };
        Ok(Self {
            rules,
            order,
            keywords,
            all_ascii_keywords,
            prefilter_skips_all,
            filter: Program::compile(&snapshot.filter)?,
            tokenizer,
            words,
        })
    }

    /// `disabled` 中的规则不检出自己的秘密，但仍可作为其他规则的组件提供前置证据：
    /// 父规则要求的上下文是否存在与该组件是否被报告无关。
    pub(super) fn detect(
        &self,
        texts: &[&str],
        disabled: &BTreeSet<String>,
    ) -> Result<Vec<DetectedCredential>> {
        if self.prefilter_skips_all {
            return Ok(Vec::new());
        }
        let off: Vec<bool> = self
            .rules
            .iter()
            .map(|rule| disabled.contains(&rule.id))
            .collect();
        let mut unique = HashMap::new();
        let mut reported_positions = HashSet::new();
        let mut secrets: Vec<DetectedCredential> = Vec::new();
        let mut present = vec![false; self.keywords.patterns_len()];
        for (source_index, raw) in texts.iter().enumerate() {
            present.fill(false);
            // Unicode 中只有 U+0130 ('İ') 和 U+212A ('K') 转小写会产生 ASCII 字符；
            // 其余文本直接原位做 ASCII 大小写不敏感多模式匹配，零分配且语义完全一致。
            let needs_unicode_lower = !self.all_ascii_keywords
                || (!raw.is_ascii() && raw.contains(['\u{0130}', '\u{212A}']));
            let haystack: Cow<'_, str> = if needs_unicode_lower {
                Cow::Owned(raw.to_lowercase())
            } else {
                Cow::Borrowed(raw)
            };
            for found in self.keywords.find_overlapping_iter(haystack.as_bytes()) {
                present[found.pattern().as_usize()] = true;
            }
            let references = reference_ranges(raw);
            let mut candidates: Vec<Option<Vec<Finding<'_>>>> =
                (0..self.rules.len()).map(|_| None).collect();
            let mut composites: Vec<Composite<'_>> = Vec::new();
            for &index in &self.order {
                let rule = &self.rules[index];
                if off[index]
                    || rule.skip_report
                    || !rule.keywords.is_empty()
                        && !rule.keywords.iter().any(|&keyword| present[keyword])
                {
                    continue;
                }
                if candidates[index].is_none() {
                    candidates[index] = Some(self.find(raw, index, &references)?);
                }
                for component in &rule.components {
                    // Upstream component scans bypass keyword routing and do not
                    // recursively require their own components or skipReport.
                    if candidates[component.rule].is_none() {
                        candidates[component.rule] =
                            Some(self.find(raw, component.rule, &references)?);
                    }
                }
                for primary in candidates[index].as_deref().unwrap_or_default() {
                    if self.suppressed(primary, &composites) {
                        continue;
                    }
                    let mut attached = Vec::new();
                    let mut satisfied = true;
                    for component in &rule.components {
                        let mut found = false;
                        for candidate in candidates[component.rule].as_deref().unwrap_or_default() {
                            if component.near(primary, candidate) {
                                found = true;
                                attached.push(candidate.clone());
                            }
                        }
                        if !found && !component.optional {
                            satisfied = false;
                            break;
                        }
                    }
                    if satisfied {
                        composites.push(Composite {
                            primary: primary.clone(),
                            components: attached,
                        });
                    }
                }
            }
            for composite in &composites {
                if self.suppressed(&composite.primary, &composites) {
                    continue;
                }
                for finding in std::iter::once(&composite.primary).chain(&composite.components) {
                    // Optional generic usernames are contextual identity evidence,
                    // not credential secrets; do not turn this into PII redaction.
                    if finding.rule != composite.primary.rule
                        && self.rules[composite.primary.rule]
                            .components
                            .iter()
                            .any(|c| c.rule == finding.rule && c.optional)
                    {
                        continue;
                    }
                    if finding.secret.is_empty() || off[finding.rule] {
                        continue;
                    }
                    let credential_index = *unique.entry(finding.secret).or_insert_with(|| {
                        secrets.push(DetectedCredential {
                            secret: finding.secret.to_owned(),
                            findings: Vec::new(),
                        });
                        secrets.len() - 1
                    });
                    let findings = &mut secrets[credential_index].findings;
                    let rule_id = &self.rules[finding.rule].id;
                    if reported_positions.insert((
                        source_index,
                        finding.start,
                        finding.end,
                        finding.rule,
                    )) {
                        findings.push(DetectedFinding {
                            rule_id: rule_id.clone(),
                            source_index,
                            start: finding.start,
                            end: finding.end,
                        });
                    }
                }
            }
        }
        Ok(secrets)
    }

    fn context<'a>(
        &'a self,
        raw: &'a str,
        secret: &'a str,
        matched: &'a str,
        start: usize,
        end: usize,
    ) -> Context<'a> {
        let line_start = raw.as_bytes()[..start]
            .iter()
            .rposition(|b| matches!(b, b'\r' | b'\n'))
            .map_or(0, |i| i + 1);
        // Location uses the newline-trimmed match; fragment indexes retain
        // the original regex range, as required by Betterleaks filters.
        let location_end = start + matched.len();
        let location_line_end = raw.as_bytes()[location_end..]
            .iter()
            .position(|b| matches!(b, b'\r' | b'\n'))
            .map_or(raw.len(), |i| location_end + i);
        let line_end = if location_end == end {
            location_line_end
        } else {
            raw.as_bytes()[end..]
                .iter()
                .position(|b| matches!(b, b'\r' | b'\n'))
                .map_or(raw.len(), |i| end + i)
        };
        Context {
            raw,
            secret,
            matched,
            start,
            end,
            line_start,
            line_end,
            line: &raw[line_start..location_line_end],
            tokenizer: &self.tokenizer,
            words: &self.words,
        }
    }

    fn find<'a>(
        &self,
        raw: &'a str,
        index: usize,
        references: &[std::ops::Range<usize>],
    ) -> Result<Vec<Finding<'a>>> {
        let mut findings = self.find_betterleaks(raw, index)?;
        findings.retain(|finding| {
            !references
                .iter()
                .any(|reference| finding.start < reference.end && reference.start < finding.end)
        });
        Ok(findings)
    }

    fn find_betterleaks<'a>(&self, raw: &'a str, index: usize) -> Result<Vec<Finding<'a>>> {
        let rule = &self.rules[index];
        let Some(active) = rule.compile_active()? else {
            return Ok(Vec::new());
        };
        let bytes = raw.as_bytes();
        let mut findings = Vec::new();
        // 单调推进换行游标，避免大量命中时对 `raw[..start]` 做 O(N^2) 重复扫描。
        let mut cursor_pos = 0usize;
        let mut cursor_line = 0usize;
        let mut cursor_line_start = 0usize;
        active
            .regex
            .find_each_with_captures(bytes, |start, end, extractor| {
                let matched = raw
                    .get(start..end)
                    .ok_or(RedactionError::Detection)?
                    .trim_matches('\n');
                // Betterleaks re-matches after trimming newlines, then selects the
                // configured group, otherwise its first nonempty capture.
                let secret = if let Some((group_start, group_end)) =
                    extractor.extract_secret_range(matched.as_bytes(), rule.secret_group)
                {
                    matched
                        .get(group_start..group_end)
                        .ok_or(RedactionError::Detection)?
                } else {
                    matched
                };
                if secret.is_empty() {
                    return Ok(());
                }
                let context = self.context(raw, secret, matched, start, end);
                if self.filter.evaluate(&context)? || active.filter.evaluate(&context)? {
                    return Ok(());
                }
                if start >= cursor_pos {
                    for (offset, &byte) in bytes[cursor_pos..start].iter().enumerate() {
                        if byte == b'\n' {
                            cursor_line += 1;
                            cursor_line_start = cursor_pos + offset + 1;
                        }
                    }
                    cursor_pos = start;
                } else {
                    cursor_line = bytes[..start].iter().filter(|&&b| b == b'\n').count();
                    cursor_line_start = bytes[..start]
                        .iter()
                        .rposition(|&b| b == b'\n')
                        .map_or(0, |i| i + 1);
                    cursor_pos = start;
                }
                let start_line = cursor_line;
                let column = start - cursor_line_start;
                let location_end = start + matched.len();
                let mut end_line = start_line;
                let mut end_line_start = cursor_line_start;
                for (offset, &byte) in bytes[start..location_end].iter().enumerate() {
                    if byte == b'\n' {
                        end_line += 1;
                        end_line_start = start + offset + 1;
                    }
                }
                let end_column = location_end - end_line_start;
                // 捕获片段仍借用原输入；保留秘密自身的位置，而非外围正则上下文。
                let secret_start = secret.as_ptr() as usize - raw.as_ptr() as usize;
                findings.push(Finding {
                    rule: index,
                    secret,
                    start: secret_start,
                    end: secret_start + secret.len(),
                    start_line,
                    end_line,
                    column,
                    end_column,
                });
                Ok(())
            })?;
        Ok(findings)
    }

    fn suppressed(&self, finding: &Finding<'_>, composites: &[Composite<'_>]) -> bool {
        composites.iter().any(|other| {
            other.primary.rule != finding.rule
                && std::iter::once(&other.primary)
                    .chain(&other.components)
                    .any(|candidate| {
                        candidate.rule != finding.rule
                            && candidate.start_line == finding.start_line
                            && candidate.secret.contains(finding.secret)
                            && self.rules[candidate.rule].specificity
                                > self.rules[finding.rule].specificity
                    })
        })
    }
}
impl Component {
    fn near(&self, primary: &Finding<'_>, candidate: &Finding<'_>) -> bool {
        if let Some(lines) = self.lines
            && (candidate.start_line < primary.start_line.saturating_sub(lines)
                || candidate.start_line > primary.end_line.saturating_add(lines))
        {
            return false;
        }
        if primary.start_line == primary.end_line
            && let Some(columns) = self.columns
        {
            return candidate.column >= primary.column.saturating_sub(columns)
                && candidate.column < primary.end_column.saturating_add(columns);
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rules_without(disabled: &[&str]) -> Rules {
        Rules {
            custom: Arc::new(CompiledCustomRules::compile([]).unwrap()),
            disabled: Arc::new(disabled.iter().map(|id| (*id).to_owned()).collect()),
        }
    }

    fn detect_with(texts: &[&str], disabled: &[&str]) -> Vec<DetectedCredential> {
        detector()
            .unwrap()
            .detect(texts, &rules_without(disabled).disabled)
            .unwrap()
    }

    #[tokio::test]
    async fn canonical_bittrex_identity_preserves_secret_occurrences() {
        let secret = "a7b2c9d4e0f6g3h8i1j5k9l2m4n6o8p0";
        let text = format!("中文😀 bittrex={secret}\nbittrex={secret}");
        let matches = test_text(text.clone(), rules_without(&[])).await.unwrap();
        let selected: Vec<_> = matches
            .iter()
            .filter(|finding| finding.rule_id == "bittrex-access-key")
            .collect();
        assert_eq!(selected.len(), 2);
        assert!(
            !matches
                .iter()
                .any(|finding| finding.rule_id == "bittrex-secret-key")
        );
        let utf16: Vec<_> = text.encode_utf16().collect();
        for finding in selected {
            assert_eq!(
                String::from_utf16(&utf16[finding.start..finding.end]).unwrap(),
                secret
            );
        }
    }

    #[test]
    fn canonicalization_migrates_components_without_collapsing_distinct_policy() {
        let mut snapshot: Snapshot =
            toml::from_str(include_str!("detection/betterleaks.toml")).unwrap();
        snapshot.rules[0].components.push(CredentialRuleComponent {
            id: "bittrex-secret-key".into(),
            within: "5L".into(),
            optional: false,
        });
        canonicalize_betterleaks(&mut snapshot);
        let component = snapshot.rules[0].components.last().unwrap();
        assert_eq!(component.id, "bittrex-access-key");
        assert_eq!(component.within, "5L");
        assert!(!component.optional);
        assert!(snapshot.rules.iter().any(|rule| rule.id == component.id));
        let mut distinct: Snapshot =
            toml::from_str(include_str!("detection/betterleaks.toml")).unwrap();
        distinct
            .rules
            .iter_mut()
            .find(|rule| rule.id == "bittrex-secret-key")
            .unwrap()
            .skip_report = true;
        canonicalize_betterleaks(&mut distinct);
        assert!(
            distinct
                .rules
                .iter()
                .any(|rule| rule.id == "bittrex-secret-key")
        );
    }

    #[test]
    fn canonical_catalog_keeps_real_component_prerequisites_and_field_isolation() {
        let secret = format!("AIK_SECRET_{}", "a7B2c9D4e0F6g3H8".repeat(4));
        let client = "AIK_CLIENT_a7B2c9D4e0F6g3H8i1J5k9L2";
        let has_secret = |texts: &[&str]| {
            detect_with(texts, &[]).iter().any(|item| {
                item.secret == secret
                    && item
                        .findings
                        .iter()
                        .any(|finding| finding.rule_id == "aikido-client-secret")
            })
        };
        assert!(!has_secret(&[&secret]));
        assert!(!has_secret(&[&secret, client]));
        assert!(has_secret(&[&format!("{client}\n{secret}")]));
    }

    #[test]
    fn keyword_prefilter_runs_rules_whose_keyword_extends_another_rules_keyword() {
        // `apk_`（服务密钥）是 `apk_user_`（个人密钥）的前缀；只报告首个或最短关键词会跳过个人密钥规则。
        let personal = format!("apk_user_{}", "Zx8Qp2Lm7Vt4Rk9Hs1Jd6Fg3Wc5Nb0Ty".repeat(5));
        let service = format!("apk_{}", "Ub3Ye7Io1Ma5Sw9Xq2Ce6Rv0Gn4Hl8Pk".repeat(3));
        let text = format!("devin personal {personal}\ndevin service {service}\n");
        let detected = detect_with(&[&text], &[]);
        let rule_of = |secret: &str| {
            detected
                .iter()
                .find(|item| item.secret == secret)
                .map(|item| item.findings[0].rule_id.as_str())
        };
        assert_eq!(rule_of(&personal), Some("devin-personal-api-key"));
        assert_eq!(rule_of(&service), Some("devin-service-api-key"));
    }

    #[test]
    fn a_disabled_rule_reports_nothing_but_the_others_still_do() {
        let secret = "Q8n4Vk7sT2p9X5a3Lc6D0h1R";
        let text = format!("api_key={secret}");
        let found = |disabled: &[&str]| {
            detect_with(&[&text], disabled)
                .iter()
                .any(|item| item.secret == secret)
        };
        assert!(found(&[]));
        assert!(!found(&["generic-api-key"]));
        assert!(found(&["github-pat"]));
    }

    #[test]
    fn a_disabled_component_still_counts_as_evidence_without_being_reported() {
        let secret = format!("AIK_SECRET_{}", "a7B2c9D4e0F6g3H8".repeat(4));
        let client = "AIK_CLIENT_a7B2c9D4e0F6g3H8i1J5k9L2";
        let text = format!("{client}\n{secret}");
        let reported = |disabled: &[&str]| -> Vec<String> {
            let mut secrets: Vec<_> = detect_with(&[&text], disabled)
                .into_iter()
                .map(|item| item.secret)
                .collect();
            secrets.sort();
            secrets
        };
        assert_eq!(reported(&[]), vec![client.to_owned(), secret.clone()]);
        // 组件被禁用：客户端 ID 不再上报，但父规则仍凭它成立。
        assert_eq!(reported(&["aikido-client-id"]), vec![secret.clone()]);
        // 父规则被禁用：整个组合不再产生命中。
        assert!(reported(&["aikido-client-secret"]).is_empty());
    }

    #[tokio::test]
    async fn tester_locates_repeated_captures_and_multiline_unicode_input() {
        let secret = "Q8n4Vk7sT2p9X5a3Lc6D0h1R";
        let private_key = concat!(
            "-----BEGIN PRIVATE KEY-----\n",
            "AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8gISIjJCUmJygpKissLS4vMDEyMzQ1Njc4OTo7PD0+P0BBQkNERUZH\n",
            "-----END PRIVATE KEY-----"
        );
        let text = format!("中文😀 api_key={secret}\n次行 api_key={secret}\n{private_key}\n结束");
        let matches = test_text(text.clone(), rules_without(&[])).await.unwrap();
        let utf16: Vec<_> = text.encode_utf16().collect();
        let generic: Vec<_> = matches
            .iter()
            .filter(|found| found.rule_id == "generic-api-key")
            .collect();
        assert_eq!(generic.len(), 2);
        assert_eq!((generic[0].start_line, generic[0].start_column), (1, 13));
        assert_eq!((generic[1].start_line, generic[1].start_column), (2, 12));
        for found in &generic {
            assert_eq!(found.end_line, found.start_line);
            assert_eq!(
                found.end_column - found.start_column,
                secret.chars().count()
            );
        }
        let multiline = matches
            .iter()
            .find(|found| {
                String::from_utf16(&utf16[found.start..found.end]).unwrap() == private_key
            })
            .unwrap();
        assert_eq!((multiline.start_line, multiline.start_column), (3, 1));
        assert_eq!((multiline.end_line, multiline.end_column), (5, 26));
    }

    #[tokio::test]
    async fn builtin_rule_ids_match_compiled_rule_catalog() {
        let fast = builtin_rule_ids().expect("parse builtin rule ids");
        let compiled: Vec<String> = rule_catalog()
            .await
            .expect("compile rule catalog")
            .rules
            .into_iter()
            .map(|rule| rule.id)
            .collect();
        assert_eq!(fast, compiled);
    }

    #[test]
    fn all_bundled_rules_compile_and_validate() {
        let det = detector().expect("detector");
        for rule in &det.rules {
            rule.compile_active()
                .unwrap_or_else(|_| panic!("bundled rule {} failed to compile", rule.id));
        }
    }
}
