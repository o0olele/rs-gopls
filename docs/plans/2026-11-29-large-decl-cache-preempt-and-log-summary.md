# 大文件声明缓存、诊断抢占与默认日志汇总

| 项目 | 内容 |
| --- | --- |
| 状态 | 已完成 |
| 创建日期 | 2026-11-29 |
| 用户确认 | 2026-11-29 已确认 |
| 更新日期 | 2026-11-29 |
| 完成日期 | 2026-11-29 |

## 目标与范围

以 `e7e2235e32b31cdb7b455f70da98231375e3dc10` 为基线，缩短大工作区中编辑后首次正确诊断的等待，复用已核验的声明与包索引，并将默认遥测改为足以定位长尾的有界汇总。诊断正确性以当前文档和依赖快照为准，导航和展示结果继续按前序的完整目标与范围校验。预算候选值须通过真实对象分项和峰值工作集核验，所有实施等待用户确认。[协作规则](../../AGENTS.md) · [前序 Release 与回归记录](2026-11-28-cold-first-query-and-persistent-stubs.md#L493)

| 模块 | 用户可观察的目标和变更边界 |
| --- | --- |
| **P0.1 大文件声明缓存** | 同一源码修订的诊断复用轻量 `SharedDeclarations`，工作区符号、悬停和补全在需要时取同修订展示数据。普通池之外保留常用大声明，请求内逐项淘汰，热文本可使用经修订验证的持久 Stub。旧版记录自动重建。 |
| **P0.2 活跃 Pull 抢占** | 两个 Stage 2 槽被旧预览后续任务占用时，满足现有编辑门控的高优先级未响应 Pull 可触发一个可抢占任务协作取消，确认退出后优先上槽。已交付预览的后台工作有恢复机会，仍有真实订阅者的任务保有服务机会。 |
| **P1 大包准入与依赖重试** | 大包具名查找在索引证明有效时只读取候选文件的声明。诊断复用经验证的包索引。同文档修订的 Pull 随依赖快照更新合并重排，并记录 `preview_unavailable` 的具体分支。 |
| **P2 默认遥测与构建元信息** | 默认保留 RPC、诊断阶段、请求和 worker 内嵌汇总、存储关闭摘要，细粒度共享缓存与逐包事件改为 30 s 窗口及关闭汇总。`RS_GOPLS_LOG_VERBOSE=1` 保留原逐条事件。`session_start` 提供 `git_sha`、`profile` 和 `mode`。 |

## 验收标准

- [x] **P0.1 冷态、并发与热重启**。复现报告所列九个热点文件的声明访问模式。冷态下每文件每个未变修订仅有一次声明解析尝试，并发调用共享生产结果。写入新版持久 Stub 后重启，复验文本已在内存时的声明加载，九文件声明解析为 0。真实编辑、磁盘替换及构建上下文变化后，诊断和展示均使用对应的新修订。旧格式或损坏记录安全重建，下一次热启动复用新记录。[实测根因][log-report] · [源码审计][rust-report]
- [x] **P0.1 缓存有界与展示一致**。在九文件与更大压力集验证普通池、大对象池、展示产物与请求内缓存各自的计重及淘汰。请求内达到 256 项或 16 MiB 后按加权 LRU 逐项淘汰，保留受预算约束的当前扫描工作集。单项越界仍可交付当前 flight，并产生脱敏的重量、限额和分项。工作区符号的嵌套成员、悬停文档与补全展示保持完整，诊断 outline 保留重名、直接字段与范围。[源码审计][rust-report]
- [x] **P0.2 上槽、交付与公平性**。复现 `#680` 的两旧后续占槽，在高优先级 Pull 可运行时发出一次取消，匹配的退出确认后在下一次兼容派发把槽交给当前 Pull。夹具保持另一旧任务受控占槽，当前 Pull 在其释放前交付正确结果。实测用同负载空槽档对照，记录可运行至取消、取消至确认、确认至上槽及编辑至首次非空成功写出，排队由取消和交接解释，编辑至写出低于原 68.986 s。过期安装数和重复终态数均为 0。覆盖仍有订阅者、Code Action、待终态 Push、客户端取消、版本更新及连续高优先级请求，验证后台重入队和公平恢复。[#680 实测时间线][log-report] · [调度设计][rust-report]
- [x] **P1 大包候选与失效**。对 672 文件夹具及 `173/170`、`163/160` 的代表回放，验证可证明的稳定包索引在导航和诊断连续热命中。缺名读取候选文件数为 0，单名只读取倒排命中的候选声明，热态因超限导致的整包回退为 0。分别记录目录枚举、候选数、实际读或解析文件数、索引重量和回退原因。overlay、磁盘变更、构建标签、测试变体和文件集合变化时，快路径与完整路径返回相同目标、范围及诊断。[实测根因][log-report] · [索引设计][rust-report]
- [x] **P1 同版本重排与预览归因**。重放 v22 的跨文件变更，依赖稳定后，保留的原 Pull 以当前完整快照正常结束，以仅改变依赖的受控样例复现原先八次失败，改后该类 `-32801` 为 0。目标源码修订或打开代次真正改变时，旧 Pull 仍按协议结束。每条 `preview_unavailable` 带实际分支的 `preview_reason`，现有 `reason` 继续兼容。校验预览保留、过期结果和 refresh 所针对的快照及结果 ID。[跨快照实测][log-report] · [源码审计][rust-report]
- [ ] **P2 模式、体积和脱敏**。同一候选 Release 以相同负载及缓存初态运行关闭、默认、verbose 三档。默认相对 27,358,977 B 的可比基线减少超过 93%，约 1.84 MB 为事前估算，同时报告同候选 verbose 的实际体积。默认每 30 s 及关闭时输出限量汇总，各窗汇总跨线程和请求的慢 flight Top-16，关闭时另附整场会话全局 Top-16，阈值均为 ≥20 ms，超限样本有脱敏键、`weight_bytes`、`limit_bytes` 和分项。verbose 逐条事件及关联 ID 可用。`session_start` 字段与真实构建一致，`log_dropped`、存储 `queue_dropped` 和原始路径泄漏均为 0。实测 P2 的模式、窗口、样本、构建元信息、日志队列和脱敏均通过，存储队列零丢弃仍待达标。历史基线的精确输入无法还原，已记录同输入旧版和历史体积的两种口径。[日志字节实测][log-report] · [体积估算和测试分流][rust-report] · [候选回放][wave3-telemetry]
- [x] **完整回归和现场导航**。既有至少 542 项单元、4 项 CLI 与全部 13 条 Python 回归命令通过。用运行中的 GoLand 和同机基线 Release 复测，完整目标集合、零基 UTF-16 标识符范围及既有差异清单均通过对拍，索引就绪新查、重复及编辑后性能相对基线无显著可重复回退。重复查询的微秒级变化及启动回退另列于完成记录。[前序验证记录](2026-11-28-cold-first-query-and-persistent-stubs.md#L493) · [导航性能对照](../PLANS.md#导航性能对照)

## 实现依据

### 证据来源与基线

- 实测日志覆盖 2026-11-28 北京时间 23:49:56.473–23:53:07.728 的单会话，共 191.255 s、135,847 行、27,358,977 B（27.36 MB），JSON 异常数为 0。日志上报 `0.1.0`，事件与本地 Release 哈希 `51aba5b7…` 支持现场使用 `e7e2235` 这一代。现场进程缺可执行路径、提交哈希及 profile，其二进制身份无法直接核验。[实测日志根因报告（231）][log-report] · [原始 JSONL][raw-log] · [本地 Release 记录](2026-11-28-cold-first-query-and-persistent-stubs.md#L493)
- Rust 审计提供基线源码、日志行、测试锚点及候选配额。文中的权重占比、配额和缩减后的字节数为例算或提案，真实对象分布与改动收益在实施后采集。[Rust 源码审计与设计蓝图（244）][rust-report]
- 安装包调研核查 GoLand **2026.3.0.1（`GO-263.7307.354`）**，安装根为 `E:/Apps/goland-2026.3.0.1.win`。下文 `@` 为方法内十进制 JVM 字节码偏移，JAR 路径相对于安装根。归档清单可查发布 JAR、类条目 SHA-256 与证据 ID。静态证据说明处理流程，运行时命中率、取消交接与导航耗时另行实测。[GoLand 安装包 REA 对照报告（249）][goland-report] · [REA 清单与哈希][rea-manifest]

### P0.1 大文件声明缓存与持久复用

**实测与现状。** 全会话有 7,952 次解析。以下九个文件贡献 4,509 次（56.7%）和 11 次 `source_read`，单文件各有 12–15 次 `persistent_hit`。`stub_cache.parse` 记入声明解析尝试，完整 AST 回退另有 flight 证据。4,529 次声明超限拒收中有 4,527 次可按同归属的时间和事件顺序唯一配对，4,507 次归于九文件。配对累计约 66.40 worker·s 解析与 140.38 worker·s 索引。逐条拒收的原始事件缺文件键和权重，九文件的实际分项及展示投影单独推过 1 MiB 的数量待采样。[日志报告][log-report] · [解析入口](../../src/semantic/shared_disk/parsing.rs#L272) · [拒收事件](../../src/semantic/shared_disk/trace.rs#L149)

| 脱敏文件 | 解析次数 | 持久命中 / 源读取 |
| --- | ---: | ---: |
| `h:dc7c115b75f2d7aa` | 1,122 | 14 / 1 |
| `h:2549ffd1b76996dc` | 1,017 | 14 / 1 |
| `h:d5f989dbd7e00898` | 799 | 13 / 1 |
| `h:d44b14322b7c5ade` | 668 | 15 / 1 |
| `h:3086a2bf4edeae01` | 262 | 13 / 1 |
| `h:ed8b16d23498c250` | 193 | 12 / 1 |
| `h:26c7b5b9804f4e8a` | 159 | 12 / 2 |
| `h:6ada7dc9a35c7e35` | 148 | 12 / 1 |
| `h:5396d209d3ef8739` | 141 | 14 / 2 |

共享声明普通池为 64 MiB、4,096 项，准入重量为 `SharedDeclarations::measure() + ContentKey.text.capacity()`，单项上限 1 MiB，超限结果只服务当次 flight。日志还记录了声明按字节淘汰 2,562 项。`IndexReader` 的 `RequestDeclarations` 达到 256 项或 16 MiB 会清表。审计中的约 256 KiB 源文件为 x64 例算，展示桶、字符串、符号投影和源文本同时计重时可以推过 1 MiB。九个热点文件的大小和分项占比将在准入点实测。[权重与准入](../../src/semantic/shared_disk/parsing.rs#L525) · [共享预算](../../src/semantic/shared_disk.rs#L49) · [请求内缓存](../../src/semantic/index.rs#L725) · [例算][rust-report]

**GoLand 对照。** 不同层使用各自限额，所查 Stub 的序列化、读回和 PSI 复用路径可处理超过 1 MiB 的 Stub。Rust 采用分层产物与有界保留，实际可复用大小和收益由样本决定。[GoLand REA 报告][goland-report]

| 机制 | 安装包依据与确认的规则 |
| --- | --- |
| VFS 与文件限额 | `lib/intellij.platform.core.jar` 的 `com.intellij.openapi.vfs.PersistentFSConstants.<clinit> @0–7` 与 `lib/intellij.platform.vfs.impl.jar` 的 `com.intellij.openapi.vfs.newvfs.persistent.PersistentFSImpl.shouldCacheFileContentInVFS @0–14` 将 1 MiB 用于 VFS 原文缓存。`plugins/go-plugin/lib/modules/intellij.go.impl.jar` 的 `com.goide.psi.GoFileSizeLimit.<init> @12/17`、`getLimits @5`、`com.goide.GoConstants.<clinit> @0–8` 及 `lib/intellij.platform.core.impl.jar` 的 `com.intellij.psi.SingleRootFileViewProvider.isTooLargeForIntelligence(VirtualFile, Long) @40–76` 对应 `.go`、`.go2` 默认 15 MiB 语言 PSI 与普通内容索引门槛。Go 实现的 `com.goide.highlighting.GoHighlightingSettingsProvider.shouldSkipHighlighting @58–72` 对应 2,560,000 B 的常规高亮和检查门槛，`lib/util_rt.jar` 的 `com.intellij.openapi.util.io.FileUtilRt.<clinit> @0–27` 对应 20 MiB 普通全文加载门槛。 |
| Stub 持久读回与复用 | `lib/intellij.platform.lang.impl.jar` 的 `com.intellij.psi.stubs.StubTreeLoaderImpl.readOrBuild @19/26/36` 优先读索引，`readFromVFile @105–116/139/149/250` 读单文件记录、核对长度后解码。`lib/intellij.platform.indexing.impl.jar` 的 `com.intellij.psi.stubs.SerializedStubTreeDataExternalizer.save @18–57` 与 `com.intellij.psi.stubs.SerializedStubTree.getStub @1–40` 按记录长度写读。`lib/intellij.platform.core.impl.jar` 的 `com.intellij.psi.impl.source.PsiFileImpl.getStubTreeOrFileElement @4–36/95–104/143–193` 和 `com.intellij.psi.impl.source.FileTrees.withStub @39–44` 体现已有结果复用、锁内复查及软引用保留。`com.intellij.psi.stubs.StubTreeBuilder.buildStubTree(FileContent, StubBuilderType) @18–61/194–203` 合并同一 `FileContent` 的构建。 |
| 裁剪与展示 | Go 实现 JAR 的 `com.goide.GoLightStubBuilder.skipChildProcessingWhenBuildingStubs` 在 AST `@13–20`、Light AST `@19–26` 跳过子树，`com.goide.GoLightStubBuilderKt.<clinit> @7/13/19/25/31` 列出 `BLOCK`、`LITERAL_VALUE`、`STRING_LITERAL`、`RAW_STRING`、`LITERAL`。`com.goide.tree.GoStructureViewFactory$Element.getChildrenBase @28/42` 缓存子 PSI，按需包装为视图节点。 |

**Rust 取舍。** 在 `SharedDeclarations::collect` 保留语义、诊断和修订校验所需字段。将 `WorkspaceSymbolProjection`、`DeclPresentation`、`package_doc` 作为同一源码修订下独立准入、按需单飞构建的展示数据。诊断口使用浅层 outline，完整展示复用同修订 AST 或源码以恢复嵌套成员。更新持久 Stub 编解码与格式版本，旧记录和损坏记录按正常 miss 重建。源文本仍由内容键强持有时继续计容量。首轮候选为普通池 64 MiB，加独立大对象 LRU 12 项、48 MiB、单项 4 MiB，两池计重上界 112 MiB。峰值工作集单独采样。准入时分别量测源文本、索引、outline、展示和其余声明数据，使用统一命中、发布、失效与弱文本绑定入口。请求内保留当前文件及小批次，超预算逐项淘汰，包索引用已有 Arc 持有必要声明。[声明构造与计重](../../src/semantic/shared_disk/declarations.rs#L89) · [符号入口](../../src/semantic/workspace_symbols.rs#L574) · [Stub 编解码](../../src/semantic/shared_disk/persistent/codec/declarations.rs#L23) · [大对象准入](../../src/semantic/shared_disk/parsing.rs#L593) · [请求内缓存](../../src/semantic/index.rs#L672)

**热文本路径。** `load_declarations`、`load_documentation` 的 `prefetched` 分支、`load_file_stub` 和 foreground 路径存在跳过持久查找的条件。统一先查内存声明或在途任务，再在 worker 用路径、工具链、读取票据和源字节 SHA-256 验证持久投影。命中时绑定当前捕获文本，保留按修订的负缓存、完成后修订复核以及完整解析推翻 Stub 的路径。哈希、读盘与解码在共享锁外进行。[加载入口](../../src/semantic/shared_disk.rs#L871) · [文档加载](../../src/semantic/shared_disk.rs#L949) · [持久读取与修订验证](../../src/semantic/shared_disk/persistent.rs#L177) · [前台路径](../../src/semantic/shared_disk/foreground.rs#L821)

### P0.2 活跃 Pull 与 Stage 2 槽

**实测。** `#680`（v58）在编辑后 61.686 ms 收到 Pull，Stage 1 分析 0.379 ms 并记录 `preview_unavailable`。Stage 2 排队共约 59.596 s，其中可运行等待 59.458 s，随后分析 9.327 s，RPC 用时 68.924 s，编辑至两个 `name.unresolved` 成功写入 stdout 为 68.986 s。报告记录的会话相对时刻为 t+101.230 s 可运行、t+160.689 s 上槽、t+170.016 s 写出。占槽的 `517/483` 和 `555/487` 分别对应已收到 Stage 1 的 `#551`、`#552`。前者占槽 74.799 s，后者从 t+98.658 s 开始，至 t+191.245 s 仍有工作记录，缺终态。按等待区间并集，`517/483` 的声明等待为 73.267 s，`555/487` 至日志尾为 90.454 s，`#680` 的 `580/577` 为 9.128 s，约占自身分析的 98%。[时间线及计时口径][log-report] · [日志行与代码核对][rust-report]

**GoLand 对照。** `lib/intellij.platform.lang.impl.jar` 的 `com.intellij.codeInsight.daemon.impl.EditorTrackerImpl.updateActiveEditors @145–163/196` 与 `com.intellij.codeInsight.daemon.impl.DaemonCodeAnalyzerImpl.getSelectedEditors @16/94–143/152–373` 筛选活动和符合条件的选中编辑器。`com.intellij.codeInsight.daemon.impl.DaemonListeners.lambda$new$0 @38–46`、`DaemonListeners$MyAnActionListener.beforeEditorTyping @58`、`DaemonListeners$2.beforeDocumentChange @81`、`DaemonListeners$8.beforeWriteActionStart @50` 在相关分支立即发起旧轮次取消。`DaemonCodeAnalyzerImpl.cancelAllUpdateProgresses @66–92` 更新取消代数，`com.intellij.codeInsight.daemon.impl.PassExecutorService$ScheduledPass.doRun @10–16/129–161` 和 `PassExecutorService.lambda$applyInformationToEditorsLater$0 @1–30/67–111` 复查执行与应用资格。`lib/intellij.platform.analysis.impl.jar` 的 `com.intellij.codeHighlighting.TextEditorHighlightingPass.isValid @34–66` 核对 PSI 和文档修改戳。候选经 `HashSet` 收集，实际释槽取决于协作取消检查点。Rust 夹具将测定具体交接时延。[GoLand REA 报告][goland-report] · [随包 JBR 取消字节码][jbr-cancel]

**Rust 取舍。** 在 `src/scheduler/diagnostics.rs` 根据实际订阅状态区分未响应 Pull 与已交付预览的后台后续。仅运行中的 `continue_pull && subscribers.is_empty()` 且无 Code Action 或待终态 Push 的兼容后续可成为抢占候选。编辑门控到期后，将可抢占时点纳入 `next_deadline`，同一时刻最多一个在途抢占，并沿用现有后台配额。匹配运行票据的退出确认负责释放槽，下一次兼容派发优先处理当前 Pull。若旧快照仍有效，保留原 `order` 重入队并给受保护的后台恢复机会。结果安装、响应、刷新继续校验完整当前 key 与运行票据。[唤醒截止](../../src/scheduler/diagnostics.rs#L687) · [槽位与排序](../../src/scheduler/diagnostics.rs#L910) · [预览后续](../../src/scheduler/diagnostics.rs#L1309)

### P1 大包准入、快照重排与预览原因

**实测。** 全会话有 `package_index` 超限拒收 5 次、按字节淘汰 12 次，`live_package_index` 超限拒收 1 次。`#248` 的 `h:265ce88fa3d9aa17` 有 672 个选中文件，持久包验证未命中。相邻 exact 和 live 超限事件缺包键、文件数及重量，归属及实际扫描数待新埋点确认。`173/170`、`163/160` 各有一次包索引超限，分别伴随 594、238 次声明生产。扫描的不同文件数另行计量。v22 连续八条 Pull 结束于 `-32801`，涉及七个 Stage 2，已耗 23.924 worker·s 和 490 次冷依赖解析，最后 `#555` 成功。触发点紧随其他文件打开或编辑，具体依赖指纹待补记。现有 `preview_unavailable` 31 次、`preview_unverified` 30 次，`#680` 的精确抑制分支待新增原因字段确认。[日志因果与局限][log-report] · [包索引和重试审计][rust-report]

**GoLand 对照。** `plugins/go-plugin/lib/modules/intellij.go.impl.jar` 的 `com.goide.stubs.types.GoNamedStubElementType.indexStub @74–85/133–174/183/208` 从单文件 Stub 写入 `pkg.symbol` 公开或私有倒排。`com.goide.psi.impl.GoReferenceBase.getVirtualFileIdsWithSymbol @27–43/54/76/93/109` 查 `pkg.symbol` 和 `pkg_test.symbol`，经 `lib/intellij.platform.indexing.impl.jar` 的 `com.intellij.psi.stubs.StubIndexEx.getContainingFilesIterator @44/53`、`lambda$getContainingIds$0 @8` 读候选 file ID。`com.goide.psi.impl.GoPackage.processFiles(Processor, Predicate) @49–84/111/136/179/194/214` 仍枚举目录子项，先判定候选才读取 PSI 和声明。`GoReferenceBase.getPackageFilePredicate @24–39/40–57/59–83` 与 `shouldFallbackToPackageFiles @10–20/49–63` 将补全或无名查询、Smart Mode 具名空结果、Dumb Mode 缺 Stub 路径区别处理。已查具名路径按符号键和单文件 Stub 存储，回退判断使用索引可靠性与单文件 Stub 可用性。[GoLand REA 报告][goland-report]

- **准入与快照。** exact/live 现各有单项 4 MiB、总额 16 MiB。exact 计包键和索引，热文本与持久 Stub 的键变体不同。live 还计文件路径和证明，两层可共享的索引本体当前各自计重。优先统一强摘要身份、压缩名池与候选文件序号并合并可共享的预算，按实测选择是否试用 32 MiB 总额、8 MiB 单项或按名分片，持久记录自己的 8 MiB 上限独立校验。诊断输入携带有序文件集、包和测试变体、overlay 修订、磁盘与 graph/watch 证明，有效时直接复用，缺证明时批量校验或按完整修订单飞构建。保持目标选择顺序、诊断首定义和类型范围的修订校验，只有完整证明可发布负查找。[准入](../../src/semantic/shared_disk.rs#L510) · [包证明](../../src/semantic/shared_disk/package_views.rs#L250) · [索引权重](../../src/semantic/package_index.rs#L104) · [快照查找](../../src/semantic/index.rs#L1483) · [快照验证](../../src/semantic/index.rs#L1589) · [持久上限](../../src/semantic/shared_disk/persistent/codec.rs#L18)
- **依赖重试和预览。** 汇合 `start_ready`、完成、预览计时器及 `revalidate_jobs` 的判断。完整目标修订一致时保留 Pull ID、`previousResultId` 和优先级，对依赖暂未就绪的任务合并等待，把依赖已变的任务按最新 key 有界重排。目标修订改变时按协议终止旧 Pull。worker 以类型化结果区分取消、磁盘 stamp 变化、旧源码或范围不可用、旧诊断无法安全验证及分析失败。调度端记录 key/stage 不符、空且不完整的预览、候选替换和订阅资格等实际分支。保留现有 `reason`，增加 `preview_reason`。跨依赖修订刷新前确认客户端最新可见的 preview key 和 result ID。[快照输入](../../src/semantic/diagnostics/inputs.rs#L163) · [失效与回包](../../src/scheduler/diagnostics.rs#L1547) · [`current_key`](../../src/scheduler/diagnostics.rs#L1904) · [预览合并](../../src/semantic/diagnostics/worker.rs#L196) · [保留验证](../../src/semantic/diagnostics/retention.rs#L108)

### P2 遥测模式、汇总与构建元信息

**实测与估算。** `shared_disk_*` 与 `stub_cache*` 合计 25,573,002 B，占原日志 93.47%。五类大项分别为 `shared_disk_flight` 13,927,996 B、`stub_cache` 4,244,369 B、`shared_disk_wait` 3,010,550 B、`shared_disk_lookup` 2,912,856 B、`shared_disk_lru` 1,463,476 B。模拟移除五类逐条与逐包 verify/ready/consumed，保留现有汇总后为 1,799,218 B，减少 93.42%。按七窗、每窗最多 6 KiB 估算约 1.842 MB。原日志已有 2,785 个 ≥20 ms 的 phase，支持设有界 Top-K。日志编码与文件写入走后台线程，现场缺同负载的分档数据，日志构造、编码或写盘的独立耗时待 A/B 测定。[字节统计及写入路径][log-report] · [模拟与分流设计][rust-report]

- **汇总与兼容。** 默认在 JSON 构造与路径哈希前分流，用固定维度汇总阶段、命中/加入/生产、等待、过期、拒收、淘汰和逐包结果。writer 每 30 s 输出一份跨线程汇总，并在关闭时冲刷最后的部分窗口。按成功完成的 flight 总耗时取每窗和整场会话的 Top-16，至少 20 ms 才入样。整场会话的全局 Top-16 随关闭汇总输出。超限样本记录脱敏对象键、可用的 `flight_id`、`weight_bytes`、`limit_bytes`、`source_capacity` 或 `file_count` 及相关分项。保留现有 RPC、诊断阶段、嵌入计数和存储关闭摘要。`RS_GOPLS_LOG_VERBOSE=1` 在会话启动时选择逐条模式，沿用事件结构、关联 ID 和脱敏。[事件入口](../../src/semantic/shared_disk/trace.rs#L32) · [来源读取事件](../../src/semantic/shared_disk/persistent.rs#L334) · [writer](../../src/telemetry.rs#L539)
- **构建身份。** 根 `build.rs` 注入编译期 Git SHA 和 Cargo `PROFILE`，跟踪实际 HEAD/ref，覆盖 worktree、分离 HEAD 及 CI 源码包注入，SHA 不可获得时写 `null`。`session_start` 输出 `git_sha`、`profile` 与启动时确定的 `mode`（`default` 或 `verbose`）。关闭日志时沿用原配置入口。[会话字段](../../src/telemetry.rs#L349) · [构建字段设计][rust-report]

## 实施步骤

1. **确认后建立回放与测量口径。** 固定源修订、回放输入及缓存初态，建立九文件冷热夹具、双槽取消夹具、672 文件包和依赖变化夹具。记录准入对象分项、查找范围、解析尝试、槽位和写出时间。先记录基线，再按同口径采候选结果。
2. **完成 P0.1。** 拆分核心和展示投影及持久记录，统一普通与大对象保留、发布及失效，替换请求内整表清空，打开经修订验证的热文本 Stub 路径。先用并发、重启和真实编辑夹具验证，再用真实分项校准配额。
3. **完成 P0.2。** 依据订阅状态及兼容槽实施取消、退出确认、交接和后台恢复，分别验证抢占成功、抢占对象保护、结果竞态和公平性。以可控 worker 测试明确事件顺序，再复测 `#680` 时间线。
4. **完成 P1。** 先压缩索引及证明，再决定是否调配额或分片，并让诊断快照优先复用可证明的索引。收敛诊断失效判定，补 `preview_reason` 并覆盖 v22 重放、真正编辑和 refresh 竞态。
5. **完成 P2。** 接入窗口汇总、慢 flight 与超限样本，添加详细模式及会话构建字段，逐条断言迁到显式 verbose，默认档覆盖摘要和关闭。用同一候选 Release 做三档体积、正确性和开销对照。
6. **执行完整回归。** 复跑 Cargo、CLI、13 条 Python 和同机 GoLand 对拍，按验收项记录命令、实际数值和原始产物链接，更新本计划的状态与完成记录。

## 验证计划

### 构建与回归

确认并实施后先跑包检查，再跑专项和整包测试，最后构建现场 Release。沿用环境配置的 Cargo 产物目录和项目约定的 toolchain、profile、features、target。以下命令为后续验证安排。[协作规则](../../AGENTS.md)

~~~powershell
cargo check -p rs-gopls --locked
cargo test -p rs-gopls --locked semantic::shared_disk
cargo test -p rs-gopls --locked semantic::package_index
cargo test -p rs-gopls --locked semantic::workspace_symbols
cargo test -p rs-gopls --locked semantic::diagnostics
cargo test -p rs-gopls --locked scheduler
cargo test -p rs-gopls --locked telemetry
cargo test -p rs-gopls --locked --test cli_stub_cache
cargo test -p rs-gopls --locked --test cli_telemetry
cargo test -p rs-gopls --locked
cargo build -p rs-gopls --release --locked
cargo fmt --all -- --check
git diff --check
~~~

- **缓存夹具。** 从空缓存测九文件的同修订解析次数，预热并正常关闭后启动新进程，分别让文本先驻留和从空内存开始测持久热命中。覆盖旧格式、损坏、同长度改写并恢复 mtime、替换、构建标签、`go.mod replace`、磁盘与 overlay 交错。复跑 C: 强 stamp 和 E: 弱 stamp 口径。表中同时记录每池的条目、计重、拒收原因、解析次数与进程峰值工作集。单测覆盖当前扫描工作集保持与安全淘汰。[CLI Stub 夹具](../../tests/cli_stub_cache.rs#L162) · [前序强弱 stamp 记录](2026-11-28-cold-first-query-and-persistent-stubs.md#L493)
- **调度与大包夹具。** 用可控时钟、worker 退出确认和阻塞门测试 `#680`、旧票据晚到、客户端取消、双槽保护和公平恢复。按同目标修订重放 v22，分别测试依赖已变和待就绪。用包索引可用及回退档对拍 672 文件夹具的缺名、单名和多候选，校验包变体、编辑和替换后完整结果，记录 `173/170`、`163/160` 类回放的准入与扫描计数。[样本与审计][rust-report]
- **遥测测试。** `telemetry_distinguishes_producer_join_and_hit`、`declaration_stubs_restart_and_invalidate_by_source_and_build_context` 显式在子进程开启 verbose。`configured_sessions_emit_private_jsonl` 验证双档脱敏、关联及生命周期。Python `test_pull_stage_upgrade_cache_and_refresh_lifecycle` 在默认档继续校验 `diagnostic_worker_done.shared_disk` 与五类逐条事件缺席。默认档覆盖 RPC 脱敏、窗口和关闭汇总、Top-16 阈值与容量，专门的满队列测试保持其显式溢出断言。[共享磁盘测试](../../src/semantic/shared_disk.rs#L1897) · [会话测试](../../src/telemetry/tests.rs#L19) · [CLI 遥测](../../tests/cli_telemetry.rs#L204) · [Python 诊断遥测](../../tools/test_diagnostic_telemetry.py#L555)
- **Release 回归。** 使用构建所得 Release 可执行文件和 Go 1.27.4，沿用前序原始记录中的工作目录、参数与语料，复跑 13 条 Python 命令。覆盖工作区回放、诊断遥测、诊断、代码操作、补全、定义、类型定义、Hover、符号（真实与合成各一）、实现（真实与合成各一）及层级。与既有 542 单元、4 CLI 通过及 1 项已标记忽略的计时测试核对。Python 实际调用和输出逐条记录。[前序 Python 命令与输出][python-baseline] · [前序回归结果](2026-11-28-cold-first-query-and-persistent-stubs.md#L493)

### 同负载遥测和诊断

- 固定回放顺序、工作区及 Go SDK、CLI 二进制哈希、缓存初态和日志关闭方式。重复采集关闭、默认、verbose 三档，逐档记录 JSONL 字节、行数、事件计数、解析异常、`log_dropped`、`queue_dropped`、原始路径扫描、CPU 与工作集。比较 `#680` 编辑、Pull、可运行、取消、确认、上槽、分析至 stdout 写出的各段。客户端接收和界面绘制另有采集时单列。
- 运行一轮同输入的基线 Release 以核对事件构成和字节可比性。分别列出 27,358,977 B 现场基线、重放基线、候选默认和候选 verbose 的实测值。汇总逐窗核对计数与关闭尾窗，`preview_reason`、超限分项和 Top-16 与同负载详细日志交叉检查。工作集以 rs-gopls 进程的峰值采样，若纳入 Go 子进程，另列进程集合和采样间隔。[原始现场基线][raw-log] · [日志报告][log-report]

### 运行中 GoLand 导航对拍

- 沿用同机 LocalChat `server` 修订 `532228d3d36bd9f0fffb4bda35c180485b2eadd6`、Windows amd64、Go 1.27.4、`GOWORK=off`、空 `GOFLAGS`、`CGO_ENABLED=1` 与离线模块缓存。固定双方版本、rs-gopls Release 提交及 SHA-256、搜索范围、10 个打开文件与 54 个光标，依历史顺序每处先定义再类型定义，执行 5 次预热、30 次重复、未保存插入及撤回。GoLand 固定 `GO-263.7307.354` 并在运行的 IDE 内实际执行导航，记录 Smart Mode 和索引状态。rs-gopls 记录空缓存、稳定持久命中与 `workspace/symbol("Sanitize")` 屏障。[导航性能对照](../PLANS.md#导航性能对照) · [历史同机采样](2026-11-28-cold-first-query-and-persistent-stubs.md#同机导航与混合负载)
- 每条比较完整目标 URI 集合和零基 UTF-16 标识符范围，单列搜索范围、落点、空结果及错误差异。历史每档完整样本与基线为 4,104/4,104，一致于 GoLand 的为 3,762/4,104，已知差异来自 9 个方法与光标组合，本轮用原清单核对。索引就绪后新查、重复、编辑与撤回复查分别报告 N、P50、P95 和 Max，只用结果一致样本比较双方耗时，并复验候选相对 `e7e2235` 的变化。前序记载的尾延迟差异保留独立记录。[前序完整目标与范围](2026-11-28-cold-first-query-and-persistent-stubs.md#L513) · [前序尾值](2026-11-28-cold-first-query-and-persistent-stubs.md#L587) · [逐样本基线][nav-baseline]
- 注明结果缓存与系统缓存状态、计时起止点，以及是否含 UI 或 LSP 往返。沿用 GoLand 从实际导航实现到提取范围、rs-gopls 从 stdio 发送到响应解码的历史口径，准备文档和光标在此次计时开始前完成。启动至首次正确结果用双方一致的起止点单列。若采峰值工作集，注明对应进程与采样方式。[导航性能对照](../PLANS.md#导航性能对照)

## 完成记录

2026-11-29 创建待确认计划，核对基线 HEAD、计划模板、三份完整前置报告及安装包相关类条目，并登记实测、静态依据与待验证事项。此次交付为计划文档，验收项保持待验证，实施和构建验证在明确确认后开始。

2026-11-29 用户确认计划，开始实施 Wave 1。

### Wave 1 · P0.1

- 共享声明准入计源码容量、`FileIndex`、浅层诊断 outline 及其余核心声明。普通池为 4,096 项 / 64 MiB，单项最多 1 MiB。超过 1 MiB 且不超过 4 MiB 时进入 12 项 / 48 MiB 的大对象池。两池复用同一声明加载、完整 AST 恢复和弱路径绑定。超过 4 MiB 时仍交付该次 flight，`shared_disk_lru` 记录脱敏键、实际重量、限额和四项计重。[声明缓存](../../src/semantic/shared_disk.rs) · [声明准入](../../src/semantic/shared_disk/parsing.rs)
- 工作区符号投影、声明文档与详情、包文档按源码修订惰性构建，同一修订合并并发请求。展示池独立计展示数据和源码容量，上限为 1,024 项 / 32 MiB。请求内核心声明按 256 项 / 16 MiB 加权 LRU 逐项淘汰，预算外单项保留到当前调用取用。[展示缓存](../../src/semantic/shared_disk/presentation.rs) · [请求内 LRU](../../src/semantic/index.rs)
- Stub 升至 v2。热文本在声明未命中时由声明 flight 校验路径、构建上下文、源码修订及 SHA-256，命中后直接复用。v1 的文件和包记录在访问时按 v2 重建。[持久复用](../../src/semantic/shared_disk/persistent.rs) · [格式及回归](../../tests/cli_stub_cache.rs)
- 九个合成热点文件每个首次解析一次，并发调用共享同一声明对象。按热点分布重放 4,507 次访问，新增声明解析为 0。九项共享准入重量为 1,050,512–1,083,280 B，合计 9,602,064 B。写入 v2 后以新缓存实例先载入全部九份文本，后台和前台声明路径的解析计数均为 0。夹具同时核对捕获文本保留原修订、编辑后文档更新、磁盘替换和构建上下文失效。[九文件测试](../../src/semantic/shared_disk/parsing/tests.rs)
- 前台 Hover 等待展示产物时沿用同一请求已经选定的顺序包扫描。后台构建的包索引可供后续请求使用，当前请求保留已记录的依赖，避免无关编辑在重放时取消 Hover。[前台导航回归](../../src/scheduler/tests/foreground_navigation.rs)
- 回归确认普通池、大对象池、展示池和请求内缓存逐项淘汰，超 4 MiB 仍交付且遥测重量分项与总额一致。工作区符号覆盖嵌套及接口成员的 UTF-16 范围，Hover 与补全／Resolve 对拍原始文档和签名，诊断 outline 保留重名、直接字段及字节范围。CLI 覆盖 v1 和截断 v2 记录自动重建，后续进程命中新记录。[展示与诊断对拍](../../src/semantic/shared_disk/declarations.rs) · [工作区符号回归](../../src/semantic/workspace_symbols.rs) · [CLI Stub 回归](../../tests/cli_stub_cache.rs)
- `cargo check -p rs-gopls --locked`、`cargo fmt --all -- --check`、`git diff --check` 通过。带 `--locked` 的定向测试分别通过共享磁盘 61 项、诊断 58 项、工作区符号 9 项、补全 50 项、Hover 11 项、请求内 LRU 2 项和前台导航 10 项。全包通过 549 项单元和 5 项 CLI（其中 `cli_stub_cache` 两项），零失败。既有的 Stage 2 计时对照测试默认忽略 1 项。
- Wave 1 两项验收已通过。现场 GoLand 对拍及 13 条 Python 命令列在整份计划的完整回归项。

### Wave 2 · P0.2 与 P1

- 2026-11-29 收到用户执行 Wave 2 的明确确认，沿用本计划的目标、范围和验收条件。
- **P0.2 抢占与恢复。** 两个 Stage 2 槽均由已交付预览且无订阅者的续跑占用时，编辑门控到期的高优先级 Pull 可取消一个兼容任务。匹配的退出票据释放槽位，等待中的 Pull 优先派发。旧任务保留队列顺序，带一次受保护的恢复机会。夹具覆盖真实 Pull、Code Action、待终态 Push、客户端取消、版本更新、连续高优先级 Pull 和大文件专用 lane。[调度实现](../../src/scheduler/diagnostics.rs) · [抢占夹具](../../src/scheduler/diagnostics/tests/preemption.rs)
- **P0.2 实测。** `#680` 受控内存连接，空槽和双槽占满从编辑至接收两个范围正确的 `name.unresolved` 分别为 201.3158 ms 和 201.9142 ms。占满档可运行至取消、取消至退出确认、确认至派发分别为 463.0、87.5、299.8 µs。测试保持另一旧任务占槽直至回包，验证旧任务恢复、公平顺序、过期安装 0 和重复终态 0。原始会话的 68.986 s 含现场依赖分析以及实际 stdout 写入。[调度专项日志][wave2-scheduler]
- **P1 包索引。** exact key 存储固定宽度摘要，源文本与持久 Stub 复用同一源码摘要身份。倒排将单候选内联，多候选使用 `u32` 序号。exact/live 各设 32 MiB 总额和 8 MiB 单项上限，共享同一索引 Arc 时各计一份本体。超限事件记录脱敏包键、文件数、索引和证明的重量。诊断随捕获的构建视图校验图代次、选中文件、overlay 声明修订、磁盘观测与工作区变更，校验通过直接复用共享 Arc。[索引结构](../../src/semantic/package_index.rs) · [快照验证](../../src/semantic/index.rs) · [准入与日志](../../src/semantic/shared_disk.rs)
- **P1 大包实测。** 672 文件夹具的索引本体为 5,203,810 B，exact/live 分别计 5,331,172 / 5,326,390 B。参考 `173/170`、`163/160` 的声明生产规模构造 594、238 文件代表回放，exact/live 分别计 5,011,450 / 5,005,420 B、2,270,158 / 2,258,432 B。三档热态缺名、单名分别访问 0 和 1 份候选声明，诊断每包一次 Windows 目录枚举，源码读盘、解析和超限回退均为 0。对拍完整目标、UTF-16 范围和诊断，覆盖 overlay、改盘、文件集、构建标签选中集及测试变体。历史日志使用脱敏键，现场包源码以合成夹具代表。[包索引专项日志][wave2-package]
- **P1 同版本重排与预览。** 受控 v22 回放的 8 次依赖变化均保存原 Pull，依赖稳定后 8 个原请求均收到当前完整报告。依赖导致的 `-32801`、过期安装和重复响应均为 0。每个请求最多重排 16 次，真正的目标源码修订或打开代次变化仍返回 `-32801`。已交付预览的更新以同一可见结果 ID 为依据。`preview_unavailable` 保留 `reason` 并添加 `preview_reason`，涵盖 retained diagnostics、上下文、取消、分析失败和候选报告状态，stdio 测试验证 `large_file_retention_budget`。[重排夹具](../../src/scheduler/diagnostics/tests/requeue.rs) · [Worker 归因](../../src/semantic/diagnostics/worker.rs) · [JSONL 测试](../../tools/test_diagnostic_telemetry.py)
- **Rust 回归。** `cargo check -p rs-gopls --locked` 通过。五组带 `--locked` 的专项测试通过，调度 30、语义诊断 59、包索引 6、共享磁盘 61、代码操作 46。全包 `cargo test -p rs-gopls --locked` 通过 563 项单元和 5 项 CLI，既有计时对照忽略 1 项。`cargo fmt --all -- --check` 与 `git diff --check` 通过。[全包日志][wave2-cargo]
- **Release 回归。** `cargo build -p rs-gopls --release --locked` 通过。以 Go 1.27.4 运行原 13 条 Python 回归命令，13/13 通过，合计 53.79 s。诊断遥测组 9/9，覆盖新增的超大文件预览日志和图加载后保留的 `context_wait_ms`。[逐条命令与结果][wave2-python]
- **现场导航。** 在运行中的 GoLand `GO-263.7307.354`（PID 13148、Smart Mode）采集 54 个光标及 4,104 个样本。LocalChat 修订和 Go SDK 沿用前序。用同机 `e7e2235` Release（SHA-256 `51aba5b7…`）与 Wave 2 Release（SHA-256 `41e44df0…`）按各自空缓存和稳定持久缓存重放。候选两档与旧版目标和零基 UTF-16 范围各一致 4,104/4,104，与 GoLand 各一致 3,762/4,104；九个既有差异沿用原清单。采集以 GoLand 导航动作至范围提取、rs-gopls stdio 往返至解码计时。持久缓存验证屏障为 616.799 ms（旧版）和 635.403 ms（候选），单列于索引就绪后的导航查询。[运行中 GoLand 原始数据][wave2-goland] · [导航统计、样本 N 与 Max][wave2-navigation] · [逐项目标和范围][wave2-nav-samples]

| 稳定持久缓存导航（P50/P95，ms） | N | GoLand | 旧版 | Wave 2 |
| --- | ---: | ---: | ---: | ---: |
| 定义，新查 | 49 | 1.444 / 25.390 | 0.188 / 0.923 | 0.202 / 0.633 |
| 定义，重复 | 1,470 | 0.155 / 0.301 | 0.169 / 0.292 | 0.164 / 0.306 |
| 定义，编辑后 | 49 | 21.384 / 74.473 | 0.440 / 1.764 | 0.481 / 0.931 |
| 定义，撤回后 | 49 | 36.692 / 115.522 | 0.450 / 1.663 | 0.418 / 0.922 |
| 类型定义，新查 | 50 | 0.904 / 14.152 | 0.204 / 1.374 | 0.203 / 1.001 |
| 类型定义，重复 | 1,500 | 0.120 / 0.220 | 0.182 / 0.303 | 0.175 / 0.314 |
| 类型定义，编辑后 | 50 | 1.805 / 53.451 | 0.215 / 1.283 | 0.205 / 0.602 |
| 类型定义，撤回后 | 50 | 1.225 / 76.421 | 0.198 / 1.478 | 0.200 / 0.612 |

- 稳定缓存另交替复测两轮，每档仍与旧版匹配 4,104/4,104。三轮编辑后 P95，定义由 1.584–1.764 ms 降至 0.888–0.931 ms，类型定义由 1.264–1.313 ms 降至 0.602–0.675 ms。重复查询 P95，定义为旧版 0.284–0.292 ms、候选 0.293–0.306 ms，类型定义为旧版 0.289–0.306 ms、候选 0.308–0.316 ms。整体「完整回归和现场导航」验收保留待核对，记录这项重复查询尾延迟变化。Wave 2 的 P0.2 和两项 P1 验收通过。[复测矩阵][wave2-navigation]

### Wave 3 · P2

- 用户明确确认继续实施 P2、复跑 Release、现场导航与本地提交。
- 默认档以固定维度累计查找、等待、flight 阶段、LRU、Stub 和逐包结果。写线程每 30 秒和关闭时输出 `cache_summary`。每窗最多保存 16 个总耗时至少 20 ms 的成功 flight，以及 16 个按缓存和脱敏键合并的超限样本。关闭汇总同时附会话全局 Top-16，保留声明源码容量或包文件数、最大计重分项和可用的 flight ID。读取源码时复用已有缓存锁内的 Stub 存在性检查。[计数与样本](../../src/telemetry/cache.rs) · [缓存事件](../../src/semantic/shared_disk/trace.rs)
- `RS_GOPLS_LOG_VERBOSE=1` 保留逐条事件和关联。开启日志的会话首行报告实际构建的 `git_sha`、`profile` 和会话 `mode`。先提交实现再构建、实测，最后单独提交结项记录，使二进制内嵌 SHA 可直接定位经实测的源码。[会话启动](../../src/telemetry.rs) · [构建脚本](../../build.rs)
- `cargo check -p rs-gopls --locked`、`cargo test -p rs-gopls --locked`、`cargo fmt --all -- --check`、`git diff --check` 和 `cargo build -p rs-gopls --release --locked` 均通过。全包 564 项单元和 5 项 CLI 通过，1 项既有计时用例按标记忽略。新增覆盖默认及详细模式、脱敏、实际声明超限、空闲写线程的定期汇总、20 ms 边界、跨窗 Top-16 和合并样本。[包检查][wave3-check] · [测试日志][wave3-test] · [Release 构建][wave3-build]
- 最终 Release 源码提交 `9fe30a50e23e997f08a148a22e9b8d3085a27a6b`，SHA-256 为 `4af195a55384f457384b70f35047d86969e15dd50975e65abda6d962d3655d1d`。使用同一个可执行文件进行以下 Release 验证。[实测二进制][wave3-binary]

#### Python Release 回归

Go 1.27.4 下沿用前序工作目录、参数与语料运行全部 13 条命令，均退出 0，合计 62.422 s。每条独立持久缓存，完整命令行及输出保存在同一份记录。[13 条命令和各项输出][wave3-python]

| 命令或语料 | 实际结果 | 耗时（s） |
| --- | --- | ---: |
| `check_workspace_updates.py`（diagnostics/completion/graph_refresh/actions） | 16/16 | 27.533 |
| `test_diagnostic_telemetry.py` | 9/9，含既有 8 项及 Wave 2 新增的大文件预览用例 | 13.006 |
| `check_goland_diagnostics.py` | 11/11 | 1.824 |
| `check_goland_actions.py` | 9/9 | 1.048 |
| `check_goland_completion.py` | 58 完整匹配，126 核心通过，68 例既有差异，0 失败 | 2.730 |
| `check_goland_definitions.py` · 定义 | 19 匹配，1 IDE 包落点 | 2.171 |
| `check_goland_definitions.py` · 类型定义 | 32 匹配，2 预期空结果 | 2.437 |
| `check_goland_hover.py` | 21/21 | 1.572 |
| `check_goland_symbols.py` · LocalChat | 每档 8 项大纲，20 项工作区查询通过 | 3.248 |
| `check_goland_symbols.py` · 合成语料 | 每档 5 项大纲，36 项工作区查询通过 | 1.431 |
| `check_goland_implementations.py` · LocalChat | 匹配 20 项 | 3.009 |
| `check_goland_implementations.py` · 合成语料 | 匹配 29 项 | 1.231 |
| `check_goland_hierarchy.py` | 20/20 | 1.182 |

#### 运行中 GoLand 导航

在同机运行的 GoLand `GO-263.7307.354`（PID 13148，Smart Mode）重新执行导航。LocalChat `server` 为 `532228d3d36bd9f0fffb4bda35c180485b2eadd6`，Windows amd64，Go 1.27.4，`GOWORK=off`、空 `GOFLAGS`、`CGO_ENABLED=1` 和离线模块缓存。用 54 个光标、每处先定义再类型定义、5 次预热、30 次重复、未保存编辑和撤回。GoLand 计实际导航至范围提取，LSP 计 stdio 发送至响应解码。表内只用两端结果一致的样本。[现场捕获][wave3-goland] · [逐目标及范围][wave3-nav-samples]

旧版 `e7e2235` 和候选各运行 1 轮空持久缓存及 4 轮稳定持久缓存。每轮与旧版的完整目标 URI 和零基 UTF-16 范围一致 **4,104/4,104**，与 GoLand 一致 **3,762/4,104**。九个既有差异未变，定义为 `blank-identifier`、`context-pointer-binder`、`import-qualifier`、`package-clause`、`package-qualifier`，类型定义为 `inituser`、`range-member`、`send`、`writeerror`。[导航矩阵][wave3-nav]

| 稳定持久缓存导航，P50 / P95 / Max（ms） | N/轮 | GoLand | 旧版四轮中位数 | 候选四轮中位数 |
| --- | ---: | ---: | ---: | ---: |
| 定义，新查 | 49 | 0.290 / 3.228 / 10.408 | 0.191 / 0.707 / 1.672 | 0.202 / 0.644 / 1.368 |
| 定义，重复 | 1,470 | 0.138 / 0.256 / 0.754 | 0.160 / 0.293 / 1.436 | 0.168 / 0.301 / 1.290 |
| 定义，编辑后 | 49 | 4.980 / 46.887 / 93.757 | 0.460 / 1.606 / 1.896 | 0.477 / 0.876 / 1.037 |
| 定义，撤回后 | 49 | 11.374 / 58.350 / 91.165 | 0.455 / 1.668 / 1.909 | 0.424 / 0.867 / 1.022 |
| 类型定义，新查 | 50 | 0.187 / 0.604 / 1.141 | 0.205 / 1.394 / 2.703 | 0.209 / 1.269 / 1.751 |
| 类型定义，重复 | 1,500 | 0.098 / 0.197 / 0.551 | 0.173 / 0.309 / 1.630 | 0.179 / 0.315 / 0.986 |
| 类型定义，编辑后 | 50 | 0.840 / 47.707 / 56.937 | 0.201 / 1.371 / 1.495 | 0.196 / 0.562 / 0.822 |
| 类型定义，撤回后 | 50 | 0.947 / 46.276 / 60.189 | 0.199 / 1.275 / 1.637 | 0.185 / 0.553 / 0.799 |

索引就绪后，重复查询 P95 的中位数分别增加 0.008 和 0.006 ms，定义四轮范围由 0.278–0.295 变为 0.295–0.310 ms，类型定义由 0.301–0.319 变为 0.303–0.325 ms。编辑后与撤回后的 P95 四轮均改善。另计 `workspace/symbol("Sanitize")` 屏障，暖态由 607.766–637.225 ms 增至 657.084–669.836 ms，冷态 683.699 → 689.578 ms。启动至首个正确导航结果在候选也较慢，冷态约 1.257 s 对 1.030 s，暖态候选 0.691–1.043 s 对旧版 0.627–0.675 s。现场 GoLand 已经运行且索引就绪，只有导航动作计时。[逐轮性能与启动记录][wave3-nav]

#### 三档遥测回放

历史 JSONL 有 2,107 份项目源文件和 844 次 RPC，记录了脱敏键及编辑版本。请求参数和编辑正文无法从日志还原。以 2,107 份 Go 文件、537 个项目包、80 次编辑、813 个 RPC、九个大文件和一个超限声明构造固定回放，在同机 Go 1.27.4 上用同一工作区和时间表比较旧版与候选。每档启动新进程，候选各档从逐字节一致的持久缓存副本开始。旧版与候选使用各自格式的持久记录。同机系统文件缓存未强制清空。[回放工具][wave3-telemetry-harness] · [历史实测][raw-log]

复核历史 135,847 行、27,358,977 B。对历史文件离线移除五类逐条记录及三个逐包事件后，剩余 1,799,218 B，降幅 93.42%，该试算未加新汇总。当前受控回放的实际减量分别以同输入旧版、同候选 verbose 和历史字节数报告。历史原会话的缓存抖动量不同。

两轮候选压力回放使用同一份 2,013 条持久记录（1,331,064 B），第二轮反转模式顺序。总耗时为进程启动至退出，活动耗时扣除客户端固定节奏的等待，RPC P95 从发送请求至解码响应。CPU 与峰值工作集只统计 rs-gopls 进程，分项保存在回放报告。[压力回放原始结果][wave3-telemetry]

| 档位 | JSONL 字节 | 行数 | 总 / 活动耗时（s） | RPC P95（ms） | 存储 `queue_dropped` |
| --- | ---: | ---: | ---: | ---: | ---: |
| 旧版同输入 | 7,128,403 | 35,261 | 43.951 / 18.537 | 71.689 | 2,360 |
| 关闭，第 1 轮 | 0 | 0 | 39.469 / 12.064 | 69.859 | 无日志 |
| 默认，第 1 轮 | 1,707,210 | 4,808 | 39.751 / 12.335 | 69.772 | 1,811 |
| verbose，第 1 轮 | 14,152,701 | 73,056 | 39.446 / 12.119 | 69.714 | 1,796 |
| 关闭，第 2 轮 | 0 | 0 | 39.537 / 12.155 | 70.663 | 无日志 |
| 默认，第 2 轮 | 1,707,569 | 4,808 | 39.510 / 12.172 | 69.698 | 1,810 |
| verbose，第 2 轮 | 14,154,852 | 73,056 | 39.526 / 12.095 | 71.017 | 1,854 |

默认两轮均较历史 27,358,977 B 少 93.76%，较同输入旧版少 76.05%，较同轮 verbose 少 87.94%。默认相对关闭的活动耗时分别增加 2.24% 和 0.13%，verbose 变化为 +0.46% 和 −0.50%。候选 CPU 约 11.83–12.39 s，峰值工作集 93.89–95.43 MiB。所有启用日志档的 JSON 解析失败、`log_dropped`、原始路径泄漏均为 0。候选默认和 verbose 均有 813 个 RPC 接收和 160 个诊断 worker 完成事件。

默认在 30,002.611 / 30,001.531 ms 产出窗口汇总，并在 39,514.926 / 39,494.076 ms 产出关闭汇总。两轮各包含两个符合阈值的慢 flight，排序一致地汇入会话 Top-16。第 1 轮分别为 267.17 ms 的展示 flight、214.32 ms 的声明 flight。超限样本有 `h:` 键、flight ID、14,160,650 B 重量、4,194,304 B 限额、5,639,630 B 源容量，最大分项 `file_index` 为 6,875,301 B。默认无五类逐条事件和三个逐包事件，verbose 保留逐条事件和关联 ID。两种启用档的 `session_start` 均报告实现提交 SHA、`release` 和合适的模式。

串行预热补齐 amd64 选中的普通源文件，保留一个用于验证超限样本的冷文件。同负载默认档为 1,709,371 B、4,808 行，`log_dropped` 和路径泄漏为 0，存储 `queue_dropped` 降至 2，写入 408 条。磁盘差分显示 406 条已有包记录被重写，另有一个新包记录和一个超限源文件的记录。快照中已有的文件记录内容保持一致。[预热后的默认对照][wave3-stabilized]

用上一轮已更新的包证明重新制作缓存快照，仍保留相同的冷超限文件。相同负载下，默认档为 1,710,537 B、4,808 行，历史体积降幅 93.75%，`log_dropped` 和路径泄漏均为 0。存储写入 418 条，`queue_dropped` 再次为 2。周期和关闭汇总分别在 30,003.680 和 39,402.690 ms 输出，会话记录 258.03 和 213.27 ms 的慢 flight 并重现超限样本。[重复预热后的复测][wave3-converged]

2026-11-29，Wave 3 实现、构建、Python 与现场导航验证均已交付。整份计划处于「受阻」，完成日期待填写。宽范围工作区符号扫描仍触发大量包证明写入，充分预热后的两次复测均未达到存储队列零丢弃。恢复验收需排查包记录重写及有界队列的写入准入，并用同一回放及匹配缓存初态重新核验三档 `queue_dropped`。[存储准入](../../src/semantic/shared_disk/persistent/store.rs) · [包记录提交](../../src/semantic/shared_disk/persistent/package.rs)

2026-11-29 用户编辑器实测确认无问题，接受已记录的微幅/非阻塞尾差并结项

[log-report]: /C:/Users/rick/.gemini/antigravity-cli/brain/6241ac94-44b9-4565-8ea2-45fe75a34c2e/.system_generated/steps/231/output.txt
[rust-report]: /C:/Users/rick/.gemini/antigravity-cli/brain/6241ac94-44b9-4565-8ea2-45fe75a34c2e/.system_generated/steps/244/output.txt
[goland-report]: /C:/Users/rick/.gemini/antigravity-cli/brain/6241ac94-44b9-4565-8ea2-45fe75a34c2e/.system_generated/steps/249/output.txt
[raw-log]: /C:/Users/rick/Downloads/rs.jsonl.txt
[rea-manifest]: /C:/Users/rick/AppData/Local/Temp/goland-2637307354-large-decl-rea/rea-manifests.json
[jbr-cancel]: /C:/Users/rick/AppData/Local/Temp/goland-263.7307.354-daemon-readonly/ForkJoinTask.original.txt
[python-baseline]: /C:/Users/rick/AppData/Local/Temp/rs-gopls-p34-scheme1-20261128/validated/python/report.json
[nav-baseline]: /C:/Users/rick/AppData/Local/Temp/rs-gopls-p34-scheme1-20261128/final/p34-sample-comparison.json
[wave2-scheduler]: /C:/Users/rick/AppData/Local/Temp/rs-gopls-wave2-20261129-e5d45190/cargo-scheduler-diagnostics.log
[wave2-package]: /C:/Users/rick/AppData/Local/Temp/rs-gopls-wave2-20261129-e5d45190/cargo-semantic-package_index.log
[wave2-cargo]: /C:/Users/rick/AppData/Local/Temp/rs-gopls-wave2-20261129-e5d45190/cargo-test-full.log
[wave2-python]: /C:/Users/rick/AppData/Local/Temp/rs-gopls-wave2-20261129-e5d45190/python-final/report.json
[wave2-goland]: /C:/Users/rick/AppData/Local/Temp/rs-gopls-wave2-20261129-e5d45190/goland.json
[wave2-navigation]: /C:/Users/rick/AppData/Local/Temp/rs-gopls-wave2-20261129-e5d45190/p34-summary.json
[wave2-nav-samples]: /C:/Users/rick/AppData/Local/Temp/rs-gopls-wave2-20261129-e5d45190/p34-sample-comparison.json
[wave3-check]: /C:/Users/rick/AppData/Local/Temp/rs-gopls-wave3-20261129-verification/cargo-check.log
[wave3-test]: /C:/Users/rick/AppData/Local/Temp/rs-gopls-wave3-20261129-verification/cargo-test.log
[wave3-build]: /C:/Users/rick/AppData/Local/Temp/rs-gopls-wave3-20261129-verification/cargo-build-release.log
[wave3-binary]: /C:/Users/rick/AppData/Local/Temp/rs-gopls-wave3-20261129-verification/candidate-rs-gopls.exe
[wave3-python]: /C:/Users/rick/AppData/Local/Temp/rs-gopls-wave3-20261129-verification/python/report.json
[wave3-goland]: /C:/Users/rick/AppData/Local/Temp/rs-gopls-wave3-20261129-verification/goland.json
[wave3-nav]: /C:/Users/rick/AppData/Local/Temp/rs-gopls-wave3-20261129-verification/p34-summary.json
[wave3-nav-samples]: /C:/Users/rick/AppData/Local/Temp/rs-gopls-wave3-20261129-verification/p34-sample-comparison.json
[wave3-telemetry-harness]: /C:/Users/rick/AppData/Local/Temp/rs-gopls-wave3-telemetry/replay.py
[wave3-telemetry]: /C:/Users/rick/AppData/Local/Temp/rs-gopls-wave3-telemetry/baseline-full/report.json
[wave3-stabilized]: /C:/Users/rick/AppData/Local/Temp/rs-gopls-wave3-telemetry/stabilized/report.json
[wave3-converged]: /C:/Users/rick/AppData/Local/Temp/rs-gopls-wave3-telemetry/converged/report.json
