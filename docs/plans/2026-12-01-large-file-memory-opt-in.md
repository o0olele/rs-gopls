# 大型 Go 文件内存优化

| 项目 | 内容 |
| --- | --- |
| 状态 | 已完成 |
| 创建日期 | 2026-12-01 |
| 用户确认 | 已确认（2026-12-01） |
| 更新日期 | 2026-12-01 |
| 完成日期 | 2026-12-01 |

## 目标与范围

降低大型 `.pb.go` 的冷索引峰值、打开稳态和编辑器请求峰值。三项改动共用进程启动开关 `RS_GOPLS_LARGE_FILE_MEMORY_OPT`。默认关闭，只有字符串 `1` 启用。关闭时沿用 `4548f50` 的解析范围、原样大纲 `detail`、JSON 序列化、inlay/folding 遍历、v3 持久 Stub 键和运行时行为。

1. 大文件声明解析和打开树跳过经严格验证的纯标量复合字面量内部，保留源码、外层类型和坐标。需要完整语法树的查询仍能解析对应版本的原文。
2. 大文件的 `textDocument/documentSymbol` 和 `textDocument/semanticTokens/full` 直接编码类型化响应，并在分配大纲展示文本之前限制长初始化式的 `detail`。
3. 大文件的 `textDocument/inlayHint` 按请求范围剪枝，`textDocument/foldingRange` 跳过无需遍历的标量元素子树，两者保持原结果。

候选门槛为源码至少 **512 KiB（524,288 字节）**，且单个字面量花括号内部至少 **256 KiB（262,144 字节）**。第二、三项只看文件门槛，所以同尺寸纯声明文件也能降低响应峰值。门槛以原始缓冲区的 UTF-8 字节计，大文件路径依据 Go 源码内容，覆盖 `.pb.go` 和其他符合条件的 `.go`。小文件直接沿用现有路径。

## 验收标准

- [x] **默认关闭零影响。** 未设置、`0`、空串和其他关闭值逐组与同环境的 `4548f50` 对拍。解析范围、完整大纲 `detail`、原响应编码、inlay/folding 结果、索引与持久 Stub 行为 100% 一致。LocalChat 和常规工作区的单元、CLI 与 stdio 全部回归通过，覆盖现有 650+ 项，记录分项计数和原有忽略项。常规场景耗时在基线复测波动内。
- [x] **边界与增量编辑。** 覆盖略低于、等于和高于两个门槛，同文件多个候选，以及函数体内外、分组声明、LF/CRLF、混合换行和非 BMP 字符。闭文件声明、`PendingOpen`、已安装的打开树、未保存增量编辑与全量替换、关闭恢复磁盘和重新打开都按当前版本取树。洞内插入 `K`、删除逗号和破坏字面量后回退完整解析。修复后重新验证并恢复可裁剪状态。验证并发请求、取消、过期打开任务和后续重试。
- [x] **查找所有引用逐条一致。** ON/OFF 对照闭文件和打开文件，在 `.pb.go` 内、同包其他文件和跨包位置，双向查询类型、方法、字段、`rawDesc` 变量自身、外层 `byte`、`file_xxx_goTypes` 中 `(*MyMsg)(nil)`、含 `nil`、`true`、`false`、`iota` 或具名常量的表。覆盖 `includeDeclaration` 两值，逐条核对 URI、UTF-16 起止、所选源码、顺序与去重。打开后洞内插入 `K`、制造缺逗号语法错误、随后修复，同步比较引用、Hover、定义、类型定义和 Push/Pull 诊断。与关闭态完整树基准 100% 一致，零漏报、零误报，包括实际语法错误和恢复位置。
- [x] **LSP 结果与协议。** 大纲的嵌套和扁平模式、层级、顺序、声明和选择范围保持一致。仅启用态大纲的超限初始化式详情按约定截断。语义令牌逐个核对编码前的坐标、类型、修饰位和线上的全部五元组，`resultId` 按既有约定保留或省略。验证数字和字符串请求 ID、无结果、错误、取消、并发响应和 stdout 帧连续性。inlay、folding 完整响应 100% 等价。
- [x] **v3 混用。** 使用同一缓存目录验证 `OFF → ON → OFF`、`ON → OFF → ON` 和 ON/OFF 同时访问。核对冷写、热读、overlay 保存、监视器触发后的文件键和包键、原文修订及记录有效性。基线可继续读取合法旧记录，关闭态生成的键和记录与基线一致，裁剪摘要和截断详情均不进入 v3 文件或包记录。
- [x] **大型 `.pb.go` 的 Commit。** A 综合组闭文件冷索引峰值 **≤ 200 MiB**、打开稳态 **≤ 300 MiB**。B `rawDesc` 组两项均 **≤ 80 MiB**。A 的大纲请求增量 **≤ 128 MiB**、语义令牌请求增量 **≤ 36 MiB**。B 声明组保留为同体积对照，冷索引和打开稳态无回退，大纲增量较配对 OFF 至少下降 **50%**。分别记录 Push 与 Pull 以及精确查询回退时的峰值。
- [x] **inlay/folding 内存。** 在 A/B 的宽标量体上消除按同级元素数扩张的 `Vec<TSNode>` 分配。先实测 OFF，再在独立同口径请求窗口比较 Commit 增量。基线可复现的节点栈分配应消除，若 OFF 请求增量达到 `20 MiB`，对应 ON 请求增量至少减半。其余样本在测量波动内无回退。逐条核对窄范围、整文件范围、各行边界及折叠客户端选项。
- [ ] **常规速度与编辑器。** 两个 Release 构建、三组运行（`4548f50`、候选 OFF、候选 ON）在 LocalChat、常规合成项目和同体积对照组完成正确性及速度复测。VS Code 与 Zed 用各自的 `settings.json` 成功切换开关，重启语言服务器后验证实际进程和大纲或内存行为，并将示例补入 README。

## 实现依据

### GoLand 安装包证据

