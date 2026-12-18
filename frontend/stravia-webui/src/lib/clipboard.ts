/** 异步等待后浏览器未执行降级复制；可在下一次点击时用已生成的文本同步重试。 */
export class CopyGestureRequired extends Error {}

// 保持异步边界，让 ClipboardItem 构造失败时 Promise.all 仍能接管文本生成的失败。
async function writeDeferred(clipboard: Clipboard, data: Promise<Blob>): Promise<void> {
  await clipboard.write([new ClipboardItem({ 'text/plain': data })])
}

/** 在点击时调用，异步文本就绪前需保留触发元素供降级复制。生成或写入失败时拒绝，不绕过权限拒绝。 */
export async function copyText(value: string | Promise<string>, trigger: HTMLElement): Promise<void> {
  const clipboard = navigator.clipboard
  const deferred = typeof value !== 'string'
  // WebKit 要求在点击期间发起 write，不能先等待文本生成。
  if (deferred && typeof ClipboardItem === 'function' && typeof clipboard?.write === 'function') {
    const data = value.then((text) => new Blob([text], { type: 'text/plain' }))
    await Promise.all([data, writeDeferred(clipboard, data)])
    return
  }
  const text = deferred ? await value : value
  if (typeof clipboard?.writeText === 'function') return clipboard.writeText(text)

  // 已有文本直接在点击期间复制，临时选区必须位于触发元素所在的焦点范围内。
  const doc = trigger.ownerDocument
  const previousFocus = doc.activeElement
  const textarea = doc.createElement('textarea')
  textarea.value = text
  textarea.readOnly = true
  textarea.tabIndex = -1
  textarea.style.cssText = 'position: fixed; top: 0; left: -9999px; opacity: 0; pointer-events: none;'

  try {
    trigger.after(textarea)
    textarea.focus({ preventScroll: true })
    textarea.select()
    if (doc.activeElement !== textarea) throw new Error('Could not focus the clipboard selection')
    if (!doc.execCommand('copy')) {
      if (deferred) throw new CopyGestureRequired()
      throw new Error('Could not copy to clipboard')
    }
  } finally {
    textarea.remove()
    const focusTarget =
      previousFocus instanceof HTMLElement && previousFocus !== doc.body && previousFocus.isConnected
        ? previousFocus
        : trigger
    focusTarget.focus({ preventScroll: true })
  }
}
