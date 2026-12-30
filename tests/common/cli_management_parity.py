"""从仓库根目录运行，按 HTTP 方法和路径核对 WebUI SDK 与实际注册的管理操作。"""

from pathlib import Path
import re
import subprocess


def main() -> None:
    sdk = Path('frontend/stravia-webui/src/lib/generated/admin/sdk.gen.ts').read_text()
    # 只识别生成器当前的声明格式；格式变化时拒绝输出不完整清单。
    routes = {}
    for block in sdk.split('export const ')[1:]:
        method = re.search(r'\)\.(?:sse\.)?(\w+)<', block)
        path = re.search(r"^    url: '([^']+)'", block, re.M)
        if not method or not path:
            raise ValueError(f'未知 SDK 声明：{block.split()[0]}')
        routes[method[1].upper(), path[1]] = block.split()[0]
    if not routes or len(routes) != sdk.count('export const '):
        raise ValueError('SDK 操作缺失或重复')
    result = subprocess.run(
        ['cargo', 'test', '--locked', '-p', 'stravia-server', '--no-default-features',
         '--lib', 'cli_management_parity_inventory', '--', '--nocapture'],
        check=True, text=True, stdout=subprocess.PIPE,
    )
    print('operation_id\tmethod\tpath\tcommand\tguard\tglobal\tproject\tsdk')
    for line in result.stdout.splitlines():
        if line.startswith('PARITY\t'):
            _, op, method, path, command, guard, global_, project = line.split('\t')
            print(op, method, path, command, guard, global_, project,
                  routes.pop((method, path)), sep='\t')
    # 审批与目录属于 CLI 控制协议，不是静态业务操作。
    extra = [key for key in routes if not key[1].startswith('/cli/v2/')]
    if extra:
        raise SystemExit(f'未登记的管理操作：{extra}')


if __name__ == '__main__':
    main()
