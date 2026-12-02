use std::collections::HashMap;

use super::*;
use crate::provider_models::{ModelCost, PriceComponents};

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CanonicalModelIdentity {
    pub id: String,
    pub name: String,
}

/// 预建的 O(1) 规范模型匹配索引，复用 `match_canonical` 的四级严格-回退语义。
/// 冲突键以 `None` 占位，保证遇歧义时立即停止而不误合并。
#[derive(Debug, Clone, Default)]
pub(crate) struct CanonicalModelIndex {
    exact: HashMap<String, CanonicalModelIdentity>,
    unique_leaf: HashMap<String, Option<CanonicalModelIdentity>>,
    unique_normalized_leaf: HashMap<String, Option<CanonicalModelIdentity>>,
    unique_normalized_name: HashMap<String, Option<CanonicalModelIdentity>>,
}

impl CanonicalModelIndex {
    pub(super) fn build(models: &BTreeMap<String, Value>) -> Self {
        let mut index = Self {
            exact: HashMap::with_capacity(models.len()),
            unique_leaf: HashMap::with_capacity(models.len()),
            unique_normalized_leaf: HashMap::with_capacity(models.len()),
            unique_normalized_name: HashMap::with_capacity(models.len()),
        };
        for (id, value) in models {
            let name = value
                .get("name")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|name| !name.is_empty())
                .unwrap_or_else(|| canonical_leaf(id))
                .to_owned();
            let identity = CanonicalModelIdentity {
                id: id.clone(),
                name: name.clone(),
            };
            index.exact.insert(id.clone(), identity.clone());
            insert_unique(
                &mut index.unique_leaf,
                canonical_leaf(id).to_ascii_lowercase(),
                &identity,
            );
            let norm_leaf = normalized_price_key(canonical_leaf(id));
            if !norm_leaf.is_empty() {
                insert_unique(&mut index.unique_normalized_leaf, norm_leaf, &identity);
            }
            if let Some(raw_name) = value.get("name").and_then(Value::as_str) {
                let norm_name = normalized_price_key(raw_name);
                if !norm_name.is_empty() {
                    insert_unique(&mut index.unique_normalized_name, norm_name, &identity);
                }
            }
        }
        index
    }

    /// 解析模型对应的规范模型身份：显式 `canonical_id` 优先，否则按四级规则匹配。
    pub(crate) fn resolve(
        &self,
        model_id: &str,
        name: Option<&str>,
        explicit_canonical_id: Option<&str>,
    ) -> Option<CanonicalModelIdentity> {
        if let Some(explicit) = explicit_canonical_id.map(str::trim)
            && !explicit.is_empty()
            && validate_canonical_model_id(explicit).is_ok()
        {
            if let Some(identity) = self.exact.get(explicit) {
                return Some(identity.clone());
            }
            let fallback_name = name
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .unwrap_or_else(|| canonical_leaf(explicit));
            return Some(CanonicalModelIdentity {
                id: explicit.to_owned(),
                name: fallback_name.to_owned(),
            });
        }
        self.match_canonical(model_id, name).cloned()
    }

    pub(crate) fn match_canonical(
        &self,
        model_id: &str,
        name: Option<&str>,
    ) -> Option<&CanonicalModelIdentity> {
        let model_id = model_id.trim();
        if model_id.is_empty() {
            return None;
        }
        if let Some(identity) = self.exact.get(model_id) {
            return Some(identity);
        }
        let upstream_id = canonical_leaf(model_id);
        let leaf_key = upstream_id.to_ascii_lowercase();
        if let Some(entry) = self.unique_leaf.get(&leaf_key) {
            return entry.as_ref();
        }
        let norm_leaf = normalized_price_key(upstream_id);
        if !norm_leaf.is_empty()
            && let Some(entry) = self.unique_normalized_leaf.get(&norm_leaf)
        {
            return entry.as_ref();
        }
        let lookup_name = name
            .filter(|name| !name.trim().is_empty())
            .unwrap_or(model_id);
        let norm_name = normalized_price_key(lookup_name);
        if !norm_name.is_empty()
            && let Some(entry) = self.unique_normalized_name.get(&norm_name)
        {
            return entry.as_ref();
        }
        None
    }
}

fn insert_unique(
    map: &mut HashMap<String, Option<CanonicalModelIdentity>>,
    key: String,
    identity: &CanonicalModelIdentity,
) {
    map.entry(key)
        .and_modify(|slot| *slot = None)
        .or_insert_with(|| Some(identity.clone()));
}

fn canonical_leaf(id: &str) -> &str {
    id.rsplit('/').next().unwrap_or(id)
}

pub(crate) struct OfficialPriceIdentity {
    pub provider_id: String,
    canonical_id: String,
}

impl ProviderCatalog {
    pub(crate) async fn canonical_index(&self) -> Arc<CanonicalModelIndex> {
        Arc::clone(&self.snapshot.read().await.canonical_index)
    }

    pub(crate) async fn official_price_identity(
        &self,
        model_id: &str,
        name: Option<&str>,
        canonical_id: Option<&str>,
    ) -> Option<OfficialPriceIdentity> {
        let snapshot = self.snapshot.read().await;
        let canonical_id = if let Some(id) = canonical_id {
            validate_canonical_model_id(id).ok()?;
            id
        } else {
            snapshot
                .canonical_index
                .match_canonical(model_id, name)?
                .id
                .as_str()
        };
        let (lab, _) = canonical_id.split_once('/')?;
        // 只采用与模型厂商身份相同的目录，不从转售商或同品牌套餐猜官方 API 价。
        let provider = snapshot
            .providers
            .iter()
            .find(|provider| provider.id == lab)?;
        Some(OfficialPriceIdentity {
            provider_id: provider.id.clone(),
            canonical_id: canonical_id.to_owned(),
        })
    }
}

