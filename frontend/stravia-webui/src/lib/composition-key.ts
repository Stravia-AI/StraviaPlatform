/** Keep an IME key local to its search field. Enter must not submit the surrounding form. */
export function consumeCompositionKey(event: KeyboardEvent, composing: boolean): boolean {
  // Some browsers dispatch compositionend before the final keydown (229).
  if (!composing && !event.isComposing && event.keyCode !== 229) return false
  event.stopPropagation()
  if (event.key === 'Enter') event.preventDefault()
  return true
}
