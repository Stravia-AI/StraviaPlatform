// 匹配展示图标时只看调用 ID 的末段，保留词和版本边界，不对自定义别名做子串猜测。
export function modelLabKey(id: string): string {
  return id
    .slice(id.lastIndexOf('/') + 1)
    .trim()
    .toLowerCase()
    .replace(/[._]/g, '-')
}
