//! 只公开内置规则的完整身份。检测引擎的快照测试校验 ID 清单同步。
use std::sync::LazyLock;

pub static IDS: LazyLock<Vec<&str>> =
    LazyLock::new(|| include_str!("rule_ids.txt").lines().collect());
static NAMES: LazyLock<Vec<String>> = LazyLock::new(|| {
    let mut names: Vec<_> = IDS.iter().map(|id| display_name(id)).collect();
    names.sort_unstable();
    names
});

pub fn is_name(text: &str) -> bool {
    NAMES
        .binary_search_by(|name| name.as_str().cmp(text))
        .is_ok()
}

/// 内置规则的名称与检测对象都从 ID 派生；CLI 也使用同一转换。
pub fn display_name(id: &str) -> String {
    let mut name = String::with_capacity(id.len());
    for (index, word) in id.split('-').enumerate() {
        if index > 0 {
            name.push(' ');
        }
        let mut chars = word.chars();
        if let Some(first) = chars.next() {
            name.extend(first.to_uppercase());
            name.push_str(chars.as_str());
        }
    }
    name
}
