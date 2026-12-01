# Go 代码补全性能优化

| 项目 | 内容 |
| --- | --- |
| 状态 | 进行中 |
| 创建日期 | 2026-12-01 |
| 用户确认 | 已确认（2026-12-01：批准开工；确认引入 GoLand 式候选上限与 isIncomplete，并同意大声明池先测后定预算） |
| 更新日期 | 2026-12-01 |
| 完成日期 | 待填写 |

## 目标与范围

降低 Zed 连续输入时 Go 补全的首响应时间和长尾。保留当前修订的有序候选、UTF-16 替换范围、自动导入编辑及可解析的详情和文档。覆盖点号成员、同包、已导入包、未导入的工作区及 SDK 符号，以及大声明和不完整语法。P0、P1 沿用完整 `CompletionResponse::Array`。P2 使用对标 GoLand 的 1,000 项候选预算，先保留全部本地、同包与已导入候选，未导入自动导入候选只使用剩余额度。确有可交付项被省略时返回 `CompletionList { isIncomplete: true, items }`。 [补全冷首查计划](2026-11-26-go-completion-cold-latency.md#变更边界与非目标)

### 现场基线

`C:\Users\rick\Downloads\rs.jsonl.txt` 含 2 个 Release 会话、34,602 行、265 次 `textDocument/completion`。构建提交 `4548f502219c89680fa74b756ab2f6727da341f9`，日志 SHA-256 为 `2658c65457718c8eef36ea901f8a11c143d358803d7dd12aefb681e4c21277c1`。源码行号按 `f5a617b` 核对，相关路径与日志构建行为一致。按 `rpc_done.total_ms` 最近秩统计，P50/P90/P95/P99/Max 为 **138.8 / 666.6 / 1,149.6 / 3,725.2 / 6,035.5 ms**，超过 200 ms 有 96 次（36.2%），超过 1 s 有 18 次。150/265（56.6%）在连续编辑后以 `-32801 ContentModified` 结束，对应 worker 已花费 58.03 / 84.59 s（68.6%）。`worker_queue_ms` 最大 0.065 ms，`rank`、`render`、`encode` 最大分别为 1.36、7.92、6.22 ms。长尾主要落在 worker 内的语义计算及其共享产物等待。

1. **整文件展示生产与驻留退化。** 全服务 29 条 `cache_summary` 的 141 个慢 flight 样本中，`presentation/source` 有 136 个，占样本耗时 99.3%，单次最长 1,101.7 ms。9,041 次生产对应 8,852 次 parse 阶段记录（97.9%）。1,024 项／32 MiB 展示池发生 2,428 次字节预算驱逐，按查找计数命中率为 74.14%。有共享磁盘统计的 260 次补全中，生产数与 RPC 耗时 Pearson r = 0.745。零生产组 P50／Max 为 37.2／216.1 ms，生产超过 100 次组为 1,496.9／6,035.5 ms。S2 #531、S1 #2749 耗时约 6.04、5.05 s，分别发起 233、190 次生产且零命中。紧随其后的同文档同一行 S2 #544、S1 #2772 均返回 20 项、发起 20 次生产且零命中。源码确认请求内缺少展示 memo，旧全局 disk generation 的热正文和无凭据扫描文本均可能在声明命中时跳过展示入池。现场聚合缺少逐 flight 文件身份和准入原因，四条请求的具体分支待 P0 归因。跨文件候选只取五项轻量展示信息，生产者却构造含文档、hover 签名和符号投影的整份文件。SDK 冷导出缓存还会在前缀筛选前格式化整文件导出。
2. **大声明拒收。** `large_declarations.oversized_reject` 有 28,142 次，相当于全服务 31,178 次声明生产请求计数的 90.3%。热点条目计重为 26.82、9.52、7.54、6.26 MB，混合了源文本容量、`FileIndex` 和诊断 outline 等。单对象在一窗口有 1,828 次拒收的实例，全服务合计峰值为每窗 5,535 次。拒收后本次结果仍可交付，下次查询可能再次水化 Stub、提取声明或解析。依赖这些声明的 `same_package` P95／Max 为 360／985 ms，`type_classification` 为 307.5／557 ms。S2 的同一个汇总窗采到 26.82 MB 拒收样本 `flight_id=9878` 和 #436 的 1,101.7 ms 展示 flight `9879`，两者尚无可核对的共同文件键。
3. **未导入搜索与成员展开。** 18 次超过 1 s 的补全中，14 次最长阶段是 `candidate_expansion`（P95 1,463 ms，Max 2,813 ms），单次最多返回 1,325 项。冷预筛单次 `disk_reads` 最高 2,466，`prefilter_batch` Max 328 ms，`plan_batch` P95 164.5 ms。当前按包和文件预筛，SDK 每包只缓存最近一个 matcher。排序前，匹配类型可跨包追查别名及底层类型链，选择器先枚举可见成员再按前缀匹配。批次限制约束并行读入与文本驻留，搜索仍会处理完整范围。
4. **编辑期失效与 postings 重建。** 全服务收到 355 次 postings 失效，350 次距前一条 `didChange` 在 5 ms 内。356 次全图构表覆盖约 5,221 文件／568 包，构表 P50 37.1 ms、Max 50.3 ms，累计 13.5 s。含语法错误的 overlay 无法通过 `InterfaceSpellings::for_overlay` 等价判断，已发布的全局表可随之失效；后台构表与补全可同时使用 CPU，共享读取和主循环失效另有成本。当前数据可证明重建频率与并发机会，补全受其影响的时长待同负载复测。全局 sources 代际还会让无关编辑取消补全，批量快照安装和部分收尾校验只在外层检查取消。

核查原日志第 16,017、25,363 行的长尾 worker，第 16,144、25,459 行的后继 worker，第 24,922 行的 #436 和拒收样本，以及第 6,902、8,116 行的拒收窗口。慢 flight 口径为每窗最多 16 条、耗时至少 20 ms，样本耗时含可能重叠的墙钟时间。

### 已确认的变更边界

- P2 对超宽候选集采用 1,000 项预算。只有实际截断或提前停止展开时标记 `isIncomplete: true`，后续前缀收窄时重新查询。新增宽前缀与重触发样本，单列截断样本的对拍口径。
- P1 先量化四个热点修订的核心索引、outline 与正文占用，再定无源码轻量声明池的总预算和单项上限。同机峰值工作集控制在基线 A/A 波动之内，容差上限 5%。

## 验收标准

- [x] **P0 缓存正确性。** 固定同一文件修订，分别重放旧全局代际的热正文、无凭据扫描、带摘要扫描及正常 overlay。在同一次请求从一个文件取 20 个及 233 个成员时，每文件修订最多生产一次成功投影，重复生产为 0。可安全跨请求驻留的路径暖复查新增生产为 0。替换文件、同长恢复 mtime、watcher 或代际变更、语法修复与并发取消时，只能交付当前证明对应的内容。日志可按请求、对象哈希和入池结果区分上述分支。
- [x] **P1-A 补全展示。** 跨文件同包、选择器、工作区导入和 SDK 首响应的整文件展示生产为 0。按客户端能力验证 kind、签名、弃用、文档、snippet 和导入编辑，覆盖 v4 Stub 往返、坏数据拒绝及 v3 miss 重建。
- [x] **P1 展示与大声明。** 首次补全的候选展开整文件展示生产为 0，选中项文档和 hover 按需读取。新版、旧版能力组合及未打开文件的候选 kind、详情、标签、snippet、弃用、文档和附加编辑逐项一致。四档合成热点核心稳定驻留，交错补全与 Stage 2 回归确认无重复核心生产、超限拒收为 0，诊断范围和声明语义一致。覆盖编辑层切换与关闭、保存、重命名，以及同长改写并恢复 mtime 后的修订交付。
- [x] **P2-A 导出名与成员前置筛选。** 可验证摘要免去未命中文件的正文加载，连续输入仅在匹配语义和来源证明允许时复用。类型分类、selector 同层歧义、遮蔽与泛型行为通过定向回归。v5 摘要独立解码，v4 miss 后重建通过。
- [x] **P2-B 候选预算与响应契约。** 覆盖 999、1,000、1,001 项及受保护项超过 1,000 的场景。按去重且编辑有效的交付口径计算剩余额度，在未导入候选物化前裁剪，探测到首个可交付省略项才返回不完整列表。验证收窄前缀找回省略项、取消竞态与对拍工具。
- [ ] **P2 现场可见性与读盘。** 在同样本、同冷启动边界下，历史 2,466-read 锚点的首次查询及其前缀序列，正文读取相对同口径基线减少至少 90%，单次最高不超过 250。预热或索引构建的读盘另记，并同时报告从启动到首个正确结果的总读盘和耗时。别名、泛型、测试包、vendor、嵌入成员遮蔽及歧义和未保存源码通过对拍。
- [x] **P3 postings 时序。** 合成连续输入且无 implementation 请求时，正文临时语法错误期间全图 postings 构建为 0，修复并停顿后按当前修订最多发布 1 次。编辑期间显式 implementation 结果与当前修订的精确查找一致。
- [x] **P3 补全发布。** 无关文件编辑后，有完整依赖证明的在途补全正常交付。已读文件或负查找范围改变后返回 `-32801`。显式取消仍为 `-32800`，每个请求只回包一次。
- [x] **P3 收尾取消。** 在快照安装、扫描验证和导入编辑构造期间取消请求，下一次请求能正常完成并使用有效缓存。
- [x] **Release 构建与工作区回归。** 锁定依赖构建通过，固定二进制 SHA-256。工作区补全与实现更新检查、Python 工具回归及合成语料首查均通过。
- [x] **固定压力用例。** 四档大文件、233／20 成员、诊断交错、宽前缀收窄、连续坏语法和显式取消通过 Release 校验。四档大声明核心拒收和整文件补全展示生产均为 0。
- [x] **合成端到端正确性复验。** 126 项首查校验和 4,032 个计时样本通过，`-32801` 为 0。合成语料的延迟门槛单独验收。
- [x] **SDK 暖查尾延迟复验。** 合成暖查 1,740 个共同样本 P95 为 5.639 ms。LocalChat 固定回放暖查 44 项 RPC P95 为 15.138 ms，低于 41.5 ms 门槛。LocalChat 88 次补全未触发 SDK 目录快照复核。首查读盘仍按现场读盘项单独验收。
- [ ] **P3 现场吞吐。** 真实混合回放中全图构表次数相对同口径基线减少至少 90%，过期补全消耗的 worker 时间减少至少 80%。
- [ ] **端到端延迟。** 拟定验收门槛为同项目同编辑节奏混合回放的 `rpc_done.total_ms` P50 ≤50 ms、P95 ≤200 ms、Max ≤500 ms。报告成功、过期和显式取消各自的样本数及分位数，并保留全样本统计。对 #531／#2749 和 #544／#2772 等锚点重放同等语义场景，核对候选、展示生产和 parse 计数。启动至第一次正确结果单列。
- [ ] **GoLand 对拍。** Release 通过 `check_goland_completion.py` 的合成和真实项目两套语料，保留既有差异分类。未截断样本中，基线版和候选版完整候选、顺序、UTF-16 范围、resolve 和应用编辑后的文本一致。截断样本单列，核对结果上限、有效候选、确定性及收窄后的完整结果。实跑 GoLand `GO-263.7307.354`，每档对结果一致的共同样本报告 P50／P95、样本数与缓存状态，结果范围和行为差异单列。
- [ ] **内存。** 固定项目、查询数、编辑序列和冷暖缓存，记录 rs-gopls 主进程及进程树的峰值 RSS／工作集，并记录主进程 PrivateUsage 与核心声明和展示池驻留。候选峰值落在基线 A/A 波动范围内，容差上限 5%。关闭文件后复测驻留回落，轻量声明池实测不超过经确认的字节预算。

## 实现依据

### GoLand 安装包证据

本机安装为 GoLand `2026.3.0.1`，`build.txt` 为 `GO-263.7307.354`。核心 `plugins/go-plugin/lib/modules/intellij.go.impl.jar` 的 SHA-256 为 `2a13f1a753d5e15db70c5758e17db1dc28cc790e1d329e574d8b6a078d636784`。同时核对 `plugins/go-plugin/lib/go-plugin.jar` 的插件描述、`lib/intellij.platform.lang.impl.jar`、`lib/intellij.platform.analysis.impl.jar`、`lib/intellij.platform.indexing.impl.jar` 与 `lib/util-8.jar`。以下为安装包的类与资源，运行时结果和耗时按后述现场对拍采集。 [Track A 产物证据](2026-11-26-go-completion-context.md#rea-产物证据) · [既有 GoLand 补全基线](../goland-completion-baseline.md)

| 处理边界 | 可复核的类和方法 | 对本计划的依据 |
| --- | --- | --- |
| 声明 Stub 与失效 | Go 插件 `GoFileElementType`、`GoLightStubBuilder#skipChildProcessingWhenBuildingStubs`、`GoFile#getFunctionsMap`、`#getMethods`、`#getTypesMap`。语言平台 `PerFileElementTypeStubModificationTracker#preciseCheck` 及索引平台 `StubCumulativeInputDiffBuilder#differentiate`。 | 构建 Stub 时跳过函数体遍历，按文件聚合声明；比较 Stub 变化后推进跟踪。Rust 分开正文、核心声明、诊断投影和索引失效，并独立校验当前修订。 [既有失效证据](2026-11-30-phase1-memory-optimization.md#实现依据) |
| 跨包符号查找 | Go 插件 `GoAutoImportCompletionContributor#collectAndSortAllPublicProductionNames` 先枚举和筛选 `GoAllPublicNamesIndex.ALL_PUBLIC_NAMES`（`go.all.name`）的键，再查匹配声明。该贡献者及分析平台 `BaseCompletionLookupArranger` 都读取 `lib/util-8.jar!/misc/registry.properties:969` 的 `ide.completion.variant.limit=1000`，写入 `myLimit`。贡献者在名称收集排序后按展开计数提前退出。平台 `trimToHalfLimit` 达阈值时优先保留高优先级、前缀和冻结项，再按需填充至半限，并在实际裁剪时标记溢出。 | Rust 先筛名字再查声明。P2 的 LSP 预算以发行版默认值为参照，实际截断以 `isIncomplete` 明确告知客户端。 [索引及作用域证据](2026-11-26-go-completion-cold-latency.md#goland-安装包与索引证据) |
| 接收者与前缀 | Go 插件 `GoPsiImplUtil#calcMethods` 通过 `GoMethodIndex#find` 查询接收者方法。`GoReferenceCompletionScopeProcessor#createLookupElement` 先走 `PrefixMatcher.prefixMatches`，再做候选的类型兼容等工作。 | Rust 可先对名称判负，再展开匹配成员的类型和展示。嵌入层级、遮蔽和歧义仍需要相同的语义结果。 [类型及前缀证据](2026-11-28-perf-diagnostics-completion-watcher.md#goland-安装包依据) |
| 展示、文档与导入 | `intellij.platform.lang.impl.jar` 的 `LookupCellRenderer#scheduleVisibleItemsExpensiveRendering` 调度可见项展示，`AsyncRendering#computeExpensivePresentation` 计算重展示。`DocumentationManager#autoShowDocumentationOnItemChange` 在选项变化时触发文档，Go 插件 `GoAutoImportInsertHandler#autoImport` 在接受候选后应用导入。 | Rust 用紧凑元数据组装首响应，按客户端能力处理文档和编辑的延迟交付。LSP 客户端能力及既有编辑范围仍是验收依据。 [GoLand 采集口径](../goland-completion-baseline.md#索引就绪后的延迟) |

### Rust 源码依据与取舍

| 阶段 | 源码与取舍 |
| --- | --- |
| P0 | `IndexReader::presentation_source` 复用 `PreparedDeclarations.text` 和票据，`CompletionRead` 只保留声明／语法和类型 memo。共享池中 `presentation_key` 对无凭据扫描返回空键，`presentation_job` 对非捕获旧全局代际跳过插入；`validates_read` 则可接受仍受证明的同一热正文。准入统一依据当前可验证的文件身份、正文和路径失效。保留同长改写、目录身份与 USN 的收尾复核，弱凭据走现有保守路径。 [index.rs](../../src/semantic/index.rs#L3254-L3333) · [CompletionRead](../../src/semantic/index.rs#L1067-L1117) · [presentation.rs](../../src/semantic/shared_disk/presentation.rs#L21-L112) · [presentation_job](../../src/semantic/shared_disk/presentation.rs#L299-L316) · [shared_disk.rs](../../src/semantic/shared_disk.rs#L1874-L2004) · [current_observation](../../src/semantic/shared_disk.rs#L2092-L2110) · [profile.rs](../../src/semantic/completion/profile.rs#L34-L69) |
| P1 | `resolved_candidate` 取 kind 覆盖、detail、label 后缀、deprecated 和参数存在性。语义签名可供部分字段使用，源参数分组、命名结果、类型拼写和弃用注释需单独保留。`ImportCache::exports` 当前冷路径先做整文件展示。`render::response` 按能力传候选或延迟属性，保留不支持 resolve 的客户端及无版本文档的首响应。声明缓存按正文容量和声明权重共同准入，改用经核验的无正文轻量驻留，并按需加载诊断 outline、正文或展示。 [candidates.rs](../../src/semantic/completion/candidates.rs#L1006-L1062) · [imports.rs](../../src/semantic/completion/imports.rs#L337-L415) · [render.rs](../../src/semantic/completion/render.rs#L243-L303) · [resolve](../../src/semantic/completion/mod.rs#L298-L419) · [parsing.rs](../../src/semantic/shared_disk/parsing.rs#L561-L608) · [持久声明格式](../../src/semantic/shared_disk/persistent/codec/declarations.rs#L16-L58) |
| P2 | `Search::enqueue`、`plan_batch` 和 `consume_file` 扫描目录、文件并展开匹配。`type_presentation` 在排名前沿类型链查询，`selector` 在枚举成员后匹配。摘要绑定实际构建视图和源证明，保留折叠大小写、驼峰、子串及限定名匹配。不能证明完整的摘要回退现有查找。只裁去确定不能匹配的名称，保留最浅层遮蔽、同层歧义及泛型替换。 [imports.rs](../../src/semantic/completion/imports.rs#L1082-L1399) · [candidates.rs](../../src/semantic/completion/candidates.rs#L643-L665) · [类型分类](../../src/semantic/completion/candidates.rs#L1157-L1193) · [ranking.rs](../../src/semantic/completion/ranking.rs#L19-L121) |
| P3 | 改动触发 `Engine::edit` 的声明与拼写判断，`InterfaceSources::invalidate_with` 撤销全局表后，`advance_idle` 再提交全图构建。补全 `CompletionStamp` 统一检查 workspace、图、sources、disk 和原文修订。延迟重建时只复用仍有凭据的磁盘素材，显式实现查询核对编辑覆盖层并使用当前结果。补全发布复核实际依赖及影响结果的负查找范围，依赖不明时保留保守失效。 [semantic.rs](../../src/semantic.rs#L470-L533) · [implementation/candidates.rs](../../src/semantic/implementation/candidates.rs#L99-L160) · [后台重建](../../src/semantic/implementation/candidates.rs#L322-L414) · [worker.rs](../../src/semantic/completion/worker.rs#L22-L49) · [取消与收尾](../../src/semantic/completion/worker.rs#L339-L403) |

## 实施步骤

1. **P0 · 止住重复生产并补齐证据。** 用户确认后记录结论，将计划改为「进行中」，冻结二进制、源版本和现场复放。对旧代际热正文用当前路径及文本证明安全准入；对无凭据扫描先绑定本请求的精确文本复用，在校验成功时生成可跨请求复用的证明。新增按精确源修订、限条数和字节的 `CompletionRead` 展示 memo。慢 flight 带会话内对象哈希，缓存汇总记录命中、跳过入池原因和超限，区分文本缺证、旧代际、过期 overlay、超限及逐出。重放四个慢／后继请求验证归因。
2. **P1 · 分离轻量候选与重展示，治理大声明。** 在声明索引和版本化持久 Stub 保存生成五项展示字段所需的紧凑信息，覆盖函数／方法参数、常量及弃用标志。候选循环复用轻量元数据，SDK 导出先匹配名字再格式化命中项。整文件 `SharedPresentation` 退出补全首响应，在 resolve、hover 按需使用。客户端要求首响应文档时，对命中项按 range 从同修订源码提取并复用。自动导入保持首响应有效性检查和选中后编辑。将正文与诊断 outline 从核心声明准入拆开，用可靠修订键驻留超大只读文件的核心投影，按需载入正文和诊断材料。补齐读取旧格式的回退与新旧 Stub 对拍。
3. **P2 · 跨包摘要、前置筛选与候选预算。** 用 `FileIndex`／持久 Stub 建工作区和 SDK 的内存导出名摘要，支持按前缀收窄复用并改进 SDK matcher 缓存。预存结构体、接口和类型参数数目等基础分类，跨请求复用经证明一致的类型分类，只有确实需追查时才跟踪别名或命名底层链。在成员展开前过滤名称，同时保留浅层遮蔽和同层歧义信息。先收齐受保护候选，再用 1,000 项总预算的剩余额度展开自动导入候选。实际省略可交付项才返回 `CompletionList { isIncomplete: true, items }`，其余返回完整数组。更新对拍和计时脚本，覆盖候选超限、前缀收窄和重触发。验证图、构建标签、测试视图、导出名新增删除和 watcher 变化。
4. **P3 · 合并编辑期后台工作。** 对只影响编辑中 overlay 的 postings 工作防抖，函数体临时语法错误时保留可校验的磁盘素材骨架并标记覆盖层待更新。停顿后以最新修订合并重建，implementation 查询到达时优先验证并推进，覆盖持续编辑下的进展。收窄 `CompletionStamp` 的全局 sources 检查范围并在发布前复核实际依赖。为快照安装、循环收尾和扫描验证补齐可用的 `CancelToken` 检查点，保持过期和显式取消区分。最后执行全量回归、混合复放与 GoLand 对照，回填本计划。

## 验证计划

### 编译与回归

按仓库配置复用 Cargo 产物目录、toolchain、profile、features 与 target。以下命令在确认后执行。每阶段增加与验收项对应的定向回归，覆盖同文件重复生产、无证明扫描、热正文跨代、缓存淘汰、Stub 迁移、客户端能力矩阵、前缀／别名／遮蔽、postings 防抖与取消竞态。

```powershell
cargo check -p rs-gopls --locked
cargo test -p rs-gopls --locked semantic::completion
cargo test -p rs-gopls --locked semantic::shared_disk
cargo test -p rs-gopls --locked scheduler::tests::completion_worker
cargo test -p rs-gopls --locked semantic::implementation
cargo test -p rs-gopls --locked --test cli_telemetry
cargo test -p rs-gopls --locked
cargo build -p rs-gopls --release --locked
```

用配置的 Cargo 产物目录中的发布版设定 `$server`，按两套语料分别设置 `$workspace`、`$fixture`、`$goLandBench`。基线和候选各执行一次完整校验与分轮性能对照。

```powershell
python -B .\tools\check_workspace_updates.py $server --module completion --module implementation
python -B .\tools\check_goland_completion.py $server --workspace $workspace --fixture $fixture
python -B .\tools\compare_completion.py $server --workspace $workspace --fixture $fixture --goland-bench $goLandBench
```

### 现场项目与 GoLand 对照

- 冻结现场项目修订、Go SDK、GOOS／GOARCH、构建标签、测试视图、搜索范围、初始缓存、打开文件和连续编辑节奏。现场 JSONL 建立只读历史基线。对可还原锚点以同项目源码快照和同一编辑／请求序列复放，日志脱敏导致无法还原的样本标注后另用等价夹具覆盖。记录基线与候选提交、二进制 SHA-256、日志模式和各轮样本。交错至少五对独立会话，纳入 #531／#2749、#544／#2772、#436、大声明对象与广前缀样本。分别跑关闭遥测的性能轮和启用遥测的归因轮。
- 每轮报告补全 RPC P50/P90/P95/P99/Max、>200 ms 和 >1 s 次数、各终态数量、过期任务 worker 时间。归因轮记录展示 lookup、producer、parse、memo、准入结果，大声明超限的次数和权重组成，`disk_reads` 与预热读取、分阶段耗时、postings 失效／构建／发布和取消退出延迟。按同样采样间隔记录主进程与进程树 RSS／工作集、主进程 PrivateUsage，分别报告启动、交互峰值和关闭文件后稳态。
- 按 [导航性能对照](../PLANS.md#导航性能对照) 在同主机运行 GoLand `GO-263.7307.354`，进入 Smart Mode 后按 [补全采集与重放](../goland-completion-baseline.md#重放) 执行 BASIC 补全。复用合成与已固定修订的真实项目语料，加入可重放慢样本。分别测索引就绪后的首查、重复查询和未保存编辑后的查询，各稳定档每例至少 30 个有效计时；启动至首个正确结果与 resolve 单列。GoLand 从触发补全到排序后候选采集完成，注明呈现是否计入；rs-gopls 从 stdio 发出到完整响应解码。逐次核对完整候选、顺序、UTF-16 范围和接受后的编辑文本，仅对结果一致的样本比较 P50/P95，其他差异连同搜索范围和原因保留。

## 完成记录

- 2026-12-01 创建计划，记录现场日志、Rust 源码、GoLand 安装包证据和验收目标。
- 2026-12-01 用户批准开工，确认 P2 的 1,000 项预算与 `isIncomplete` 契约，确认 P1 在 5% 峰值工作集红线内先测后定缓存预算。本轮交付 P0。
- 2026-12-01 完成 P0。旧代际热正文入池和暖命中均校验文件内容或 USN 证明及路径失效。无凭据扫描可通过实际字节补齐证明，无法取得共享键时在请求内保存精确投影。请求 memo 上限 16 个文件／64 MiB，同时计入保留的磁盘正文。冻结批次继续使用本批精确字节，已观察到的目标路径失效可终止补全。慢展示 flight 的 `object` 可与声明拒收关联，`cache_summary.counts.presentation` 增加 admission 和 memo 分组。 [展示准入](../../src/semantic/shared_disk/presentation.rs#L137-L225) · [请求 memo](../../src/semantic/index.rs#L1090-L1241) · [计数](../../src/telemetry/cache.rs#L291-L320)
- `cargo check -p rs-gopls --locked` 通过。按 `cargo test -p rs-gopls --locked` 定向执行，`semantic::shared_disk` 89 项、`semantic::completion` 54 项、`scheduler::tests::completion_worker` 3 项、`telemetry::tests` 7 项、`--test cli_telemetry` 1 项均通过。全包复查为 670 项单元测试通过、1 项既有忽略，6 项集成测试通过，失败为 0。20／233 成员夹具在每次访问间清空共享展示池，仍分别只生产一次。旧代际暖复查、同长改写恢复 mtime、无证明扫描退回请求 memo、overlay 修订与日志脱敏均通过回归。 [补全回归](../../src/semantic/completion/tests.rs#L1950-L2001) · [展示缓存回归](../../src/semantic/shared_disk/presentation.rs#L1202-L1349)
- 现场四个请求的输入序列复放、P50／P95／Max 及峰值工作集仍待端到端验收。P0 的验证可能在每请求首次访问旧代际热正文或无凭据扫描时重读文件。P1 仍需将整文件展示生产移出候选展开，并量化真实混合负载下的峰值工作集。
- 2026-12-01 用户确认单独实现并验证 P1-A，沿用本计划的 GoLand 安装包依据与原有补全契约。
- 2026-12-01 完成 P1-A。`FileIndex` 按 UTF-16 range 保存去重展示片段及 flags，权重纳入声明缓存。工作区候选查索引，SDK 先筛名字再物化候选，eager 文档对有效编辑按文件修订分组并逐命中 range 提取。Stub v4 验证字符串池、range 和分配预算，v3 冷 miss 自动重建。延迟 resolve、导入编辑和 hover 通过原有回归。[展示表](../../src/semantic/index/completion_metadata.rs) · [首响应回归](../../src/semantic/completion/tests.rs) · [Stub 迁移](../../src/semantic/shared_disk/parsing/tests.rs)
- `cargo check -p rs-gopls --locked` 通过。定向组通过 `semantic::completion` 55 项、`semantic::shared_disk` 92 项、`semantic::index` 16 项、`cli_telemetry` 1 项、`cli_stub_cache` 3 项。全包 675 项单测通过、1 项既有忽略，6 项集成通过，失败为 0。后续 P1-B 可直接把含展示表及其权重的 `FileIndex` 作为大声明核心，拆分正文与 outline 后再量化热点预算。
- 2026-12-01 用户确认单独实施 P1-B，保留 v4 持久格式并用四档合成热点核定无正文声明池预算。
- 2026-12-01 完成 P1-B。声明核心按路径、stamp 摘要和 SHA-256 验证，热命中只交付核心和票据。前台导航把验证提交到现有加载队列。诊断消费方独立缓存 outline 与包名称。v4 文件和包记录仍带完整诊断字段，必要时由后台写入构建。 [磁盘池](../../src/semantic/shared_disk.rs) · [诊断缓存](../../src/semantic/shared_disk/diagnostic_outlines.rs) · [交错请求与失效](../../src/semantic/completion/tests.rs)
- `cargo check -p rs-gopls --locked` 通过。定向回归通过补全 56 项、共享磁盘 95 项、诊断 60 项（1 项既有忽略）、索引 16 项、接收者布局与编码 2 项及 CLI 遥测 1 项。`cargo test -p rs-gopls --locked --quiet` 全包通过 680 项单测和 6 项集成测试，0 失败，1 项既有忽略。
- 2026-12-01 用户确认单独实施 P2-A，沿用现有完整候选协议，候选预算留给 P2-B。

### P1-B 预算实测

Windows x64 合成夹具使用分组生成的结构体、两层容器字段和方法，正文补足四个现场字节档。下表为缓存权重，单位 B。正文由 `TextCache` 独立管理，outline 由诊断按需构建。核心池实记包含修订证明和 LRU 键。

| 结构体数 | 正文容量 | outline | FileSymbols | 展示表 | FileIndex | 核心池实记 |
| ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| 248 | 8,716,642 | 787,594 | 12,937,873 | 1,362,646 | 14,300,929 | 14,329,243 |
| 86 | 5,376,635 | 273,244 | 4,462,699 | 472,618 | 4,935,727 | 4,943,767 |
| 64 | 2,609,510 | 203,394 | 3,336,937 | 351,750 | 3,689,097 | 3,696,939 |
| 54 | 945,502 | 171,644 | 2,794,315 | 296,810 | 3,091,535 | 3,096,151 |
| 合计 | 17,648,289 | 1,435,876 | 23,531,824 | 2,483,824 | 26,017,288 | 26,066,100 |

采用磁盘核心池 **12 项／48 MiB／单项 24 MiB**。四核心合计 24.86 MiB，记录 12 次热命中和 0 次超限拒收。清除正文与 AST 缓存后，正文弱引用均失效，四项仍返回 `text: None` 且各只生产一次。接收者参数由 `Vec` 改为无分配的空定长切片，x64 每个索引桶缩小 8 B，按夹具实际桶数合计约 469,504 B。诊断 outline 与包诊断名称分别限 16 MiB 和 8 MiB。后台写入仍生成完整 v4 诊断字段。真实混合负载的峰值工作集留在端到端验收。 [四热点与 v4 水化回归](../../src/semantic/shared_disk/large_core_tests.rs)

### P2-A 读盘验证

Windows NTFS 上用同一 32 文件工作区包、查询前缀和 SDK 禁用条件，对比无 Stub 与已写入 v5 Stub 的全新引擎。强证明轮断言候选完全一致。Go 正文读取从 **32 降至 1**，唯一一次是命中文件，预筛正文读取从 **32 降至 0**。Stub 写入在计量前完成，Stub 文件校验 I/O 单独于正文口径。接续前缀验证命中表复用、overlay 增删及构建文件集合变动。缺少强证明的文件走现有扫描回退。该合成结果未替代原日志 2,466-read 锚点的端到端复放。 [冷暖对照回归](../../src/semantic/completion/tests.rs)

- 2026-12-01 完成 P2-A。v5 File Stub 将导出名摘要放在独立 metadata 段，兼容回退仍通过版本 miss 触发。搜索保留原有文件顺序和可见性规则，在同一绑定、文件视图和有效证明下收窄命中集，SDK 的同代 watch 允许跳过已判负文件。类型分类使用实际命中声明的 `TypeDetails`，命名链继续走请求内解析缓存。selector 在克隆成员前滤名，保留全部嵌入分支及原遮蔽和歧义判定。仍返回完整候选数组。 [摘要](../../src/semantic/index/export_names.rs) · [搜索](../../src/semantic/completion/imports.rs) · [成员](../../src/semantic/resolver.rs)
- `cargo check -p rs-gopls --locked` 通过。定向组通过补全 60 项、成员枚举 10 项、共享磁盘 96 项、索引 16 项及 Stub 集成 3 项。`cargo test -p rs-gopls --locked --quiet` 全包通过 685 项单测、6 项集成测试，0 失败，1 项既有忽略。验证包含匹配器 1→2 字符 substring 切换、摘要改动、测试包变体、overlay、文件监听、v5 损坏元数据和 v4 重建。并行回归修正了 Windows 重用进程号时测试临时目录的重名问题。

### P2-B 候选预算验证

- 2026-12-01 用户确认单独实施 P2-B，按编辑有效且去重后的受保护项计算剩余额度。工作区和 SDK 先用导出名摘要确定匹配等级，再按包权重、导入路径和包内文件顺序展开。额度用尽后，确认首个额外可交付项即结束候选展开。前缀缩窄复用受来源证明约束的完整名称命中集。`Array` 和 `CompletionList` 使用同一个逐项可取消编码器。 [搜索](../../src/semantic/completion/imports.rs) · [响应](../../src/semantic/completion/render.rs) · [编码](../../src/semantic/completion/worker.rs)
- 合成 1,001 项夹具返回 1,000 项，物化次数恰为 1,000，文件展开只到入选文件和溢出探测文件。恰好 1,000 项、后续文件只有重复声明或无效导入编辑时返回完整数组。超过 1,000 项的本地、同包和已导入候选全部交付，`triggerKind: 3` 可找回前次省略项。Rust 回归覆盖候选展开及编码阶段的取消。 [补全回归](../../src/semantic/completion/tests.rs)
- 对拍脚本用 `completionBudget` 标记预期截断样本，检查受保护项、剩余额度、重复请求的确定性及收窄后的结果。计时脚本接受合法不完整预热响应，单列截断样本的分位数。现场日志锚点、固定真实项目与 GoLand 对拍留待最终统一验收。 [正确性对拍](../../tools/check_goland_completion.py) · [性能对照](../../tools/compare_completion.py)
- `cargo check -p rs-gopls --locked` 通过，补全定向测试 65 项通过。全包 `cargo test -p rs-gopls --locked --quiet` 通过 690 项单测与 6 项集成测试，0 失败，1 项既有忽略。两份对拍脚本通过 `py_compile`，Python 全套 43 项通过、9 项既有跳过、0 失败。

### P3 编辑期调度与取消验证

- `TypePostings` 按路径保留编辑修订和解析状态，合并待重探包，主循环在最后一次相关编辑后 400 ms 唤醒后台构建。临时语法错误保留磁盘素材，暂停后台构表。显式 implementation 推进当前修订，无法确认的 overlay 按不确定候选处理。层级查询可在 postings 不可用时使用精确扫描。 [postings](../../src/semantic/implementation/candidates.rs) · [空闲调度](../../src/main.rs)
- 补全发布检查目标文档、workspace、包图、磁盘代际，以及正向读取和负查找覆盖的文件、包与目录。用有界日志复核期间的 overlay 变化与 Pending → Parsed 转换。缺少依赖证明或历史覆盖时继续保守失效。 [依赖证明](../../src/semantic/completion/dependencies.rs) · [发布复核](../../src/scheduler/completion.rs)
- 快照安装、目录与文件复核、导入编辑、编码及结果交付增加取消检查。安装过程中取消后，下个请求从干净的 worker 缓存继续。扫描验证只取消本请求专属的等待与任务。 [补全 worker](../../src/semantic/completion/worker.rs) · [扫描复核](../../src/semantic/shared_disk/persistent.rs) · [导入编辑](../../src/semantic/actions/imports.rs)
- `cargo check -p rs-gopls --locked` 通过。定向前缀为 `cargo test -p rs-gopls --locked --quiet --bin rs-gopls`。`semantic::implementation` 66 项、`semantic::hierarchy` 14 项、`scheduler::tests::completion_worker` 4 项、`semantic::completion` 66 项、`semantic::actions` 47 项、`semantic::shared_disk` 97 项通过，失败为 0。 [postings 时序](../../src/semantic/implementation/candidates/tests.rs) · [补全并发与取消](../../src/scheduler/tests/completion_worker.rs) · [收尾与恢复](../../src/semantic/completion/worker.rs)
- `cargo test -p rs-gopls --locked --quiet` 全包通过 698 项单测和 6 项集成测试，0 失败，1 项既有忽略。显式 implementation 与关闭候选过滤后的当前修订精确查找结果一致。P3 现场吞吐仍待真实混合负载复放，计划保持进行中。

### 2026-12-01 最终 Release 验证

`cargo build -p rs-gopls --release --locked` 成功，1 分 14 秒，输出无编译警告。以 `cargo metadata --format-version 1 --no-deps --locked` 取得配置的产物目录，生成 `E:\Code\rs-gopls\target\release\rs-gopls.exe`（13,976,576 B），`rs-gopls.exe version` 为 `rs-gopls 0.1.0`。SHA-256 为 `84646480db301d2b44e4d6f9f0f51a2bab486e4ac6c7693275665cdeb9c257e0`。源码为 `f5a617b2af7bb74f2dd37e79a2929ed45a09713a` 上含 P0–P3 的工作树。Cargo／rustc 1.95.0，Windows 11 10.0.26300，AMD Ryzen 7 255（8 核／16 线程）。

合成项目使用 `tools/fixtures/completion`、`goland-completion.json`。真实项目使用干净的 `%TEMP%\rs-gopls-large-pb-opt-20261201\acceptance-phase3\localchat-worktree\server`，固定 LocalChat 提交 `532228d3d36bd9f0fffb4bda35c180485b2eadd6`，语料为 `tools/fixtures/completion/external-goland-completion.json`，初始打开 `internal/api/api.go`。GoLand 归档由 `GO-263.7307.354` 于 2026-11-26 采集。两份基准位于 `%TEMP%\rs-gopls-goland-baseline`。合成 `fixture-completion-bench.json` 的 SHA-256 为 `5b46b541a2942af755a4cd35691e24560d57cebe2774c8881584b48b950b0874`，LocalChat `localchat-completion-bench.json` 为 `4ba9d4b68e437e7c43fccc3aaddc3d687b8a4ad4d9664a4185924155460b70e5`，均匹配既有记录。已运行的 GoLand PID 30100 打开的是独立的 implementation-navigation 工作区。冻结 LocalChat 工作区尚无 GoLand 模块配置与项目可信状态，本轮使用对应的已采集基准。 [历史基准与计时口径](../goland-completion-baseline.md)

在 Go 1.27.4 windows/amd64、`CGO_ENABLED=1`、`GOWORK=off`、`GOPROXY=off`、空 `GOFLAGS` 下逐项执行，合成项目沿用语料的 vendor 视图。工具为每轮启动新服务器，沿用默认持久 Stub 目录。GoLand 归档在 Smart Mode 索引稳定后计 BASIC 触发至排序、呈现与范围采集。Release 以 `workspace/symbol` 等待测试视图包图就绪，计 stdio JSON-RPC 发出到完整解码。每例先首查，再预热 5 次、复查 30 次、做同一缓冲区编辑后首查。共同样本要求候选和编辑验证通过，resolve 单独计时。

```powershell
cargo build -p rs-gopls --release --locked
$cargoOutput = (cargo metadata --format-version 1 --no-deps --locked | ConvertFrom-Json).target_directory
$server = Join-Path $cargoOutput 'release\rs-gopls.exe'
& $server version
Get-FileHash -LiteralPath $server -Algorithm SHA256
python -B .\tools\check_workspace_updates.py $server --module completion --module implementation
python -B -m unittest discover -s tools -p 'test_*.py'
# $workspace、$fixture、$goLandBench 分别为上面的合成及 LocalChat 路径
python -B .\tools\check_goland_completion.py $server --workspace $workspace --fixture $fixture --json $correctnessReport
python -B .\tools\compare_completion.py $server --workspace $workspace --fixture $fixture --goland-bench $goLandBench --json $timingReport
# 用归档二进制复查 LocalChat，并重跑合成正确性及完整计时
python -B .\tools\check_goland_completion.py $archivedServer --workspace $localChat --fixture $externalFixture --json $archivedCorrectnessReport
python -B .\tools\check_goland_completion.py $archivedServer --workspace $synthetic --fixture $syntheticFixture --json $archivedSyntheticCorrectnessReport
python -B .\tools\compare_completion.py $archivedServer --workspace $synthetic --fixture $syntheticFixture --goland-bench $syntheticGoLandBench --json $archivedSyntheticTimingReport
```

- 工作区更新检查 12/12 通过（补全 5、implementation 7），17.046 秒。Python 共 52 项，43 通过、9 既有跳过、0 失败。
- 合成正确性 126/126 通过，完全匹配 58，既有有意差异 68。计时轮耗时 279.988 秒，退出码 1。52 个用例的全部 260 次预热、1,560 次复查及 52 次编辑后首查返回 `-32801 ContentModified`。1,612 个计时失败单列，未进入共同分位。归档 `4548f50` 在同机同语料同参数下完成合成正确性和全部计时，计时轮 18.342 秒、退出码 0，三档共同样本为 58／1,740／58，协议失败为 0。
- LocalChat 正确性通过 19/22，完全匹配 13，`local-inferred`、`local-same-package`、`local-edit-type` 分别有 129／3／5 个预期依赖候选缺失。归档 `4548f502219c89680fa74b756ab2f6727da341f9` 在同一冻结工作区缺失完全相同的 137 个候选，12 份保存的受影响或有意差异原始响应一致。候选计时轮耗时 84.593 秒，退出码 1，96 个失败均来自这 3 个用例。两套基准本轮均无截断样本。

| 语料 | 阶段 | 共同／计时 | GoLand 归档 P50／P95 ms | Release P50／P95 ms | 校验失败 |
| --- | --- | ---: | ---: | ---: | ---: |
| 合成 | 首查 | 58／126 | 78.744／139.691 | 2.045／274.942 | 0 |
| 合成 | 复查 | 1,260／3,780 | 29.737／94.065 | 0.773／247.964 | 1,560 |
| 合成 | 编辑后首查 | 42／126 | 32.445／82.548 | 0.948／232.564 | 52 |
| LocalChat | 首查 | 13／22 | 43.394／446.738 | 3.363／267.430 | 3 |
| LocalChat | 复查 | 390／660 | 29.282／123.590 | 2.587／448.873 | 90 |
| LocalChat | 编辑后首查 | 13／22 | 36.075／139.921 | 3.007／442.344 | 3 |

在合成三档完全相同的 58／1,260／42 个共同样本上，`4548f50` P50／P95 为 1.527／6.036、0.776／3.971、0.974／4.018 ms。按同样样本 ID 与轮次回查 11-27 已保存的 rs-gopls P0+P1，合成三档 P95 为 4.661／2.529／2.398 ms，LocalChat 为 13.234／10.505／12.482 ms。

| 性能轮 | Windows 主进程 WorkingSet 峰值 MiB | 采样进程树 WorkingSet 峰值 MiB | 采样主进程 PrivateUsage 峰值 MiB |
| --- | ---: | ---: | ---: |
| 合成 Release | 48.469 | 47.977 | 38.188 |
| 合成归档 `4548f50` | 59.066 | 58.422 | 49.562 |
| LocalChat Release | 93.684 | 93.684 | 84.871 |

按 50 ms 采样，Windows 主进程峰值使用进程计数器的高水位。合成两版成功交付量不同，这组内存数据用于描述本轮。GoLand 历史归档没有同期内存计数。

#### GoLand 本机重新采集

`python -B $liveRun\run_capture.py` 在独立配置、索引和 TEMP 中启动 `E:\Apps\goland-2026.3.0.1.win\bin\goland64.exe ideScript E:\Code\rs-gopls\tools\capture_goland_completion.groovy`。本轮只采集合成工作区，40 个语料与源码文件均通过字节一致性检查。PID 40224 使用 `GO-263.7307.354` 和 Go SDK 1.27.4，于 10:35:02 UTC 进入稳定 Smart Mode。完成 126 个首查后，第 22 个计时用例 `scope-production-test-only` 停在 JetBrains 评估反馈模态窗口。JVM 线程转储确认 EDT 在反馈窗口等待。采集器没有完成 JSON，未产生可用于对拍的本轮分位或一致性数据。原有 PID 30100 与本轮无关，结束时保持运行。

受阻前后共观测 202.752 秒，按 50 ms 目标间隔记录 3,491 份进程快照。GoLand 主进程 WorkingSet 高水位为 2,737.0 MiB，进程树采样峰值为 3,232.9 MiB，主进程 PrivateUsage 采样峰值为 2,346.0 MiB。这些数值覆盖未完成的 Smart Mode 会话和弹窗等待。原始文件保存在 `%TEMP%\rs-gopls-20261201-live-completion-xb8cucq8`（`$liveRun`），包括 `result.json`、`memory.jsonl`、启动日志、查询进度和 JVM 线程转储。

#### 大文件与连续输入

同一候选与归档 `4548f50`（SHA-256 `3ca08784b9f5924f770aa9fbd17bb053dd4a2770acc16584f37a004946d2ced7`）使用相同 Go SDK 和编辑序列。单轮新进程使用独立空 Stub 缓存，保留 OS 和 Go 命令缓存。LocalChat 22 处各跑首查、两次暖查、编辑后首查。压力夹具固定 8,716,642／5,376,635／2,609,510／945,502 B 四个文件，查询 233／20 个重复成员和四个 96 字段选择器，并交错全量诊断、48 文件未导入前缀、12 次坏语法编辑与修复。压力试验两版各收到 36 个有效答复和 4 个 `-32800`，无 `-32801`，39/40 个响应摘要一致。唯一差异是宽匹配从 1,152 项完整数组变成 1,000 项不完整列表，收窄后均恢复出 24、4 项。LocalChat 两版各 88 个成功响应且摘要全部相同，这里的检查口径是同序列两版响应一致。

```powershell
$stage3 = Join-Path $env:TEMP 'rs-gopls-completion-final-stage3-20261201'
$replay = Join-Path $stage3 'replay.py'
$measurements = Join-Path $stage3 'measurements'
python -B $replay --binary $server --workspace $localChat --sdk $goSdk --scratch $measurements --suite all --pairs 1 --repeats 2
python -B $replay --binary $archivedServer --workspace $localChat --sdk $goSdk --scratch $measurements --suite all --mode off --pairs 2 --repeats 2 --label baseline-aa
python -B $replay --binary $archivedServer --workspace $localChat --sdk $goSdk --scratch $measurements --suite all --mode on --pairs 1 --repeats 2 --label baseline-telemetry
```

| 负载 | 二进制／遥测 | 样本 | stdio P50／P95／Max ms | 起进程至首个有效结果 ms | 主进程峰值 WS／Private MiB | 关文档 800 ms WS／Private MiB |
| --- | --- | ---: | ---: | ---: | ---: | ---: |
| LocalChat | 归档 A/A，关 | 各 88 | 3.107／41.496／1,701.360<br>3.006／42.305／1,680.879 | 1,713.330／1,691.847 | 98.375／88.711<br>99.371／89.816 | 86.273／78.312<br>86.059／78.734 |
| LocalChat | 归档，开 | 88 | 3.101／43.387／1,693.164 | 1,705.596 | 98.746／89.996 | 86.523／78.629 |
| LocalChat | Release，关 | 88 | 4.702／440.635／1,493.550 | 1,506.665 | 95.180／86.711 | 84.430／76.633 |
| LocalChat | Release，开 | 88 | 4.590／456.512／1,420.528 | 1,432.395 | 95.211／87.531 | 84.039／75.898 |
| 大文件 | 归档 A/A，关 | 各 40 | 23.877／252.420／1,006.851<br>24.829／269.138／1,031.002 | 1,019.213／1,042.678 | 102.008／94.695<br>102.355／94.977 | 81.926／75.621<br>81.016／74.941 |
| 大文件 | 归档，开 | 40 | 26.679／241.999／1,008.912 | 1,020.630 | 101.988／94.914 | 82.039／75.016 |
| 大文件 | Release，关 | 40 | 3.955／94.711／1,092.430 | 1,143.329 | 101.059／89.973 | 67.520／59.477 |
| 大文件 | Release，开 | 40 | 4.004／94.177／567.506 | 579.975 | 101.383／94.719 | 67.797／59.363 |

压力轮 WorkingSet 为 Windows 主进程高水位，PrivateUsage 以 25 ms 采样。关闭遥测时，两种负载的 Release 主进程峰值均低于归档 A/A 的较低值，关文档后继续回落。压力轮未采样进程树，`cache_summary` 未提供逐项驻留字节。P1-B 的 24.86 MiB 来自独立的合成权重回归，保留其原口径。

| 遥测指标 | LocalChat 归档 → Release | 大文件归档 → Release |
| --- | ---: | ---: |
| 补全 worker 展示生产／会话展示解析 | 264／263 → 0／0 | 52／52 → 0／0 |
| 会话声明解析 | 148 → 145 | 61 → 54 |
| 大声明超限拒收 | 4 → 0 | 32 → 0 |
| 大声明核心命中 | 0 → 16 | 0 → 33 |
| 首个补全正文读取／后续累计／后续单次最大 | 517／28／7 → 1,681／28／7 | 2／1／1 → 2／0／0 |
| 会话共享磁盘文本 read 阶段 | 2,336 → 3,548 | 56 → 56 |
| 会话 postings 构建 | 12 → 10 | 20 → 6 |
| 坏语法窗口 postings 构建 | — | 12 → 0 |

遥测没有丢日志。首个补全读取是请求内计数，后台 SDK 和 Go 命令 I/O 未按启动区间完整计量。大文件修复后至关闭前构建 1 次，关闭后另构建 1 次。LocalChat 的 `rpc_done.total_ms` P50／P95／Max 为归档 2.347／42.407／1,689.801 ms 与 Release 3.896／453.367／1,417.207 ms，去掉首查后 Release 仍为 3.896／448.795／459.995 ms，超过 200 ms 的 P95 门槛。大文件对应为 24.819／241.611／1,006.292 ms 与 3.011／93.126／564.016 ms，去掉首查后 Release 为 3.011／93.126／132.370 ms。Release 大文件的 36 个有效答复为 3.349／132.370／564.016 ms，4 个显式取消为 0.271／0.368／0.368 ms。LocalChat 的 `local-interface`、`local-edit-type` 暖态慢查询正文读取为 0，`plan_batch` 和 `validate_scan` 占主要耗时。大文件独立诊断请求从 78.775 ms 降到 3.546 ms。

#### 证据与剩余验收

对拍和原始 JSON 在 `%TEMP%\rs-gopls-completion-final-stage2-20261201-182232-877`。压力重放脚本为 `%TEMP%\rs-gopls-completion-final-stage3-20261201\replay.py`，`measurements` 下的 `stage3-evidence.json`、各轮 JSON 与 JSONL 保留逐请求、缓存和内存读数。历史 `rs.jsonl.txt` 哈希校验通过，#222 为 2,466-read 锚点。#222、#531／#2749、#544／#2772、#436 的原日志只保留文档哈希、版本、时间、行列及修改计数，缺少可重放的项目修订、文档 URI 映射、缓冲区内容和编辑范围。现场读盘 90%／250 次门槛、过期 worker 时间下降 80%、五对交错现场对照及现场整树内存保持未验收。GoLand 对拍已出现上述校验失败，延迟门槛也未通过，计划保持「进行中」。

### 2026-12-01 端到端回归修复与复测

- 修复沿用同一计划。P3 的另行修正覆盖 128／129 次磁盘代际边界和 `retain_workspace` 防抖期限。
- P2-A 先读取同代 SDK watch 摘要，交付前复核 watch。有效 SDK 目录快照或扫描票据仍可进入名称规划，目录快照用于裁剪时在交付前复核。Windows 强证明复用目录级 USN 证明，未覆盖的文件仍按单文件强证明处理，并在发布前校验路径代际。 [SDK 与预算入口](../../src/semantic/completion/imports.rs) · [摘要读取](../../src/semantic/index.rs) · [证明](../../src/semantic/shared_disk/persistent.rs)
- P2-B 将已扫描的命中文本交接给后续候选物化，原始正文最多保留 128 项，和解析态请求缓存共享原有 16 MiB 字节上限。保留 1,000 项预算及其溢出语义。 [请求缓存](../../src/semantic/index.rs)
- P1-B 移除包视图快速读取对未验证无正文核心的直接接纳，正常前台读取走后台 `load_cached_core`。Stub 恢复在全局文件锁外计算 SHA-256，锁内按当前条目的指纹与摘要匹配移除。回归覆盖无 watcher 的同长改写并恢复 mtime。 [前台读取](../../src/semantic/shared_disk/foreground.rs) · [Stub 恢复与目录证明回归](../../src/semantic/shared_disk/persistent.rs)

第一轮修复版本 `56bbc537556447dea55b2e60aaeae42d5eb98a5fe82685cbdf596d29d65c3736` 已执行全包测试与端到端复验。合成 4,032 个计时样本的校验失败和 `-32801` 均降至 0。合成首查／暖查／编辑后 P95 为 41.060／44.192／43.776 ms。LocalChat 完整计时暖查 P95 为 77.216 ms，固定压力重放中排除首查的 RPC P95 为 55.338 ms。首个补全正文读取为 638，其中非项目预筛已恢复为归档的 463 次。第二轮在同一字节预算内增加扫描交接条数，将不同目录之间重复读取的 USN 日志合并。

同卷日志区间、SDK 清单刷新及全体 SDK 文件紧凑规划的组合实验为 `5d078696f1cf78e98f3e904a581aad6c0bbbbab7df273c7e9d15af3efa35b06c`。全包 705 单测和 6 集成通过，Release 构建 59.66 秒，无警告。合成 4,032 样本校验仍全过，三档 P95 恶化为 113.545／105.978／102.090 ms，LocalChat 为 118.493／121.915／126.341 ms。移除这些额外路径，保留目录级批量证明、SDK 词法负筛选与扩容后的扫描正文交接。

最终候选依次执行 `cargo check -p rs-gopls --locked`、`cargo test -p rs-gopls --locked --quiet`、`cargo build -p rs-gopls --release --locked`。704 项单测与 6 项集成测试通过，0 失败，1 项既有忽略。Release 构建用时 1 分 06 秒，无警告。通过 `cargo metadata --format-version 1 --no-deps --locked` 取得配置的产物目录。产物 `E:\Code\rs-gopls\target\release\rs-gopls.exe` 为 14,024,192 B，SHA-256 为 `c6607e4177144e898b005f2e474306d47866f5a9cbbd2134ec94f1e8e6a52c72`。

沿用上节固定 Go 1.27.4 SDK、GoLand 归档、合成语料及冻结的 LocalChat 532228d，使用同一参数重跑。

```powershell
python -B .\tools\check_workspace_updates.py $server --module completion --module implementation
python -B -m unittest discover -s tools -p 'test_*.py'
python -B .\tools\check_goland_completion.py $server --workspace $workspace --fixture $fixture --json $correctnessReport
python -B .\tools\compare_completion.py $server --workspace $workspace --fixture $fixture --goland-bench $goLandBench --json $timingReport
```

工作区检查 12/12 通过，Python 43 项通过、9 项既有跳过。合成首查 126/126 核心通过，58 完全匹配，68 为既有有意差异。完整计时 4,032 项通过，退出码 0，`-32801` 从 1,612 降至 0，260 次预热失败也全部消除。LocalChat 首查 19/22 通过，三例仍缺 137 个归档版同样缺失的候选。其 704 个计时样本有 96 个相同缺失导致的校验失败，0 个新增失败，0 个预热错误。

| 语料与阶段 | 最终共同／总样本 | 回归版 P50／P95 ms | 最终 P50／P95 ms | 归档参照 P50／P95 ms |
| --- | ---: | ---: | ---: | ---: |
| 合成首查 | 58／126 | 2.045／274.942 | 1.627／39.428 | 1.527／6.036 |
| 合成暖查 | 1,740／3,780 | 0.773／247.964 | 0.854／61.937 | 0.863／4.049 |
| 合成编辑后 | 58／126 | 0.948／232.564 | 1.242／67.133 | 1.088／4.044 |
| LocalChat 首查 | 13／22 | 3.363／267.430 | 3.561／81.393 | 3.022／13.234 |
| LocalChat 暖查 | 390／660 | 2.587／448.873 | 2.406／110.274 | 0.329／10.505 |
| LocalChat 编辑后 | 13／22 | 3.007／442.344 | 3.379／106.584 | 0.816／12.482 |

最终合成三档与归档 `4548f50` 的共同样本 ID 完全一致。回归版暖查与编辑后共同样本较少，逐样本交集另有报告。LocalChat 的归档列取历史 P0+P1 完整计时报告。当前阶段的 `4548f50` LocalChat 参照来自相同冻结项目上的正确性复验及下述固定压力重放。

完整计时报告保存的合成 2,176 份实际候选响应均与 `4548f50` 相同。独立正确性报告中已有响应仅存在不透明修订代号差异，LocalChat 缺失元组在名称、包和源码路径上与归档一致。两套完整计时的主进程峰值 WorkingSet／进程树采样 WorkingSet／主进程采样 PrivateUsage 分别为合成 50.434／49.473／40.113 MiB 和 LocalChat 92.461／92.438／83.367 MiB，采样间隔 50 ms。

#### 固定压力重放与最终验收

复用同一个冻结 LocalChat 工作区和上节大文件合成根，开启与关闭遥测分别使用新进程和空 Stub 目录。此前归档的试验保持相同 SDK、编辑序列及采样口径。

```powershell
$stage3 = Join-Path $env:TEMP 'rs-gopls-completion-final-stage3-20261201'
$replay = Join-Path $stage3 'replay-current.py'
$syntheticRoot = Join-Path $stage3 'measurements\synthetic'
$measurements = Join-Path $stage3 'measurements-r4'
python -B $replay --binary $server --workspace $localChat --sdk $goSdk --scratch $measurements --synthetic-root $syntheticRoot --suite all --mode on --pairs 1 --repeats 2
python -B $replay --binary $server --workspace $localChat --sdk $goSdk --scratch $measurements --synthetic-root $syntheticRoot --suite all --mode off --pairs 1 --repeats 2
```

| 指标 | 归档 `4548f50` | 回归版 `84646480` | 最终 `c6607e41` | 验收 |
| --- | ---: | ---: | ---: | --- |
| LocalChat 暖查 44 项 RPC P50／P95／Max ms，遥测开 | 1.837／39.047／125.290 | 2.778／428.466／458.045 | 1.882／43.364／78.535 | P95 高于 41.5 ms |
| LocalChat 非启动 RPC P50／P95／Max ms，遥测开 | 2.347／40.626／125.290 | 3.896／448.795／459.995 | 2.791／60.842／78.535 | 仍高于归档 |
| LocalChat 首查正文读取 | 517 | 1,681 | 572 | 超 517 门槛 55 次 |
| 大文件全部 40 项 stdio P50／P95／Max ms，遥测开 | 26.679／241.999／1,008.912 | 4.004／94.177／567.506 | 4.313／93.685／584.322 | 降幅保留 |
| LocalChat 主进程峰值 WS／Private MiB，遥测关 | 98.375／88.711 至 99.371／89.816 | 95.180／86.711 | 79.609／71.539 | 低于归档 |
| 大文件主进程峰值 WS／Private MiB，遥测关 | 102.008／94.695 至 102.355／94.977 | 101.059／89.973 | 102.008／93.402 | WS 等于 A/A 较低值，PrivateUsage 更低 |

关闭遥测时，LocalChat 88 项 stdio P50／P95／Max 为 2.739／58.291／1,275.256 ms，暖查 44 项为 2.137／47.608／71.270 ms。大文件 40 项为 3.663／93.360／583.859 ms。开启遥测从进程启动到首个有效结果，LocalChat 为 1,309.493 ms，大文件为 595.031 ms。两种语料两种模式的响应签名均与回归版一致。LocalChat 88/88 成功，压力用例 36 成功、4 次显式取消、0 次过期。宽前缀返回 1,000 项不完整列表，收窄后为 24／4 项完整数组。

LocalChat 首查读盘拆为 518 次预筛（87 项目、431 非项目）及 54 次非预筛，第二次读取从回归版 75 次降到 4 次。后续共 28 次正文读取，单次最高 7，和归档一致。合成压力首查 2 次，后续 0 次。两个遥测轮的整文件展示生产、展示解析和大声明拒收均为 0，大声明核心命中为 16／33。LocalChat 全轮 postings 构建为 10。大文件为 6，临时坏语法期间 0，修复后至关闭前 1。遥测无丢弃。

LocalChat 剩余慢例的 `plan_batch` 为 22–32 ms。`validate_sdk_names` 在 24/88 个样本出现，P50／P95 为 11.821／13.668 ms，解释该组 `validate_scan` 的大部分耗时。该阶段复核缺少同代 watch 证明的 SDK 目录观察值。压力试验关文档后 800 ms 主进程 WS／PrivateUsage 为 LocalChat 79.609／71.539 MiB、大文件 72.332／65.137 MiB。压力轮只采主进程，现场整树内存验收保留。

原始正确性、完整计时与逐样本差异保存在 `%TEMP%\rs-gopls-completion-revalidation-r4-stage2-20261201-191118-965`，压力输出保存在 `$measurements` 的 `profile-evidence.json`、`same-corpus-comparison.json` 及各轮 `service.jsonl`。计划保持「进行中」。合成三档本机性能、LocalChat 暖查和首查读取、完整 GoLand 对拍的门槛仍未全部通过。真实 Zed 混合会话、2,466-read 锚点、现场 postings 与过期 worker 时间以及整树内存仍需现场复测。

### SDK watcher 生命周期与尾延迟复验

直接对照 `git show 4548f50:src/semantic/index.rs` 和 `git show 4548f50:src/semantic/completion/imports.rs`。归档在文件目录元数据相同时可更新缓存名称的 watch 代际，之后 `matching_sdk_files` 用该代际复用负筛选文件集。当前保持原始快照代际的独立证明，断链后需要走目录读取和交付前复核。尝试对已失效的同构建 SDK 重建时发现，建表线程退出会让 Win32 挂起的目录通知被置为已触发。独立实验在同一 GOROOT 上未写入文件，建表线程退出前 `WaitForSingleObject` 返回 258，退出后返回 0。并行 `ReadDirectoryChangesW` 记录没有文件变化。重建诊断版本的 10 次 SDK 观察均为代际 1、目录清单复用 false，复查在 `import_wait` 多花 108–144 ms。相应证据为 `%TEMP%\rs-gopls-completion-final-stage3-20261201\mini-r5-ab\mini-ab-evidence.json`。

Windows watcher 改由随快照存活的线程创建、轮询和重挂，响应同步确认真实通知。建表期间收到真实或延迟通知时允许完整重扫一次，仍无法取得稳定证明则保留保守回退。同构建键的失效快照可以重新采集，SDK 文件负筛选直接复用目录清单拥有的词法快照，通用需求扫描替换 `FileNames` 时不会抹掉目录清单的证明。同 SDK 换用新 watcher 时保留已解析索引，索引重新验证正文后才可获新 watch 的证明。新增回归覆盖短命建表线程退出、真实 SDK 变更后同构建键重建以及词法判负不构造紧凑摘要。 [watcher](../../src/semantic/completion/disk_observation.rs) · [SDK 清单](../../src/semantic/completion/sdk.rs) · [前置筛选](../../src/semantic/completion/imports.rs)

LocalChat 原先多出的 55 次正文生产有独立口径。首查 worker 正文查找总数为归档 575（517 生产、57 命中、1 合并）和上轮候选 573（572 生产、1 命中）。项目预筛增加 54，非项目预筛减少 32，非预筛增加 33，二次读取为 3／4。两版都在生产包图就绪后、测试视图发布前处理首查。归档在首查前完成生产视图 postings 构建，候选的生产 postings 未在该窗口发布。现有日志没有逐路径命中明细，无法将命中差额全部归给 postings；未用额外预热转移首查计数。该差额与正文读取为 0 时发生的 SDK 暖查尾延迟分开验收。

#### 锁定构建与完整对拍

`cargo check -p rs-gopls --locked` 与 `cargo test -p rs-gopls --locked --quiet` 通过，707 项单测、6 项集成通过，1 项既有跳过，0 失败。`cargo build -p rs-gopls --release --locked` 用时 58.43 s，0 警告。通过 `cargo metadata --format-version 1 --no-deps --locked` 找到 `E:\Code\rs-gopls\target\release\rs-gopls.exe`，大小 14,095,360 字节，复测前后 SHA-256 均为 `98646f2c438da35d36079801dc6caaa4d5e693911a36f512402e5f4030ffbf8d`。

同一 Go 1.27.4 SDK、提交固定为 `532228d3` 的干净 LocalChat，以及归档 GoLand `GO-263.7307.354` 计时文件。完整计时与下节固定回放串行运行。

```powershell
python -B .\tools\check_workspace_updates.py $server --module completion --module implementation
python -B -m unittest discover -s tools -p 'test_*.py'
python -B .\tools\check_goland_completion.py $server --workspace $fixtureRoot --fixture "$fixtureRoot\goland-completion.json" --json "$timingReport\candidate-fixture-correctness.json"
python -B .\tools\compare_completion.py $server --workspace $fixtureRoot --fixture "$fixtureRoot\goland-completion.json" --goland-bench "$goLandBaseline\fixture-completion-bench.json" --json "$timingReport\candidate-fixture-compare.json"
python -B .\tools\check_goland_completion.py $server --workspace $localChat --fixture "$fixtureRoot\external-goland-completion.json" --json "$timingReport\candidate-localchat-correctness.json"
python -B .\tools\compare_completion.py $server --workspace $localChat --fixture "$fixtureRoot\external-goland-completion.json" --goland-bench "$goLandBaseline\localchat-completion-bench.json" --json "$timingReport\candidate-localchat-compare.json"
```

工作区检查 12/12 通过。Python 52 项，43 通过、9 跳过，两条命令均退出 0。合成对拍首查 126/126 核心通过，完整计时 4,032/4,032 通过、`-32801` 为 0，两条命令均退出 0。完整计时存档的 2,176 份实际候选响应与 `4548f50` 一致。LocalChat 完整计时 704 项，96 项失败来自归档已有的三例候选缺失，0 个新增失败、0 个预热错误，退出 1。独立 LocalChat 对拍退出 1，除同样三例（共缺 137 项）外，`local-autoimport-json` 有 1 次 resolve 返回 `-32801`。完整计时和固定压力回放中没有相同错误，固定压力回放只测首响应。

独立冷启动另做 A/B 验证。无遥测五轮中本轮二进制复现一次，上轮五次未复现。基础遥测六轮中本轮复现一次，上轮六次未复现。该失败轮补全 #22 在 1,045.968 ms 返回，测试包图于 1,049.275 ms 发布，resolve #23 随后收到并在 `rev_check` 返回 `-32801`。原候选携带图代际 1，包图发布推进代际。独立检查继续保留冷启动条件，计时脚本继续在图就绪后测量，两者沿用现有过期保护。该轮证据在 `%TEMP%\rs-gopls-completion-final-stage3-20261201\standalone-resolve-r6\r6-3-basic.jsonl`。 [resolve 修订校验](../../src/semantic/completion/mod.rs#L348) · [包图发布](../../src/semantic/workspace_install.rs#L331)

| 共同样本 | 共同／总数 | GoLand 归档 P50／P95 ms | rs-gopls 参照 P50／P95 ms | 上轮 `c6607e41` P50／P95 ms | 本轮 P50／P95 ms |
| --- | ---: | ---: | ---: | ---: | ---: |
| 合成首查 | 58／126 | 78.744／139.691 | 1.527／6.036 | 1.627／39.428 | 1.444／8.521 |
| 合成暖查 | 1,740／3,780 | 31.377／95.674 | 0.863／4.049 | 0.854／61.937 | 0.861／5.639 |
| 合成编辑后 | 58／126 | 32.445／106.779 | 1.088／4.044 | 1.242／67.133 | 1.157／6.078 |
| LocalChat 首查 | 13／22 | 43.394／446.738 | 3.022／13.234 | 3.561／81.393 | 3.741／50.354 |
| LocalChat 暖查 | 390／660 | 29.282／123.590 | 0.329／10.505 | 2.406／110.274 | 2.344／58.769 |
| LocalChat 编辑后 | 13／22 | 36.075／139.921 | 0.816／12.482 | 3.379／106.584 | 3.402／61.522 |

rs-gopls 参照列中，合成为归档 `4548f50` 同 ID 同轮次，LocalChat 为历史 P0+P1 完整计时；下节的 LocalChat 固定回放才是 `4548f50` 同语料对照。完整计时所有样本均保留，分位只取完全匹配项。每档无截断项。完整计时的主进程峰值 WS／进程树采样峰值 WS／主进程采样峰值 PrivateUsage 为合成 49.926／48.609／40.004 MiB，LocalChat 93.617／93.617／84.605 MiB，采样间隔 50 ms。归档 GoLand 未在本轮实跑，运行环境和计时边界见原基线记录。

#### 固定压力回放与请求级证明

沿用上一轮两条 `replay-current.py --suite all --mode on/off --pairs 1 --repeats 2` 命令，`$measurements` 改为 `Join-Path $stage3 'measurements-r6'`，保持 `$syntheticRoot` 和其他参数。新进程和空 Stub 目录，先开遥测再关遥测。

| 指标 | 归档 `4548f50` | 上轮 `c6607e41` | 本轮 |
| --- | ---: | ---: | ---: |
| LocalChat 暖查 44 项 RPC P50／P95／Max ms，遥测开 | 1.837／39.047／125.290 | 1.882／43.364／78.535 | 1.922／15.138／38.527 |
| LocalChat 暖查 44 项 stdio P95 ms，遥测关 | 38.459–41.363（A/A） | 47.608 | 13.338 |
| LocalChat 非启动 87 项 RPC P50／P95／Max ms，遥测开 | 2.347／40.626／125.290 | 2.791／60.842／78.535 | 2.658／25.033／38.527 |
| LocalChat 首查／后续正文读取 | 517／28 | 572／28 | 572／28 |
| 大文件 40 项 stdio P50／P95／Max ms，遥测开 | 26.679／241.999／1,008.912 | 4.313／93.685／584.322 | 4.221／100.611／590.581 |
| LocalChat 主进程峰值 WS／采样 PrivateUsage MiB，遥测关 | 98.375／88.711 至 99.371／89.816 | 79.609／71.539 | 79.988／71.758 |
| 大文件主进程峰值 WS／采样 PrivateUsage MiB，遥测关 | 102.008／94.695 至 102.355／94.977 | 102.008／93.402 | 100.641／93.859 |

关闭遥测时，LocalChat 88 项 stdio P50／P95／Max 为 2.805／26.293／1,454.055 ms，暖查 44 项为 2.091／13.338／33.767 ms。大文件 40 项为 3.615／94.653／614.999 ms。主进程关文档 800 ms 后 WS／PrivateUsage 为 LocalChat 79.988／71.758 MiB、大文件 70.340／63.211 MiB。开启遥测时，进程启动至首次有效响应为 LocalChat 1,276.032 ms、大文件 601.613 ms。LocalChat 88 项均成功。大文件 36 项成功、4 项显式取消、0 项过期，成功 RPC P50／P95／Max 为 3.495／127.874／588.505 ms，取消为 0.295／0.350／0.350 ms。两种模式的响应签名均和前轮一致，宽前缀 1,000 项不完整列表收窄为 24／4 项完整数组。大文件关闭遥测的诊断请求耗时 3.310 ms，归档同轮为 73.516 ms。

两套压力回放中整文件展示生产、展示 parse、大声明超限拒收和日志丢弃均为 0，大声明核心命中 16／33。LocalChat 的首查 572 次正文生产包含项目预筛 87、非项目预筛 431、其他 54，4 次为二次读取；后续 28 次，单次最多 7。大文件首查 2 次、后续 0 次。两套完整会话 TextCache 正文生产为 2,459／56，声明解析为 145／54。LocalChat postings 构建 8 次，大文件 6 次，坏语法期间 0、修复后至关闭前 1。LocalChat SDK 目录快照复核从 24/88 降至 0/88。定向三版遥测的当前 10 次请求保持 watcher 代际 0，后续 9 次复用清单。`scope-receiver` 三个暖查 `plan_batch` 从上轮 20.192／54.046／21.075 ms 降至 1.671／7.094／9.971 ms，归档同轮为 1.916／1.671／1.731 ms。当前 10 次 `validate_scan` 为 0.096–0.173 ms。

完整对拍报告在 `%TEMP%\rs-gopls-completion-revalidation-r6-stage2-20261201-193622-480`，压力回放的汇总和 JSONL 在 `$measurements`。计划保持「进行中」。合成暖查回到个位数，LocalChat 固定回放满足暖查门槛，大文件保留接近 4／94 ms 的关闭遥测速率。LocalChat 完整计时、首查正文 517 次目标及独立 resolve 对拍仍有差距。现场 Zed 编辑序列、2,466-read 锚点、postings 和过期 worker 时间、现场整树内存及 GoLand 实跑仍未覆盖。

#### P3 计时重放回归修复

- 旧 Release 稳定复现。保持查询缓冲区打开，反复打开及关闭无关文件。第 128 次关闭后仍有候选，第 129 次关闭后及无事件复查都返回 `-32801`。归档 `4548f50` 在相同最小序列保持候选一致。全套对拍先跑完 126 个首查事务，之后在同一服务进程重开、预热、复查及编辑。关闭累积超过 128 条磁盘失效历史后，热声明仍绑定原票据，worker 会在最终依赖发布复核之前拒绝该票据。
- 热声明复用在历史不足时重新核对源字节与当前缓存绑定，再发放当前代际票据。已知路径失效和同长恢复 mtime 的正文改写仍拒绝旧结果。工作区图裁掉最后一个脏 overlay 时清除空闲防抖期限。 [票据刷新](../../src/semantic/shared_disk/presentation.rs) · [调度回归](../../src/scheduler/tests/completion_worker.rs) · [postings 回归](../../src/semantic/implementation/candidates/tests.rs)
- `cargo check -p rs-gopls --locked` 通过。`cargo test -p rs-gopls --locked --quiet` 定向通过 `semantic::completion` 66 项、`scheduler::tests::completion_worker` 5 项、`semantic::implementation` 67 项、同长改写票据复核 1 项，失败为 0。
- 新调试二进制按原对拍顺序重放全部 126 个合成用例，保留首查、重开、单次预热、单次复查及编辑后首查。四个阶段各 126 项，全部通过，其中原先受影响的 52 个用例均通过。完整 Release 计时轮及其延迟门槛仍待复测。
