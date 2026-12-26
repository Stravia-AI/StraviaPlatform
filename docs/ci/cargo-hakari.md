# 宿主 Rust 依赖的 feature 对齐

从仓库根目录运行 `task generate:hakari`。它先准备 `target/patch`，再生成 `backend/crates/stravia-workspace-hack/Cargo.toml`、同步成员依赖并验证。`devenv` 提供 `cargo-hakari`；只消费已提交清单的构建不需要它。

新增成员、调整依赖或 feature、更新锁文件或合并这类变更后，重新运行该任务。检查并一起提交生成清单、受影响的成员清单和 `Cargo.lock`。不要直接编辑 `BEGIN HAKARI SECTION` 和 `END HAKARI SECTION` 之间的内容。升级 `rustls` 补丁时，同步更新 `.config/hakari.toml` 中的排除路径。直接生成指向 `target/patch` 的依赖会让 `cargo fmt --all` 检查外部补丁源码。

## 哪些依赖不对齐

`.config/hakari.toml` 使用与 workspace 相同的 resolver 2。`platforms` 决定生成哪些平台的依赖，不能阻止 `manage-deps` 向 Wasm 成员写入宿主依赖。为此，`traversal-excludes` 排除了以下路径：

- Wasm 插件、SDK fixtures 和它们共用的工作区依赖。新增插件时先更新排除表，再生成。即使只给共享的 `stravia-protocol-contract` 加上宿主依赖，也会影响插件。
- `stravia-desktop` 不参与计算，以免把 Tauri、WebKit 带给其他成员。桌面仍通过宿主库间接使用对齐后的依赖。
- SQLx 及直接使用的子包保留各自的数据库特性，避免把测试专用的 SQLite 反序列化带进生产图。`serde_json` 的 `arbitrary_precision` 会改变数值处理，不强制 CLI 启用。

## 提交前或 CI 只读核验

```sh
task prepare:crates
cargo hakari generate --diff
cargo hakari manage-deps --dry-run
cargo hakari verify
cargo tree --locked --target wasm32-wasip2 -p 'stravia-vendor-*' --prefix none
cargo check --locked --target wasm32-wasip2 -p stravia-vendor-codex -p stravia-vendor-capability-contract-fixture
```

生成和成员依赖检查应无差异，Wasm 树中不应出现 `stravia-workspace-hack`。分别运行以下命令，检查两个默认构建图都没有 `tauri`、`webkit`、`sqlite-deserialize` 或 `bundled-vendors`。不要同时选择两个包，也不要加入 dev 边，否则 Cargo 会合并 feature 或纳入测试依赖。

```sh
cargo tree --locked -p stravia-server -e normal,build --prefix none -f '{p}|{f}'
cargo tree --locked -p stravia-cli -e normal,build --prefix none -f '{p}|{f}'
```

比较跨 `-p` 的差异时，分别对每个宿主成员运行 `cargo tree -p <成员> -e normal,build,dev --prefix none -f '{p}|{f}'`，去掉行尾的 ` (*)` 后统计每个依赖不同的版本与 feature 组合。`cargo tree --workspace -e features` 只展示合并后的图，不能单独反映切换包时的缓存复用情况。组合数也不等于实际编译耗时。
