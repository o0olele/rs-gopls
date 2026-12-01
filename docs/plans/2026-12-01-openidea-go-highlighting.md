# OpenIDEA 的 Go 高亮与 GoLand 对齐

| 项目 | 内容 |
| --- | --- |
| 状态 | 已完成 |
| 创建日期 | 2026-12-01 |
| 用户确认 | 2026-12-01 用户指定补全 gopls 高亮请求，本次实施 rs-gopls 服务端工作。 |
| 更新日期 | 2026-12-01 |
| 完成日期 | 2026-12-01 |

## 目标与范围

用户指定在 rs-gopls 中补全 `textDocument/semanticTokens/full`。以截图里的 `NewFarmMod` 为样例，验证服务端能区分包、类型、函数、方法和字段。下表保留 GoLand Islands Dark 的视觉参照，供客户端将令牌映射到配色时使用。

| 代表性源码 | GoLand 中的用法 | 目标前景色 |
| --- | --- | --- |
| `farm.NewFarm` 中的 `farm`、`glog.TraceDepth` 中的 `glog` | 导入包限定符 | `#AFBF7E` |
| `RegisterGetFarmDataCaller(…)`、`RoomDBMgr_GetMe()`、`SetOwner(…)` | 直接调用的函数或方法 | `#B09D79` |
| `NewFarmMod`、作为回调传入的 `GetFarmData`、`FarmOperation` | 函数声明、作为值引用的方法 | `#56A8F5` |
| `mod.farm`、`room.minStartNum`、`room.MaxNum` 的末段 | 结构体字段 | `#BCBEC4` |
| `uint32`、`uint64` | Go 预声明类型 | `#CC7832` |
| `Room`、`FarmMod`、`IMod` | 用户类型引用 | `#6FAFBD` |

## 验收标准

本次交付按用户明确指定的服务端范围验收。

- [x] 跨文件及跨包的函数、方法值、函数字段、类型、普通字段按实际声明返回标准令牌，字段写入及常量修饰符正确。
- [x] 索引尚未就绪时可请求高亮，就绪后客户端能取得完整结果，后续请求能反映未保存的声明变化。
- [x] 通过真实 stdio 请求、GoLand 编辑器基线重放和 Rust 回归。

## 实现依据

**GoLand。** 本机安装于 `D:\Jetbrains\GoLand`，构建号为 `GO-263.7307.354`。在 `plugins/go-plugin/lib/modules/intellij.go.impl.jar` 中，`com.goide.highlighting.GoHighlightingAnnotator.highlightRefIfNeeded` 根据解析目标区分成员与函数。对于已解析的函数和方法，调用位置走 `getColorForCall`，其余值引用走 `getColor`。同一 JAR 的 `colorscheme/GoDarcula.xml` 定义包、函数调用和类型引用的颜色。平台 `lib/intellij.platform.resources.jar` 中的 `themes/islands/IslandSchemeDark.xml` 定义默认函数声明及标识符颜色。本机配色选择和图二取样与表中数值一致。[既有 GoLand 语义采集基线](../goland-editor-baseline.md)

