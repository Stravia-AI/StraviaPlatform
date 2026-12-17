const segmenter = new Intl.Segmenter(undefined, { granularity: 'grapheme' })

/** 取尾部至多 `limit` 个 UTF-16 码元，起点对齐到其后的字素边界，不切开代理对或组合字符。 */
export function boundedTail(text: string, limit: number): string {
  if (text.length <= limit) return text
  let start = text.length - limit
  // 截断点落在代理对中间时向后跳过该代理对，尾部不会因此超出 `limit`。
  const unit = text.charCodeAt(start)
  if (unit >= 0xdc00 && unit <= 0xdfff) start += 1
  const boundary = segmenter.segment(text).containing(start)
  if (boundary && boundary.index < start) start = boundary.index + boundary.segment.length
  return text.slice(start)
}

/** 取头部至多 `limit` 个 UTF-16 码元，不切开代理对。 */
export function boundedHead(text: string, limit: number): string {
  if (text.length <= limit) return text
  const end = text.charCodeAt(limit - 1) >= 0xd800 && text.charCodeAt(limit - 1) <= 0xdbff ? limit - 1 : limit
  return text.slice(0, end)
}
