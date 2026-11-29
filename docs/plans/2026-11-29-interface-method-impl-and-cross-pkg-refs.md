# Go 接口方法实现导航与跨包引用

| 项目 | 内容 |
| --- | --- |
| 状态 | 受阻 |
| 创建日期 | 2026-11-29 |
| 用户确认 | 2026-11-29 已确认（确认本版性能修复、语义修复、验收标准；已确认项 2 仅含原声明 T.M，项 3 incomingCalls 同步启用） |
| 更新日期 | 2026-11-29 |
| 完成日期 | 待填写 |

## 目标与范围

**优先修复实现导航和大包引用的性能。** 用户现场已能跳转到实现。日志中独立实现请求耗时 57.3–57.9 秒，同位置请求重叠时达 96.0 秒，同会话最慢引用耗时 17.47 秒。本次先修复两条路径共用的声明查找，再交付接口导航与跨包引用的语义修复。

1. **捕获快照上的包级声明索引。** 正向 postings 将 568 个活动包筛到 7 个，消费约 0.13 ms。此后精确匹配因 `use_captured_disk = true` 禁用 `PackageDeclIndex`，对符号和类型的每次查找可能线性遍历包内文件。两次独立慢请求在约 4.13 秒准备之后又耗时 53.2–53.8 秒，触发 148.8–149.6 万次共享声明命中。以同会话记录的单包 672 文件作为规模依据，在捕获的源码修订上复用或构建索引，支持负查找并保留探测与精确匹配使用同一源码的约束。 [包查找](../../src/semantic/index.rs#L1524) · [索引开关](../../src/semantic/index.rs#L1600) · [捕获源码回归](../../src/semantic/implementation/forward_tests.rs#L379)
2. **查询期缓存与热路径复用。** 从准备阶段到 `ImplementationSearch` 完成，保留 `TypeDetails`、正负符号结果和规范化方法集。消除切片间重建解析器时丢弃的结果及 256 项／16 MiB 声明工作集在大包中的反复装载。复用捕获快照的已验证读取凭据，减少重复 `fs::metadata`。定位并解决 7,544,639 B 声明对象（约 7.20 MiB）超过 4 MiB 单项上限后的反复拒收和重算。引用热命中复用已有文本指纹，减少大包验证成本。 [声明工作集](../../src/semantic/index.rs#L673) · [引用热命中](../../src/semantic/index.rs#L2239) · [凭据验证](../../src/semantic/shared_disk.rs#L1440)
3. **主循环响应与在途合并。** 将耗时的查询准备及单候选匹配拆成可取消单元，或移到有界的快照 worker，消除日志中并发 hover 3.7–3.95 秒的分派等待。同文档、同坐标、同修订的在途 `implementation` 共享一次计算，避免 2029 和 2044 各做约 52 秒匹配。每个请求独立响应和取消，编辑或包图变化使旧修订的工作失效。 [实现推进](../../src/semantic/implementation.rs#L521) · [调度推进](../../src/scheduler.rs#L906)

**接口方法查实现（`textDocument/implementation`）。** 在接口方法声明上查找满足完整接口契约的实现，返回实际方法声明的标识符范围。修复以下五类路径。

1. `Close|()` 中光标落在名称右边界时，`Source::reference_at_offset` 的零宽查询跳过标识符。将该位置识别为接口方法名，同时保留参数和结果类型自身的导航行为。
2. 同名词法绑定抢占 `method_elem`，使 `reference_location` 和 `local_references` 错判目标。覆盖 `type I[M any] interface { M() }`、`type ( M struct{}; I interface { M() } )` 和 `func f(M int) { var _ interface { M() } }`。
3. `func f() { type I interface { M() } }` 中的局部 `I` 被 `implementation_subject` 当作包级 `TypeIdentity::named`。保留其词法声明身份，覆盖有无同名包级类型两种情形。
4. 支持从 SDK `builtin.go` 中的 `error.Error` 发起查询。该文件通常缺少 `active_package` 归属。普通实现搜索也要展开 `interface { error }` 的 `Error` 契约，以及 `struct { error }` 提升的 `Error`。
5. 保留 `func f[T any](x interface { M(T) })` 中匿名接口的外层类型参数环境。将 `interface { interface { M() } }` 中的匿名接口作为嵌入方法集处理，修复误标 `has_type_terms` 导致的拒绝和漏算。

未导出方法入口保持声明包搜索范围。纯嵌入 `I` 的包装类型或子接口所提升的 `I.M` 沿用现有自指过滤，多个候选共用一个方法声明时只返回一处。独立构建组及未纳入活动 `go.work` 或包图的模块超出当前组的语义范围。

**具体方法查跨包引用（`textDocument/references`）。** 在活动构建组内，复用接口候选索引并以 `T` 和 `*T` 的完整方法集发现 `T.M` 对应的全部接口方法声明，包括与实现包互不导入的接口以及子接口继承的方法。将原具体方法和已匹配的接口方法作为声明集合，按各声明所属包合并候选范围，统一扫描并按解析后的声明身份匹配。覆盖直接调用、方法值、方法表达式、嵌入子接口上的调用和泛型约束调用。同步修复 `C` 经 `A`、`B` 两路嵌入同一 `I` 时 `Resolver::member` 误判 `c.M()` 歧义，以及 `func f[T I](t T) { T.M(t) }` 丢失接收者。具体方法查询仅纳入该具体方法和它的接口契约；同一接口的其他具体实现及其直接调用不纳入。从 `I.M` 发起的引用查询保留现有直接绑定范围。

已确认从 `T.M` 查询时，`includeDeclaration: true` 仅加入原声明 `T.M`，匹配到的接口方法只计入调用和其他用法。`callHierarchy/incomingCalls` 同步启用跨包接口调用展开，并按调用方归组。

2026-11-29 用户确认按本版性能修复、语义修复及验收标准开工。阶段 1、阶段 2 审查通过，用户授权实施步骤 5。全量回归、现场性能与 GoLand 对照留待阶段 4。

## 验收标准

- [x] 在单包 600–700 文件的合成基准中，`use_captured_disk = true` 的精确匹配使用快照一致的 `PackageDeclIndex`。重复符号、接收者和类型查询及已知不存在的名称均走索引，完整包的查找全文件回退计数为 0。捕获源码一致性回归 `exact_search_uses_the_source_version_already_read_by_the_probe` 通过。 [捕获源码回归](../../src/semantic/implementation/forward_tests.rs#L379)
- [x] 大包夹具的准备和精确阶段跨切片复用查找与方法集结果。同一已捕获文件修订的凭据复用不随查找次数重复执行元数据读取，超限热点声明在同一查询中最多生产一次，已有读取指纹的引用热命中重算全文次数为 0。编辑后使用新修订结果。
- [x] 同位置、同修订的两个并发在途 `implementation` 请求只启动一轮精确匹配，各自得到精确响应。取消一侧时另一侧仍可完成。与慢实现请求并发的 hover 在实现响应返回前可完成。受控大包回放的 hover 分派等待 P95 不超过 370 ms，约为现场 3.7 秒的十分之一。
- [ ] 同级工作区规模、固定输入和缓存条件下，可重放慢样本的 `implementation` 与跨包 `references` P95 均不超过同轮旧版基线的十分之一。另对照现场 57.3–57.9 秒和 17.47 秒分别报告 5.73 秒和 1.75 秒量级目标的达成情况。与运行中的 GoLand `GO-263.7307.354` 同条件核对结果及 P50/P95。
- [x] 同一包级接口方法的首字符、末字符及紧邻名称右侧的 `(` 返回相同的去重实现集合和 UTF-16 范围。参数、结果类型和注释上的导航保留现有行为。
- [x] 三个同名词法绑定样本在方法声明上正确查找实现和引用；同名局部变量、类型参数及短声明的原有引用行为通过回归。
- [x] 块内具名接口在有无同名包级类型时均按自身完整签名查找实现；专为同名包级接口编写的方法不会误入结果。
- [x] 从 SDK `error.Error` 能查到实际声明的实现。嵌入 `error` 的接口排除缺少 `Error` 的候选；从独立的 `interface { Error() string }` 方法声明查询时，命中 `struct { error }` 提升的 `Error`。同坐标的原声明自指依旧过滤。
- [x] 泛型函数内匿名接口保留外层 `T` 及其约束；嵌套匿名接口的类型查询、方法查询和签名比较均计入嵌入方法。缺少方法或签名不符的候选被排除。
- [x] 普通接口类型和方法的声明处及调用处回归通过，覆盖值和指针接收者、别名、提升、子接口、测试包和未保存缓冲区。保持私有方法范围、纯嵌入自指过滤及独立构建组边界。
- [x] 在同一构建组中，A 声明 `I`、B 声明 `T`，A 与 B 互不导入，C 只导入 A。从 `T.M` 查询能命中 A 和 C 的 `i.M()` 及 `T.M` 的直接用法，覆盖仅 `*T` 满足接口的变体。
- [x] 扩展引用命中直接调用、方法值、常规方法表达式、经嵌入子接口的调用、菱形嵌入的 `c.M()`、约束接收者的 `t.M()` 和类型参数方法表达式 `T.M(t)`。同一源码范围只出现一次，结构体实际存在的选择器歧义仍被判定为歧义。
- [x] 同名异签名、只实现接口部分方法、同一接口的其他具体实现及其直接用法均不误报。从 `I.M` 发起的结果与原直接引用基线兼容。从 `T.M` 查询时，`includeDeclaration: false` 仅返回用法，`true` 在相同用法集合上只增加 `T.M` 自身声明。
- [x] 从具体方法发起 `callHierarchy/incomingCalls` 同步展开跨包接口调用，将 A 和只导入 A 的 C 中的调用归到各自调用方，核对调用区间和去重结果。
- [x] 两条请求在搜索中可取消。打开、编辑、关闭缓冲区及包图变更后，旧候选和旧结果不再返回，覆盖新增与删除契约关系后的命中、未命中和位置变化。
- [ ] 与运行中的 GoLand `GO-263.7307.354` 核对完整目标集合和零起点 UTF-16 范围。记录索引就绪后的新查询、重复查询和编辑后查询的 P50、P95、样本数与缓存状态，结果差异样本单列。

## 实现依据

### 日志实证基线

`C:\Users\rick\Downloads\rs.jsonl.txt` 共 25,750 行，来自 release `9fe30a50`。同一脱敏文档的四次实现请求如下。位置为零起点 LSP 行列，耗时均为毫秒。postings 前后两列为 `rpc_recv → postings_consumed → rpc_done` 的墙钟区间，主动执行与非执行余量采用 RPC 日志口径。

| 请求／位置 | 总耗时 | 主动执行／非执行余量 | postings 前／后 | 消费 postings | 声明缓存命中 | 结果 |
| --- | ---: | ---: | ---: | ---: | ---: | --- |
| 2029 `141:5` | 95,989.7509 | 51,693.9864／44,295.7138 | 31.3338／95,958.3734 | 0.2093 | 1,415,634 | 2 个位置 |
| 2044 `141:5` | 51,830.2091 | 51,779.9149／50.2639 | 35.1681／51,794.9533 | 0.1344 | 1,415,590 | `ContentModified` |
| 3216 `149:6` | 57,894.1973 | 57,893.3383／0.8261 | 4,131.5439／53,762.6151 | 0.1307 | 1,488,303 | 1 个位置 |
| 3385 `150:6` | 57,327.9230 | 57,322.6757／5.2104 | 4,134.1126／53,193.7712 | 0.1358 | 1,496,070 | 1 个位置 |

- 含测试的活动图为 568 包，postings 覆盖 5,220 文件，四次请求均筛至 7 包。请求区间内无包图重载、postings 构建或诊断 worker 事件，workspace 和 shared-source 等待均为 0。2029 与 2044 重叠 44,316.9491 ms，同位置重复执行。同期 hover 的分派等待为 3,949.8523、3,717.4206 和 3,939.2565 ms。同步准备先解析接口目标和方法集，精确阶段再整候选推进，2 ms 预算在候选处理之后检查。 [准备](../../src/semantic/implementation.rs#L348) · [精确阶段](../../src/semantic/implementation.rs#L572) · [切片限时](../../src/semantic/implementation.rs#L685) · [调度](../../src/scheduler.rs#L955)
- 精确阶段启用 `use_captured_disk` 后，包级查找退回整个包的文件列表。每轮方法、嵌入、别名及签名类型解析都会触发符号或类型查询。每次 `advance` 新建解析器和有界声明工作集，共享声明热命中仍可能再次校验读取凭据。缓存窗口记录同一声明对象计重 7,544,639 B（约 7.54 MB 或 7.20 MiB），超过 4,194,304 B 单项上限并反复拒收。窗口计数覆盖整个进程，拒收次数的逐请求归属和各热路径耗时待补采。 [索引开关](../../src/semantic/index.rs#L1600) · [文件遍历](../../src/semantic/resolver.rs#L1389) · [类型查找](../../src/semantic/index.rs#L2076) · [方法匹配](../../src/semantic/implementation/method_sets.rs#L489) · [快照工作集](../../src/semantic/snapshot.rs#L397) · [大声明准入](../../src/semantic/shared_disk/parsing.rs#L593)
- 最慢引用 3316 为 17,470.4727 ms，4 包／723 文件，371 批，返回 150 条，声明缓存命中 583,902 次，65 次候选 AST 解析合计 172.4612 ms，5 次读盘合计 1.5231 ms。其他引用记录印证单包可达 672 文件，具体实现候选文件与类型数未记录。3316 的目标只标记为成员，日志未记录符号文本或返回落点，跨包语义结果由新增夹具验收。 `reference_input` 的共享声明命中仍重算全文指纹。 [包内引用验证](../../src/semantic/index.rs#L2173) · [热命中指纹](../../src/semantic/index.rs#L2239)

### GoLand 安装包依据

核对安装目录 `E:\Apps\goland-2026.3.0.1.win`。产品为 GoLand `2026.3.0.1`，`build.txt` 为 `GO-263.7307.354`，`product-info.json` 的 `buildNumber` 为 `263.7307.354`。Go 实现位于 `plugins/go-plugin/lib/modules/intellij.go.impl.jar`，SHA-256 为 `2a13f1a753d5e15db70c5758e17db1dc28cc790e1d329e574d8b6a078d636784`。以下调用链来自已核查的 REA 证据 `ev_6c7c39a219d2e02923e7b819150326c434f3135777e22df0b1f7e49c6cdda5ee`，安装包中的类和摘要已复核。现场结果和耗时待采集。

| GoLand 路径 | 安装包依据 |
| --- | --- |
| 实现导航入口 | `lib/intellij.platform.lang.impl.jar` 中的 `GotoImplementationAction`、`GotoImplementationHandler` 和 `lib/intellij.platform.analysis.impl.jar` 中的 `TargetElementUtilBase.doFindTargetElement` 支持标识符右边界与实现定位。`lib/intellij.platform.indexing.jar` 中的 `DefinitionsScopedSearch` 调用 `com.goide.go.GoMethodInheritorsSearch.processQuery`，随后进入 `GoInheritorsSearch.processTypeSpec`。 |
| 实现候选及精确匹配 | 共享 Stub 索引包含 `GoMethodFingerprintIndex`（`go.method.fingerprint`）、`GoMethodSpecFingerprintIndex`（`go.spec.fingerprint`）、`GoTypeSpecInheritanceIndex`（`go.type.spec.inheritance`）、`GoMethodSpecInheritanceIndex`（`go.method.spec.inheritance`）和 `GoTypeAliasIndex`（`go.typeSpec.redeclared`）。候选用 `GoTypeUtil.isImplementsInterface(iface, candidate, true, false, true, context)` 核验，此处 `checkPointers=false`。`GoUniqueIdentifier$Companion.of` 与 `checkAmbiguousMethods` 处理方法身份、同签名及菱形嵌入，`GoGotoUtil.getSameNamedMethodOfTypeSpec` 取得方法落点。Rust 的指针查找范围按当前实现行为与现场落点验收。 |
| 具体方法向上发现契约 | `GoFindUsagesHandlerFactory.createFindUsagesHandlerInner` 读取默认值为 `true` 的 `go.find.usages.always.use.top.hierarchy.methods`，启用 `findBaseMethods`。`GoMethodFindUsagesHandler.processElementUsages` 经 `GoSuperMethodSearch.processQuery` 进入 `GoGotoSuperHandler$GoSuperSearch.processMethodOwners`，从 `go.spec.fingerprint` 查候选接口并核验原接收者满足完整方法集。接口与实现之间无需导入关系。 |
| 引用搜索与选择器 | `GoMethodFindUsagesHandler.createFindBaseProcessor` 为每个命中接口方法调用 `GoReferencesSearch.search(..., ignoreAccessScope=true)`，`FindUsagesHandlerBase.processElementUsages` 搜索原具体方法。`GoUseScopeOptimizer.getRestrictedUseScope` 对方法跳过基于 import 的剪枝。`GoReference.processQualifier`、`processGoType` 和 `processExistingType` 支持普通调用、方法值、方法表达式、子接口与泛型约束的用法解析。兄弟具体实现的直接调用保持独立。 |

### Rust 方案

**共用声明读取。** 在 `src/semantic/index.rs` 和 `src/semantic/package_index.rs` 保留 `use_captured_disk` 的一致性约束，只有包视图、有序文件集合、声明和打开缓冲区修订与捕获快照一致时才复用 `PackageDeclIndex`。证明不足时以捕获字节重建相应包视图，缺少可靠候选的文件保留保守回退。保存查询期的 `TypeDetails`、正负符号查找、规范化方法及声明数据，以包视图、源码修订、方法身份和泛型替换为键，供准备和各切片重用。在已有内存约束下复用超限热点声明投影，修订验证放在捕获或发布边界，引用复用读取凭据携带的指纹。共享路径的优化同时覆盖现有引用验证。

**执行与取消。** `src/semantic/implementation.rs` 将准备、依赖装载和匹配划为可取消单元，`src/scheduler.rs` 在同文档、同坐标、同修订下合并在途工作，并独立管理各订阅请求的取消与结果写出。版本变化时使相关共享工作失效。补充索引、精确候选和主循环切片计数，分别记录声明查找、元数据、AST 解析与语义比较。

**实现导航语义。** 在 `src/semantic/source.rs` 将右边界回退限于接口方法声明名，在 `src/scope.rs` 和 `src/semantic/resolver.rs` 明确成员声明与词法绑定的优先级，并在 `src/semantic/references.rs` 的局部快路径复用该识别规则。保留短声明复用绑定。在 `src/semantic/implementation.rs` 保留块内声明身份并为内建 `error` 建立查询入口。修正 `src/symbols.rs` 对匿名接口嵌入的抽取，配合 `src/semantic/implementation/method_sets.rs` 展开预声明 `error` 及嵌入方法，传递匿名接口的词法类型参数环境，继续返回实际方法声明。`src/semantic/resolver.rs` 合并同一接口方法的重复嵌入路径，保留结构体选择器歧义，并让类型参数方法表达式通过约束类型获得接收者。

**跨包引用语义。** 在 `src/semantic/implementation/candidates.rs` 复用 `InterfaceSources` 和 `TypePostings` 发现接口候选，沿用 `ImplementationCache` 的候选包、接口方法集缓存和失效路径。查询内复用接收者方法集和归一化签名，以完整契约和包限定方法身份核验关系。只在局部快路径之外的具体方法引用查询触发关系发现。在 `src/semantic/references.rs` 持有按规范化路径与声明范围去重的目标集合。`src/semantic/references/candidates.rs` 以每个相关声明包的现有候选范围为种子求并集，保留测试视图和打开缓冲区。`src/semantic/references/large_file.rs` 复用标识符偏移预筛，扫描后按解析到的声明身份匹配集合。候选和文件分批处理并检查取消及源码、包图修订，通过索引和逐声明范围限制扫描。`src/semantic/hierarchy/call.rs` 同步复用扩展搜索，将调用点归到实际调用方。

## 实施步骤

1. 待整体范围获确认后，将计划改为「进行中」。固定现场同级规模、旧版和候选版运行条件，建立 600–700 文件单包夹具、预期 UTF-16 结果集及可重放性能基线。
2. 优先交付捕获快照一致的包索引和跨切片缓存。依次验证正负查找、捕获字节一致性、声明工作集复用、大声明装载、凭据验证和引用热命中指纹复用。以计数和基准确认大包查找成本下降，再接入后续语义功能。
3. 拆分查询准备和精确匹配的长单元，合并同位置同修订的在途工作。用并发 hover、重复实现请求、单侧取消和编辑失效回放核对响应与最长切片。
4. 修复右边界、成员声明优先级与局部接口身份。补齐 `error`、匿名接口嵌入和词法类型参数，验证五类实现导航及正常声明、调用处回归。修复菱形接口选择器和类型参数方法表达式，核对声明身份与结构体歧义。
5. 在已验证的声明读取路径上接入接口关系发现、候选范围合并和多目标验证。`includeDeclaration: true` 仅增加原声明 `T.M`，incoming calls 同步展开跨包接口调用。用 A/B/C 及负例核对完整引用集合与调用方分组。
6. 运行 Rust 和 stdio 回归，构建发布版并与运行中的 GoLand 对拍。记录精确落点、性能、差异及未决项，更新本计划的验收、状态和日期。

## 验证计划

**已采集基线（`61cf539`）。** `cargo check -p rs-gopls --locked` 通过，总耗时 14.713 秒。`cargo test -p rs-gopls --locked semantic::implementation` 为 38 passed，总耗时 15.797 秒，用例耗时 0.60 秒。`cargo test -p rs-gopls --locked semantic::references` 为 16 passed，总耗时 0.463 秒，用例耗时 0.13 秒。两组均为 0 failed、0 ignored。实现后按同顺序复跑，按需补跑解析器和调用层级相关用例，沿用环境配置的 Cargo 产物目录、工具链和构建选项。

**大包基准与捕获一致性。** 合成 600–700 文件的包，包含跨文件声明、引用和缺失名称，加入超过 4 MiB 准入上限的热点声明及跨包接口契约。复跑 `exact_search_uses_the_source_version_already_read_by_the_probe`，覆盖筛选后无监听改盘，以及编辑和包图变化后的失效。分别计数候选包、文件、类型、正负索引命中、线性回退、跨切片复用、凭据和元数据检查、超限拒收和重新生产、全文指纹计算、并发请求实际匹配轮数及最长主循环切片。以 `RS_GOPLS_IMPLEMENTATION_STATS=1` 采集 stderr 的索引、预筛、解析和匹配计时，配合 JSONL 的 RPC、缓存和调度计数。将声明装载计时与实际 AST 解析分开核验。正式耗时在两版同一日志模式和采样条件下采集，专项高频计数用于归因。 [捕获一致性](../../src/semantic/implementation/forward_tests.rs#L379) · [实现阶段统计](../../src/semantic/implementation/stats.rs#L68)

**新增测试与 stdio 回归。** 在实现及解析器测试覆盖五类导航边界、光标边界和声明身份，在引用测试覆盖多目标合并、选择器、错误契约排除、声明选项、取消和修订失效。通过 `tools/workspace_checks/implementation.py`、`tools/workspace_checks/references.py` 及现有 stdio harness 增加 A/B/C 模块内多包夹具和精确 UTF-16 期望，验证真实 LSP 请求、测试变体及未保存编辑。复跑 `tools/check_goland_implementations.py`、`tools/check_goland_references.py` 和相关工作区回归。验证 `incomingCalls` 的跨包调用方分组和调用范围。

**运行中 GoLand 对照。** 现有 GoLand 引用基线固定在「当前方法」模式，用于直接引用兼容回归。本次另用启用基方法搜索的 Find Usages 采集跨包扩展样本，包括 A/B/C、方法值、方法表达式、子接口和泛型约束。另用 Go to Implementation 采集五类声明查询，记录编辑器实际动作、请求位置和完整落点。固定同一主机、GoLand `GO-263.7307.354`、rs-gopls 旧版和验证版发布构建、项目修订、Go SDK、活动构建范围、打开文件和编辑序列。每次核对去重后的目标路径及零起点 UTF-16 半开范围。按索引就绪后的新查询、重复查询、编辑后查询分场景报告 P50/P95 和样本数，另记录并发 hover 分派等待和同位置请求合并。对比新旧 Rust 版本的共同结果样本，并与 GoLand 同条件对照。跨包新语义与旧版结果有差异的样本单列，另用同类跨包等结果夹具量化共用读取路径加速，并与 GoLand 核对扩展后的完整结果和耗时。记录缓存状态、计时起止点及是否包含界面操作。单次现场日志用于说明量级，P50/P95 按回放实测计算。 [现有引用基线](../goland-references-baseline.md) · [现有实现基线](../goland-implementation-baseline.md) · [导航性能对照](../PLANS.md#导航性能对照)

## 完成记录

### 阶段 1，2026-11-29

- 修改 Rust 源码前，从 `61cf539` 构建 release 并保留旧二进制。用 [`tools/benchmark_large_package_navigation.py`](../../tools/benchmark_large_package_navigation.py) 在 Go `1.24.3 windows/amd64` 上回放同一夹具。夹具包含 640 文件单包、跨包接口契约、包内缺失类型名、两个不满足完整接口的接收者和 4.25 MiB 热点源文件。每版运行五个独立 LSP 会话，索引就绪后核对 8 个实现和 14 个现有引用的 UTF-16 范围，再发送同位置双请求及并发 hover。
- 从候选筛选到精确匹配传递磁盘读取凭据，包声明索引按相同文件顺序和源码修订复用或重建。实现 worker 共享查询期解析缓存。超限热点声明保留紧凑投影和快照凭据，投影缓存上限为 64 项、32 MiB，超出容量的条目可能在淘汰后重算。引用 worker 共享正负符号查找，使用读取凭据指纹，并在发布前复核已读文件。
- 同位置同修订的在途实现只计算一次，各订阅请求独立取消。验证了 worker 阻塞时 hover 仍能完成，取消首个请求后其余订阅收到精确范围。捕获源码回归覆盖了预筛后无监听改盘，保留原修订或在原快照已淘汰时返回 `ContentModified`。

| 640 文件回放指标 | 旧版 `61cf539` | 阶段 1 |
| --- | ---: | ---: |
| 实现耗时 P50／P95（ms） | 9,696.1106／9,784.8223 | 68.6246／68.9431 |
| 引用耗时 P50／P95（ms） | 206.3688／208.3789 | 15.8970／17.5364 |
| 并发 hover 分派等待 P50／P95（ms） | 766.7521／787.3687 | 0.0287／0.0506 |
| 实现包内线性回退／索引查找 | 未采集 | 0／38 |
| 实现／引用声明缓存命中 | 86,248／8,309 | 1／639 |
| 实现声明元数据复核 | 未采集 | 0 |
| 实现单次查询大声明生产 | 未采集 | 1 |
| 引用热路径全文指纹重算 | 未采集 | 0 |
| 每会话超限声明拒收 | 408 | 2 |
| 同位置双请求实际匹配轮数 | 2 | 1 |

五轮结果范围均一致，计数每轮相同。实现 P95 为旧版的约 1/142，现有引用 P95 为旧版的约 1/11.9，均满足合成夹具的十分之一目标。五轮并发 hover 均在实现响应前结束。旧版逐查询缺少的计数保留为未采集，拒收计数覆盖整次会话。原始 JSON 位于 `%TEMP%/rs-gopls-61cf539-stage1/baseline.json` 与 `stage1.json`。

`cargo check -p rs-gopls --locked` 通过。用同一 Cargo 产物目录运行 `cargo test -p rs-gopls --locked` 的 `semantic::implementation`、`semantic::references`、`scheduler` 和 `captured_large_package_lookup` 过滤器，分别通过 39、17、93 和 1 项，用例耗时分别为 0.49、0.12、5.20 和 0.91 秒。672 文件包索引回归覆盖缺失名称和热点大声明，独立的捕获与调度回归覆盖修订变化。release 构建和 Rust 格式检查均通过。

### 阶段 2，2026-11-29

- 阶段 1 审查通过。接口方法名的右边界复用同一声明范围，返回相同的去重实现。词法查找、导航与引用共用方法声明识别，块内接口按实际声明匹配完整方法集。
- `error.Error` 从 SDK 声明进入现有 postings 和包级索引。回归检查了普通接收者、指针接收者、别名、接口和结构体嵌入、同名遮蔽及指向 `error` 的指针别名。精确阶段使用包级索引，线性回退为零。
- 匿名接口保留可见类型参数并复用现有约束匹配，回归覆盖 `any`、直接 `~int`、同名包级类型及重复 `T` 的一致性。现有匹配器对经具名接口间接表达的类型集或方法约束仍可能过宽。嵌套匿名接口进入方法集和签名归一化，声明 Stub 缓存升至 v3 以重建旧提取结果。
- 菱形接口嵌入按方法声明身份及规范化签名合并。结构体同层歧义和接口不同签名冲突仍被拒绝。类型参数方法表达式通过约束定位声明并保留显式接收者，值选择器和词法遮蔽各有回归。
- 新增 13 项测试。`cargo check -p rs-gopls --locked` 通过。`cargo test -p rs-gopls --locked` 的实现、引用、解析器、源码和作用域过滤器分别为 47、18、8、9、8 项通过。附加的层级、补全、重命名和持久化缓存过滤器分别为 12、50、40、28 项通过。Rust 格式检查和 `git diff --check` 通过。
- Release stdio 回归核对接口方法首字符、末字符及右边界的精确结果，验证菱形选择器和类型参数方法表达式定位到同一契约声明，并从实际 Go SDK 查询 `error.Error` 到工作区实现。
- 用同一 640 文件夹具复跑五轮。实现 P50／P95 为 64.4058／66.1945 ms，引用为 13.6695／14.2426 ms，hover 分派等待为 0.0275／0.0349 ms。五轮均通过结果范围校验，包级线性回退为零，同位置双请求每轮只匹配一次。原始数据位于 `%TEMP%/rs-gopls-61cf539-stage1/stage2.json`。

### 阶段 3，2026-11-29

- 阶段 2 审查通过。具体方法查询使用现有实现 worker，按构建组、方法名和参数形状选择候选，复用快照一致的包级声明索引及规范化方法集核验 `T`、`*T` 的完整契约。证明附在缓存结果中，参与引用结束前的源码复核。当前扩展覆盖索引中的纯方法集接口，带类型项的约束接口仍需类型集核验。
- 对原始声明及已核验接口的反向导入、测试变体和打开缓冲区取并集。验证按规范化文件路径和 UTF-16 声明范围纳入用法。`includeDeclaration` 只控制原始声明，接口入口仍按原直接绑定搜索。正反例覆盖 A–E、子接口的继承与独立重声明、菱形和泛型调用、私有方法身份、无关构建组、异签名、不完整契约及兄弟实现。
- `incomingCalls` 复用引用扩展，按调用方分组去重。具体方法入口的 `fromRanges` 只采用实际调用的选择器。回归覆盖契约 worker 阻塞时取消、打开和编辑时丢弃旧结果、关闭缓冲区后恢复，以及更改后的精确位置。
- 新增 6 项 Rust 回归。`cargo check -p rs-gopls --locked` 通过。`cargo test -p rs-gopls --locked` 的引用、层级、实现和调度过滤器分别通过 22、13、48、93 项。Rust 格式检查和 `git diff --check` 通过。
- `cargo build --release --locked` 通过，`python -B tools/check_workspace_updates.py target/release/rs-gopls.exe --module implementation --module references` 的 12 项检查全通过。引用夹具验证实际测试变体、未保存编辑、UTF-16 范围及八组 `incomingCalls` 调用方，实现夹具复核接口方法名的三种光标位置。

### 阶段 4，2026-11-29

**Release 与全量回归。** `cargo test -p rs-gopls --locked` 共 596 项，595 通过、0 失败、1 忽略，墙钟 19.037 秒。忽略项为已有的 `stage2_cache_timings_by_ast_size`。首轮两项 CLI 持久化用例仍读取 v2 目录，与阶段 2 的 v3 声明缓存不一致。将 `tests/cli_stub_cache.rs` 的规格版本同步到 v3 后全量复跑通过。`cargo build --release --locked` 退出 0，同一 Release 的 SHA-256 为 `5a62acd982fffdf0688e2b4ccf9943d5c7949e3632427630b1b4c9733b4d7efe`。implementation 和 references stdio 复跑共 12 项通过，墙钟 15.325 秒。原始日志位于 `%TEMP%/rs-gopls-stage4/cargo-test-final.txt` 与 `stdio-final.txt`。

**LocalChat 历史对照。** 工作区为 `E:\Code\localchat\server`，HEAD 为 `532228d3d36bd9f0fffb4bda35c180485b2eadd6`，Go `1.27.4 windows/amd64`，`GOTOOLCHAIN=local`。两份检查器使用同一 Release，均退出 0。实现和超类型 20/20 样本匹配，含 91 个实现及 10 个超类型落点。沿用历史基线对 3 个活动包图外 `x/tools` 测试目标的排除。引用 34/34 组匹配，关闭及开启 `includeDeclaration` 各 17 组，合计分别为 111 和 128 条。具体方法 `*App.GetSession` 的声明、调用样本各 1／2 条，`*App.GetSessions` 为 0／1 条，`*App.Config` 为 23／24 条。四组样本均无额外跨包接口调用，两份检查均无缺失、多余、重复及请求错误。两个校验进程的墙钟分别为 13,048.7 和 2,234.4 ms。原始结果和遥测位于 `%TEMP%/rs-gopls-stage4-localchat/`。 [实现语料](../goland-implementation-baseline.md) · [当前方法引用语料](../goland-references-baseline.md)

LocalChat 校验使用现有工作树，其中 `server/cmd/test/main.go` 已有 16 行本地新增。两个历史语料均未包含此文件。

**最终 640 文件回放。** 保持 Go `1.24.3 windows/amd64`、夹具内容、日志模式、禁用持久 Stub、测试 postings 就绪后发送请求、20 ms 后发并发 hover。每版五个独立 stdio 会话。P50 取中位数，P95 取最近秩。实现和引用按 RPC 总耗时，hover 按分派排队时间，均排除 IDE 界面操作。

| 640 文件指标 P50／P95（ms） | 旧版 `61cf539` | 阶段 2 | 最终 Release |
| --- | ---: | ---: | ---: |
| 接口方法查实现 | 9,696.1106／9,784.8223 | 64.4058／66.1945 | 65.8130／75.4001 |
| 具体方法查引用 | 206.3688／208.3789 | 13.6695／14.2426 | 51.8026／53.3716 |
| 并发 hover 分派等待 | 766.7521／787.3687 | 0.0275／0.0349 | 0.0327／0.0391 |

最终五轮分别精确匹配 8 个实现和 15 个引用。引用相比旧版和阶段 2 的 14 个结果新增 `api/api.go` 的 `value.Probe(1)`，零起点 UTF-16 `7:49–7:54`。仅调整脚本的结果断言和报告，计时条件与请求参数一致。五轮包索引查找各 38 次、线性回退和引用热路径全文指纹重算各 0 次、实现热点大声明各生产 1 次、同位置双请求各匹配 1 轮，hover 均先于实现响应。实现、引用声明缓存命中分别为 1 和 639 次，整个会话各发生 3 次大声明共享缓存拒收，旧版为 408 次。

实现 P95 相对旧版约快 130 倍，扩展引用约快 3.9 倍。扩展引用的 P95 高于阶段 2 的直接引用，契约发现的声明装载为 32.765–35.327 ms，候选范围由 2 包／641 文件变为 3 包／642 文件。阶段 2 与最终引用的结果集合不同，扩展路径的观测耗时也高于旧版 P95 十分之一的 20.8379 ms。现场性能验收保留待测。原始回放为 `%TEMP%/rs-gopls-stage4/large-package-final.json`。

**运行中 GoLand。** 通过指定安装的 `goland64.exe ideScript` 运行只读状态脚本。原进程 PID `30100` 同处 Windows 会话 1，探测前后主窗口句柄均为 `0`、标题为空。启动器退出 `0`，3,547.5289 ms 内由新进程 PID `1852` 执行脚本。脚本报告 `GO-263.7307.354`、`headless=false`、已打开项目数 `0`，stderr 为空。现有进程保持原状，本轮未采集实时 GoLand 导航样本。证据位于 `%TEMP%/rs-gopls-stage4-goland-20261129-122928/probe.json`。

**合成 A/B/C 补充回放。** 同一 Release 与 Go `1.27.4 windows/amd64`，A／B 互不导入，C 只导入 A。B 的 `T` 只通过指针方法集满足 `I`，夹具另含值接收者、异签名、部分契约和兄弟实现。`go test ./...` 通过。每个功能单独启动五个会话，测试 postings 就绪后首次查询，再每会话预热五次及重复十次。编辑组修改 A 的未保存接口，新增 `Extra()` 必需方法并移动行号，确认结果更新。持久 Stub 关闭，进程内缓存启用。计时从发送导航请求前到完整 LSP 响应到达，排除核对、编辑通知发送和界面操作。五轮新查询、五十轮重复和五轮编辑后查询按功能分别统计。

| A/B/C 样本 P50／P95（ms） | 首查 n=5 | 重复 n=50 | 编辑后 n=5 |
| --- | ---: | ---: | ---: |
| 接口方法查实现 | 1.3088／1.4389 | 0.1496／0.2092 | 0.9319／1.5822 |
| 具体方法查扩展引用 | 2.9374／3.7116 | 0.66885／1.0951 | 1.3721／1.9663 |

120 组计时及 50 组预热均匹配完整 UTF-16 集合。编辑后实现由 2 个变为 1 个，引用由 9 条变为 B 中的 1 条直接调用。引用编辑前分别命中 A 5 条、B 1 条、C 3 条。夹具、报告和十份原始 JSONL 保存在 `%TEMP%/rs-gopls-stage4-goland-20261129-122928/synthetic-abc-go127/`。

### 独立审查补修，2026-11-29

- postings 或 probe 通道断开时唤醒事件循环，将同轮结果写回所有仍订阅的实现请求。普通实现查询发现磁盘凭据冲突后失效相应 postings、磁盘读取及结果缓存。回归注入辅助线程 panic、空通道断开和无 watcher 的磁盘编辑，检查两条合并请求均结束及后续查询重建成功。 [调度回归](../../src/scheduler/tests/foreground_navigation.rs#L565) · [候选回归](../../src/semantic/implementation/candidates/tests.rs#L131)
- 接口成员选择在首次匹配的深度合并重复路径，复合类型实参参与实例化身份计算。29 层泛型菱形回归对六类实参分别检查最多访问 59 个接口实例，最浅方法命中、结构体歧义和不同签名仍有测试。 [解析器回归](../../src/semantic/resolver.rs#L3710)
- 内嵌匿名接口的方法在实现查询中使用外层完整契约。回归排除只实现 `M` 而缺少 `N` 的 `OnlyM`，并覆盖块内嵌入和别名的声明处绑定、泛型方法接收者重命名及约束、`T.M(t)` 和 `U.M(u)` 签名帮助的显式接收者。 [实现回归](../../src/semantic/implementation/forward_tests.rs#L170) · [签名帮助回归](../../src/semantic/signature_help.rs#L814)
- 无关文件发生读取错误时，直接引用和候选扫描继续使用可读文件。部分包索引只在请求内使用，包含完整有序文件和读取凭据的快照才能跨请求复用。共享大声明投影最多保留 32 项、16 MiB，单项上限 8 MiB。读取凭据匹配且当前快照仍可取得原始字节时，复用声明投影。回归检查不可读文件、同一修订的复用、编辑后的失效及日志热点声明的准入。 [引用回归](../../src/semantic/references/tests.rs#L65) · [捕获修订回归](../../src/semantic/index.rs#L3266) · [准入回归](../../src/semantic/shared_disk.rs#L1950)

`cargo check -p rs-gopls --locked` 通过，墙钟 2.474 秒。全量 `cargo test -p rs-gopls --locked` 共 605 项，604 通过、0 失败、1 项既有忽略，墙钟 29.995 秒，含 9 项新增回归。中间一轮曾出现 CLI 持久 Stub 重建用例读取目标文件时遇到文件不存在，单测复跑及最终全量均通过。Release 构建通过，墙钟 36.630 秒，SHA-256 为 `55f61335e5a7044bd728cac127ae000c19d7a86cb22918d4282eb31d88f7f7c3`。同一二进制的 implementation/references stdio 检查 12/12 通过，耗时 15.051 秒。

LocalChat `532228d3d36bd9f0fffb4bda35c180485b2eadd6` 在 Go `1.27.4 windows/amd64`、`GOTOOLCHAIN=local` 下复跑 GoLand 历史语料。实现及超类型 20/20 样本匹配（91 个实现、10 个超类型落点），引用 34/34 组匹配（不含声明 111 条、含声明 128 条），均无缺失、多余、重复。两项检查分别耗时 2.567 秒和 1.985 秒。原始输出位于 `%TEMP%/rs-gopls-review-followup/`。

**640 文件复测。** Go `1.24.3 windows/amd64`、同一夹具与日志模式、禁用持久 Stub。两版分别串行运行五个独立会话，保持测试 postings 就绪后的实现、首次引用、同位置并发实现及 20 ms 后 hover 的请求顺序。每会话在原序列后追加十次相同引用。首次引用发生在首次实现之后，进程内仍保留已加载的索引和源码。P50 取中位数，P95 取最近秩。

| 指标 P50／P95（ms） | 旧版 `61cf539` | 补修 Release |
| --- | ---: | ---: |
| 接口方法查实现，n=5 | 9,810.5370／9,830.8849 | 66.3251／70.3064 |
| 首次具体方法查引用，n=5 | 199.9656／202.2077 | 21.3851／23.7984 |
| 重复具体方法查引用，n=50 | 196.3335／203.2335 | 10.20945／12.6824 |
| hover 分派等待，n=5 | 777.5942／788.3962 | 0.0378／0.0603 |

两版每轮均精确命中 8 个实现，旧版引用 14 条，补修版 15 条。额外契约调用为 `api/api.go` 零起点 UTF-16 `7:49–7:54`。补修版每轮同位置请求匹配 1 次（旧版 2 次），两个请求在 1.25–1.87 ms 内返回，早于 20 ms 的 hover 发送点。测试通过暂停 worker 核验实际重叠时 hover 和剩余请求仍可完成。包内线性回退、实现声明元数据验证及引用全文指纹重算均为 0。实现／引用声明缓存命中由 86,248／8,309 降为 1／639，每会话超限拒收由 408 降为 1。

定位约 33 ms 的声明装载时，首次契约发现已复用两个包级索引，仍因 `zz_hot.go` 的 4 MiB 总重量上限而重新生产一份声明。共享投影生效后，五轮契约发现每轮复用两个包索引和一份大声明投影，包索引重建与大声明生产各为 0，声明装载降至 20–32 µs。首次引用 P95 由阶段 4 的 53.3716 ms 降至 23.7984 ms，仍高于阶段 1 的十分之一目标 20.8379 ms。本轮首次引用的校验阶段为 6.1305–13.1405 ms。重复引用 P95 为 12.6824 ms。两版原始报告为 `%TEMP%/rs-gopls-review-followup/old-isolated-repeat.json` 和 `final-repeat.json`。 `git diff --check` 通过。

### 独立复审补修，2026-11-29

- 清理冲突的 postings 时推进实现专用修订号。调度合并和 worker 结果发布都核对该修订。回归让两条在途请求持有同一份旧 postings，确认首条检测到磁盘冲突后，已排队的旧结果也无法发布，同坐标可以重新查询。 [worker 回归](../../src/semantic/implementation/worker/tests.rs#L11)
- 迭代生成完整的实例化类型键，并在接口方法集收集时按解析后的实例去重。回归核对 33 层切片实参的直接嵌入、别名嵌入均能定位方法，以及 29 层泛型菱形的接口类型入口和方法入口均返回正确实现。 [选择器回归](../../src/semantic/resolver.rs#L3700) · [实现回归](../../src/semantic/implementation/forward_tests.rs#L907)
- 块内类型别名在声明处绑定，传给实现查询的签名归一化。回归覆盖局部 `Arg = int` 遮蔽包级 `Arg`、复合别名与返回值、以及局部具名类型的独立身份。 [别名回归](../../src/semantic/implementation/forward_tests.rs#L277)
- 候选读取失败后仍返回本次可确认的实现及接口契约。读过不完整候选集的查询跳过跨请求结果缓存。回归模拟候选文件无需 watcher 通知恢复可读，第二次实现和引用查询均补回结果。 [实现回归](../../src/semantic/implementation/error_tests.rs#L48) · [引用回归](../../src/semantic/references/tests.rs#L65)

`cargo check -p rs-gopls --locked` 通过，墙钟 2.141 秒。最终 `cargo test -p rs-gopls --locked` 共 610 项，609 通过、0 失败、1 项既有忽略，墙钟 17.128 秒。`cargo build --release --locked` 通过，墙钟 36.059 秒。Release SHA-256 为 `bbbc0209cdfbcb7ebf07981e1f8739373756c1e3dfef6029aaf555881c31b21f`。用该二进制执行 `python -B tools/check_workspace_updates.py target/release/rs-gopls.exe --module implementation --module references`，12/12 项通过，墙钟 15.787 秒。`git diff --check` 通过。验证日志位于 `%TEMP%/rs-gopls-interface-final/`。

2026-11-29 用户初步实测通过并确认提交代码

### 遗留项

- 带类型集的接口约束（例如 `interface { ~int; M() }`）仍需在跨包接口发现中核验类型项。
- 跨包接口引用发现尚未展开嵌入预声明 `error` 引入的契约。
- 多 workspace root 经 `replace` 共享同一物理文件时，`incomingCalls` 调用方的构建组归属仍需专项覆盖。

### 验收阻塞与恢复条件

14 项验收已勾选，现场工作区性能复测和运行中 GoLand 对拍两项待验证。当前本机 GoLand `GO-263.7307.354` 的 PID `30100` 主窗口句柄为 `0`，标题为空。阶段 4 的 `ideScript` 探测由另启进程执行，报告已打开项目数为 `0`，无法采集目标项目已完成索引后的实时导航样本。用户现场工作区的同条件复测也待执行。 [GoLand 探测记录](C:/Users/rick/AppData/Local/Temp/rs-gopls-stage4-goland-20261129-122928/probe.json)

在 GoLand 打开目标项目并完成索引后，重跑实时对拍脚本。用同一发布版在用户现场工作区复测实现与跨包引用，核对剩余两项验收的结果集合、UTF-16 范围和性能。两项验证通过后勾选验收、填写完成日期，并将计划标记为「已完成」。