**OpenIDEA。** 本机安装版本为 0.1.56。该版本把 LSP 的 `method` 和 `function` 统一映射到函数样式类，用声明修饰符区分声明；Go 的映射没有再区分直接调用和作为值使用。语义令牌缺失时，编辑器显示 Go 语法高亮，点号后的名字可能呈现字段样式。内置深色配色中，字段为 `#C77DBB`，函数调用和用户类型均为 `#BCBEC4`。截图不足以鉴别当时的服务器或单个粉色符号的令牌来源。[语义分类](https://github.com/l0ng-ai/openidea/blob/v0.1.56/src/editor/lsp/semantic/index.ts) · [Go 语法规则](https://github.com/l0ng-ai/openidea/blob/v0.1.56/src/editor/core/cm/languages.ts) · [样式映射](https://github.com/l0ng-ai/openidea/blob/v0.1.56/src/editor/lsp/theme.ts) · [默认配色](https://github.com/l0ng-ai/openidea/blob/v0.1.56/src/styles/tokens.css)

**语言服务器。** 本机 PATH 上的官方 `gopls v0.24.0` 在临时两包夹具中将 `farm` 标为 `namespace`，将 `RegisterGetFarmDataCaller` 标为 `function`，将 `GetFarmData` 和 `SetOwner` 都标为 `method`，将 `minStartNum` 标为 `property`。OpenIDEA 文档确认其默认服务为 `gopls`，可配置其他路径。截图会话的实际配置仍待核实。[OpenIDEA 的 Go 支持](https://github.com/l0ng-ai/openidea/blob/v0.1.56/docs/zh/languages/go.mdx)

修复前，本仓库的 `textDocument/semanticTokens/full` 只查当前文档。使用当时的 release 二进制重放跨文件夹具时，注册回调这一整行仅返回 `farm:namespace`。将管理器声明移回当前文件后，`RoomDBMgr_GetMe:function` 和 `GetFarmData:method` 出现，外包注册函数仍缺失。原夹具中的七个目标均可通过定义跳转解析。[符号识别](../../src/semantic/editor/mod.rs) · [令牌生成](../../src/semantic/editor/semantic_tokens.rs) · [原单文件边界](../goland-editor-baseline.md#单文件解析边界)

## 实施步骤

1. 在同包跨文件和两包夹具里复现缺失的符号，补充声明遮蔽、读写标志、同名方法与函数字段测试。
2. 在包图就绪时复用导航已有的包、类型和成员解析。保留标准 LSP legend 和 UTF-16 范围编码。
3. 处理首次高亮请求、包图后台加载和客户端刷新协商。用成对的客户端和服务器消息检验首次返回及刷新后的结果。
4. 更新 GoLand 令牌重放，要求原来因单文件限制豁免的十处引用也匹配。保存实际验证结果。

## 验证计划

- 运行 `cargo check -p rs-gopls --locked`、`cargo test -p rs-gopls --locked`、`cargo build -p rs-gopls --release --locked`。
- 使用 release 二进制运行 `tools/check_workspace_updates.py --module editor` 和 `tools/check_goland_editor.py`，核对冷启动、就绪、未保存编辑与关闭恢复以及已有编辑功能。

## 完成记录

2026-12-01 已核对截图像素、GoLand 安装包、OpenIDEA 对应版本源码，并在临时 Go 模块上验证两种服务器的行为。用户随后明确选择服务端交付。修复前的协议复现确认仅发高亮请求时没有触发包加载；即使预先加载工作区，严格的 GoLand 语义重放也有十处遗漏。

首次 release 回归另复现了加载时序问题。在两包、三个文件的夹具中，包图安装成功后服务器请求刷新，接下来的高亮请求遇到正在进行的声明源文件后台读取，返回了 `-32603`。该请求的共享读取重试次数为零。协议回归从受控冷启动直接进入刷新，覆盖了提前预热工作区的基线重放未触发的路径。

高亮现复用工作区声明解析。共享读取尚在进行时，调度器保留请求，等读取结束后继续计算。关闭文档后同时请求大纲、内联提示和折叠范围也可等待同一份磁盘内容。冷启动协议用例验证了单独请求高亮能启动包加载、就绪后通知客户端刷新，以及另一文件里的方法临时改为函数字段、关闭后恢复时的分类。[协议回归](../../tools/workspace_checks/editor.py) · [调度回归](../../src/scheduler/tests/semantic_refresh.rs)

| 最终验证 | 结果 |
| --- | --- |
| Rust 检查、格式、release 构建 | `cargo check -p rs-gopls --locked`、`cargo fmt --all -- --check` 和 `cargo build -p rs-gopls --release --locked` 均通过。 |
| Rust 测试 | `cargo test -p rs-gopls --locked -- --test-threads=2` 共通过 618 项，忽略 1 项。 |
| release stdio 编辑器回归 | 5 个场景全部通过。另起会话重复冷启动刷新、未保存编辑及关闭恢复两组竞态，各连续通过 3 次。 |
| GoLand 编辑器基线 | 85/85 项查询通过，实际发送 89 个请求。语义令牌直接匹配 497 处，原来豁免的 10 处全部匹配，无未约定差异。 |
| 扩展工作区回归 | 两次全量运行均通过 61/62 项。`hierarchy-workspace-folders` 在多根工作区的层级与诊断场景等待 LSP 消息超时，单独重跑通过。该场景未发送语义高亮请求。 |
