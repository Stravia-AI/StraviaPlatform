const segmenter = new Intl.Segmenter(undefined, { granularity: 'grapheme' })

/**
 * 判断字符是否位于空白分隔符上（含换行）。
 * 用于在尾部截断落在词中间时，向前推进到更自然的词或行边界。
 */
function isWhitespace(char: string): boolean {
  return /\s/.test(char)
}

/**
 * 截断落在词中间时，向前（向文本末尾方向）尝试推进到下一个行首或空白后的起点。
 * 若推进后会清空非空尾段（例如整段无空白的长 URL / token / 连续 CJK 文本），则退回字素边界，
 * 保证结果不超 `limit` 且不返回空字符串。
 */
function alignTailBoundary(text: string, start: number): number {
  if (start <= 0 || start >= text.length) return start
  // 起点本身已紧邻空白/换行，或截断点本身就是空白（说明没有切开前一个词），直接保留字素边界。
  if (isWhitespace(text[start - 1]) || isWhitespace(text[start])) return start

  // 优先跳过当前被半切的词，落到其后第一个空白/换行之后的非空白起点。
  let cursor = start
  while (cursor < text.length && !isWhitespace(text[cursor])) {
    cursor += 1
  }
  if (cursor >= text.length) {
    // 整个尾窗内没有空白（例如长 URL、哈希或连续 CJK 文本），回退字素边界。
    return start
  }
  while (cursor < text.length && isWhitespace(text[cursor])) {
    cursor += 1
  }
  // 若空白后没有剩余可见内容，同样回退字素边界，避免清空尾窗。
  return cursor < text.length ? cursor : start
}

/**
 * 取尾部至多 `limit` 个 UTF-16 码元，起点对齐到字素边界，
 * 并在落在词中间时优先向后推进到空白或行边界，避免首词被半截切开。
 */
export function boundedTail(text: string, limit: number): string {
  if (text.length <= limit) return text
  let start = text.length - limit
  // 截断点落在代理对中间时向后跳过该代理对，尾部不会因此超出 `limit`。
  const unit = text.charCodeAt(start)
  if (unit >= 0xdc00 && unit <= 0xdfff) start += 1
  const boundary = segmenter.segment(text).containing(start)
  if (boundary && boundary.index < start) start = boundary.index + boundary.segment.length
  start = alignTailBoundary(text, start)
  return text.slice(start)
}

/** 取头部至多 `limit` 个 UTF-16 码元，不切开代理对。 */
export function boundedHead(text: string, limit: number): string {
  if (text.length <= limit) return text
  const end = text.charCodeAt(limit - 1) >= 0xd800 && text.charCodeAt(limit - 1) <= 0xdbff ? limit - 1 : limit
  return text.slice(0, end)
}
