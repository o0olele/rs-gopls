# 计划 B · 超大依赖的自动导入补全与单项文档解析性能优化

| 项目 | 内容 |
| --- | --- |
| 状态 | 已完成 |
| 创建日期 | 2026-12-25 |
| 用户确认 | 已确认（2026-12-25，优先实施计划 B） |
| 更新日期 | 2026-12-25 |
| 完成日期 | 2026-12-25 |

## 目标与范围

在已有包上下文的工作区中，用户在多行结构体字面量输入 `va`，首次补全就能看到字段 `val`、变量 `value` 和可自动导入的值。选中其他包的候选时及时显示该声明的文档，接受后生成正确的限定名和导入编辑。保留 `KeysAndValues` 的完整候选语义、排序及现有 `isIncomplete` 契约。

本机仓库根目录的 `log.jsonl`（`rs-gopls 0.1.4`，release，`8a4a6f4`）中，`#114` 补全耗时 **2,412.42 ms**，其中 `file_index` 占 2,326.48 ms。目标依赖的 `FileIndex` 权重 35.38 MiB，声明缓存项共 40.09 MiB，超过单项 24 MiB 上限，累计拒缓存 2 次。`#139` resolve 耗时 **2,780.11 ms**，其中共享源等待 2,779.82 ms。一次补全及随后 20 次 resolve 的总跨度为 **5,603.90 ms**。

- 自动导入按匹配名称提取顶层导出声明，向候选构造和期望类型评分传递所需数据。用独立有界缓存复用同一修订的结果，避免跨匹配等级反复构建超限对象。
- `completionItem/resolve` 按单个目标提取文档。客户端要求首轮返回文档（eager）或允许延迟解析（lazy）时，共用文档规则和缓存。
- 补齐轻量路径命中、完整回退原因、共享任务对象标识、索引子项权重以及构建和等待耗时的遥测。

**边界** 维持 24 MiB 上限及现有完整索引契约。轻量记录不发布为完整 `FileIndex`、文件存根或持久化包索引。不改计划 A 涉及的无 `go.mod` 等本地降级补全。`KeysAndValues` 时间预算、包索引回退优化仅在 P4 根据剩余耗时评估，若需实施则另列计划。

## 验收标准

### 结构性验收

- [x] 给定下文大文件夹具、目标文件关闭且无完整索引，首次请求 `va¦` 并命中简单导出变量和函数。按目标对象核对，名称规划、候选展开、描述、`expected_weight` 和 eager 文档阶段新增完整 `DeclarationCore` 构建次数均为 0。用 `S{val: va¦}` 验证期望类型评分实际执行。
- [x] 清空目标展示缓存后分别解析有文档和无文档的真实候选，再依次解析同文件 20 个不同目标。文档路径新增 `SharedPresentation::collect()` 和完整声明构建次数均为 0，避免逐项重扫整份文件。已有可验证的完整缓存仍可复用。
- [x] 同修订跨匹配等级、穿插小文件、重复请求和并发请求时，同一文件的轻量定位结果在请求内只构建一次，并发冷读合并为一次生产。缓存命中时不重复构建。强制淘汰后结果等价，记录条目数、字节数、峰值、超限拒收和回收，验证配置上限及请求释放。
- [x] 在 `v → va` 取消并重试、直接展开、已有导入及间接类型查找样本中，能按请求、共享任务和脱敏对象关联命中、回退、生产、加入等待及拒缓存。能拆分符号、展示元数据、导出名及其他权重，区分排队、构建和等待。默认日志不输出源码、符号正文或绝对路径。

### 语义等价性验收

- [x] 在相同输入和客户端能力下，对照基线和强制完整路径，逐项比对候选身份、顺序、`kind`、`sortText`、`filterText`、详情、弃用标记、snippet、UTF-16 替换范围及附加导入编辑。`KeysAndValues` 下 `S{va¦}` 保留三类候选，`KeysOnly` 下 `S{x: 1, va¦}` 仅给字段键，`ValuesOnly` 下 `S{val: va¦}` 仅给值表达式。接受候选后分别得到 `val: `、`model.ValueProbe` 和 `model.ValidateProbe()`，后两者各引入一次 `example.test/bench/model`，主编辑与附加编辑不重叠。
- [x] 分别构造恰好 1,000 项、超出一项、额外项均为重复或编辑无效、受保护项自身超过上限的用例。保留本地、同包和已有导入候选。仅当确实省略可交付的自动导入项才返回 `isIncomplete = true`，缩窄前缀重新请求能找回省略项。
- [x] 对图内依赖与 SDK，覆盖别名、点导入、空白导入、名称冲突、分组及多名称声明、泛型、推断值、单返回值和接口方法集。私有名、字段与方法不作为包级自动导入项。遇到不可靠语法、复杂类型或不充分的修订证明时走原有完整路径或失效处理，记录理由，不以局部结果证明名称不存在。
- [x] eager 首轮结果与 lazy 解析后的可见内容一致。逐项对照原文档路径的普通注释、分组 `const/var/type`、单项优先和组注释回退、行尾注释、空行、指令、`Deprecated:`、无文档、跨行及非 ASCII 文本。覆盖 Markdown、纯文本、已有文档与仅延迟导入编辑的能力组合。
- [x] 更改调用文件、目标文件或包图，覆盖同长度注释重写、磁盘与未保存文档切换、关闭重开。旧请求依原契约失效，新查询只读新修订。取消一个订阅者不影响其他订阅者，取消或失败不发布半成品。完成后无遗留请求引用。

### 性能基线与目标验收

- [x] 用下文生成器校准声明核心至 38–44 MiB，记录源码、索引及缓存项的实际权重。在优化前复现超过 24 MiB 的拒缓存及重复构建，记录每条路径的耗时与构建数。不能复现时先查明缓存状态和命中分支。
- [x] 按验证计划分别报告基线和优化后的 P50/P95、样本数、最大值及一次补全加 20 次 resolve 的总跨度。下表为原定目标，P0 校准后维持不变。验收条件如需实质调整，更新本计划并重新确认。
- [x] 在轻型共同样本上，completion 和 resolve 各自的 P95 增量均 ≤ `max(基线 P95 × 10%, 2 ms)`。同时比较 eager 首轮和 lazy 全序列，排除耗时转移。

| 索引就绪后的服务端 RPC | 冷态 P50 / P95 | 热态 P50 / P95 |
| --- | --- | --- |
| 大依赖 completion | ≤ 100 / 200 ms | ≤ 10 / 30 ms |
| 单目标 resolve | ≤ 50 / 100 ms | ≤ 2 / 10 ms |

## 实现依据

### Go、LSP 与编辑器对照

