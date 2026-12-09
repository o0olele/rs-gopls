# 补全性能优化（P0 + P1 + P2）

| 项目 | 内容 |
| --- | --- |
| 状态 | 已完成 |
| 创建日期 | 2026-12-09 |
| 用户确认 | 已确认（2026-12-09；要求切分支并按每个小节提交） |
| 更新日期 | 2026-12-09 |
| 完成日期 | 2026-12-09 |

## 目标与范围

基于真实使用日志 [rs.jsonl.txt](../../rs.jsonl.txt)（对应提交 `a0e7364`，49 次 `textDocument/completion`，16 次 > 100 ms，10 次 > 300 ms，5 次 > 1,000 ms，最慢 **2,040.56 ms**）定位出的三大核心瓶颈，实施 **P0 + P1 + P2** 三阶段协同优化，消除热态编辑下的秒级补全卡顿与主循环阻塞：

1. **P0 — `local_candidates` 热声明复用、请求内缓存与细粒度埋点**
   - 解决最慢 5 次补全（1.08–2.04 秒，98.43% 耗时在 `local_candidates`）中单次请求产生 **15,072–28,542 次共享声明命中**、约 **3× 互斥锁获取**及每次命中最多 **2 次 `fs::metadata`** 的性能放大问题。
   - 引入独立于 256 项 / 16 MiB LRU 的请求内轻量声明读集与交付边界复核，为普通补全路径启用请求级 symbol memo 与原始成员声明复用，并在回退全包遍历后构建请求私有 `PackageDeclIndex`。
   - 为 `local_candidates` 补充细分子阶段与元数据复核计时/计数，保留既有 JSONL 字段兼容性。
2. **P1 — `expected_weight` 无损方法集剪枝与请求内键缓存**
   - 解决 `#1207` 中 `same_package` 1,060.89 ms 内 `expected_weight` 独占 **1,007.98 ms** 的接口方法集评分热点。
   - 按期望接口所需方法名剪枝候选方法集枚举（早停 + 避免为无关方法构造签名键），归一化 `MemoType` 外层标记并增加请求内精确键/底层键/签名缓存，同时补充评分细粒度观测指标与阈值计数（**本期默认纯无损，不启用会改变排序的有损截断**）。
3. **P2 — `semanticTokens/full` 异步化与主循环事件优先级治理**
   - 解决主循环同步执行 `semanticTokens/full`（Avg 336.23 ms、P95 1,425.71 ms、Max 1,987.07 ms，单次最多重放 92–115 次）导致补全结果回收延迟 **64–70 ms**、`didChange` 派发排队最高 **75.05 ms**、`completionItem/resolve` 排队 **75.37 ms** 的主循环队头阻塞问题。
   - 将 `semanticTokens/full` 迁至独立双槽只读快照 worker（支持按文档最新修订复用、依赖让出重投、协作取消、`ContentModified`/`RequestCancelled` 终态管理与后台编码），并调整 `main.rs` 调度顺序将补全结果回收置于文档高亮、语义标记与诊断之前，辅以公平轮次防饥饿。

### 变更边界与非目标

