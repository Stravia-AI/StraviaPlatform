import { createSubscriber } from 'svelte/reactivity'

let now: number | undefined
const subscribe = createSubscriber((update) => {
  now = Date.now()
  const sync = () => {
    now = Date.now()
    update()
  }
  const timer = window.setInterval(sync, 60_000)
  window.addEventListener('focus', sync)
  document.addEventListener('visibilitychange', sync)
  return () => {
    window.clearInterval(timer)
    window.removeEventListener('focus', sync)
    document.removeEventListener('visibilitychange', sync)
    now = undefined
  }
})

/** 额度倒计时和时间轴共用毫秒时钟；仅在有响应式订阅时计时，不触发额度请求。 */
export function allowanceNow(): number {
  subscribe()
  return now ?? Date.now()
}
