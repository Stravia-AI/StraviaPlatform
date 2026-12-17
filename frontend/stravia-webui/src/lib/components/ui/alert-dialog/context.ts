import { getContext, setContext } from 'svelte'

/** 异步确认由调用方在成功后关闭；等待中禁止取消和重复提交。 */
export interface AlertDialogContextValue {
  readonly pending: boolean
  closeAfterAction: () => void
}

const alertDialogContextKey = Symbol('alert-dialog')

export function setAlertDialogContext(value: AlertDialogContextValue): void {
  setContext(alertDialogContextKey, value)
}

export function getAlertDialogContext(): AlertDialogContextValue | undefined {
  return getContext<AlertDialogContextValue | undefined>(alertDialogContextKey)
}
