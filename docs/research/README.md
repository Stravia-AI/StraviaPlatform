# 上游调研与实证记录

这里记录官方发行物、协议抓包、受控对照和基准测量。**版本号表示采样对象，不表示当前支持范围。** 产品行为以[插件设计](../design/vendor-plugins.md)和[协议设计](../design/README.md)为准；设计取舍见 [ADR](../adr/README.md)，术语见[领域词表](../../GLOSSARY.md)。

## 登录、多轮思考与会话分叉

2026-12-12 的五组验证使用合成凭据和隔离的本地上游。**CLI 实测**说明官方程序在这些响应下发出了什么；**Wasm 契约**说明插件如何处理相同场景。两者都不能证明生产账号可用，也不更新历史 TLS 指纹。

| 官方 CLI | 本地 CLI 观测 | 插件验证与限制 |
| --- | --- | --- |
| [Antigravity 1.6.0](antigravity-oauth.md#2026-12-18agy-160-隔离验证) | 分阶段授权、项目、目录、额度、推理、分叉、搜索、生图 | [生命周期验收](../../backend/crates/stravia-admin/src/vendor_auxiliary_tests/antigravity_shape_acceptance_tests.rs)区分父子分支与重启恢复。 |
| [Claude Code 2.1.346](claude-code-cli-alignment.md) | 授权码登录、刷新、带思考历史的五轮父子会话 | [契约测试](../../backend/crates/stravia-vendor-claudecode/tests/contract.rs)验证签名思考块和分支锚点。跨进程样本不能证明同进程线程续接。 |
| [Devin 3000.17.16](devin-cli-alignment.md) | 手动授权码兑换后停在套餐校验，**未完成登录** | 推理和分叉仅有 [Wasm 历史重放验证](../../backend/crates/stravia-admin/tests/integration/vendor_acceptance/vendor_builtin_contract/devin.rs)，不是 CLI `/fork` 实测。 |
| [Grok Build unified 2.0.15](grok-oauth.md) | 设备登录、模型发现、新建、续接、分叉及返回父会话 | [契约测试](../../backend/crates/stravia-vendor-grok/tests/contract.rs)验证分支历史。CLI 与插件的流传输方式不同。 |
| [Kiro 3.10.2](kiro-cli-request-alignment.md) | 设备登录、ACP 分叉、父子交替五轮及 effort 对照 | [契约测试](../../backend/crates/stravia-vendor-kiro/tests/contract.rs)验证宿主已提供的分支身份，不推断 CLI 的共享根。 |

## 按问题查证

| 问题 | 证据与采样范围 |
| --- | --- |
| Antigravity 如何取得项目、目录和额度？ | [OAuth 与请求协议](antigravity-oauth.md)区分静态分析、隔离捕获及授权实连。 |
| Antigravity Business 如何选择组织并调用区域服务？ | [Business / Teams](antigravity-oauth.md#business--teams)记录许可选择、区域、额度可见性、工具与分叉的隔离样本。 |
| 同名模型是否应合并？不同档位实际调用哪个模型？ | [Antigravity 模型映射](antigravity-model-mapping.md)记录 Agent 清单、重定向、档位、跨模型续接和缓存对照。 |
| 网页搜索摘要的来源如何核验？ | [Antigravity 搜索](antigravity-cli-web-search.md)区分 CLI 工具、独立搜索请求与真实引用。 |
| Claude Code 的默认思考和 beta 如何随模型变化？ | [2.1.323 三模型实连](claude-code-fable-5-2.md)与 [2.1.334 历史捕获](claude-code-cli-alignment.md#21334-历史基线)是不同批次。 |
| Codex 的 HTTP、WebSocket、Responses Lite 和推理档位如何变化？ | [Codex 0.172.0](codex-cli-0-172-alignment.md)对比 0.167.0 源码及隔离采样。 |
| Devin 的 HTTP/2、Connect 和模型元数据如何解码？ | [3000.15.14 历史记录](devin-cli-alignment.md#历史记录30001514)包含传输样本和字段对照。 |
| Kiro 的额度与传输证据来自哪种入口？ | 3.4.0 的 [GetUsageLimits](kiro-cli-credits.md)与 [TLS/ALPN](kiro-cli-tls.md)分别记录授权实连和合成样本的边界。 |
| omp 如何发现模型、选择压缩候选和接管工具？ | [omp 19.5.1 客户端扩展](omp-client.md)记录模型发现、压缩回退、独立搜索与图片交付限制。 |
| OpenCode 免费目录是否等于模型可用？ | [Zen 模型与限制](opencode-free-models.md)对照公开目录、实际请求、条款及历史第三方观察。 |

## 跨协议研究与性能

- [上游原生压缩](upstream-remote-compaction.md)：厂商能力、状态回放和未确认项。Stravia 只保留 [Responses 原生压缩](../design/open-responses.md#原生压缩)。
- [四协议 HTTP 基准](protocol-http-benchmark.md)：测量方法、隔离要求、历史矩阵、存储升级与扫描成本。比较前先核对负载、观测配置和统计口径。
