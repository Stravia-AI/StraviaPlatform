const segmenter = new Intl.Segmenter(undefined, { granularity: 'grapheme' })

/**
 * 尾部向后对齐词/行边界的最大前跳码元数上限：
 * 避免长无空格段落（例如连续 CJK）末尾带短尾行（如 `\n好` / ` OK`）时跳过几乎整段文本，导致尾窗崩塌。
 */
const MAX_TAIL_ALIGN_SKIP = 48

/**
 * 判断字符是否位于空白分隔符上（含换行）。
 * 用于在尾部截断落在词中间时，向前推进到更自然的词或行边界。
 */
function isWhitespace(char: string): boolean {
  return /\s/.test(char)
}

/** 将索引对齐到字素簇边界（不切开组合附加符号或代理对）。 */
function alignToGraphemeStart(text: string, index: number): number {
  if (index <= 0 || index >= text.length) return index
  let pos = index
  const unit = text.charCodeAt(pos)
  if (unit >= 0xdc00 && unit <= 0xdfff) pos += 1
  if (pos >= text.length) return text.length
  const boundary = segmenter.segment(text).containing(pos)
  if (boundary && boundary.index < pos) return boundary.index + boundary.segment.length
  return pos
}

/**
 * 截断落在词中间时，向前（向文本末尾方向）在有限步长内尝试推进到下一个行首或空白后的起点。
 * 若超过最大前跳上限（`min(MAX_TAIL_ALIGN_SKIP, floor(limit / 4))`）或推进后会清空非空尾段
 * （例如长 URL / token / 连续 CJK 文本后仅剩极短尾行），则退回字素边界，保证结果不超 `limit` 且不崩塌。
 */
function alignTailBoundary(text: string, start: number, limit: number): number {
  if (start <= 0 || start >= text.length) return start
  const maxSkip = Math.min(MAX_TAIL_ALIGN_SKIP, Math.floor(limit / 4))
  if (maxSkip <= 0) return start
  // 起点本身已紧邻空白/换行，或截断点本身就是空白（说明没有切开前一个词），直接保留字素边界。
  if (isWhitespace(text[start - 1]) || isWhitespace(text[start])) return start

  // 优先跳过当前被半切的词，落到其后第一个空白/换行之后的非空白起点，且前跳不超过上限。
  const maxCursor = Math.min(text.length, start + maxSkip)
  let cursor = start
  while (cursor < maxCursor && !isWhitespace(text[cursor])) {
    cursor += 1
  }
  if (cursor >= text.length || !isWhitespace(text[cursor])) {
    // 超过上限仍未遇到空白，或整个尾窗内没有空白（例如长 URL、哈希或连续 CJK 文本），回退字素边界。
    return start
  }
  while (cursor < text.length && isWhitespace(text[cursor])) {
    cursor += 1
  }
  if (cursor >= text.length || cursor - start > maxSkip) {
    // 跳过空白后没有剩余可见内容或总前跳超出上限，回退字素边界，避免清空或过度截短尾窗。
    return start
  }
  const aligned = alignToGraphemeStart(text, cursor)
  return aligned < text.length && aligned - start <= maxSkip ? aligned : start
}

/**
 * 取尾部至多 `limit` 个 UTF-16 码元，起点对齐到字素边界，
 * 并在落在词中间时优先向后推进到空白或行边界，避免首词被半截切开。
 */
export function boundedTail(text: string, limit: number): string {
  if (text.length <= limit) return text
  const start = alignToGraphemeStart(text, text.length - limit)
  return text.slice(alignTailBoundary(text, start, limit))
}

/** 取头部至多 `limit` 个 UTF-16 码元，不切开代理对。 */
export function boundedHead(text: string, limit: number): string {
  if (text.length <= limit) return text
  const end = text.charCodeAt(limit - 1) >= 0xd800 && text.charCodeAt(limit - 1) <= 0xdbff ? limit - 1 : limit
  return text.slice(0, end)
}
