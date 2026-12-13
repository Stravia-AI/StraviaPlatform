use std::collections::HashMap;

use regex_automata::{Anchored, Input, meta::Regex};

use super::Result;
use crate::RedactionError;

const CL100K_VOCAB_ZST: &[u8] = include_bytes!("cl100k_base.bin.zst");

/// 等价于 OpenAI `cl100k_base` 预分词正则的前 5 个确定性分支与整段空白匹配；
/// 空白分支（`\s+$` / `\s*[\r\n]` / `\s+(?!\S)` / `\s`）在 [`next_piece`] 中精确切分，
/// 避免为唯一一个负向前瞻引入 `fancy-regex` 回溯引擎。
const CL100K_PRETOKENIZE_PATTERN: &str = concat!(
    r"'(?i:[sdmt]|ll|ve|re)",
    r"|[^\r\n\p{L}\p{N}]?\p{L}+",
    r"|\p{N}{1,3}",
    r"| ?[^\s\p{L}\p{N}]+[\r\n]*",
    r"|\s+",
);

pub(super) struct Cl100kTokenizer {
    /// 以 `backing` 字节切片为键的 rank 映射（零逐 token Vec 堆分配）。
    /// `ranks` 的生命周期由拥有 `backing` 的 Box 保证稳定；为保持纯 safe Rust，
    /// 直接存 `(u32, u32)` 偏移太慢，使用紧凑 `Box<[u8]>` 键仍极省内存且完全安全。
    ranks: HashMap<Box<[u8]>, u32>,
    regex: Regex,
}

impl Cl100kTokenizer {
    pub(super) fn load() -> Result<Self> {
        let raw =
            zstd::stream::decode_all(CL100K_VOCAB_ZST).map_err(|_| RedactionError::Detection)?;
        let mut ranks = HashMap::with_capacity(100_256);
        let mut cursor = raw.as_slice();
        let mut rank: u32 = 0;
        while !cursor.is_empty() {
            let len = cursor[0] as usize;
            cursor = &cursor[1..];
            if cursor.len() < len {
                return Err(RedactionError::Detection);
            }
            let (token, rest) = cursor.split_at(len);
            ranks.insert(token.into(), rank);
            cursor = rest;
            rank += 1;
        }
        let regex =
            Regex::new(CL100K_PRETOKENIZE_PATTERN).map_err(|_| RedactionError::Detection)?;
        Ok(Self { ranks, regex })
    }

    /// 计算与 `tiktoken_rs::cl100k_base().encode_ordinary(text).len()` 精确一致的 token 数量。
    pub(super) fn count_ordinary(&self, text: &str) -> usize {
        let mut total = 0usize;
        let mut pos = 0usize;
        while pos < text.len() {
            let Some((start, end)) = self.next_piece(text, pos) else {
                break;
            };
            let piece = &text.as_bytes()[start..end];
            if self.ranks.contains_key(piece) {
                total += 1;
            } else {
                total += byte_pair_merge_count(&self.ranks, piece);
            }
            pos = end;
        }
        total
    }

    fn next_piece(&self, text: &str, pos: usize) -> Option<(usize, usize)> {
        let m = self
            .regex
            .find(Input::new(text).range(pos..).anchored(Anchored::Yes))?;
        let start = m.start();
        let end = m.end();
        let slice = &text[start..end];
        // 非空白分支（前 4 个必含非空白字符）或已到文本末尾的空白（`\s+$`）直接整段返回。
        if end == text.len() || !slice.chars().all(char::is_whitespace) {
            return Some((start, end));
        }
        // `\s*[\r\n]`：若连续空白中包含 CR/LF，贪婪匹配至最后一个 CR/LF。
        if let Some(last_nl) = slice.rfind(['\r', '\n']) {
            return Some((start, start + last_nl + 1));
        }
        // `\s+(?!\S)`：不含换行且后接非空白；若多于 1 个空白字符，吐出最后一个留待下轮与后续非空白合并。
        if let Some((last_char_idx, _)) = slice.char_indices().next_back()
            && last_char_idx > 0
        {
            return Some((start, start + last_char_idx));
        }
        // 兜底 `\s`：仅剩 1 个空白字符（例如后接数字）。
        Some((start, end))
    }
}