- **不在本期范围**：P3 自动导入冷态预筛读盘优化（`#127` / `#516`）与客户端弹窗渲染优化；本期不修改 `completionItem/resolve` 的协议语义，也不改变补全排序启发式分值（`+5 / +4 / 0`）和插入文本。
- **待用户确认的设计取舍**：
  1. **P1 预算策略**：默认仅做**纯无损优化 + 预算阈值观测日志**（如 20 ms / 128 次昂贵未命中触发观测计数但不截断），保证候选顺序、去重胜者与插入文本 100% 等价；是否需要同时实现可选的截断模式？
  2. **P2 并发与公平参数**：默认采用 **2 个独立 `semanticTokens` worker 槽位** + 主循环每处理 **8 个常态事件**触发 1 次公平轮次；是否在验收阶段按实测微调。
  3. **GoLand 实测对照**：验收阶段默认执行 `cargo check -p rs-gopls`、全量受影响测试及合成 release 压测；若本机同时运行 GoLand，可按 [导航性能对照](../PLANS.md#导航性能对照) 补录对拍数据。

## 验收标准

### P0 验收标准

- [x] **细粒度埋点可见**：`completion_profile` 与 `completion_worker` 新增 `local_candidates` 子阶段（`visible_bindings`、`unqualified_locals`、`selector_receiver`、`selector_members`、`imported_scope`、`struct_literal_fields`）及 `metadata_recheck` / 缓存驱逐 / symbol memo / 包索引回退计数，且原有字段与脱敏/汇总语义兼容。
- [x] **单请求免重复校验与回退复用**：普通热路径中，同一来源版本的每个唯一路径在单次补全内至多执行 1 次候选期验证与 1 次最终 `validate_disk` 复核；同一包完整覆盖有序文件选择形成私有 `PackageDeclIndex` 后，后续查找跳过全包逐文件遍历。
- [x] **热点合成压测达标**：在 320 文件大依赖包（触发 256 项上限）和 20–28 MiB 声明权重（触发 16 MiB 上限）两类合成热查复现用例上，共享声明命中数、互斥锁获取数与元数据探测次数各下降 **≥ 90%**，`local_candidates` P95 下降 **≥ 80%**；轻型共同样本 P95 回归 **≤ 10%**。
- [x] **缓存一致性与语义零回归**：在 `validate_disk` 钩子前改写已读文件（覆盖正命中、阴性查找、包索引剪枝文件、版本冲突）、overlay 新增同名声明、测试包切换、取消、点导入、泛型替换、指针方法与嵌入菱形歧义场景下，不返回陈旧或错误候选，LSP 完整候选、顺序、`sortText`、编辑范围与 `isIncomplete` 与基线等价。

### P1 验收标准

- [x] **方法集无损剪枝**：期望接口评分仅收集期望接口所需方法拼写（`visible_members_matching`），候选侧为无关方法构造的签名数为 **0**；保留完整嵌入遍历、浅层字段遮蔽、不可用指针方法、同深冲突与跨包未导出方法包身份语义。
- [x] **请求内键缓存生效**：`MemoType` 归一化最外层 `addressable`/`type_expression` 并缓存精确键、底层键与所需方法签名（递归键纳入剩余深度保留 16 层截断，方法集缓存保留查找包语境，取消/失败不入缓存）；重复类型每个归一化键只做一次完整评分，且在同请求的导入批次间继续复用。
- [x] **压测与等价性达标**：在 256 泛型接收者 × 32 无关方法 × 1,024 候选的合成方法集压测用例中，`expected_weight` P95 下降 **≥ 80% 且 ≤ 50 ms**；普通热查 P95 回归不超过 **max(10%, 2 ms)**；完整响应（候选身份、顺序、`sortText`、替换范围、插入与附加编辑、`isIncomplete`）与基线逐项等价。

### P2 验收标准

- [x] **`semanticTokens/full` 迁出主循环**：通过独立双槽异步 worker 执行，主线程提交与结果回收各自处理耗时 **P95 ≤ 2 ms**；遇到缺失共享依赖或待完成打开解析时释放槽位并在依赖就绪后重投，同文档同修订多请求共享计算并独立应答。
- [x] **并发取消与终态正确**：有效 `didChange` 立即摘除同文档旧修订请求返回 `-32801 ContentModified`；`$/cancelRequest` 摘除对应 ID 返回 `-32800 RequestCancelled` 并在最后一个订阅者离开时取消 worker；覆盖连续 v1/v2/v3 编辑、取消与结果同时就绪、关闭后同版本重开、迟到结果、worker 断连与 shutdown；保留冷启动局部 token + `SemanticRefresh` 与大文件 typed 响应。
- [x] **主循环防阻塞与防饥饿**：`main.rs` 常态顺序将补全结果回收置于文档高亮、语义标记与诊断之前，并加入 8 事件公平轮次防止后台源饥饿；与重型 `semanticTokens/full` 重叠的编辑窗口内，补全 `result_queue_ms` **P95 ≤ 5 ms**，`didChange` 与 `completionItem/resolve` 的 `dispatch_queue_ms` **P95 ≤ 10 ms**（文件监视 75 ms 合并窗口单列）。

## 实现依据

### 1. 现场日志证据（[rs.jsonl.txt](../../rs.jsonl.txt)）

- **P0 证据**：最慢 5 次补全（`#194` 2,040.56 ms、`#168` 1,963.95 ms、`#1260` 1,961.69 ms、`#545` 1,910.59 ms、`#1207` 1,082.49 ms）均满足 `disk_reads = 0`、`full_parses = 0`、`declaration_parses = 0`、`workspace_wait_ms = 0`、`completion_worker.queue_ms ≤ 0.012 ms`，但共享声明缓存命中达 **15,072–28,542 次**，且共享锁获取数严格符合 `3 × 声明命中数 + 1/2/14`（对应 `load_cached_core` 查 `large_core` 锁 `files` → `validates_read` 调 `fs::metadata` 并 `cached_core_for_bytes` 再锁 `files` → 锁 `parsed` 命中声明 → `remember_declarations` 再次校验票据调第二次 `fs::metadata`）。
- **P1 证据**：`#1207` 的 `local_candidates` 1,082.69 ms 中 `same_package` 占 1,060.89 ms，其中 `expected_weight` 独占 **1,007.98 ms**（聚合评分缓存仅命中 1 次）；`#1260` 的 `expected_weight` 占 88.73 ms。
- **P2 证据**：62 次 `semanticTokens/full` Avg **336.23 ms**、P95 **1,425.71 ms**、Max **1,987.07 ms**（`#1263` 执行 823.08 ms + 重放 92 次、`#204` 执行 1,527.04 ms + 重放 115 次），导致 `#194` / `#1260` 补全结果回收多等 **64.02 / 70.05 ms**、`didChange` 派发最高等 **75.05 ms**、`completionItem/resolve` `#1281` 执行仅 0.11 ms 却排队 **75.37 ms**。

### 2. Go 语言规范与 LSP 3.17 语义约束

- **Go 选择器与方法集**（[Selectors](https://go.dev/ref/spec#Selectors)、[Method sets](https://go.dev/ref/spec#Method_sets)）：
  - 复用按 `(package.id(), receiver)` 缓存的**有序原始成员声明**时，每条嵌入路径仍必须独立应用可见性、泛型实参替换、值/指针接收者与可寻址性、方法表达式接收者、最浅层遮蔽与同深歧义规则；不可跨路径或跨包合并已过滤结果。
  - 接口实现判定中，可寻址的值类型 `T` 不能靠隐式取址满足要求指针接收者的方法；未导出方法必须比对声明包身份。
- **Go 类型身份与赋值兼容**（[Type identity](https://go.dev/ref/spec#Type_identity)）：
  - 类型别名保持底层类型身份，命名定义类型即使底层类型相同也具有独立身份；方法集与类型键缓存必须保留查找包语境与泛型实参，保留现有 16 层递归截断深度。
  - 保留现行补全评分规则（精确/接口匹配 `+5`、底层/数值族/`nil` 启发式 `+4`、函数直接匹配 `+5` 插入函数名否则按唯一返回值加分）。
- **LSP 3.17 请求取消与语义标记**（[CancelRequest](https://microsoft.github.io/language-server-protocol/specifications/lsp/3.17/specification/#cancelRequest)、[Completion](https://microsoft.github.io/language-server-protocol/specifications/lsp/3.17/specification/#textDocument_completion)、[SemanticTokens](https://microsoft.github.io/language-server-protocol/specifications/lsp/3.17/specification/#textDocument_semanticTokens)）：
  - 被取消或因文档内容变更作废的请求必须返回对应响应（`-32800 RequestCancelled` / `-32801 ContentModified`），由主循环独占终态判定以防重复响应或遗漏响应。
  - `semanticTokens/full` 保持 `full: true`、空 `resultId`、增量位置编码、冷启动局部结果 + `workspace/semanticTokens/refresh` 及大文件 typed JSON 编码格式不变。

### 3. Rust 模块与实现取舍

- **P0 模块**：
  - 埋点：`src/semantic/completion/mod.rs`、`src/semantic/completion/candidates.rs`、`src/semantic/completion/profile.rs`、`src/scheduler/completion.rs`、`src/telemetry.rs`（高频计数在线程本地累加，仅在粗粒度阶段边界合并入 profile，避免锁放大）。
  - 请求内读集与交付复核：`src/semantic/index.rs`、`src/semantic/shared_disk.rs`、`src/semantic/shared_disk/presentation.rs`、`src/semantic/completion/worker.rs`（在 `CompletionRead` 维护独立于 256 项 LRU 的轻量读集，建议预算 4,096 路径 / 2 MiB，记录首次版本证明与弱引用；同一快照免重复 stat，交付前在 `validate_disk` 对唯一依赖统一做一次新鲜复核）。
  - Symbol memo 与私有包索引：`src/semantic/resolver.rs`、`src/semantic/snapshot.rs`、`src/semantic/package_index.rs`（普通补全显式开启限定于单次 resolver 生命周期的 symbol memo 及 `(package.id(), receiver)` 原始成员声明缓存；在回退遍历完整覆盖有序包文件且全部可信时，顺手构造请求私有 `PackageDeclIndex` 供后续查找复用，避免首查预加载冷文件）。
- **P1 模块**：
  - `src/semantic/completion/expected.rs`、`src/semantic/completion/candidates.rs`、`src/semantic/completion/profile.rs`（保存期望接口方法原始拼写、未导出方法包身份与签名，通过 `visible_members_matching` 按名剪枝；`MemoType` 剥离最外层 `addressable`/`type_expression` 并缓存精确键/底层键/签名；仅写完整结果，不缓存取消或暂态失败）。
- **P2 模块**：
  - `src/scheduler/semantic_tokens.rs`（新增）、`src/scheduler.rs`、`src/dispatch.rs`、`src/semantic.rs`、`src/semantic/snapshot.rs`、`src/semantic/editor/semantic_tokens.rs`、`src/main.rs`、`src/rpc_telemetry.rs`、`src/protocol.rs`、`src/transport.rs`。
  - 捕获拥有所有权的快照输入（`Arc<Workspace>`、overlay revision、`PendingOpen::read_snapshot()`、包文件选择、磁盘变化、待处理 watch 与包视图 epoch），worker 持独立 parser 与临时索引，交付前由 worker 复核实际读集、主循环核对代次与 75 ms watch 门控。
  - 主循环 `select_biased!` 常态顺序调整为：`客户端 FIFO → graph 更新 → workspace timer → open parse → completion result → document highlight result → semantic tokens result → diagnostics result → diagnostics timer → wake/search/idle`，每 8 个常态事件执行 1 次公平探测轮次。

### 4. 待验证推断

- 当前脱敏日志未记录 `local_candidates` 内各子分支耗时与 256 项工作集驱逐计数，因此 `#194/#545/#1260` 究竟由 `unqualified_locals` 还是 `selector_members` 主导，需在 P0 埋点落地后由合成复现与真实日志二次验证。
- `semanticTokens/full` 异步化后新增并行 worker 线程，对共享磁盘缓存与 CPU 的竞争影响需在重放基准中一并观测。
- 2 个 `semanticTokens` worker 槽位、4,096 路径 / 2 MiB 读集预算和 8 事件公平配额均为初版参数，待基准测试验证后按需微调。

## 实施步骤

按文件依赖分三波推进（Wave 1 并行处理无冲突的 P0 与 P2；Wave 2 在 P0 基础上落地 P1 以避免 `candidates.rs`/`profile.rs` 冲突并准确测量净收益；Wave 3 联合验证与基准对拍）：

1. **Wave 1A — P0：补全细粒度埋点、请求内读集、symbol memo 与私有包索引**
   - 先落细粒度埋点（`local_candidates` 子阶段、`metadata_recheck`、缓存驱逐与回退原因计数）和两类合成压测基线用例（320 文件条目超限 + 20–28 MiB 字节超限），记录优化前基线指标。
   - 在 `CompletionRead` 实现独立于 LRU 的请求内读集与弱引用复用，接入 `filtered_index` / `index_navigation_file` / `remember_declarations` 去重 stat，并将唯一依赖接入 `validate_disk` 最终复核。
   - 为普通补全启用请求级 `symbol memo` 与 `(package.id(), receiver)` 原始成员声明缓存，在回退全包遍历可信时晋升为请求私有 `PackageDeclIndex`。
   - 补齐缓存一致性、竞态改写、Go 语义与遥测序列化单测，运行 `cargo check -p rs-gopls` 及相关测试。
2. **Wave 1B — P2：`semanticTokens/full` 异步化与主循环调度优先级**（与 Wave 1A 并行）
   - 提取 `semanticTokens/full` 拥有所有权的快照输入与 worker 执行路径，新增 `src/scheduler/semantic_tokens.rs`（双槽 worker、按文档最新修订共享、依赖让出重投、协作取消、读集复核、后台编码与跨线程 telemetry）。
   - 替换 `src/dispatch.rs` 同步入口，接入 `src/scheduler.rs` 的编辑/取消/关闭/失效/预热协调，保持冷启动局部返回 + `SemanticRefresh` 与 typed 响应不变。
   - 调整 `src/main.rs` 事件循环分支优先级（补全回收前移）并引入 8 事件公平轮次。
   - 补齐 gate 并发测试、连续编辑/取消/重开/断连/无 watcher 磁盘改写/公平轮次测试，运行 `cargo check -p rs-gopls` 及相关测试。
3. **Wave 2 — P1：`expected_weight` 无损剪枝与请求内键缓存**（Wave 1A 合并后执行）
   - 在 `expected.rs` 保存期望方法原始拼写、未导出方法包身份与签名，改用 `visible_members_matching` 剪枝并早停；断言/类型分支未命中直接返回 `0`，非函数期望跳过匿名 `func` 直接评分。
   - 归一化 `MemoType` 最外层 `addressable`/`type_expression`，补充请求内精确键、底层键与所需方法签名缓存（保留 16 层深度截断与包语境），随 `SymbolSearch` 贯通导入批次。
   - 在 `profile.rs` 补充 `expected_weight` 细分耗时/命中/阈值观测计数，补齐方法集语义、泛化缓存与压测单测，记录优化前后对比数据。
4. **Wave 3 — 集成回归、Release 基准压测与计划更新**
   - 运行完整受影响测试集及 release 构建合成基准（记录索引就绪首查、预热 5 次后 30 次复查、编辑后首查的 P50/P95 及重叠 `semanticTokens` 窗口下的 `result_queue_ms` / `dispatch_queue_ms`）。
   - 若本机有运行中的 GoLand，按 [导航性能对照](../PLANS.md#导航性能对照) 核对共同样本可见结果与耗时。
   - 更新本计划验收勾选与完成记录。

## 验证计划

- **增量编译与单元/集成回归**（严格沿用环境 Cargo 产物目录，不覆写 target dir）：
  - `cargo check -p rs-gopls`
  - `cargo test -p rs-gopls completion`
  - `cargo test -p rs-gopls index`
  - `cargo test -p rs-gopls resolver`
  - `cargo test -p rs-gopls semantic_tokens`
  - `cargo test -p rs-gopls scheduler`
  - `cargo test -p rs-gopls --test cli_telemetry`
- **合成压测与并发重放**：
  - **P0 热点样本**：320 小文件依赖包（条目超限）+ 128 文件 20–28 MiB（字节超限）+ 80–96 命名接收者 `root.¦`，验证声明命中/锁获取/元数据探测降幅 **≥ 90%**、`local_candidates` P95 降幅 **≥ 80%**。
  - **P1 热点样本**：256 泛型接收者 × 32 无关方法 × 1,024 候选赋值/选择器查询，验证无关方法签名构造数为 **0**、`expected_weight` P95 降幅 **≥ 80% 且 ≤ 50 ms**、候选响应逐项等价。
  - **P2 并发重放**：重型 `semanticTokens/full` 与编辑/补全/resolve 重叠窗口，验证补全 `result_queue_ms` **P95 ≤ 5 ms**、`didChange`/`resolve` `dispatch_queue_ms` **P95 ≤ 10 ms**、主线程 token 提交/回收 **P95 ≤ 2 ms**。
- **GoLand 兼容对照**：
  - 复用现有 126 项补全语料（[docs/goland-completion-baseline.md](../goland-completion-baseline.md)）验证可见结果与编辑行为零回归；若实测本机运行中 GoLand，固定双方版本、Go SDK、工作区修订与操作序列记录共同样本 P50/P95。

## 完成记录

- **完成分支**：`perf/completion-p0-p2`（基于 `a0e7364`），按小节完成 7 个功能提交 + 计划提交：
  - `e1733ef`：`docs(plan): add completion perf p0-p2 plan`
  - `51343b4`：`perf(completion): add local_candidates sub-phase and metadata telemetry`（P0.1）
  - `3d16e75`：`perf(completion): add request-scoped declaration read-set and delivery validation`（P0.2）
  - `214a76d`：`perf(completion): enable completion symbol memo, member reuse, and private package index`（P0.3）
  - `b98050d`：`perf(semantic-tokens): move semanticTokens/full off main loop to async worker`（P2.1）
  - `ae2e278`：`perf(scheduler): prioritize completion results and add main-loop fairness turn`（P2.2）
  - `ecf6bc1`：`perf(completion): prune expected interface methods and add weight telemetry`（P1.1）
  - `743592b`：`perf(completion): normalize MemoType and cache request-scoped type and method keys`（P1.2）
- **合并态（`743592b`）联合编译与测试验证**（0 告警、0 失败）：
  - `cargo check -p rs-gopls`：通过（0 告警）
  - `cargo test -p rs-gopls completion -- --test-threads=1`：118 通过（117 单元 + 1 集成，2 个 Release 压测按 `--ignored` 单跑）
  - `cargo test -p rs-gopls index -- --test-threads=1`：45 通过
  - `cargo test -p rs-gopls resolver -- --test-threads=1`：12 通过
  - `cargo test -p rs-gopls semantic_tokens -- --test-threads=1`：28 通过
  - `cargo test -p rs-gopls scheduler -- --test-threads=1`：118 通过
  - `cargo test -p rs-gopls --test cli_telemetry`：1 通过
- **Release 压测实测对比（预热 5 次、采样 30 次）**：
  - **P0 热点样本（优化前 → 最终合并态 `743592b`）**：
    - 320 文件 / 88 接收者：声明命中 `28,864 → 320`（-98.9%）、锁获取 `86,594 → 962`（-98.9%）、元数据探测 `57,817 → 640`（-98.9%）、`local_candidates` P95 **`4,200.18 ms → 16.19 ms`**（**-99.61%**）
    - 128 文件 / 24 MiB / 88 接收者：声明命中 `12,089 → 128`（-98.9%）、锁获取 `36,269 → 386`（-98.9%）、元数据探测 `24,267 → 256`（-98.9%）、`local_candidates` P95 **`2,012.15 ms → 10.20 ms`**（**-99.49%**）
    - 8 文件轻型样本：`local_candidates` P95 **`2.00 ms → 0.46 ms`**（**-76.9%**）；三样本完整响应 SHA-256 与基线一致。
  - **P1 热点样本（优化前 → 最终合并态 `743592b`）**：
    - 256 泛型接收者 × 32 无关方法 × 1,024 候选：`expected_weight` P95 **`370.02 ms → 15.15 ms`**（**-95.90%**，≤ 50 ms）、端到端 P95 `428.25 ms → 56.60 ms`、候选侧无关方法签名构造数 `16,384 → 0`、完整评分/缓存命中 `1,024/512 → 256/768`
    - 16 候选轻型样本：端到端 P95 **`2.45 ms → 0.73 ms`**（**-70.3%**）；压力与轻型及 8 个语义场景完整响应 SHA-256 与基线完全一致。
  - **P2 并发重放（P2.2 Release，30 个与 P95 2,002 ms 重型 `semanticTokens/full` worker 重叠窗口，60 条 typed 响应）**：
    - 补全 `result_queue_ms` P95：**0.029 ms**（≤ 5 ms）
    - `didChange` `dispatch_queue_ms` P95：**0.180 ms**（≤ 10 ms）
    - `completionItem/resolve` `dispatch_queue_ms` P95：**0.032 ms**（≤ 10 ms）
    - Token 主线程提交 / 回收 P95：**0.064 / 0.081 ms**（≤ 2 ms）
- **遗留项与后续建议**：
  - P3（冷/热自动导入预筛读盘放大，如原日志 `#127` 2,192 次预筛读盘与 `#516` 181 次热态读盘）不在本期范围，可按需单独立项优化。
  - 本次已通过合成压测与完整响应 SHA-256 核验；实机编辑器体感与运行中 GoLand 现场对拍可在更新 release 二进制后结合新版 JSONL 细粒度埋点进一步确认。
