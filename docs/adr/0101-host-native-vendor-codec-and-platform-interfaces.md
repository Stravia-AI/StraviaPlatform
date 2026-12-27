---
status: accepted
---

# 由宿主原生提供标准协议 Codec 与共享平台能力

> **现行接口**：下文记录最初的 `stravia:platform@1.0.0` 决策。当前 [平台契约](../../backend/crates/stravia-vendor-sdk/wit/deps/stravia-platform/platform.wit) 为 `stravia:platform@2.0.0`，通用接口仍为 `helpers`，Anthropic 思考处理使用 `anthropic-thinking`，不再提供 `vendor-compat`。

取代 [ADR-0069](0069-bundle-pinned-codecs-in-vendor-plugins.md)。

Stravia 将标准协议编解码与跨插件共享平台能力作为宿主原生能力提供，通过独立 WIT 包 `stravia:codec@1.0.0`（核心协议无关接口 `transform` + 可选协议专属接口 `open-responses`）和 `stravia:platform@1.0.0`（通用长期原语 `helpers` + 可选供应商/代际兼容接口 `vendor-compat`）暴露给 Wasm Vendor Component。插件产物不再静态链接 `stravia-protocol-codec`、`stravia-runtime-contract` 或宿主侧公共实现，只保留该 Vendor 自身的描述符、认证、端点编排、私有协议适配与最小 DTO 粘合层。

具体分层如下：

- **`stravia-protocol-contract`**：纯协议与能力 DTO crate，不含宿主异步运行时、锁或执行期逻辑，是 Guest 与 Host 共享的数据结构定义。
- **`stravia-vendor-sdk`**：极薄 Guest 绑定层，提供 `stravia:vendor@1.0.0`、`stravia:net@1.1.0`、`stravia:state@1.1.0` 与可选的 `stravia:codec@1.0.0`、`stravia:platform@1.0.0` 调用封装；在宿主单测中通过本地注册钩子直连原生实现，不改变 Wasm 产物依赖闭包。
- **`stravia-vendor-platform`**：宿主侧标准实现，承载四类标准 Codec（OpenAI-compatible、Anthropic、Gemini、Open Responses，含流式解码器与累加器资源）、Thinking 规则评估与整段请求体原子归一化、上游错误分类、URL 拼接、模型目录装饰、套餐与账号规范化等跨插件能力，由 `stravia-vendor-runtime` 以有界资源和负载上限暴露给 Guest。
- **`stravia-vendor-common`**：Guest 侧极薄编排转发层，复用宿主 `codec` 与 `platform` 接口完成常规推理编解码与事件派发。常规流式与一元推理通过 `decoded-delta { kind, payload }`、`push-raw-deltas` 与 `OperationOutput::InferRaw` 透传宿主产出的规范 JSON 字节，不强制 Guest 反序列化未知的未来 `AiStreamDelta` / `AiResponse` 变体。
- **私有协议归属不变**：Bedrock、Cohere、Gateway 等私有 wire 协议及各专属插件的认证、额度、私有端点与差异化转换仍由所属插件拥有；`base` 仅保留私有适配器与动态目录编排。

长期演进与稳定性约束：

- **通用原语与特化适配分离**：`stravia:codec/transform` 仅包含协议无关编解码原语（`encode-request` 与 `decode-response` 均预留 `options-json` 及 `metadata-json` 扩展槽）；Open Responses 压缩归入独立的 `stravia:codec/open-responses`。`stravia:platform/helpers` 仅保留供应商无关的通用能力；Anthropic / Gemini / 厂商 Thinking 规则归入独立的 `stravia:platform/vendor-compat`，复杂规则（如 Anthropic 思考归一化）以整段原子操作下沉宿主，避免宿主与旧插件半截逻辑分裂。
- **前向兼容边界**：`stravia-vendor-runtime` 按已加载插件描述符声明的 `canonical_format_version` 对宿主出站 `AiResponse` / `AiStreamDelta` 做版本投影；结合 Guest 侧 opaque 透传，宿主未来扩展新 IR 变体不会破坏存量未重编插件。
- **Opt-in 与主版本准入**：已发布的 1.0 插件未导入 `stravia:codec` 或 `stravia:platform`，新宿主仍按既有准入规则兼容运行；导入新接口的插件在旧宿主加载时会因未知宿主接口明确失败并提示升级宿主；两包沿用与 `stravia:net` 相同的主版本准入与向后兼容 minor 演进纪律（见 [ADR-0093](0093-split-controlled-network-into-stravia-net-with-major-version-admission.md)）。

这一选择放弃了 ADR-0069“每个插件冻结一份标准 codec 副本”的隔离语义，换取三个直接收益：宿主修复或升级标准协议、Thinking 映射与公共平台能力时所有依赖宿主接口的插件自动生效，无需重发插件；单个插件的 Wasm 体积显著收敛，不再重复携带标准编解码器与正则/运行时依赖；发布选择脚本（`select_vendor_plugins.py`）只追踪每个插件的 wasm32 生产与构建依赖闭包，宿主侧 `stravia-protocol-codec`、`stravia-vendor-platform` 及测试专用 `dev-dependencies` 变更不再触发无关插件重发。代价是宿主必须通过稳定的 WIT 契约与测试保护标准编解码和平台辅助函数的向后兼容行为，不能在同主版本下静默破坏既有语义。
