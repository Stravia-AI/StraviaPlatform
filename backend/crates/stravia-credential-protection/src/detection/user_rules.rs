//! 用户自定义规则的本地检测。规则先编译，请求路径只做匹配。
//!
//! 与内置规则相同：不解码、不联网，且与已有脱敏标记重叠的命中不再替换。
use std::collections::HashMap;

use super::pattern::Regex;

use super::expression;
use super::{DetectedCredential, DetectedFinding, reference_ranges};
use crate::custom::{CustomRuleError, CustomRuleSpec, invalid};

enum Matcher {
    Literal {
        text: String,
        /// 弱文本只在词边界处命中，与出站替换共用同一判定，避免 `pass` 命中 `password`。
        weak: bool,
    },
    Pattern {
        regex: Regex,
        secret_group: usize,
        /// 已转小写；命中任一关键词才扫描，语义与内置规则一致。
        keywords: Vec<String>,
        min_entropy: Option<f64>,
    },
}

struct CompiledRule {
    id: String,
    matcher: Matcher,
}

#[derive(Default)]
pub struct CompiledCustomRules(Vec<CompiledRule>);

impl CompiledCustomRules {
    /// 已启用的自定义规则 ID；停用或删除的规则不在其中。
    pub(crate) fn ids(&self) -> impl Iterator<Item = &str> {
        self.0.iter().map(|rule| rule.id.as_str())
    }

    pub(crate) fn compile<'a>(
        rules: impl IntoIterator<Item = (&'a str, &'a CustomRuleSpec)>,
    ) -> Result<Self, CustomRuleError> {
        rules
            .into_iter()
            .map(|(id, spec)| {
                let matcher = match spec {
                    CustomRuleSpec::Simple { text } => Matcher::Literal {
                        weak: crate::strength::is_weak(text),
                        text: text.clone(),
                    },
                    CustomRuleSpec::Pattern {
                        regex,
                        secret_group,
                        keywords,
                        min_entropy,
                    } => {
                        let regex =
                            expression::regex(regex).map_err(|_| invalid("regex", "invalid"))?;
                        if *secret_group >= regex.captures_len() {
                            return Err(invalid("secret_group", "out_of_range"));
                        }
                        Matcher::Pattern {
                            regex,
                            secret_group: *secret_group,
                            keywords: keywords.iter().map(|word| word.to_lowercase()).collect(),
                            min_entropy: *min_entropy,
                        }
                    }
                };
                Ok(CompiledRule {
                    id: id.to_owned(),
                    matcher,
                })
            })
            .collect::<Result<_, _>>()
            .map(Self)
    }

    pub(super) fn detect(&self, texts: &[&str]) -> Vec<DetectedCredential> {
        let mut credentials: Vec<DetectedCredential> = Vec::new();
        if self.0.is_empty() {
            return credentials;
        }
        let mut index: HashMap<&str, usize> = HashMap::new();
        for (source_index, raw) in texts.iter().enumerate() {
            let references = reference_ranges(raw);
            let lower = raw.to_lowercase();
            for rule in &self.0 {
                for (start, end) in rule.matcher.find(raw, &lower) {
                    if references
                        .iter()
                        .any(|reference| start < reference.end && reference.start < end)
                    {
                        continue;
                    }
                    let secret = &raw[start..end];
                    let position = *index.entry(secret).or_insert_with(|| {
                        credentials.push(DetectedCredential {
                            secret: secret.to_owned(),
                            findings: Vec::new(),
                        });
                        credentials.len() - 1
                    });
                    credentials[position].findings.push(DetectedFinding {
                        rule_id: rule.id.clone(),
                        source_index,
                        start,
                        end,
                    });
                }
            }
        }
        credentials
    }
}

impl Matcher {
    /// 返回秘密在 `raw` 中的字节区间；区间总落在字符边界上且非空。
    fn find(&self, raw: &str, lower: &str) -> Vec<(usize, usize)> {
        match self {
            Self::Literal { text, weak } => raw
                .match_indices(text.as_str())
                .map(|(start, matched)| (start, start + matched.len()))
                .filter(|&(start, end)| !weak || crate::strength::at_word_boundary(raw, start, end))
                .collect(),
            Self::Pattern {
                regex,
                secret_group,
                keywords,
                min_entropy,
            } => {
                if !keywords.is_empty() && !keywords.iter().any(|word| lower.contains(word)) {
                    return Vec::new();
                }
                regex
                    .captures_iter(raw.as_bytes())
                    .filter_map(|captures| {
                        let whole = captures.get(0)?;
                        let group = if *secret_group > 0 {
                            captures.get(*secret_group)
                        } else {
                            (1..captures.len())
                                .find_map(|i| captures.get(i).filter(|m| !m.is_empty()))
                        }
                        .unwrap_or(whole);
                        // `(?-u)` 等写法可能产生字符中间的区间，无法作为文本替换。
                        let secret = raw.get(group.start()..group.end())?;
                        if secret.is_empty()
                            || min_entropy.is_some_and(|minimum| {
                                expression::entropy(secret.as_bytes()) < minimum
                            })
                        {
                            return None;
                        }
                        Some((group.start(), group.end()))
                    })
                    .collect()
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn found(text: &str, haystack: &str) -> Vec<(usize, usize)> {
        let spec = CustomRuleSpec::Simple { text: text.into() };
        let rules = CompiledCustomRules::compile([("custom.t", &spec)]).unwrap();
        rules.0[0].matcher.find(haystack, &haystack.to_lowercase())
    }

    #[test]
    fn a_weak_simple_rule_matches_only_whole_words() {
        assert_eq!(
            found("pass", "pass password bypass (pass)"),
            vec![(0, 4), (22, 26)]
        );
        assert_eq!(found("pass", "请用pass登录"), vec![(6, 10)]);
    }

    #[test]
    fn a_strong_simple_rule_matches_inside_longer_words() {
        let strong = "Xk9mQ2vLp7Rt4Zw8";
        let haystack = format!("a{strong}b");
        assert_eq!(found(strong, &haystack), vec![(1, 1 + strong.len())]);
    }
}
