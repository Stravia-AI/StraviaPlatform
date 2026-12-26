/// 内置规则的名称与检测对象都从 ID 派生；CLI 构建时也使用同一转换。
pub(super) fn display_name(id: &str) -> String {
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