fn byte_pair_merge_count(ranks: &HashMap<Box<[u8]>, u32>, piece: &[u8]) -> usize {
    if piece.len() <= 1 {
        return piece.len();
    }
    // 标准 tiktoken BPE 合并，只保留边界索引以计算最终 token 数。
    let mut parts: Vec<(usize, u32)> = Vec::with_capacity(piece.len() + 1);
    let mut min_rank = (u32::MAX, usize::MAX);
    for i in 0..piece.len() - 1 {
        let rank = ranks.get(&piece[i..i + 2]).copied().unwrap_or(u32::MAX);
        if rank < min_rank.0 {
            min_rank = (rank, i);
        }
        parts.push((i, rank));
    }
    parts.push((piece.len() - 1, u32::MAX));
    parts.push((piece.len(), u32::MAX));

    let get_rank = |parts: &[(usize, u32)], i: usize| -> u32 {
        if i + 3 < parts.len() {
            ranks
                .get(&piece[parts[i].0..parts[i + 3].0])
                .copied()
                .unwrap_or(u32::MAX)
        } else {
            u32::MAX
        }
    };

    while min_rank.0 != u32::MAX {
        let i = min_rank.1;
        if i > 0 {
            parts[i - 1].1 = get_rank(&parts, i - 1);
        }
        parts[i].1 = get_rank(&parts, i);
        parts.remove(i + 1);

        min_rank = (u32::MAX, usize::MAX);
        for (idx, &(_, rank)) in parts[..parts.len() - 1].iter().enumerate() {
            if rank < min_rank.0 {
                min_rank = (rank, idx);
            }
        }
    }
    parts.len() - 1
}

#[cfg(test)]
mod tests {
    use super::Cl100kTokenizer;

    #[test]
    fn cl100k_count_matches_upstream_tiktoken_across_edge_cases_and_corpora() {
        let ours = Cl100kTokenizer::load().expect("load compact cl100k");
        let upstream = tiktoken_rs::cl100k_base().expect("load upstream cl100k");

        let cases = [
            "",
            " ",
            "  ",
            "   a",
            "   123",
            "   1234567",
            " \t\u{00A0}  hello",
            " \n  hello",
            " \r\n \n  hello\r\n\r\n",
            "\r\n\r\n   \t\t  world",
            "don't I'll WE'VE THEY'RE can't won't 'S 'D 'M 'T 'LL 'VE 'RE",
            "foo_bar-baz!@#$$%^&*()_+[]{}|;:',.<>?/`~",
            " !?hello  !?world   !123",
            "中文测试日本語テスト한국어🚀🔥🇺🇸",
            "sk-proj-abc123DEF456ghi789JKL012mno345PQR678stu901VWX234yz",
            "AKIAIOSFODNN7EXAMPLE wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY",
            "  \n\t  \r  abc  1234  !@#\n\n  def   ",
            "a\u{2003}\u{2003}b\u{3000}\u{3000}1\u{00A0}!",
            "   \r   \n   ",
            "1 12 123 1234 12345 123456 1234567890",
            "---===***\r\n\r\n   foo",
            "'s't'd'm'll've're'''''",
            " \u{000B}\u{000C}  test",
        ];

        for case in cases {
            let got = ours.count_ordinary(case);
            let want = upstream.encode_ordinary(case).len();
            assert_eq!(got, want, "token count mismatch for {case:?}");
        }

        // 用完整 betterleaks.toml 与 words.txt 切片做大语料对拍。
        let rules_raw = zstd::stream::decode_all(
            &include_bytes!(concat!(env!("OUT_DIR"), "/betterleaks.toml.zst"))[..],
        )
        .unwrap();
        let rules_text = std::str::from_utf8(&rules_raw).unwrap();
        for chunk in rules_text.lines().take(500) {
            assert_eq!(
                ours.count_ordinary(chunk),
                upstream.encode_ordinary(chunk).len(),
                "mismatch on betterleaks line: {chunk:?}"
            );
        }
        assert_eq!(
            ours.count_ordinary(&rules_text[..16_384]),
            upstream.encode_ordinary(&rules_text[..16_384]).len(),
            "mismatch on 16 KiB betterleaks prefix"
        );
    }
}