impl OfficialPriceIdentity {
    pub(crate) fn model<'a>(&self, scope: &'a CatalogProviderScope) -> Option<&'a Value> {
        let (_, upstream_id) = self.canonical_id.split_once('/')?;
        let compatible = |model: &&CatalogModelSource| {
            model
                .metadata
                .get("canonical_id")
                .and_then(Value::as_str)
                .is_none_or(|id| id.eq_ignore_ascii_case(&self.canonical_id))
        };
        let models = || scope.models.iter().filter(compatible);
        fn id(model: &CatalogModelSource) -> Option<&str> {
            model.metadata.get("id").and_then(Value::as_str)
        }
        let exact = unique(models().filter(|model| id(model) == Some(upstream_id))).ok()?;
        if let Some(model) = exact {
            return Some(&model.metadata);
        }
        let insensitive = unique(
            models()
                .filter(|model| id(model).is_some_and(|id| id.eq_ignore_ascii_case(upstream_id))),
        )
        .ok()?;
        if let Some(model) = insensitive {
            return Some(&model.metadata);
        }
        // 官方目录可以让多个别名条目（如 `deepseek-flash`、`deepseek-v4-flash`）声明
        // 同一个 `canonical_id`；它们同属这个型号，取 ID 最接近型号 ID 的一个。
        let canonical = closest(
            models().filter(|model| {
                model
                    .metadata
                    .get("canonical_id")
                    .and_then(Value::as_str)
                    .is_some_and(|id| id.eq_ignore_ascii_case(&self.canonical_id))
            }),
            upstream_id,
        )
        .ok()?;
        if let Some(model) = canonical {
            return Some(&model.metadata);
        }
        // 展示名称可能被不同日期版本复用；官方目录须有相同的模型版本身份。
        closest(
            models().filter(|model| id(model).is_some_and(|id| same_price_name(id, upstream_id))),
            upstream_id,
        )
        .ok()
        .flatten()
        .map(|model| &model.metadata)
    }
}

/// 在同一价格身份的候选中取 ID 与 `target` 编辑距离最小者；距离并列仍是歧义。
fn closest<'a>(
    candidates: impl Iterator<Item = &'a CatalogModelSource>,
    target: &str,
) -> Result<Option<&'a CatalogModelSource>, ()> {
    let mut best: Option<(usize, &CatalogModelSource)> = None;
    let mut tied = false;
    for model in candidates {
        let id = model
            .metadata
            .get("id")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let distance = edit_distance(id, target);
        match best {
            Some((current, _)) if distance > current => {}
            Some((current, _)) if distance == current => tied = true,
            _ => {
                best = Some((distance, model));
                tied = false;
            }
        }
    }
    if tied {
        Err(())
    } else {
        Ok(best.map(|(_, model)| model))
    }
}

/// 忽略大小写的 Levenshtein 距离。
fn edit_distance(left: &str, right: &str) -> usize {
    let right: Vec<char> = right.chars().flat_map(char::to_lowercase).collect();
    let mut row: Vec<usize> = (0..=right.len()).collect();
    for left in left.chars().flat_map(char::to_lowercase) {
        let mut diagonal = row[0];
        row[0] += 1;
        for (index, &right) in right.iter().enumerate() {
            let above = row[index + 1];
            row[index + 1] = (diagonal + usize::from(left != right))
                .min(above + 1)
                .min(row[index] + 1);
            diagonal = above;
        }
    }
    row[right.len()]
}

fn unique<T>(mut matches: impl Iterator<Item = T>) -> Result<Option<T>, ()> {
    let first = matches.next();
    if matches.next().is_some() {
        Err(())
    } else {
        Ok(first)
    }
}

fn without_claude_thinking(value: &str) -> &str {
    let value = value.trim();
    // Claude 的 thinking 是渠道推理控制；官方输出价已包含推理 Token。
    if value
        .get(..6)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("claude"))
    {
        for suffix in ["-thinking", " (thinking)"] {
            if let Some(start) = value.len().checked_sub(suffix.len())
                && let (Some(base), Some(tail)) = (value.get(..start), value.get(start..))
                && tail.eq_ignore_ascii_case(suffix)
            {
                return base;
            }
        }
    }
    value
}

fn price_name_tokens(value: &str) -> impl Iterator<Item = &str> {
    without_claude_thinking(value)
        .split(|ch: char| ch.is_ascii_whitespace() || matches!(ch, '-' | '_' | '.'))
        .filter(|token| !token.is_empty())
}

fn normalized_price_key(value: &str) -> String {
    let mut key = String::with_capacity(value.len());
    for (index, token) in price_name_tokens(value).enumerate() {
        if index > 0 {
            key.push('\0');
        }
        for ch in token.chars() {
            key.push(ch.to_ascii_lowercase());
        }
    }
    key
}

fn same_price_name(left: &str, right: &str) -> bool {
    let mut left = price_name_tokens(left);
    let mut right = price_name_tokens(right);
    loop {
        match (left.next(), right.next()) {
            (Some(left), Some(right)) if left.eq_ignore_ascii_case(right) => {}
            (None, None) => return true,
            _ => return false,
        }
    }
}

pub(crate) fn has_model_prices(cost: &ModelCost) -> bool {
    fn has_prices(prices: &PriceComponents) -> bool {
        [
            prices.input,
            prices.output,
            prices.cache_read,
            prices.cache_write,
        ]
        .iter()
        .any(Option::is_some)
    }
    has_prices(&cost.prices)
        || cost.context_over_200k.as_ref().is_some_and(has_prices)
        || cost.tiers.iter().any(|tier| has_prices(&tier.prices))
}