本机安装目录为 `E:\Apps\goland-2026.3.0.1.win`，`build.txt` 为 `GO-263.7307.354`。核对了 `plugins/go-plugin/lib/modules/intellij.go.impl.jar`（SHA-256 `2a13f1a753d5e15db70c5758e17db1dc28cc790e1d329e574d8b6a078d636784`）内的类字节与已有字节码证据头。复用 `$env:TEMP\goland-stub-evidence-2wcauhfh` 的原始记录和仓库中已归档的实现依据。 [前序 Stub 证据](2026-11-30-phase2-memory-optimization.md#实现依据) · [声明裁剪证据](2026-11-29-large-decl-cache-preempt-and-log-summary.md#实现依据)

| 类与方法 | 安装包观察与对应 Rust 取舍 |
| --- | --- |
| `com.goide.GoLightStubBuilder#skipChildProcessingWhenBuildingStubs`（AST、Light AST）及 `#shouldSkipChildProcessing` | 两个入口按元素类型查询 `GoLightStubBuilderKt.<clinit>` 建立的跳过集合，含 `BLOCK`、`LITERAL_VALUE`、`STRING_LITERAL`、`RAW_STRING`、`LITERAL`。见 `EV-STUB-GO.txt:218–305`。`rs-gopls` 延续声明树省略函数体的思路，仅在词法、语法和消费者等价性证据齐备时裁剪标量内部。 |
| `com.goide.GoLightFileElementType#getBuilder`、`com.goide.GoFileElementType#getBuilder` / `#doParseContents` | 轻量文件类型构造 `GoLightStubBuilder`，后者的文件解析入口构建 lexer、`GoPsiBuilder` 并调用 `PsiParser.parse`。见 `EV-STUB-GO-ROUTE.txt:1–16` 与 `EV-STUB-GO.txt:1–105`。Rust 相应保留独立的严格全树入口。GoLand 证据确认的是 Stub 构建期间的遍历裁剪，编辑器 `Source.tree` 的 included ranges 和回退策略由 Rust 对拍验证。 |
| `GoStructureViewFactory$Element#getChildrenBase`、`#getPresentationTextInner`，以及 `GoHighlightingAnnotator#annotate`、`GoInlayParameterHintsProvider`、`GoFoldingBuilder#buildLanguageFoldRegions` | 结构展示从 PSI 声明取展示文本，编辑器功能分别识别符号、参数/结构字段和折叠边界。复用仓库现有范围、种类、顺序和客户端协议规则。LSP 直写和展示截断是 Rust 侧设计。 [结构视图证据](2026-11-26-go-document-and-workspace-symbols.md#实现依据) · [编辑器证据](2026-11-27-go-editor-single-file-enhancements.md#实现依据) |

### 开关与编辑器配置

仓库启动环境的同类正向布尔开关 `RS_GOPLS_LOG_VERBOSE`、`RS_GOPLS_IMPLEMENTATION_STATS` 和 `RS_GOPLS_TRACE_CAPACITY` 都用 `std::env::var_os` 精确匹配 `1`。`RS_GOPLS_STUB_CACHE` 有独立的默认开启、`0` 关闭规则。新开关启动时读取一次，`0`、空串、缺省、`true`、带空白或非 Unicode 值均关闭。开关由启动进程环境决定，现有 `GoEnvironment` 的项目环境合并及 Go 子进程转发照常运行。编辑器修改配置后重启语言服务器。 [日志](../../src/telemetry.rs#L397) · [实现统计](../../src/semantic/implementation/stats.rs#L28) · [容量追踪](../../src/workspace/capacity.rs#L16) · [持久 Stub 设置](../../src/semantic/shared_disk/persistent/store.rs#L100)

VS Code 沿用 README 的官方 Go 扩展 `golang.go` 0.58.0 路径。在可信工作区的 `.vscode/settings.json` 合并下列键，执行 **Go: Restart Language Server**，用 **Go: Locate Configured Go Tools** 核对 `gopls` 路径。扩展把 `go.toolsEnvVars` 合并进启动环境并传给替代的 `gopls` 可执行文件。 [仓库说明](../../README.md#official-go-extension) · [Go 扩展环境合并](https://github.com/golang/vscode-go/blob/v0.58.0/extension/src/goEnv.ts#L45-L70) · [进程启动](https://github.com/golang/vscode-go/blob/v0.58.0/extension/src/language/goLanguageServer.ts#L384-L398)

```json
{
  "go.alternateTools": { "gopls": "<RS_GOPLS_BINARY>" },
  "go.toolsEnvVars": { "RS_GOPLS_LARGE_FILE_MEMORY_OPT": "1" }
}
```

Zed 沿用 README 的内置 `gopls` 适配器。在 `.zed/settings.json` 合并以下配置，执行 **editor: restart language server** 或重新打开项目。`lsp.gopls.binary.env` 传给启动进程，`lsp.gopls.initialization_options.env` 继续用于 Go 工作区环境。两种编辑器均可通过设置文件启用，使用已有的 Go 扩展或适配器即可。确认后给 README 的两个入口补充示例，复用现有集成方式。 [仓库说明](../../README.md#use-rs-gopls-in-zed) · [Zed 启动设置](https://zed.dev/docs/configuring-languages#configuring-language-servers) · [Zed 显式 binary 启动路径](https://github.com/zed-industries/zed/blob/46375fbf64574f01dc08fd2d2998aa7bbb7f0377/crates/project/src/lsp_store.rs#L753-L788)

```json
{
  "languages": { "Go": { "language_servers": ["gopls"] } },
  "lsp": {
    "gopls": {
      "binary": {
        "path": "<RS_GOPLS_BINARY>",
        "env": { "RS_GOPLS_LARGE_FILE_MEMORY_OPT": "1" }
      }
    }
  }
}
```

### 纯标量复合字面量

1. 在现有按版本解析的入口共用可取消的原文字节扫描。先过文件门槛，再识别并验证带显式切片或数组类型的无键候选，保留整个 `type`（如 `[]byte`）、两侧花括号以及原有字节和 UTF-16 位置。`[...]T`、依赖元素数或元素类型的数组表达式，以及其它无法证明等价的场景，用原有完整解析。候选扫描不复制整份源码或为每个元素分配记录。 [现有 `Source` 解析入口](../../src/semantic/source.rs#L334)
2. 白名单由 Go 词法和逗号列表语法共同约束。元素只准合法整数（十进制、二进制、八进制和十六进制）、浮点、虚数、字符、字符串，以及作用于合适标量的合法一元 `+`、`-`、`^`。验证数字下划线、指数、字符和字符串转义、最长匹配、一元运算符记号、逗号状态、尾逗号和自动分号。允许空白与 Go 注释作为 trivia，并保留对字节跨度、分号插入和折叠有意义的信息。可以可靠保留为原父节点子项的普通行注释保留其原文跨度与必要换行。首版遇到块注释、区域或编译指令、多行原始字符串、注释父节点不明确或无法证明范围时回退。任何标识符或预声明名（包括 `nil`、`true`、`false`、`iota`）、选择器、类型名、调用、转换、键值、内嵌字面量以及语法错误（如 `1 2`）均使相应候选走完整解析。复用既有词法助手定位候选，并用 Go 规范和 Tree-sitter 对拍验证裁剪条件。 [Go 语言规范](https://go.dev/ref/spec#Lexical_elements)
3. 用 Tree-sitter `included_ranges` 排除已证明安全的内部区间，范围坐标始终取原始 `LineIndex`。解析后反验每段恰好落在对应 `composite_literal` 的 `literal_value` 内，外层类型、括号、保留的注释位置及父节点归属可确认，且裁剪树无新增 `ERROR`/`MISSING`。扫描或证明失败时立即取消相应裁剪，树形或边界不可信时以原文重解析该文件。无论成功、取消、失败或回退均恢复解析器 ranges。闭文件声明路径与既有函数体裁剪合并区间，无法获得可靠声明树时走现有 `fallback_to_full`。 [闭文件声明与全树](../../src/semantic/shared_disk/parsing.rs#L312)
4. `didOpen` 的同步与 `PendingOpen` worker、`OpenText` 解析和已安装 `Source::edit` 共用判定。用原文逐项应用 LSP 批次的 UTF-16 编辑。编辑进入或触及洞、改变大括号/类型或尺寸门槛、跨区、全量替换以及无法证明区间有效时，按当前文本重新扫描和验证。仅在旧树、已编辑范围和新证明兼容时复用增量树。洞失效时用真实文本恢复完整树。源码、行索引、洞元数据、语法修订和文档版本一起提交，过期结果丢弃。Hover 或其他查询落入洞且需要元素语法时，用同版原文取完整树。诊断需要元素数量、值、可表示性、类型绑定或无法在裁剪树上证明结果等价时，同样回退。把 `K` 插入 `{…}` 或造成缺逗号后，下一次请求得到新完整树及对应引用与诊断。 [打开文档入口](../../src/semantic.rs#L288) · [PendingOpen](../../src/semantic/open_overlay.rs#L96) · [增量编辑](../../src/semantic/source.rs#L588) · [语法诊断](../../src/semantic/diagnostics/syntax.rs#L73)
5. 闭文件 `references` 保留原文候选筛选，并在精确校验时从严格 `FullAst` 路径取全树。其他显式要求完整树的调用同样沿用严格入口，打开文件回退使用该版本的 overlay 原文。声明树和裁剪打开树标明来源，无法冒充完整树命中缓存；仅需声明、符号和位置且已证明等价的路径可使用裁剪树。继续遵守取消和版本失效，完整树回退沿用现有缓存预算。 [大文件引用](../../src/semantic/references/large_file.rs#L140) · [磁盘完整树](../../src/semantic/shared_disk/parsing.rs#L164)
6. 对每个洞保存原始半开字节区间、非空元素信息及整段原文 SHA-256。把带类型标记、原文长度和摘要的记录按声明顺序纳入仅用于内存的 `declaration_summary`，区间坐标随版本单独维护。超出现有摘要预算时继续采用缺摘要就推进声明修订的策略。v3 已比较声明摘要记录字节，变更后的压缩摘要具有独立语义。首版将依赖裁剪树的文件及其派生包记录限制在内存，跳过其 v3 发布，避免用压缩摘要与完整摘要的差异判废旧记录。可从 v3 读取经原始内容与现有校验确认的完整产物，来源不可证明时按当前模式重建。未受裁剪影响的产物沿用原 v3 键、版本、编解码和写入规则。保存 overlay、后台文件写入、包记录和缓存校验均核查来源。 [声明摘要](../../src/semantic/index/declaration_summary.rs#L42) · [v3 比对](../../src/semantic/shared_disk/persistent.rs#L707) · [包记录发布](../../src/semantic/shared_disk/persistent/package.rs#L126)
7. 闭文件实际裁剪时，由声明解析生成紧凑的工作区符号投影。工作区符号查询核对文件观测与原文后复用同一份投影，省去为 Hover 和补全构建展示数据所需的第二次解析。投影计入内存缓存权重。 [声明投影](../../src/semantic/shared_disk/declarations.rs) · [工作区符号查询](../../src/semantic/workspace_symbols.rs)

### 类型化响应与大纲详情

- `dispatch.rs` 的两个即时请求从当前文档快照取得源码长度，在 ON 且达到门槛时传递原有 LSP 类型。`protocol.rs` 用带请求 ID 的类型化 JSON-RPC 结果信封，`serde_json::to_writer` 一次编码到单一 UTF-8 响应体缓冲，再交由 `transport.rs` 现有的唯一有序写出路径。沿用 `Content-Length`、`\r\n\r\n` 与响应体组成的帧，长度以 UTF-8 字节计。序列化成功后才写帧，错误沿用现有 JSON-RPC 错误通路。保留与其他响应、通知和 shutdown 的排队顺序、背压、flush 和内存连接测试入口。遥测使用请求 ID、类型化计数和帧长度，省去构造 `Value`。关闭态及普通文件继续走现有 `serde_json::Value` 响应。 [协议](../../src/protocol.rs#L55) · [传输](../../src/transport.rs#L29) · [请求分派](../../src/dispatch.rs#L805) · [遥测](../../src/rpc_telemetry.rs#L437)
- `symbols.rs` 在从原文构造 `OutlineSymbol.detail` 前对初始化表达式部分实施 **512 UTF-8 字节预算**，超限则保留能容纳的最长完整 UTF-8 前缀及末尾 `…`，省略号占预算。保留显式类型和原有 `= `，短表达式、其他详情、层级、范围与扁平模式照常输出。`document_symbols.rs` 继续复用现有投影及客户端能力协商，诊断、工作区符号、类型推断、引用和导航继续使用各自的原文或声明数据。 [大纲提取](../../src/symbols.rs#L628) · [打开树大纲缓存](../../src/semantic/source.rs#L928) · [大纲响应](../../src/semantic/document_symbols.rs#L61)
- `semantic_tokens.rs` 保留现有 legend、顺序、UTF-16 五元组、去交叠和差分编码，直接用现有 LSP 类型的 serde 形状。当前 `result_id: None` 时省略 `resultId`，存在时原样编码。`Editor::symbol` 识别标识符等符号类型，裁剪体内的纯标量不会贡献语义令牌，外层类型和其余符号需逐条核对。 [符号识别](../../src/semantic/editor/mod.rs#L330) · [令牌生成](../../src/semantic/editor/semantic_tokens.rs#L40)

### 内联提示与折叠

- `inlay_hint.rs` 以请求的行窗口剪掉根本无法产出提示的子树，保留跨范围的祖先（如起于窗口外的调用、结构字面量和返回语句）。最终仍用原有半开 UTF-16 范围判断提示锚点。常量求值保留窗口外的绑定、分组隐式表达式、作用域与 `iota`，保持原求值和返回顺序。共享 `descendants` 已用游标。把 `Hints::fields` 的结构体判定前置，用迭代和计数替代先收集所有 `named_children`，保留拒绝键值元素、字段数和参数过滤规则。 [内联提示](../../src/semantic/editor/inlay_hint.rs#L15) · [编辑器游标](../../src/semantic/editor/mod.rs#L1163)
- `folding_range.rs` 将 `nodes.extend(named_children)` 的宽度栈改为游标遍历，只跳过已证明无法贡献折叠的标量元素子树。使用原有括号边界和裁剪元数据恢复非空字面量的外层折叠。遇到可折叠子项时保留遍历，维持多行原始字符串、分组和块注释、区域标记的原父分组及首次标记选择规则。复用现有排序、去重、包含关系及 `lineFoldingOnly` 投影。 [折叠遍历](../../src/semantic/editor/folding_range.rs#L41) · [注释与区域](../../src/semantic/editor/folding_range.rs#L257)
- ON 达到文件门槛时，`foldingRange` 复用类型化响应，直接编码已排序的范围数组。 [请求分派](../../src/dispatch.rs) · [文档快照](../../src/semantic.rs)

## 实施步骤

1. 确认计划后冻结 `4548f50` Release、夹具原文字节及回放配置。实现启动开关和门槛，分别验证未设、`0`、`1`、其他值以及常规文件的分派。
2. 实现词法及逗号列表验证、included ranges、声明摘要和 v3 来源隔离。接入闭文件声明、打开缓冲区、`PendingOpen` 与 `didChange`，覆盖完整树入口、洞内编辑、取消和缓存切换。先做闭/开对拍，随后采样索引和打开阶段。
3. 接入大纲详情预算及两个请求的类型化协议路径。对拍现有 payload 和帧流，验证长初始化式首次投影就使用预算，并测量两个请求的独立阶段。
4. 实现提示剪枝与折叠游标，核对裁剪和全树两种来源的结果，复测实测分配和 Commit。继续完成引用、诊断、导航与常规速度验收。
5. 补充 README 配置示例，在 VS Code 和 Zed 以干净的父进程环境做启用及关闭验证。更新同一计划，记录命令、基线、实际指标和验收状态。

## 验证计划

### 构建、功能与兼容

- 先运行 `cargo check -p rs-gopls --locked`，再运行 `cargo test -p rs-gopls --locked` 和 `cargo build -p rs-gopls --release --locked`。沿用项目工具链、profile、features、target 及环境配置的产物目录。用 `cargo metadata --format-version 1 --no-deps --locked` 获取 Release 路径，冻结基线二进制副本用于对拍。
- OFF 执行全量现有 Rust 单元/CLI 与 `python -B tools/check_workspace_updates.py <server>`。用 `tools/check_goland_symbols.py`、`tools/check_goland_editor.py`、`tools/check_goland_references.py` 和 `tools/check_phase3_replay.py <server> --prior <baseline>` 检查 stdio。ON 跑对应回放并增加大文件专项，覆盖名称遮蔽（含本地 `byte`）、测试包视图、带引号和伪括号的字面量、合法与非法转义、自动分号及类型错误（如 `[]byte` 元素为 `256` 或 `^1.0`）、超限与接近门槛的编辑、同长度洞内改写、位置移动及缓存断言。核对完整诊断序列、位置、消息和版本。不透明 `resultId` 在各会话内核对关联、`previousResultId` 和 `unchanged`，协议直写单测验证给定的同一 ID 编码一致。
- 用同一份原文和逐步版本化 overlay 验证引用。按 `(URI, startLine, startCharacter, endLine, endCharacter, 源码片段)` 逐项比较，同时检查原响应顺序及重复项。强制冷热缓存、闭开交替、错误引入、恢复和取消重试。保留每一条不一致请求及原始响应，包括空集或错误结果。对 v3 比较两种顺序下的文件键/包键和 v3 已有条目可读性，以缓存内容和事件核对读写、拒收及失效。
- VS Code 与 Zed 分别记录版本、真实构建路径和语言服务器重启前后 PID。清除父进程同名环境变量，仅编辑上文设置。用同一个长初始化式大纲的 `detail` 和相同夹具的解析/内存采样确认 `1` 生效，改 `0` 或删除设置后重启并核对回到关闭态。

### 大文件内存复放

复用 `$env:TEMP\rs-gopls-large-pb-profile` 下的 `fallback-fixtures/manifest.json`、`report.md`、`measurements.csv`、`verification.json`、`ts_heap_probe.jsonl` 和 `profile_lsp.py`。以下实测值来自历史 Release `116b3cf3bc20b197f36494fbeb98eb5f8389d0e4`（SHA-256 `55951b1610032a5df51f3ea7287ccb2f407d42c93749907b0533e6a2366790ec`），由每轮 `server.jsonl` 的 `session_start.git_sha` 核对。正式验收核对两版二进制提交与 SHA-256，按同一输入重采 `4548f50` 基线，并记录三组实际指标。

| 样本 | 原始字节 | 历史冷索引 Commit 峰值 | 历史打开 Commit 稳态 | ON 目标 |
| --- | ---: | ---: | ---: | --- |
| A `a_mixed`，4,500 个消息、36,000 个 getter、1,000,000 个描述符元素 | 12,550,540（11.97 MiB） | 658.07 MiB | 691.31 MiB | ≤ 200 / 300 MiB |
| B `b_raw`，1,635,000 个描述符元素 | 8,381,566（7.99 MiB） | 698.18 MiB | 716.31 MiB | ≤ 80 / 80 MiB |
| B `b_declarations`，5,080 个消息、40,640 个 getter | 8,382,469（7.99 MiB） | 265.35 MiB | 284.43 MiB | 无回退，验证响应优化 |

历史 A 大纲峰值 `1213.08 MiB`，比请求前稳态高 `521.77 MiB`。语义令牌峰值比其请求前稳态高 `72.13 MiB`，B 声明组大纲增加 `577.79 MiB`。同版本 Tree-sitter 静态库的独立探针记录 A 打开树的 C 申请量由 `520,903,856` 降至 `152,904,304` 字节，B raw 由 `601,725,920` 降至 `46,368` 字节。探针只计树分配，测试目标以完整进程实测判定。

正式复放固定同一 Windows 主机、`go1.24.3 windows/amd64`、隔离 Go 模块、离线包加载、应答和采样起止点。先用 `verification.json` 的 SHA-256 核对原文件，包含 `control` 微型对照。用临时回放副本参数化 `profile_lsp.py` 的可执行文件路径，补采 `inlayHint` 和 `foldingRange` 的独立请求窗口，各阶段保持一致的注册能力、编辑和诊断状态。每组至少三轮，每轮新建 LSP 进程并关闭持久 Stub，另测持久缓存兼容。用 package 关键字上的空 Hover 等待异步打开，关闭后继续采样 15 秒。主进程 Commit 取 `PrivateUsage`，约 4.4 ms 采样，稳态取阶段末 0.5 秒中位数，请求增量取窗口峰值减请求前稳态。同时记录 PWS、WS、进程生命周期峰值以及延迟。Pull、Push 与精确查询取完整树的阶段分别复放，记录诊断交付阶段和发生重叠的请求。此前估算的 `20–104 MiB` 是需以分配跟踪核对的临时 `TSNode` 容量，inlay/folding 的 Commit 基线由本次新增窗口实测取得。

### 常规速度与 GoLand 现场对照

- 固定 LocalChat `server` 修订 `532228d3d36bd9f0fffb4bda35c180485b2eadd6`、常规编辑器夹具和大型合成模块。Release 三组使用相同 Go SDK、目标架构、搜索范围、打开文件、请求序列与编辑序列。交错至少五轮，报告 P50/P95、样本数、缓存状态和首个正确结果耗时。常规场景分别测启动、首查、重复、编辑、索引及四个相关编辑器请求。用同版 A/A 复测量化波动，候选两种模式的 P50/P95 都须落在基线波动内。出现可重复回退即定位并修复后重跑。
- 在运行中的 GoLand `GO-263.7307.354` 同主机采集查找用法、定义和类型定义的对应查询。以固定项目修订、同一 Go SDK、范围和编辑条件核对完整目标集合和 UTF-16 范围，只对结果一致样本统计首查、重复与编辑后三档，记录开始和结束点、是否计界面操作、就绪条件和样本数。范围差异单列并保留证据。 [导航性能对照](../PLANS.md#导航性能对照) · [现有引用现场口径](../goland-references-baseline.md)

## 完成记录

2026-12-01 已核查仓库启动约定、编辑器设置、GoLand 类字节与已有剖析数据，形成待确认计划。功能实现、构建、编辑器运行验证和性能复测待用户确认后进行。

2026-12-01 用户确认后开始第一阶段。核对 `HEAD` 为 `4548f502219c89680fa74b756ab2f6727da341f9`，源码工作区干净。现有 Release 内嵌提交不符，使用同一 Cargo 产物目录运行 `cargo build -p rs-gopls --release --locked`，核实内嵌提交后冻结 `C:\Users\rick\AppData\Local\Temp\rs-gopls-large-pb-opt-20261201\rs-gopls-baseline-4548f50.exe`。版本输出为 `rs-gopls 0.1.0`，大小为 13,294,592 字节，SHA-256 为 `3ca08784b9f5924f770aa9fbd17bb053dd4a2770acc16584f37a004946d2ced7`。同目录保存四组合成夹具、已核对原文 SHA-256 的 `fallback-fixtures/manifest.json` 与历史回放配置。

第一阶段验证结果

- [x] 默认关闭，只有 `1` 启用。测试覆盖非 Unicode 值、两个字节门槛的临界值、词法白名单、注释归属、LF/CRLF、非 BMP 字符与解析取消后的 ranges 恢复。复杂数组长度和无法证明安全的类型写法走完整解析。
- [x] 闭文件、同步打开、异步打开和编辑都验证裁剪范围。裁剪增量树仅在编辑后的 ranges 与重新扫描结果一致时复用。完整诊断和落入洞内的 Hover 使用当前版本原文的请求内完整树。内联提示和折叠沿用完整树计算。
- [x] ON/OFF 逐项对拍引用 URI、UTF-16 范围、源码片段、顺序、去重和 `includeDeclaration` 两值。同步比较 Hover、定义、类型定义和两阶段诊断，覆盖插入 `K`、缺逗号、修复、全量替换、关闭后恢复磁盘、重新打开和过期异步解析。
- [x] v3 文件与包记录通过冷写、热读、ON/OFF 交替、共用存储、保存 overlay 和同长度磁盘替换的回归。已有完整记录保持可读，严格 FullAst 查询不会用裁剪摘要判废 v3 记录。
- [x] `cargo check -p rs-gopls --locked` 与 Release 构建通过。`cargo test -p rs-gopls --locked` 通过 655 项单元测试和 6 项 CLI 测试，保留原有忽略项 `semantic::diagnostics::tests::caches::stage2_cache_timings_by_ast_size`。定向通过 `semantic::source` 10 项、`semantic::shared_disk` 86 项、`semantic::references` 25 项、`semantic::diagnostics` 60 项、`semantic::large_file` 5 项及 `cli_stub_cache` 3 项。
- [x] `b_raw` 第一阶段各跑一轮。使用 Go 1.24.3、Pull 能力、关闭 v3 Stub、约 4.3–4.4 ms 采样间隔。三组的工作区符号、闭文件定义、Hover 与打开就绪响应一致。候选 Release SHA-256 为 `3554405256f1a0f4e948dbef1e6355932722be34c448b5768386927343de6aad`。原始数据在冻结目录 `runs/phase1-*-b-raw`。

| `b_raw` Release | 冷索引 Commit 峰值 | 打开 Commit 稳态 | 打开 Commit 峰值 |
| --- | --- | --- | --- |
| `4548f50` | 697.72 MiB | 718.23 MiB | 718.28 MiB |
| 候选 OFF | 697.35 MiB | 715.64 MiB | 715.64 MiB |
| 候选 ON | 14.27 MiB | 23.97 MiB | 50.67 MiB |

计划继续进行。后续阶段完成响应直写、大纲详情、内联提示和折叠优化、README、正式重复内存与速度复测，以及编辑器现场验收。

### 第二阶段（2026-12-01）

- [x] 优化 2 已接入当前文档的 512 KiB 门槛。大纲在分配详情前按 512 UTF-8 字节限制初始化式，省略号计入预算，显式类型和 `= ` 保留。两个请求用类型化 JSON-RPC 信封编码，复用 stdio 写线程的有序帧发送和 flush。单测覆盖 UTF-8 边界、磁盘和 overlay、嵌套与扁平符号、语义令牌五元组和 `resultId`、数字与字符串 ID、取消和编码失败。
- [x] 优化 3 已接入同一门槛。inlay 用游标按行剪枝，保留跨行祖先并按需加载窗口外常量声明组，结构体字段用游标校验和遍历。folding 用深度游标跳过无折叠贡献的标量元素，根据原始括号和裁剪元数据恢复外层折叠。单测逐条核对窄范围、整文件、UTF-16 半开边界、隐式常量表达式和 `iota`，以及完整树、裁剪树、CRLF 注释、区域归属和 `lineFoldingOnly`。
- [x] README 已补充 VS Code 官方 Go 扩展的 `go.toolsEnvVars` 和 Zed 内置 `gopls` 的 `lsp.gopls.binary.env` 示例，记录默认关闭和重启语言服务器生效。
- [x] `cargo check -p rs-gopls --locked`、`cargo test -p rs-gopls --locked` 和 `cargo build -p rs-gopls --release --locked` 通过。新增 10 项单元测试，共通过 665 项单元和 6 项 CLI 测试，保留 1 项原有忽略项。`python -B tools/check_workspace_updates.py target/release/rs-gopls.exe` 的 61 项全部通过，`git diff --check` 通过。
- [x] 候选 Release 实际 stdio 对拍在 ON、OFF 各发送一批请求并验证 7 条响应的顺序、UTF-8 `Content-Length` 和 JSON 字段。长初始化式的嵌套大纲响应体由 525,674 字节降到 1,182 字节，初始化式保留 511 UTF-8 字节。语义令牌、普通文件、错误和 shutdown 响应逐字段一致。类型化响应的 `rpc_done.response_bytes` 与帧头长度一致，原有计时、计数和写入状态字段均在。
- [x] `target/release/rs-gopls.exe` 大小为 13,426,688 字节，SHA-256 为 `a10c21f316ce3f25c723dbdab75c430307a358adb13a3edae9d7137f85d8c04d`。冻结基线的 SHA-256 复核为 `3ca08784b9f5924f770aa9fbd17bb053dd4a2770acc16584f37a004946d2ced7`。

### 第三阶段（2026-12-01）

首轮 A 综合组复放中，候选 ON 冷索引峰值为 244.43 MiB，峰值落在工作区符号的第二次解析之后、声明展示构建期间。候选 ON 的 folding 请求增量为 65.82 MiB，主要来自 76,506 个折叠范围的 JSON 中间对象。修复后用新 Release 重新开始三组正式复放。首轮采样保留在 `acceptance-phase3/memory/formal/`。临时证据路径均相对于 `C:\Users\rick\AppData\Local\Temp\rs-gopls-large-pb-opt-20261201`。

| Release | 二进制 | SHA-256 |
| --- | --- | --- |
| 冻结基线 `4548f50` | `rs-gopls-baseline-4548f50.exe` | `3ca08784b9f5924f770aa9fbd17bb053dd4a2770acc16584f37a004946d2ced7` |
| 修复前候选 | `acceptance-phase3/rs-gopls-candidate-a10c21f.exe` | `a10c21f316ce3f25c723dbdab75c430307a358adb13a3edae9d7137f85d8c04d` |
| 验收候选 OFF / ON | `target/release/rs-gopls.exe`，冻结副本为 `acceptance-phase3/rs-gopls-candidate-final.exe` | `b32534d11c7f44d6738a784c9ec344377084264ea8ed1d609d935f6f8ec7968c` |

`cargo check -p rs-gopls --locked`、`cargo test -p rs-gopls --locked`、`cargo build -p rs-gopls --release --locked` 使用既有 Cargo 产物目录并通过。修复后 Rust 测试通过 665 项单元及 6 项 CLI，保留原有忽略项 `semantic::diagnostics::tests::caches::stage2_cache_timings_by_ast_size`。见 `acceptance-phase3/cargo-*-final.log`。

#### 协议与持久 Stub

- 核心协议覆盖基线、ON 和四种关闭值（未设、`0`、空串、`true`）。每组逐条对拍 285 项结果，另有 9 项 Pull 的不透明 `resultId` 通过同会话的 full、unchanged 和失效校验。两种候选各累计验证 182 条引用请求、559 个位置，含两种 `includeDeclaration` 值、UTF-16 源码片段、顺序和去重。核心样本每组解码 222 个语义令牌、比较 36 个内联提示及 44 个折叠区间。两种候选对基线均为零差异，ON 按约定截断超限大纲详情。
- 四组关闭值各有 292/310 帧 UTF-8 响应体逐字节相同，其余 18 帧的诊断 ID 在会话内验证。ON 有 268/310 帧逐字节相同，另有 18 个诊断 ID 帧、12 个类型化或截断的大纲帧、12 个类型化折叠帧。解析后的折叠字段及数组顺序完全一致，JSON 对象键按类型字段声明顺序写出。
- 边界专项覆盖多候选、分组、函数体内外、非 BMP 和混合换行、局部 `byte`、外部测试包、同字节改写及挂起打开时立即编辑。Push 与 Pull 各等待 Stage 2，用含实际缺逗号与未解析名的编辑版本核对诊断和修复后的清除。三模式合计 6 个取消、内容过期和重试用例，以及 108 条冷盘、overlay、关闭恢复与同长度同 mtime 文件监视的工作区符号查询均通过。见 `protocol-acceptance-final/evidence-manifest.json`、`wire-and-cancellation.json`、`diagnostic-stages.json` 和 `cold-projection-results.json`。
- v3 在 20 个 Release 进程里核对 97 条响应及 1,670 个断言。覆盖双向切换、基线互读、并发读写、overlay 保存与 watcher 更新。冷写记录的键、版本、原文修订和有效负载逐字节相符，各轮 NTFS USN 游标及派生校验和随现场采样变化。热读复核完整 SHA-256。两类内存优化产物均未写入 v3。见 `cache-acceptance-rebuild/replay-20261201-121308-405404/summary.json`。

#### 编辑器配置

核对 README 三段 JSON、VS Code 1.148.0 的 Go 扩展 0.58.0 安装清单和 Zed 1.30.2 的同提交配置解析。两个等价启动器都从对应的 `settings.json` 读取配置，以干净父进程环境串行重启实际 Release。十次服务 PID 均独立，退出码均为 0。每格为冻结 `b_raw` 的冷峰 / 打开稳态（MiB）。见 `third-pass-editor-final/report.json`、`settings-provenance.json` 和各次启动采样。

| 启动配置 | 候选缺省 | 候选 `1` | 候选 `0` | 候选移除键 | 基线带 `1` |
| --- | ---: | ---: | ---: | ---: | ---: |
| VS Code `go.toolsEnvVars` | 696.57 / 709.40 | 13.54 / 21.88 | 700.05 / 713.22 | 696.82 / 709.04 | 697.34 / 707.66 |
| Zed `lsp.gopls.binary.env` | 695.67 / 710.51 | 14.06 / 22.11 | 698.68 / 710.22 | 698.61 / 710.46 | 695.98 / 708.64 |

候选开启时 `rawDesc` 的大纲详情为 514 UTF-8 字节，其中 512 字节为带省略号的初始化式，2 字节为 `= `。其余八次均为 8,379,387 字节，和原文推导的 SHA-256 一致。十次去掉该详情后的 19 项大纲逐项相同。

#### 既有 GoLand 语料和工作区回归

在 Go 1.27.4、固定 LocalChat `server` 修订 `532228d3d36bd9f0fffb4bda35c180485b2eadd6` 和仓库合成夹具上，`check_goland_symbols.py`、`check_goland_editor.py`、`check_goland_references.py` 及定义、类型定义脚本合计 21 次回放成功。七组逐查询报告在基线、候选 OFF、候选 ON 三组间完全一致。静态语料来自 GoLand `GO-263.7307.354`。

| GoLand 历史语料回放 | 每模式核对结果 |
| --- | --- |
| LocalChat 符号 | 8 个文件的嵌套和扁平大纲，20 个工作区查询各回放两次。14 个查询与 GoLand 的物理符号集合相同，历史 GoLand 原始结果有 73 条重复行 |
| 合成符号 | 5 个文件的嵌套和扁平大纲，36 个工作区查询各回放两次。27 个查询与 GoLand 的物理符号集合相同，历史 GoLand 原始结果有 47 条重复行 |
| LocalChat 引用 | 34/34 个请求匹配，含声明 128 个位置，不含声明 111 个位置。漏项、额外项和重复项均为 0 |
| 编辑器 | 85/85 个独立查询，89 个 LSP 请求，0 项新差异。覆盖语义令牌、突出显示、内联提示、列折叠和纯行折叠 |
| 定义与类型定义 | 定义 19 个匹配、1 个已知包落点差异。LocalChat 类型定义 32 个匹配、2 个预期为空。合成类型定义 24 个匹配 |

逐项数据见 `third-pass-editor-final/goland-historical/comparison.json`、`invocations.json` 和三模式的原始报告。

`check_workspace_updates.py` 三模式各通过 61 项。基线初跑的 `mutations` 遇到 Windows 文件访问冲突，定向重试和随后完整重跑均通过。候选 OFF 与 ON 的 `check_phase3_replay.py --prior <baseline>` 各通过三组场景的五轮配对，共 30 条计时结果，并通过飞行中测试视图复用、预热取消和 15 轮 watcher 批次对拍。见 `acceptance-phase3/workspace-final-*.log`、`phase3-replay-final-*.json` 和 `regression-exits-final.txt`。

#### inlay / folding 分配跟踪

用最终 Release 和配套 PDB 追踪八个独立进程的请求窗口，捕获不小于 1 MiB 的堆申请。四对 OFF/ON 的响应摘要逐一相同，四种 ON 请求均未出现对应的宽节点向量分配。A folding 仍有最大 8 MiB 的类型化最终响应缓冲。见 `cache-acceptance-rebuild/heap-replay-20261201-121321-408978/node-vector-proof.json`、调用栈和反汇编。

| 夹具 | 请求 | OFF 对应堆申请数 | OFF 单次最大值（MiB） | ON 对应堆申请数 |
| --- | --- | ---: | ---: | ---: |
| `a_mixed` | inlay | 6 | 32.00 | 0 |
| `a_mixed` | folding | 3 | 31.89 | 0 |
| `b_raw` | inlay | 7 | 64.00 | 0 |
| `b_raw` | folding | 1 | 49.90 | 0 |

#### 正式 Commit 复放

同一 Windows 主机、Go 1.24.3，离线且关闭 v3，每轮新建服务进程。四组源码逐轮核对 `fallback-fixtures/manifest.json` 的 SHA-256 与文件大小，依次为 12,550,540、8,381,566、8,382,469 和 2,119 字节。共 72 个进程，四夹具 × 三模式 × 三轮 × Push/Pull。采样只计服务主进程的 Win32 `PrivateUsage`，阶段采样间隔中位数 4.43 ms。各进程独立采样，最多四个夹具或诊断队列同时运行。请求增量取独立窗口 Commit 峰值减请求前稳态。15 s 关闭稳态取 Pull 会话关闭后最后 0.5 s 的中位数。表内为三轮中位数，单位 MiB。

| 夹具 | Release | 冷索引峰 | 打开稳态 | 大纲 Δ | 语义令牌 Δ | inlay Δ | folding Δ | 关闭 15 s |
| --- | --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| a_mixed | 4548f50 | 658.43 | 679.29 | 529.05 | 71.98 | 48.11 | 62.26 | 41.06 |
| a_mixed | 候选 OFF | 657.74 | 679.41 | 529.27 | 72.48 | 48.11 | 61.71 | 40.48 |
| a_mixed | 候选 ON | 179.19 | 259.24 | 74.85 | 16.05 | 0.00 | 8.11 | 37.09 |
| b_raw | 4548f50 | 699.56 | 711.64 | 32.06 | 0.00 | 96.65 | 50.00 | 30.82 |
| b_raw | 候选 OFF | 699.08 | 710.77 | 32.06 | 0.00 | 96.65 | 50.00 | 30.66 |
| b_raw | 候选 ON | 14.38 | 22.91 | 0.02 | 0.00 | 0.00 | 0.02 | 19.60 |
| b_declarations | 4548f50 | 265.66 | 279.10 | 580.18 | 80.44 | 0.00 | 73.62 | 35.70 |
| b_declarations | 候选 OFF | 265.34 | 279.65 | 579.41 | 80.25 | 0.00 | 73.60 | 35.43 |
| b_declarations | 候选 ON | 265.07 | 278.96 | 94.83 | 22.05 | 0.00 | 16.66 | 32.46 |
| control | 4548f50 | 6.49 | 5.55 | 0.13 | 0.00 | 0.00 | 0.03 | 6.79 |
| control | 候选 OFF | 6.33 | 5.75 | 0.13 | 0.00 | 0.00 | 0.02 | 6.96 |
| control | 候选 ON | 6.55 | 5.58 | 0.15 | 0.00 | 0.00 | 0.00 | 7.25 |

| 夹具 | Release | Push 打开诊断峰 | Push 编辑诊断峰 | Pull 诊断峰 | 洞内 Hover 峰 | 引用峰 | 关闭后定义峰 |
| --- | --- | ---: | ---: | ---: | ---: | ---: | ---: |
| a_mixed | 4548f50 | 778.77 | 799.41 | 824.14 | 727.31 | 786.67 | 624.73 |
| a_mixed | 候选 OFF | 777.97 | 797.69 | 824.76 | 727.83 | 787.43 | 623.45 |
| a_mixed | 候选 ON | 992.99 | 1009.33 | 1021.59 | 865.53 | 322.94 | 197.65 |
| b_raw | 4548f50 | 709.77 | 735.02 | 720.45 | 720.10 | 721.08 | 716.54 |
| b_raw | 候选 OFF | 710.26 | 719.70 | 719.57 | 719.23 | 720.20 | 715.95 |
| b_raw | 候选 ON | 697.83 | 715.20 | 708.71 | 697.66 | 28.48 | 20.80 |
| b_declarations | 4548f50 | 392.27 | 403.14 | 433.76 | — | 338.40 | 224.67 |
| b_declarations | 候选 OFF | 391.99 | 404.35 | 434.24 | — | 338.76 | 227.25 |
| b_declarations | 候选 ON | 391.53 | 403.62 | 418.15 | — | 332.06 | 209.58 |
| control | 4548f50 | 6.32 | 6.34 | 6.07 | — | 6.79 | 6.79 |
| control | 候选 OFF | 6.00 | 6.02 | 6.29 | — | 6.96 | 6.98 |
| control | 候选 ON | 6.12 | 6.14 | 6.06 | — | 7.25 | 7.27 |

36 个逐轮数值门槛全部通过。A 的 ON 三轮最高冷峰 179.78、打开稳态 259.73、大纲增量 90.60、语义令牌增量 17.68 MiB。B raw 的 ON 最高冷峰 14.84、打开稳态 23.55 MiB。同体积声明组的冷峰和打开稳态中位数均持平或下降，大纲增量三轮分别下降 83.63%、83.49% 和 85.86%。配对 OFF 增量达到 20 MiB 的 inlay/folding 请求全部至少减半。A 的 ON Pull 诊断中位峰值为 1,021.59 MiB，OFF 为 824.76 MiB。精确 Hover 与诊断需要完整语法树，临时与裁剪的打开树同时存活，诊断峰值高于打开稳态。

24 组冻结夹具三模式响应摘要对拍均一致，覆盖工作区符号、inlay、folding、语义令牌、引用、定义、Hover 和 Push/Pull 诊断。大纲比较仅对已约定的超限初始化式做归一化，Pull 比较完整诊断项。见 `acceptance-phase3/memory-summary.json`、`acceptance-phase3/memory/formal-retest/` 内每轮的采样、报告和服务日志，以及 `protocol-acceptance-final/formal-digests.json`。

同体积声明组的三轮 Pull 回放也记录了请求耗时。基线 / OFF / ON 的冷索引中位耗时为 27.29 / 27.78 / 28.10 s，打开为 1.77 / 1.81 / 1.79 s，大纲为 1.56 / 1.47 / 1.02 s，语义令牌为 6.21 / 6.13 / 5.84 s，inlay 为 0.74 / 0.70 / 0.71 s，folding 为 1.16 / 1.09 / 0.97 s。该组在正式内存回放期间计时。

#### 常规速度复测

LocalChat 使用固定干净副本与 Go 1.27.4，合成对照使用 `control` 与 Go 1.24.3。每轮交错运行基线 A、同版 A/A、候选 OFF 和候选 ON，各用新 LSP 进程，关闭持久 Stub，共用系统和 Go 磁盘缓存。计时以进程启动或请求发出为起点，到客户端收到并解析响应为止。逐条核对结果，定义与类型定义核对落点和 UTF-16 区间。每个会话记录索引后首查、五次重复查询及 overlay 编辑后首查。

首跑每个项目五轮，共 40 个进程，结果完全一致。有 10 个项目、请求与模式组合的至少一项分位数超出当轮 A/A 波动。独立串行复测每个项目 20 轮，共 160 个进程，结果仍全部一致。以两个基线的较高分位数加上对应分位数逐轮配对 A/A 最大绝对差作为波动上界，候选两模式的 192 个分位数比较全部落在上界内，首跑偏离未复现。证据见 `acceptance-phase3/performance/summary.json`、`acceptance-phase3/performance-repeat/summary.json` 和逐进程记录。

下表每格为 P50/P95（ms）。每种模式每项目的启动、索引、首查和编辑后首查各 20 个样本，重复查询各 100 个样本。编辑器和导航各行按首查、重复、编辑后首查排列。

**LocalChat**

| 请求 | 基线 A | 基线 A/A | 候选 OFF | 候选 ON |
| --- | ---: | ---: | ---: | ---: |
| 启动至 initialize | 9.665/28.906 | 9.811/28.426 | 9.640/28.297 | 9.417/31.880 |
| 启动至首个正确符号 | 413.184/424.529 | 414.252/438.588 | 413.599/441.555 | 421.467/463.612 |
| 冷工作区符号 | 402.237/413.415 | 403.141/412.432 | 403.413/426.060 | 410.759/431.688 |
| definition | 0.943/1.149 · 0.204/0.283 · 0.840/1.125 | 0.963/1.296 · 0.200/0.286 · 0.820/1.341 | 0.998/1.188 · 0.199/0.309 · 0.850/1.159 | 0.993/1.291 · 0.202/0.297 · 0.800/1.084 |
| typeDefinition | 0.305/0.368 · 0.189/0.264 · 0.252/0.313 | 0.328/0.386 · 0.199/0.273 · 0.246/0.334 | 0.300/0.336 · 0.197/0.312 · 0.224/0.304 | 0.290/0.405 · 0.190/0.283 · 0.236/0.349 |
| references | 0.322/0.391 · 0.212/0.290 · 0.311/0.374 | 0.358/0.408 · 0.240/0.351 · 0.347/0.433 | 0.333/0.377 · 0.219/0.343 · 0.301/0.360 | 0.378/0.438 · 0.235/0.362 · 0.281/0.373 |
| documentSymbol | 0.741/0.887 · 0.402/0.681 · 0.552/0.823 | 0.666/0.900 · 0.433/0.815 · 0.628/0.853 | 0.706/0.948 · 0.419/0.799 · 0.649/0.794 | 0.737/1.096 · 0.445/0.930 · 0.666/0.777 |
| semanticTokens/full | 31.298/32.564 · 31.594/34.081 · 30.959/32.671 | 31.134/32.530 · 31.466/33.489 · 31.431/32.679 | 31.630/33.270 · 31.302/33.524 · 31.347/32.850 | 31.265/33.002 · 31.332/33.017 · 31.571/33.400 |
| inlayHint | 12.492/13.443 · 12.483/13.905 · 12.971/14.962 | 12.540/13.302 · 12.460/13.803 · 12.481/13.588 | 12.474/13.370 · 12.389/13.597 · 12.810/14.087 | 12.805/13.388 · 12.441/13.592 · 12.626/13.964 |
| foldingRange | 1.496/1.830 · 1.339/1.727 · 1.481/1.725 | 1.502/1.899 · 1.257/1.698 · 1.566/2.089 | 1.522/2.072 · 1.391/2.014 · 1.422/1.687 | 1.524/1.955 · 1.360/1.887 · 1.526/1.813 |

**Synthetic**

| 请求 | 基线 A | 基线 A/A | 候选 OFF | 候选 ON |
| --- | ---: | ---: | ---: | ---: |
| 启动至 initialize | 10.279/12.053 | 9.902/30.501 | 9.793/33.222 | 9.314/11.249 |
| 启动至首个正确符号 | 106.631/118.954 | 105.613/127.780 | 106.609/118.603 | 105.455/120.967 |
| 冷工作区符号 | 96.447/110.335 | 96.094/115.113 | 96.489/100.273 | 96.618/110.028 |
| definition | 0.208/0.267 · 0.102/0.155 · 0.217/0.383 | 0.223/0.270 · 0.102/0.183 · 0.223/0.271 | 0.235/0.271 · 0.099/0.142 · 0.216/0.282 | 0.225/0.286 · 0.114/0.185 · 0.192/0.294 |
| typeDefinition | 0.169/0.240 · 0.096/0.185 · 0.133/0.180 | 0.176/0.238 · 0.096/0.160 · 0.116/0.161 | 0.165/0.271 · 0.096/0.140 · 0.137/0.168 | 0.182/0.275 · 0.094/0.167 · 0.125/0.197 |
| references | 2.149/2.876 · 0.715/0.990 · 0.805/1.057 | 2.013/2.432 · 0.715/0.966 · 0.783/1.174 | 2.193/2.742 · 0.735/0.968 · 0.745/0.995 | 2.068/2.594 · 0.716/0.981 · 0.689/0.961 |
| documentSymbol | 0.137/0.172 · 0.091/0.159 · 0.103/0.151 | 0.135/0.217 · 0.095/0.165 · 0.105/0.133 | 0.137/0.185 · 0.092/0.167 · 0.115/0.180 | 0.155/0.181 · 0.094/0.144 · 0.108/0.166 |
| semanticTokens/full | 0.170/0.240 · 0.122/0.208 · 0.114/0.182 | 0.176/0.285 · 0.134/0.231 · 0.127/0.184 | 0.160/0.209 · 0.118/0.198 · 0.132/0.234 | 0.187/0.239 · 0.115/0.200 · 0.125/0.196 |
| inlayHint | 0.128/0.196 · 0.106/0.191 · 0.117/0.147 | 0.132/0.206 · 0.104/0.175 · 0.109/0.158 | 0.129/0.193 · 0.095/0.176 · 0.118/0.208 | 0.141/0.166 · 0.091/0.172 · 0.107/0.201 |
| foldingRange | 0.113/0.151 · 0.088/0.167 · 0.091/0.119 | 0.117/0.219 · 0.090/0.198 · 0.089/0.153 | 0.110/0.173 · 0.082/0.172 · 0.094/0.156 | 0.124/0.184 · 0.086/0.174 · 0.098/0.158 |

#### 待完成的现场验收

- 在各自已信任的 `b_raw` 工作区中，通过 VS Code 与 Zed 的设置将开关切换为 `1`、`0`、移除键，每次从编辑器重启语言服务器并记录实际二进制路径、前后 PID、大纲详情与 Commit。本次已完成相同设置和启动环境的进程回放。
- 当前 GoLand `GO-263.7307.354` 进程启动的是 `implementation-navigation`。按用户的信任设置打开 `acceptance-phase3/localchat-worktree/server`，在相同 SDK、搜索范围和 overlay 序列下实测定义、类型定义、查找用法，记录首查、重复与编辑后的完整目标集和计时。信任与安全窗口留由用户处理。

### 用户确认结项

2026-12-01，用户确认结项验收，认可大文件 Commit 门槛 36/36 全部通过、两种候选各 182 条查找引用请求及 559 个位置与基线零差异、v3 持久 Stub 混用验证的 1,670 个断言，以及常规速度复测的 192 个分位数比较均在基线 A/A 波动上界内，未发现可复现的速度回退。

用户同意暂缓实机 VS Code 与 Zed 的手动重启核验及运行中 GoLand 的现场补采，并接受已单列记录的 `a_mixed` Pull 诊断完整语法树回退峰值（候选 ON 中位数 1,021.59 MiB，候选 OFF 824.76 MiB）。
