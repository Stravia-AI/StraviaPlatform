import type { VendorConfigField } from '../src/lib/types'

export const midConversationField: VendorConfigField = {
  key: 'mid_conversation_system',
  group: 'advanced',
  label: { 'en-US': 'Mid-conversation instructions', 'zh-CN': '对话内指令' },
  description: {
    'en-US':
      'Automatic sends instructions as user reminders. Choose native roles only if the endpoint accepts them. Gemini always uses reminders.',
    'zh-CN': '自动模式会把对话内指令作为用户提醒发送。仅在端点支持时选择原生角色。Gemini 始终使用用户提醒。',
  },
  kind: {
    type: 'enum',
    options: [
      { value: 'auto', label: { 'en-US': 'Automatic', 'zh-CN': '自动' } },
      { value: 'native', label: { 'en-US': 'Native roles', 'zh-CN': '原生角色' } },
      { value: 'user_reminder', label: { 'en-US': 'User reminders', 'zh-CN': '用户提醒' } },
    ],
  },
  default_json: 'auto',
  secret: false,
  required: false,
}