- 按 Go 规范的[导出标识符](https://go.dev/ref/spec#Exported_identifiers)、[限定标识符](https://go.dev/ref/spec#Qualified_identifiers)及[导入声明](https://go.dev/ref/spec#Import_declarations)筛选包级导出名称，遵循 Unicode 大写、文件作用域、导入别名、点导入和空白导入规则。[Go Doc Comments](https://go.dev/doc/comment) 说明文档注释紧邻声明。分组优先级、行尾合并和指令清理以本项目现有输出为兼容基线。
- 按 LSP 3.17 [补全与延迟属性](https://github.com/microsoft/language-server-protocol/blob/gh-pages/_specifications/lsp/3.17/language/completion.md#L1-L7)、[CompletionList.isIncomplete](https://github.com/microsoft/language-server-protocol/blob/gh-pages/_specifications/lsp/3.17/language/completion.md#L299-L307) 和 [completionItem/resolve](https://github.com/microsoft/language-server-protocol/blob/gh-pages/_specifications/lsp/3.17/language/completion.md#L776-L786)，首轮提供排序、过滤和主编辑，按协商能力延迟详情、文档及附加编辑。未完成列表重算后整体替换。1,000 项及省略判断属于项目策略。
- GoLand 2026.3（`GO-263.7307.354`）的插件静态字节码显示，`BOTH` 模式首次 Basic 补全默认搜索未导入符号，字段、普通符号和未导入符号基础权重依次为 45、35、5。`GoLightStubBuilder` 跳过 `BLOCK`、`LITERAL_VALUE` 等，`GoAllPublicNamesIndex` 提供公开名称，`GoDocumentationProvider.generateDoc` 按目标声明和相邻注释取文档。**尚未在 GoLand 中计时**。首次候选、实际名次、接受后的编辑、分组文档和响应耗时均待在运行中的编辑器核对。

### 可复现的合成用例

创建模块 `example.test/bench`，确保 `app`、`model` 均在包图中。仅打开 `app/main.go`，不预先导入 `model`。发送前移除光标标记 `¦`。

```go
package main

type S struct{ val, x uint32 }

func main() {
    var value uint32
    _ = value
    _ = S{
        va¦
    }
}
```

在 `model/generated.go` 声明带注释的 `var ValueProbe uint32` 和 `func ValidateProbe() uint32 { return 1 }`。另加 18 个 `ValueProbeNN` 变量，按上述两项、编号 01–18 的顺序解析。用 `VerifyAccount` 触发驼峰匹配，用 `OtherValue` 验证未限定自动导入排除纯子串命中，`model/small.go` 放另一个前缀命中。其余名称使用 `RecordNNN` 和 `CodeNNN`，避免触发结果上限。另测单字段原例、已有导入、类型位置及明确期望 `uint32` 的值位置。

复用 [generated_source](../../src/semantic/shared_disk/large_core_tests.rs#L11) 和[权重测量](../../src/semantic/shared_disk/large_core_tests.rs#L126)。从 600 个结构体、每个 96 个 `map[string][]*Item` 字段及一个方法起步，加数千条分组常量。调节记录数使核心达到目标，函数内填充将源码控制在 8–12 MiB。生成相同源码字节数、少量声明的对照组及普通小包组。只提交生成器，记录最终参数和内容摘要。

### Rust 调用点与改造方案

基线版本为 `8a4a6f4`，以下链接指向 P4 工作树中的对应实现。

1. **归因** 在 [Trace::phase](../../src/semantic/completion/profile.rs#L148)、[load_declarations_for](../../src/semantic/index.rs#L4641)、[FlightTrace](../../src/semantic/shared_disk/trace.rs#L13) 及[拒缓存记录](../../src/semantic/shared_disk/parsing.rs#L711)关联请求与生产者，区分自动导入、[已有导入](../../src/semantic/completion/imports.rs#L1968)和[间接类型查找](../../src/semantic/index.rs#L4038)。按 [DeclarationCore::weights](../../src/semantic/shared_disk/declarations.rs#L109) 拆分权重。[包索引回退计数](../../src/semantic/package_index.rs#L221)按迭代文件次数累加，另记去重文件数和实际加载数。
2. **文档** [Target](../../src/semantic/completion/render.rs#L31) 已含路径、名称的 UTF-16 范围和修订。[resolve_completion_item](../../src/semantic/completion/mod.rs#L347) 从 item/data 恢复详情并重算导入编辑。[resolve_target](../../src/semantic/completion/mod.rs#L414) 仅从[展示结果](../../src/semantic/completion/mod.rs#L460)读取文档。保留调用方版本、指纹、图、目标打开状态和读取票据校验。在[前台共享加载入口](../../src/semantic/shared_disk/foreground.rs#L1074)复用已验证缓存，未命中时派发后台单目标任务，避免 [SharedPresentation::collect](../../src/semantic/shared_disk/presentation.rs#L729) 遍历所有声明和成员。
3. **单目标提取** 复用 [completion_doc_syntax](../../src/semantic/shared_disk/presentation.rs#L397) 和恢复条件，沿 [node_at_range](../../src/semantic/presentation.rs#L403) → [owner](../../src/semantic/completion/render.rs#L152) → [documentation](../../src/semantic/presentation.rs#L50) 取原始文档，与 [EagerDocs::fill](../../src/semantic/completion/render.rs#L643) 共用。校验目标确属声明名，按路径、精确修订和范围缓存文档或已确认无文档的结果，按客户端能力包装。首次可复用省略函数体的语法树，仍需整文件解析时单独计时。后续利用可信的声明与组边界定位，避免固定行数截取及逐目标重解析。
4. **名称与声明** 保留 [StructLiteral 分支](../../src/semantic/completion/candidates.rs#L262)、[search_names](../../src/semantic/completion/candidates.rs#L949)、[保护候选与预算](../../src/semantic/completion/imports.rs#L1321)和[省略标志](../../src/semantic/completion/render.rs#L491)。[ExportNames](../../src/semantic/index/export_names.rs#L10) 的偏移只指向名称池。扩展 [scan_declarations](../../src/semantic/completion/sdk_names.rs#L114)，可靠时记录顶层名称、声明、分组和必要注释的源码范围。按命中提取，跳过无关成员和函数体。可用 [describe_with_docs](../../src/semantic/completion/render.rs#L98) 同步缓存选中声明的文档。无法证明边界时复用[现有依赖声明解析](../../src/semantic/shared_disk/parsing.rs#L326)。
5. **候选和评分** 在 [plan_auto_import_file](../../src/semantic/completion/imports.rs#L1698)、[expand_auto_imports](../../src/semantic/completion/imports.rs#L1784) 和 [candidate_index](../../src/semantic/completion/imports.rs#L2322) 区分轻量与完整来源。现有[图内文件入口](../../src/semantic/index.rs#L3639)和 [SDK export_index](../../src/semantic/completion/imports.rs#L592) 均返回完整索引。向 [resolved_candidate](../../src/semantic/completion/candidates.rs#L1070) 和 [sdk_export_candidate](../../src/semantic/completion/imports.rs#L2591) 提供符号种类、名称范围、修订、描述、类型头、签名、导入环境与初始化摘要。打通[描述回读](../../src/semantic/completion/candidates.rs#L1167)、[symbol_type](../../src/semantic/resolver.rs#L3216)、[inferred_weight](../../src/semantic/completion/expected.rs#L289) 和 [argument_or_result](../../src/semantic/completion/expected.rs#L825)。需要完整方法集或跨文件类型证据时显式回退，保留原评分。
6. **缓存与并发** [请求声明缓存](../../src/semantic/index.rs#L1096)超过 16 MiB 时仅保留一个临时槽，下次插入即清空。[磁盘声明核心](../../src/semantic/shared_disk.rs#L1633)超过 24 MiB 拒收。按文件和已验证修订复用轻量定位表，涉及语义时同时区分包及图版本。请求内跨等级去重，关闭文件经 `SharedDiskCache` 合并并发任务，分设条目数、总字节和单项上限。预算按 P0 权重分布选定并用淘汰测试锁定。保留 overlay 优先、取消和[交付前校验](../../src/semantic/completion/render.rs#L484)，避免长期持有整份源码或语法树。

## 实施步骤

用户已于 2026-12-25 确认优先实施计划 B。按[协作规则](../../AGENTS.md)分阶段实施，目标、范围或验收条件发生实质变化时重新确认。

1. **P0（合成夹具、基线与遥测）** 固定大文件、等字节对照和轻型样本，复现拒缓存、取消后重试和文档慢请求。产出可重放输入、基线响应、分阶段计时和按对象关联的计数。
2. **P1（resolve 单目标文档路径）** 接入后台按范围提取和有界单声明缓存，覆盖 eager/lazy、分组与修订异常。提交文档逐项等价和全文件展示构建增量为零的断言。
3. **P2（轻量导出声明与候选评分）** 接入图内和 SDK 候选，贯通描述、插入、期望类型与文档定位。提交完整路径差分、简单样本零完整声明构建和复杂样本可归因回退的测试。
4. **P3（复用、并发与预算）** 合并同修订任务，覆盖多匹配等级、交错文件、取消、淘汰和磁盘失效。提交生产次数、峰值权重、回收与过期结果断言。
5. **P4（残余评估、回归与收尾）** 运行全量回归、真实 stdio 和 GoLand 对照。按剩余耗时决定是否另列时间预算或包索引工作。逐项记录证据并勾选，通过后填写完成日期。受阻时记录原因及恢复条件。

## 验证计划

### 检查与定向回归

按 [AGENTS.md](../../AGENTS.md) 使用环境配置的 Cargo 产物目录和项目工具链、features、target。常规检查沿用默认 profile，发布版性能对照使用现有 release 配置。不传 `--target-dir`，不覆盖 `CARGO_TARGET_DIR`、`CARGO_BUILD_BUILD_DIR`，不另建编译目录。

```powershell
cargo check -p rs-gopls
cargo test -p rs-gopls --bin rs-gopls semantic::completion::tests::
cargo test -p rs-gopls --bin rs-gopls semantic::shared_disk::presentation::tests::
cargo test -p rs-gopls --bin rs-gopls semantic::shared_disk::large_core_tests::
cargo test -p rs-gopls --test completion_auto_import_resolve
cargo test -p rs-gopls --release --test completion_auto_import_resolve -- --ignored --nocapture --test-threads=1
cargo test -p rs-gopls --release --bin rs-gopls semantic::completion::tests::perf_auto_import_resolve:: -- --ignored --nocapture --test-threads=1
cargo test -p rs-gopls
cargo fmt --check
git diff --check
```

`completion_auto_import_resolve` 和 `perf_auto_import_resolve` 是 P0 新增的 stdio 测试和发布版基准。按实际模块名核对每条过滤命令命中数、通过数和忽略原因。复用[预算边界](../../src/semantic/completion/tests.rs#L1482)、[重触发](../../src/semantic/completion/tests.rs#L4688)、[能力协商](../../src/semantic/completion/tests.rs#L4767)、[语法恢复](../../src/semantic/shared_disk/presentation.rs#L1448)、[取消](../../src/semantic/shared_disk/presentation.rs#L1619)及[跨批次评分测试](../../src/semantic/completion/tests/perf_p1_imports.rs#L7)。

### 性能测量与编辑器核对

- 复用 [perf_p0 的采样参数](../../src/semantic/completion/tests/perf_p0.rs#L10)和[分位数算法](../../src/semantic/completion/tests/perf_p0.rs#L159)。同机固定发布版、SDK、模块图、输入修订、触发方式、客户端能力及缓存状态。每组预热 5 次、正式测量 30 次，排序取第 15 和第 29 个样本。冷态每次独立重置目标内存缓存并隔离持久化命中，保留就绪包图和 SDK。热态复用同修订。单测冷 resolve 时保留有效候选及票据，仅重置目标文档与展示产物，另测真实连续流程。
- 用 [stdio 客户端](../../tests/support/mod.rs#L55) 执行 `initialize → initialized → didOpen → textDocument/completion → completionItem/resolve`。从实际响应按目标文件、范围和名称选择 20 项，固定顺序逐项等待。记录每个 RPC 从收到到完成、首个补全到最后 resolve、仅 20 次 resolve 的跨度。另测 `didChange`、取消、重查和接受编辑。成功样本逐项比对，超时、取消及差异单列。
- 按[导航性能对照](../PLANS.md#导航性能对照)在运行中的 GoLand 固定版本、同一主机、合成工作区、SDK、范围、打开文件和编辑序列。索引就绪后分别测首次 Basic 补全、重复查询和编辑后查询，再选择相同目标查看文档并接受编辑。核对完整候选、相对名次、范围、插入和文档。按相同起止点单列触发到正确列表可见、选中到正确文档可见的界面耗时，与服务端 RPC 分开报告。只比较可见结果一致的共同样本，注明样本数、P50/P95、缓存及界面操作。差异和无法核对项单列。公开记录使用相对路径与合成输入，本地原始结果可存于 `bench-results/`。

## 完成记录

### 2026-12-25 现场基线与计划起草

本机仓库根目录 `log.jsonl` 第 1 行记录 `0.1.4`、`8a4a6f4`、release。以下均为修复前单次现场观测，不能据此推算基准 P95。

| 日志行 | 观测 |
| --- | --- |
| 1469–1472 | `#114` 返回 56 项，RPC 2,412.42 ms。字段 0.029 ms、预筛选 0.20 ms、展开 2,374.86 ms，其中 `file_index` 2,326.48 ms。包索引回退迭代 238 次，私有构建 5 次，请求声明超限 2 次，声明 join 1 次、请求生产 21 次。 |
| 1518–1520 | `#139` RPC 2,780.11 ms，`shared_source_wait_ms` 2,779.82 ms。 |
| 1533 | `h:22b2cc0d11c7c213` 缓存项 42,034,663 字节，其中 `file_index` 37,095,171 字节。拒缓存 2 次，记录关联声明任务 1125（`#114`，1,186.77 ms）。同对象展示任务 1181（`#139`）耗时 2,779.45 ms。 |
| 1421、1473、1532 | 按 `ts_ms`，收到 `#114` 至完成 `#143` 为 5,603.90 ms。仅从收到 `#124` 到完成 `#143` 的 20 次 resolve 跨度为 3,188.69 ms。 |

声明任务 1099（1,236.52 ms）归属已取消的 `#109`（第 1416、1423、1533 行），摘要未给出其对象标识。`#114` 是否等待该任务、完整索引由哪条路径触发，留待 P0 归因。展示任务耗时包含整个加载过程。起草时仅做只读调研。

### 2026-12-25 P0 · 确认与测量口径

用户确认优先实施计划 B，状态更新为「进行中」。本阶段只新增可观测性、夹具与基线测试，保留补全和 resolve 行为。P1–P4、GoLand 运行时对照及优化后验收仍待实施。

- [声明来源](../../src/telemetry/completion.rs#L9)区分自动导入缺少名称摘要、直接展开、已有导入、候选语义回读、类型或符号查找。`export_name_hits` 统计已验证的轻量名称摘要，`completion_docs` 区分按目标语法取文档与使用磁盘展示投影。`package_index_fallback_files` 统计迭代次数，`package_index_fallback_unique_files` 按请求去重，`package_index_fallback_loads` 统计实际进入共享声明加载的次数（含命中及等待），`package_index_fallback_producers` 单列发起生产的次数。
- [共享任务](../../src/semantic/shared_disk/trace.rs#L38)在创建时绑定生产请求及脱敏对象。`flight_us` 按窗口汇总各阶段微秒数，`slow_declaration_waits` 关联耗时至少 20 ms 的等待与原生产请求，每份补全记录至多 16 条。拒缓存的 `weight_parts` 沿用[原权重算法](../../src/semantic/shared_disk/declarations.rs#L109)，文件索引内细分符号、补全元数据、导出名与其他开销。
- [共享生成器](../../tests/support/auto_import_fixture.rs#L21)仅在临时工作区生成文件。首轮 550 个结构体和 2,048 条常量的核心约 31.02 MiB。最终采用 560 个结构体 × 96 字段、560 个方法和 20,000 条常量。实测未限定自动导入调用 [match_start](../../src/semantic/completion/imports.rs#L1071)，`OtherValue` 只作子串反例，新增 `VerifyAccount` 命中驼峰等级，`ValueSmall` 命中另一文件的前缀等级。修正了 Windows 下测试对路径分隔符的比较。
- [发布版基准](../../src/semantic/completion/tests/perf_auto_import_resolve.rs#L948)使用进程内 LSP 会话。每个样本新建引擎、worker、内存缓存并安装确定的包图，测试存储不启用持久化，排除 SDK 枚举、进程启动和 stdio 传输。首次补全后依次解析 20 个同文件目标，首个 `ValueProbe` 计为展示冷态。随后同修订重查并再次解析该目标，记录热态。总跨度从首次补全开始至第 20 次 resolve 完成，包含测试客户端选项和调度开销。真实 [stdio 测试](../../tests/completion_auto_import_resolve.rs#L10)单独验证外显行为。

### P0 优化前实测

Windows amd64，AMD Ryzen 7 255（8 核 16 线程），Rust 1.95.0，Go 1.24.3。执行上文 release 基准命令，单线程运行测试，耗时 316.00 s。各组独立预热 5 轮、测量 30 轮，共 90 个有效样本。下表每格依次为 **P50 / P95 / 最大值**，单位 ms。等字节组第 4 轮全序列出现 1,076.048 ms 离群值，构建数未变，原因待查，保留在统计内。

| 夹具 | 冷 completion | 热 completion | 冷 resolve | 热 resolve | 冷补全 + 20 次 resolve |
| --- | --- | --- | --- | --- | --- |
| 密集 9 MiB | 3086.824 / 3437.939 / 3532.605 | 3048.993 / 3460.582 / 3476.160 | 2967.596 / 3270.538 / 3292.186 | 0.293 / 0.381 / 0.744 | 6037.864 / 6666.105 / 6722.263 |
| 等字节少声明 9 MiB | 32.526 / 36.205 / 36.384 | 2.017 / 2.382 / 2.484 | 14.609 / 17.858 / 130.419 | 0.188 / 0.258 / 0.454 | 50.728 / 57.250 / 1076.048 |
| 轻型 16 KiB | 5.515 / 6.502 / 6.728 | 1.831 / 2.321 / 2.451 | 3.089 / 3.578 / 4.124 | 0.189 / 0.269 / 0.317 | 12.254 / 13.481 / 14.645 |

| 夹具 | 源码字节 | 声明核心 | FileIndex | symbols | completion_metadata | export_names | 索引其他 | 核心其余 |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| 密集 | 9,437,184 | 40,405,634 | 37,984,260 | 33,924,031 | 3,637,453 | 422,350 | 426 | 2,421,374 |
| 等字节少声明 | 9,437,184 | 89,312 | 70,394 | 62,666 | 6,531 | 771 | 426 | 18,918 |
| 轻型 | 16,384 | 89,312 | 70,394 | 62,666 | 6,531 | 771 | 426 | 18,918 |

密集组生成文件 SHA-256 为 `9a284f46d840f8e3fff55d3df156395c146b2c99f8d54aba00c8925fe8f4ebd2`，核心 38.53 MiB，索引 36.22 MiB。校准时含缓存键的拒收项为 40,406,206 字节，超过 25,165,824 字节上限。两组对照均为一个结构体、96 个字段、一个方法和 8 条常量，差异仅为函数体填充长度。

按 `model/generated.go` 实际生产计数，排除预热和独立校准。密集组每次冷、热补全都各构建 2 次 `DeclarationCore`，各拒缓存 2 次，30 轮累计 **120 次构建、120 次拒缓存**。两组对照各 30 次冷构建、热构建与拒缓存均为 0。三组均为每轮 20 次 resolve 共构建 1 次 `SharedPresentation`，每组 30 次，随后单项热 resolve 无新增构建。展示构建内部仍可创建独立 `FileIndex`，不计入声明核心构建数。

同样大小的两份文件延迟差异集中在声明密度高的样本。P1 应优先消除首次文档投影并保留后续命中，P2/P3 应覆盖跨匹配等级的两次物化及同修订重查。以上为优化前基线，验收项暂不勾选。

### P0 真实 stdio 与定向验证

- 首次直接启动大文件会话，resolve 收到 `ContentModified`（-32801）。沿用 [cli_stub_cache 的就绪探针](../../tests/cli_stub_cache.rs#L227)，在独立测试包请求引用，等待测试包图就绪后再执行补全与 20 次 resolve。保留服务器的版本和包图检查，未引入休眠或失败重试。
- 一次成功的 release stdio 运行中，补全 `#3` 的声明任务 67、612 分别耗时 962.36、1,000.19 ms，来源均为 `auto_import_candidate`。两条慢等待、两次拒缓存的汇总和首次 resolve `#4` 的展示任务 616（2,651.64 ms）均指向同一脱敏对象。该次运行包含 SDK，任务耗时与进程内基准分开记录。原现场任务 1099 缺少对象标识，无法追溯确认归属。
- 加入上述关联断言后复跑通过。该次包索引回退迭代 66 次，去重 47 个文件，进入共享声明加载 2 次，发起生产 2 次。两次大文件生产均来自自动导入直接展开。迭代数无法直接推算加载次数，原现场的 238 次也需用新遥测重新采样。
- `cargo check -p rs-gopls`、两批定向单测（35 + 16）、两项调试版 stdio 集成测试、发布版大文件 stdio 与发布版基准均通过。已覆盖取消 `v` 后 `va` 加入已有生产、已有导入与自动导入归因、eager/lazy、分组和行尾文档、脱敏、索引与缓存回归。`cargo fmt --check` 和 `git diff --check` 通过。P0 未运行全量测试，未变更优化目标。

### 2026-12-25 P1 · 单目标文档提取

- [resolve_target](../../src/semantic/completion/mod.rs#L414) 保留调用文件、包图、overlay 和磁盘票据检查。[前台读取](../../src/semantic/shared_disk/foreground.rs#L1074)复用 `QueryReadMemo`，未命中时通过共享加载池执行，交付前复核磁盘修订。[eager 补全](../../src/semantic/completion/render.rs#L708)使用相同的文档结果，Markdown 和纯文本在响应端包装。
- [共享任务](../../src/semantic/shared_disk/completion_docs.rs#L197)优先使用已验证的完整展示缓存，随后按 `DiskSourceRev`（含路径）及 UTF-16 范围查原始文档。相同目标合并等待，同文件其他目标等候首个语法上下文就绪。[提取](../../src/semantic/completion/render.rs#L113)核验声明名，沿用 `owner` 与 `documentation` 的注释规则。仅缓存已确认的文档和无文档结果。错误恢复按订阅者检查可用证据，不持久化恢复结果。
- [语法缓存](../../src/semantic/shared_disk/completion_docs.rs#L174)保留 Tree-sitter 树和行索引，独立上限 16 个修订、80 MiB，按每节点 64 字节加行表等估算。文档缓存上限 4,096 项、2 MiB。两者均不保留整份源码或 `FileIndex`。对至少 4 MiB 的文件，[声明解析](../../src/semantic/shared_disk/parsing.rs#L402)复用刚通过可靠性检查的省略函数体语法树，缓存淘汰后按需重新解析。
- 遥测 `completion_docs` 区分 `target_hit`、`target_build`、`disk_presentation` 和 `recovery_skipped`。按共享任务 `completion_doc` 与 `presentation` 的 `index` 阶段次数区分实际提取和全文件展示构建，单独记录验证任务。

### P1 实测与验证

沿用 P0 主机、发布版、固定包图和 [LSP 回放](../../src/semantic/completion/tests/perf_auto_import_resolve.rs#L107)。每组预热 5 轮、正式 30 轮，按 nearest-rank 取 **P50 / P95**，单位 ms。首项为补全后首次取文档，保留本轮补全生成的语法上下文。热态为同修订再次解析同一目标。两阶段的连续 20 项均按每轮总跨度减去该轮冷补全耗时后再取分位数，含客户端选项与调度开销。

| 夹具 | 阶段 | 首项 resolve | 热 resolve | 连续 20 项 | 冷补全 + 20 项 |
| --- | --- | ---: | ---: | ---: | ---: |
| 密集 9 MiB | P0 | 2967.596 / 3270.538 | 0.293 / 0.381 | 2971.340 / 3275.261 | 6037.864 / 6666.105 |
| 密集 9 MiB | P1 | 0.456 / 0.630 | 0.275 / 0.407 | 7.194 / 8.446 | 2829.446 / 3012.595 |
| 等字节少声明 9 MiB | P0 | 14.609 / 17.858 | 0.188 / 0.258 | 18.248 / 21.290 | 50.728 / 57.250 |
| 等字节少声明 9 MiB | P1 | 0.446 / 0.653 | 0.262 / 0.433 | 8.875 / 10.025 | 44.936 / 49.182 |
| 轻型 16 KiB | P0 | 3.089 / 3.578 | 0.189 / 0.269 | 6.748 / 7.733 | 12.254 / 13.481 |
| 轻型 16 KiB | P1 | 1.392 / 2.554 | 0.235 / 0.317 | 8.651 / 9.880 | 15.016 / 17.232 |

- 密集组首项和连续 20 项的 P95 分别降低 99.98% 和 99.74%。热 resolve P95 增加 0.026 ms。三组在 90 轮的所有 resolve 中均未新增 `SharedPresentation::collect()` 或 `DeclarationCore` 构建。按目标文件计，密集组、等字节组和轻型组分别新增 0、0、30 次语法解析。每轮另查未注明文档的 `VerifyAccount` 两次，第二次命中无文档结果。
- [强制淘汰对照](../../src/semantic/completion/tests/perf_auto_import_resolve.rs#L894)保留有效候选和读取票据，移除完整展示、声明及完整语法缓存，每轮再清空单目标文档和语法上下文。另预热 5 轮、正式 30 轮。密集组首项 **611.550 / 695.456 ms**，连续 20 项 **618.801 / 701.729 ms**。每轮仅解析一次，完整声明和全文件展示构建增量均为 0。末轮语法缓存 1 项、估算 54,167,436 字节（51.66 MiB），文档 20 项、5,529 字节。
- 轻型组冷、热补全 P95 为 7.513、2.886 ms，较 P0 增加 1.011、0.565 ms。冷、热 resolve P95 分别减少 1.024 ms、增加 0.048 ms。单次 RPC 均在计划容差内。连续 20 项 P95 增加 2.147 ms，含补全总跨度 P95 增加 3.751 ms，P4 复核逐项调度与验证开销。
- **P2 注意事项** 密集组补全仍有 120 次声明构建和 120 次拒缓存。当前快速首项依赖声明阶段留下的语法上下文。语法淘汰后的首项超过目标，轻量导出路径需保留可信的声明、分组、注释边界或同等定位依据，避免将整文件解析成本转移到文档请求。

`cargo check -p rs-gopls`、`cargo fmt --check`、`git diff --check` 通过。补全 82 项、展示 17 项、调度与源码及大文件缓存 21 项、遥测 8 项通过。调试版 stdio、发布版大文件 stdio 和两个 release 基准通过。大文件 stdio 中 20 次 resolve 均记录单目标提取，无完整声明或展示生产。覆盖[全量展示差分](../../src/semantic/shared_disk/presentation.rs#L1557)、[取消与同长度改写](../../src/semantic/shared_disk/presentation.rs#L1619)、[源码释放与淘汰](../../src/semantic/shared_disk/presentation.rs#L1525)、[eager/lazy、已有文档与仅延迟导入编辑](../../src/semantic/completion/tests/perf_auto_import_resolve.rs#L761)。计划仍为「进行中」，最终验收、全量回归和运行中的 GoLand 对照留待 P4。

### 2026-12-25 P2 · 顶层导出声明与局部解析

- [词法定位](../../src/semantic/completion/exports.rs#L90)复用 `sdk_names::Tokens`，扫描 package、imports、顶层导出名称、单条声明、分组和注释边界。跳过方法、私有名称及成员，记录需省略的函数体和复合字面量内部区间。按 Go 分号插入规则保留分组右括号后的分隔符，避免局部解析要求补齐结束符。分组常量依赖前一项时，不单独解释其类型和值。
- [切片解析](../../src/semantic/completion/exports.rs#L428)使用 Tree-sitter included ranges，输入文件头、命中项、相邻注释及必要的分组头尾。原始字节和行表保留 UTF-16 映射。[CompletionExport](../../src/semantic/completion/exports.rs#L531)携带精确修订、符号、签名、类型头、初始化范围和字面量默认类型、导入环境、详情与弃用标记。局部语法和符号结果随本次提取释放，不发布到完整索引、存根或包索引。
- [文件选择](../../src/semantic/completion/imports.rs#L2322)和[修订检查](../../src/semantic/index.rs#L3765)保留 overlay 优先、读取票据与已有完整索引。默认对至少 256 KiB 的关闭文件启用切片，小文件沿用完整路径。此阈值是 P2 的实现选择，差分测试可按引擎强制切换。图内依赖与 SDK、已有导入和未导入符号共用[命中处理](../../src/semantic/completion/imports.rs#L2187)。保留原匹配等级、受保护项、去重、1,000 项预算与省略标志。
- [候选描述](../../src/semantic/completion/candidates.rs#L1130)、[符号类型](../../src/semantic/resolver.rs#L3226)、[推断值](../../src/semantic/completion/expected.rs#L289)与[单返回值](../../src/semantic/completion/expected.rs#L825)复用局部数据。需要方法集、复杂类型证明、非常量推断、继承表达式或遇到边界不可靠、名称与定位不符时，显式退回完整路径。[export_routes](../../src/telemetry/completion.rs#L21)区分图内和 SDK 切片命中、完整缓存、overlay、小文件与回退原因，按命中项或文件选择计次，不记录路径、符号或正文。
- [后台文档提取](../../src/semantic/shared_disk/completion_docs.rs#L331)在未命中已有展示、文档或语法缓存时用[单目标切片](../../src/semantic/completion/exports.rs#L488)校验声明名并复用原注释规则。已知的错误恢复仍需通过交付检查。原 80 MiB 语法预算分给整树 64 MiB 和[定位表](../../src/semantic/shared_disk/locators.rs#L10) 16 MiB，后者最多 32 个修订，只保留名称、偏移和行表。原 24 MiB 声明单项上限未改。

### P2 结构与语义核对

- [密集夹具](../../src/semantic/completion/tests/perf_auto_import_resolve.rs#L370)分别对 `va¦`、`val: va¦` 及 eager、lazy 客户端进行冷启动验证。目标文件无整文件语法解析、完整声明构建或展示构建。每轮补全仅构建一次定位表，清空定位表、单目标文档与语法缓存后连续解析 20 个不同目标也只重建一次。
- [局部与全文件对照](../../src/semantic/completion/exports/tests.rs#L4)覆盖注释、指令、分组、行尾、UTF-16、转义、原始字符串、多个初始化器和解析器状态复原。[强制路径差分](../../src/semantic/completion/tests/perf_auto_import_resolve.rs#L426)逐项比较 LSP 候选和 resolve 响应，包含三种字面量模式、导入别名、点导入、空白导入、命名冲突、多名称声明、泛型、推断值和单返回值。另核对[保守回退及原因](../../src/semantic/completion/tests/perf_auto_import_resolve.rs#L515)、[磁盘与 overlay 切换](../../src/semantic/completion/tests/perf_auto_import_resolve.rs#L609)、[SDK](../../src/semantic/completion/tests/perf_auto_import_resolve.rs#L686)、[1,000 与 1,001 项](../../src/semantic/completion/tests/perf_auto_import_resolve.rs#L723)及[取消和同长度改写](../../src/semantic/shared_disk/presentation.rs#L1619)。
- 发布版大文件 stdio 回放记录 `graph_slice = 21`，拒缓存列表为空，20 次 resolve 均走单目标提取。包含真实 SDK 的请求仍有其他文件的声明生产，不能把目标文件的零构建外推到整个工作区。包索引回退迭代 66 次，去重 47 个文件，实际加载和生产均为 2 次。

### P2 实测与后续

[发布版回放](../../src/semantic/completion/tests/perf_auto_import_resolve.rs#L948)沿用 P0 的固定包图、夹具、5 轮预热及 30 轮测量，nearest-rank，单位 ms。下表依次为 **P50 / P95 / 最大值**。首项 resolve 使用本轮补全后的状态，热态使用同一修订，连续 20 项按各轮序列耗时扣除冷补全后统计。

| 夹具 | 冷补全 | 热补全 | 首项 resolve | 热 resolve | 连续 20 项 | 冷补全 + 20 项 |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| 密集 9 MiB | 36.992 / 39.923 / 40.230 | 1.859 / 3.048 / 3.177 | 0.412 / 0.550 / 0.564 | 0.142 / 0.216 / 0.221 | 4.818 / 6.078 / 6.167 | 41.962 / 44.818 / 44.981 |
| 等字节少声明 9 MiB | 30.324 / 33.316 / 34.223 | 2.516 / 3.123 / 3.243 | 0.439 / 0.593 / 0.653 | 0.196 / 0.329 / 0.340 | 7.680 / 8.407 / 9.463 | 37.923 / 41.504 / 42.579 |
| 轻型 16 KiB | 5.627 / 6.267 / 6.368 | 2.075 / 2.665 / 2.772 | 1.260 / 1.479 / 1.520 | 0.201 / 0.246 / 0.269 | 7.921 / 8.488 / 8.559 | 13.535 / 14.447 / 14.504 |

- 密集组相对 P1，冷补全 P95 降低 98.67%，热补全降低 99.90%，冷补全加 20 项总跨度降低 98.51%。两组 9 MiB 文件的测量轮次中，目标文件的完整声明、拒缓存、整树文档解析和完整展示生产均为 0。独立权重校准仍能复现一次 38.53 MiB 声明核心拒缓存。轻型组在 30 次冷补全中各构建一次完整声明，热补全与 resolve 均未新增完整声明。
- [强制淘汰](../../src/semantic/completion/tests/perf_auto_import_resolve.rs#L894)保留候选和修订票据，清空展示、声明、整树、单目标文档与定位表。另作 5 + 30 轮，密集组首项 **21.220 / 23.143 ms**、20 项 **28.404 / 30.899 ms**（P50 / P95）。相对 P1 的冷首项 P95 降低 96.67%。末轮整树缓存为 0，定位表估算 5,312,147 字节（5.07 MiB），20 份文档共 5,529 字节。
- 轻型组相对 P0，冷补全、热补全、首项 resolve 和热 resolve 的 P95 变化依次为 -0.235、+0.345、-2.099、-0.022 ms。连续 20 项和含补全总跨度分别增加 0.755、0.966 ms，均在 2 ms 容差内，P4 需继续核对累计调度成本。
- `cargo check -p rs-gopls`、补全 112 项、展示 17 项、遥测 8 项、调试版 stdio、发布版大文件 stdio、两个发布版基准、`cargo fmt --check` 与 `git diff --check` 通过。计划保持进行中，P3 继续做并发冷读合并、跨匹配等级与超限条目复用、命中及淘汰计量，评估同一声明和导入头重复切片的成本。全量回归、运行中 GoLand 对照与最终勾选留待 P4。

### 2026-12-25 P3 同修订复用、并发与预算

- [共享定位表](../../src/semantic/shared_disk/locators.rs#L104)以含规范化路径、观测及指纹的 `DiskSourceRev` 为键。补全请求经已有有界队列生产，文档任务可以在当前工作线程认领尚未开始的扫描，避免线程池互等。生产者在锁外完成词法检查、导入解析和称重，首个仍有订阅者的成功结果才可入缓存。最后一名订阅者取消时移除对应任务，迟到结果不能覆盖重试。
- [并发测试](../../src/semantic/shared_disk/locators/tests.rs#L37)使用 1 MiB 关闭文件，3 个补全订阅和 1 个文档订阅得到 1 次生产、3 次加入。首个订阅者取消，其余订阅者共享结果，导入环境构建 1 次。全员取消、文档订阅撤销、生产异常和不可靠输入均未写入定位表。失败重试可用，定位表存活时可释放原始源码。
- [请求级复用](../../src/semantic/index.rs#L1309)以精确修订复用定位表、导入环境和本次 eager 所需文档。记录首次复杂类型回退原因，后续优先复用可验证的完整索引或沿用回退决定。[同组批量切片](../../src/semantic/completion/exports.rs#L586)按源码顺序每批最多 64 个命中，共享分组头尾，候选仍按原等级和顺序消费。无法确认的结果走原单项校验或完整路径。
- [跨等级测试](../../src/semantic/completion/tests/perf_auto_import_resolve.rs#L256)将共享单项上限缩至 1 字节，穿插 `small.go` 并跨 Exact、Prefix、FoldedPrefix、CamelHump 查询。23 个图内切片命中，18 个同组声明合并为 1 批。每个请求对大文件只生产 1 次定位表、解析 1 次 imports、拒收 1 次，结束后定位表强引用为 0。重查结果相同，eager 复用候选文档，无新增文档提取。已缓存定位表的接口方法集回退仅记录 1 次，完整声明生产 1 次。
- [定位表预算](../../src/semantic/shared_disk/locators.rs#L10)设为 32 项、合计 16 MiB、单项 8 MiB。密集 9 MiB 夹具落在 5–6 MiB 内，24 MiB 完整声明上限不变。[淘汰测试](../../src/semantic/shared_disk/locators/tests.rs#L264)分别限制项数和总字节，交替查询 3 份文件，核对最近使用顺序、峰值、淘汰后重建、拒收不驱逐小项和引用释放。[遥测](../../src/telemetry/cache.rs#L114)中 `retired_bytes` 为移出共享缓存的估算权重，活跃请求可临时持有独立引用。快照按缓存寿命累计，[窗口计数](../../src/telemetry/tests.rs#L470)独立重置。
- [包图刷新](../../src/semantic/completion/tests/perf_auto_import_resolve.rs#L337)可复用未变化的词法结果，旧语义目标返回 `-32801`。[关闭重开](../../src/semantic/completion/tests/perf_auto_import_resolve.rs#L609)覆盖相同版本号、不同等长注释，结合[恢复时间戳的等长改写](../../src/semantic/shared_disk/presentation.rs#L1619)验证新请求只返回当前文档。

### P3 验证结果

- [调试版 stdio](../../tests/completion_auto_import_resolve.rs#L247)使用 512 KiB 合成文件。定位表生产 1 次，串行命中 20 次，1 项常驻，当前与峰值均为 137,871 字节。加入、失败、放弃、拒收、淘汰和移出字节均为 0。图内切片命中 21 项、分组解析 1 批，20 次 resolve 各提取 1 份目标文档，均未触发完整声明或展示生产。包索引回退访问 66 次、去重 47 个文件、加载 2 次，留待 P4 结合发布版耗时评估。
- [队列接手测试](../../src/semantic/shared_disk/locators/tests.rs#L89)暂停补全任务入队，由文档工作线程完成同一生产，两个订阅者均成功。排队任务只持有生产者的弱引用。7 项定位表专项测试以 7 个测试线程另跑 10 轮，70 次通过。
- `cargo check -p rs-gopls`、补全 114 项、共享磁盘 112 项（含展示 17 项）、遥测 9 项、stdio 2 项、`cargo fmt --check` 和 `git diff --check` 通过。同步修正旧遥测断言，分别校验 `file_index` 的 4 个子项和完整权重，避免重复计入。计划保持进行中，4 项忽略的单元基准与 1 项发布版 stdio 未在本阶段运行。P4 继续全量回归、发布版复测、运行中 GoLand 对照及最终验收。

### 2026-12-25 P4 · 结构与语义终验

按上文验收顺序核验。P4 仅补强基准和集成验证，未改变补全、resolve 或缓存的生产逻辑。

| 项次 | 验证与结果 |
| --- | --- |
| 结构 1 | [密集夹具](../../src/semantic/completion/tests/perf_auto_import_resolve.rs#L370)覆盖 `va¦`、`val: va¦` 及两种客户端。[值位置测试](../../src/semantic/completion/tests/perf_auto_import_resolve.rs#L1052)断言期望类型评分与函数单返回值评分实际执行，目标整树、完整声明和展示新增构建均为 0。 |
| 结构 2 | [单目标对照](../../src/semantic/shared_disk/presentation.rs#L1557)及[连续查询](../../src/semantic/completion/tests/perf_auto_import_resolve.rs#L107)验证已缓存展示、有文档、无文档及负缓存。20 个不同目标无新增完整声明或展示，密集文件无整树解析。 |
| 结构 3 | P3 的并发、跨等级、穿插小文件、同修订重查、主动淘汰、超限拒收、引用释放及预算测试在全量回归中通过。 |
| 结构 4 | [并发前缀重试](../../src/semantic/completion/tests/perf_auto_import_resolve.rs#L807)、[来源拆分](../../src/semantic/completion/tests/perf_auto_import_resolve.rs#L856)和[共享任务遥测](../../src/semantic/shared_disk.rs#L3463)覆盖生产和等待关联、各阶段计时、脱敏及权重核算。真实 stdio 调试回放在 `v` 时收到取消响应 `-32800`，改回 `va` 后顺序与首次一致。 |
| 语义 1 | [强制路径差分](../../src/semantic/completion/tests/perf_auto_import_resolve.rs#L426)比较三种字面量模式的完整候选及 resolve 响应。[编辑应用](../../src/semantic/completion/tests/perf_auto_import_resolve.rs#L1018)从原文按 UTF-16 范围应用互不重叠的编辑，去除光标占位后得到 `val: `、`model.ValueProbe`、`model.ValidateProbe()`，分别引入 0、1、1 次依赖。 |
| 语义 2 | [预算边界](../../src/semantic/completion/tests.rs#L1483)、[受保护项](../../src/semantic/completion/tests.rs#L1593)、[切片差分](../../src/semantic/completion/tests/perf_auto_import_resolve.rs#L723)与[缩窄前缀](../../src/semantic/completion/tests.rs#L4689)验证 1,000 / 1,001、重复、编辑无效、受保护项超限和找回省略项。 |
| 语义 3 | [定位表](../../src/semantic/completion/exports/tests.rs#L4)、图内差分、[SDK 对照](../../src/semantic/completion/tests/perf_auto_import_resolve.rs#L686)及[回退用例](../../src/semantic/completion/tests/perf_auto_import_resolve.rs#L515)覆盖导入绑定、名称冲突、泛型及推断，排除私有名、成员、方法和伪声明。复杂证明沿用完整路径。 |
| 语义 4 | [文档逐项对照](../../src/semantic/completion/exports/tests.rs#L4)覆盖普通和分组声明、组回退、行尾、空行、指令、弃用、跨行、无文档及非 ASCII。[能力组合](../../src/semantic/completion/tests/perf_auto_import_resolve.rs#L761)验证两种文档格式、已有文档和仅延迟导入编辑。 |
| 语义 5 | [旧目标失效](../../src/semantic/completion/tests.rs#L5041)、[请求释放](../../src/semantic/completion/tests.rs#L4145)和 P3 修订测试验证调用文件、目标文件、包图、overlay、等长改写、重开以及独立取消和失败清理。 |

### P4 · Release 性能终测

**性能 1，复现与权重。** 版本、主机、工具链、SDK 及包图与 P0 一致。密集文件 9,437,184 字节，摘要与 P0 一致。独立校准的完整声明核心 40,405,634 字节（38.53 MiB），其中 `FileIndex` 37,984,260 字节，四个子项与 P0 相同。含键 40,406,206 字节，仍触发一次 24 MiB 拒收。该校准与计时会话独立。P0 密集组 30 轮共 120 次声明生产、120 次拒缓存、30 次完整展示生产。P4 两组 9 MiB 文件中，这三项与目标整树文档解析均为 **0**。轻型组 30 轮各冷建一次声明，首次文档查询各解析一次语法，后续查询复用，热查询无新增声明。

**性能 2，固定包图。** [进程内 LSP 基准](../../src/semantic/completion/tests/perf_auto_import_resolve.rs#L948)按上文命令在单测试线程运行。三组各独立预热 5 次、测量 30 次，lazy 与 eager 各 90 个有效样本，另有强制淘汰 30 个。未丢弃异常值，无超时、取消或结果差异。复算 90 组 lazy 原始样本，第 15、第 29 及第 30 个顺序统计量与各项输出一致。下表为 **P50 / P95 / 最大值**，单位 ms。首项表示该轮补全后的首次 resolve，连续 20 项取该轮总跨度减去冷补全。P0 见上文「P0 优化前实测」及「P1 实测与验证」中的连续 20 项记录。

| 操作 | 密集 9 MiB | 等字节少声明 9 MiB | 轻型 16 KiB |
| --- | ---: | ---: | ---: |
| 冷补全 lazy | 37.484 / 41.396 / 42.818 | 30.003 / 31.665 / 31.687 | 5.524 / 6.260 / 6.547 |
| 热补全 lazy | 1.820 / 2.317 / 2.489 | 2.337 / 2.698 / 3.063 | 1.928 / 2.337 / 2.566 |
| 首项 resolve | 0.374 / 0.512 / 0.539 | 0.438 / 1.405 / 8.474 | 1.223 / 1.544 / 1.855 |
| 热 resolve | 0.134 / 0.215 / 0.238 | 0.194 / 0.258 / 0.282 | 0.197 / 0.277 / 0.295 |
| 连续 20 项 resolve | 4.826 / 5.741 / 5.919 | 7.686 / 9.543 / 16.153 | 7.704 / 8.891 / 9.162 |
| 冷补全 + 20 项 resolve | 42.130 / 47.137 / 48.040 | 37.781 / 40.806 / 47.801 | 13.238 / 14.856 / 15.422 |
| 冷补全 eager | 55.523 / 61.792 / 62.675 | 30.567 / 32.480 / 33.506 | 7.690 / 9.271 / 9.327 |

- 密集组 P95 相对 P0，冷补全从 3,437.939 降至 41.396 ms，热补全从 3,460.582 降至 2.317 ms，首项从 3,270.538 降至 0.512 ms，整段从 6,666.105 降至 47.137 ms（缩短 99.29%，约 141 倍）。两组 9 MiB 的冷、热补全及首项、热 resolve 均通过上表目标。
- [强制清缓存](../../src/semantic/completion/tests/perf_auto_import_resolve.rs#L894)保留目标票据与候选，清空完整语法、声明、展示、单项目标文档和定位表。密集文件真冷首项 **23.614 / 27.995 / 30.219 ms**，20 项 **31.525 / 36.145 / 38.339 ms**。冷首项满足 50 / 100 ms 目标。末轮语法缓存为 0，定位表 5,312,211 字节，20 份文档 5,529 字节。这里没有清除操作系统文件缓存。
- [eager 首轮](../../src/semantic/completion/tests/perf_auto_import_resolve.rs#L1018)直接交付文档及导入编辑。按相同样本逐一比较整个列表的标签顺序和 20 个目标的可见字段，仅排除会话专有的 `data`。密集组 eager 首轮 P95 比 lazy 全序列高 14.655 ms，等字节和轻型组分别低 8.325、5.586 ms。eager 会处理全列表，lazy 只解析指定 20 项。密集组 eager 无额外整文件投影或目标文档提取，两条路径均未出现秒级延迟。P0 未单列 eager 计时，无法推算其跨版本增幅。

**性能 3，轻型回归。** P0 各项 P95 的 10% 均小于 2 ms，故允许增量均为 2 ms。按未舍入的 P4 样本计算，四项 RPC 和两个累计跨度均通过。

| 轻型组 P95，ms | P0 | P4 | 增量 | 允许增量 |
| --- | ---: | ---: | ---: | ---: |
| 冷补全 | 6.502 | 6.2599 | −0.2421 | 2 |
| 热补全 | 2.321 | 2.3373 | +0.0163 | 2 |
| 首项 resolve | 3.578 | 1.5440 | −2.0340 | 2 |
| 热 resolve | 0.269 | 0.2765 | +0.0075 | 2 |
| 连续 20 项 | 7.733 | 8.8909 | +1.1579 | 2 |
| 冷补全 + 20 项 | 13.481 | 14.8562 | +1.3752 | 2 |

### P4 · 真实 stdio、残余开销与收尾

- [发布版大文件 stdio](../../tests/completion_auto_import_resolve.rs#L253)包含真实 SDK 和跨进程传输。包图就绪后单次回放，补全 125.346 ms，20 项 resolve 的跨度约 9.612 ms，含补全总跨度约 136.243 ms。单项按服务端 `rpc_done.total_ms` 统计，跨度由末项完成时间减去首项估算接收时间。20 个不同目标的单项 P50 / P95 / 最大值为 0.338 / 0.634 / 0.736 ms，合计 7.637 ms，余下约 1.975 ms 包含客户端选项和请求间隔。这是单条真实序列，不能作为 30 轮冷补全 P95。
- **自动导入与包索引**。图内切片命中 21 项，同组 1 批，定位表生产 1 次、命中 20 次、峰值 5,312,214 字节，未拒收。包索引回退 66 次访问、47 个文件、2 次实际加载及 2 次生产。定位表任务耗时 20.146 ms，另一脱敏对象的 `candidate_semantics/full_ast` 任务耗时 50.799 ms。两项来自不同对象，不能将后者归因于密集目标，也不能将并发任务耗时直接相加。现有证据不支持单列包索引优化或在 `KeysAndValues` 增加时间截断。保留首次完整搜索和现有 1,000 项预算，若现场仍慢，优先核对该完整语法任务及原 238 次回退中实际加载占比。
- **文档与客户端**。20 次真实 resolve 各提取 1 份文档，新增完整声明及全量展示均为 0。轻型 20 项 P95 增量 1.158 ms，当前保留逐项修订验证和取消。密集 eager 首轮仍高于 lazy 全序列，后续排查可分开测量[交付验证和文档格式化](../../src/semantic/completion/render.rs#L696)，本轮数据不能单独确定差额来源。
- **全量及定向回归**。最终 `cargo check -p rs-gopls`、`cargo test -p rs-gopls` 通过，共 **909 通过、0 失败、6 默认忽略**，含 889 个单元测试及 8 个集成测试二进制中的 20 个用例。另按验证计划执行定向过滤，补全 91 通过、4 个基准忽略，展示 17 通过，大声明核心 2 通过，调试版 stdio 2 通过、1 个大文件用例忽略。发布版指定基准 2 通过，常规 stdio 2 通过，另加 `--ignored` 大文件 stdio 1 通过。默认忽略中属于计划 B 的 3 项均已单独执行，其余为原有的 `perf_p0`、`perf_p1` 和 Stage 2 诊断计时。定向及发布版结果未重复加进全量通过数。`cargo fmt --check`、`git diff --check` 通过，Git 提示工作树 LF 后续可能按配置转换为 CRLF。
- **GoLand 对照**。上文 `GO-263.7307.354` 仅为静态字节码依据。终验时本机无运行中的 GoLand，未取得实际界面候选、排序、接受编辑和界面耗时。待本机有运行中的 GoLand 时，按[导航性能对照](../PLANS.md#导航性能对照)另行补测。本文不以服务端耗时代替编辑器计时。
- **结论**。2026-12-25，结构 4/4、语义 5/5、性能 3/3 通过，计划 B 标记已完成。独立代码审查如需修订，沿用本计划记录修复和复验结果。

### 2026-12-25 独立代码审查修订

审查提出 3 项 P1、4 项 P2。以下为缺陷修复，沿用原验收目标。上文 P4 表格保留审查前数据，交付以本节复验为准。

| 编号 | 修复与回归依据 |
| --- | --- |
| P1-1 | [声明语法校验](../../src/semantic/completion/exports/proof.rs#L68)在词法定位后用 Go 解析器检查包作用域。按声明种类和分组复用仅首个普通名称不同、其余字节相同的声明，完整十进制常量初始化可共用语法形状。保留缺少末尾分隔符的组末项，逐个核对省略位置确属函数体，校验时保留复合字面量初始化器。校验失败时禁用该定位表的名称否定与文档确认，沿用原恢复检查。[三态差分](../../src/semantic/shared_disk/completion_docs/tests.rs#L6)覆盖 `var Broken = (1 + )`，冷态与仅有恢复展示时不交付，具备完整声明证据后交付。 |
| P1-2 | [文件内临时复用](../../src/semantic/shared_disk/completion_docs.rs#L331)把回退语法与恢复标志限定在本次 eager 文件处理内，不把恢复结果发布为可靠缓存。[1 字节上限测试](../../src/semantic/shared_disk/completion_docs/tests.rs#L47)覆盖 20 个目标及恢复语法，处理结束检查弱引用释放。另有[实际 eager 补全](../../src/semantic/completion/tests/perf_auto_import_resolve.rs#L1086)验证继承常量的 20 份文档。 |
| P1-3 | [分组批次](../../src/semantic/completion/exports.rs#L586)共享同一份组文档，保留单项注释和行尾优先级，lazy 仅使用弃用判定。[320 项、128 KiB 组注释](../../src/semantic/completion/exports/tests.rs#L176)检查跨 5 批的指针一致性以及 lazy 无正文。 |
| P2-1 | [请求级缓存](../../src/semantic/completion/exports/request.rs#L18)按 LRU 限制 32 项、合计 16 MiB，包含定位表、键和已保存的 eager 文档。无匹配时、lazy 最后匹配等级、转入完整路径或 eager 消费时收缩引用。[预算测试](../../src/semantic/completion/exports/request.rs#L110)缩小上限模拟多文件共享拒收，检查淘汰及超限单项释放。超出两层预算时允许再次按修订加载，优先限制驻留内存。 |
| P2-2 | 数组按 spec 的共享分配计重一次，采用饱和运算。[多名称测试](../../src/semantic/completion/exports/tests.rs#L227)检查 512 个名称引用同一组 512 个初始化器区间，附加权重仅为一份数组及引用计数头。 |
| P2-3 | [文档订阅检查](../../src/semantic/shared_disk/completion_docs.rs#L318)在定位、目标提取、整树回退与缓存前检查存活订阅，移除任务时核对身份。无等待者则停止后续工作，另有[活跃补全](../../src/semantic/shared_disk/locators/tests.rs#L369)时继续生产共享结果。已开始的同步解析可以结束，取消后不发布语法缓存。 |
| P2-4 | [自动导入来源](../../src/semantic/completion/imports.rs#L1882)覆盖候选查找及完整回退。[分支差分](../../src/semantic/completion/tests/perf_auto_import_resolve.rs#L515)核对继承常量、方法集、复杂类型及推断回退由 `auto_import_candidate` 生产，名称规划的加载单列为 `auto_import_unknown_names`。 |

### 审查修订后复验（2026-12-25）

- `cargo check -p rs-gopls` 通过。定向回归 48 项通过，包含 9 个新增测试和扩展的回退、取消与密集夹具断言。另将 11 个共享定位与文档用例以 8 个测试线程执行 10 轮，110 次通过。全量 `cargo test -p rs-gopls` **918 通过、0 失败、6 默认忽略**，其中单元测试 898 项，集成测试 20 项。计划 B 的 2 个发布版基准和 1 个大文件 stdio 均另行执行。
- [密集夹具的声明校验](../../src/semantic/completion/tests/perf_auto_import_resolve.rs#L1052)向解析器提交 22,194 字节，占 9,437,184 字节原文的 0.235%。该值针对当前夹具，不同比例的重复声明会改变校验量。两组 9 MiB 的计时请求仍为 0 次完整声明、0 次拒收、0 次完整展示、0 次整树文档解析。独立权重校准仍能复现一次超限拒收。
- 沿用 P4 口径，单测试线程，三组各预热 5 次、测量 30 次，另测 30 次强制淘汰。下表每格为 **P50 / P95 / 最大值**，单位 ms。

| 操作 | 密集 9 MiB | 等字节少声明 9 MiB | 轻型 16 KiB |
| --- | ---: | ---: | ---: |
| 冷补全 lazy | 43.254 / 62.147 / 69.387 | 31.645 / 36.295 / 38.556 | 5.600 / 6.499 / 6.980 |
| 热补全 lazy | 1.909 / 2.877 / 3.201 | 2.382 / 3.038 / 3.616 | 1.928 / 2.793 / 2.912 |
| 首项 resolve | 0.388 / 0.570 / 0.590 | 0.442 / 0.675 / 0.681 | 1.257 / 1.657 / 1.893 |
| 热 resolve | 0.142 / 0.222 / 0.280 | 0.199 / 0.264 / 0.292 | 0.195 / 0.304 / 0.310 |
| 连续 20 项 resolve | 4.775 / 8.099 / 8.614 | 7.698 / 8.703 / 8.752 | 7.846 / 8.681 / 9.087 |
| 冷补全 + 20 项 resolve | 48.354 / 69.780 / 78.001 | 39.476 / 45.046 / 47.259 | 13.318 / 14.835 / 15.606 |
| 冷补全 eager | 63.937 / 67.943 / 70.658 | 31.545 / 41.485 / 43.663 | 7.496 / 8.408 / 8.480 |

- 密集组冷补全 P95 由审查前 41.396 增至 62.147 ms，30 轮中最后两次为 62.147 和 69.387 ms，均保留。冷补全 P50 增加 5.770 ms。包含 20 项的总跨度 P95 由 47.137 增至 69.780 ms，相对 P0 的 6,666.105 ms 仍缩短 98.95%（约 95.53 倍）。该差额包含新增声明校验及样本波动，未单独归因。
- 密集组强制清空定位表、语法、展示、声明和文档后，首项 31.400 / 36.830 / 39.980 ms，20 项 38.489 / 44.288 / 47.487 ms。首项满足 50 / 100 ms 目标。末轮整树缓存为 0，定位表 5,312,219 字节，20 个文档共 5,529 字节。
- 轻型组相对 P0 的 P95 增量依次为冷补全 −0.0034、热补全 +0.4716、首项 resolve −1.9211、热 resolve +0.0350、连续 20 项 +0.9481、补全加 20 项 +1.3541 ms，均在 2 ms 内。两组 9 MiB 的冷、热 RPC 仍满足全部分位数目标。独立复算 90 条 lazy 样本与基准汇总一致，逐一核对 eager 和 lazy 可见字段通过。
- 发布版常规 stdio 2 项和大文件 stdio 1 项通过。单次大文件回放补全 123.707 ms，连续 20 项约 9.155 ms，含补全约 134.292 ms。定位表生产 1 次、命中 20 次、无拒收，20 次 resolve 均无新增完整声明或展示。包索引回退仍为 66 次访问、47 份文件、2 次实际加载，维持原残余评估。
- `cargo fmt --check`、`git diff --check` 通过。结构 4/4、语义 5/5、性能 3/3 复验通过，保留已完成状态与完成日期。GoLand 运行时界面对照仍待本机有运行中的实例后另行补测。
