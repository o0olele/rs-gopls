# 第二阶段无损速度内存优化

| 项目 | 内容 |
| --- | --- |
| 状态 | 已完成 |
| 创建日期 | 2026-11-30 |
| 用户确认 | 已确认（2026-11-30） |
| 更新日期 | 2026-12-01 |
| 完成日期 | 2026-12-01 |

## 目标与范围

降低 LocalChat 和 `golang.org/x/text@v0.36.0` 的冷索引峰值和交互稳态内存。定义、类型定义、Hover、签名、引用、实现、补全和诊断保持完整结果以及首查、重复、编辑后的延迟。实施分为 P1-1 磁盘文本准入、P2-1 实现倒排和 P2-2 包图与 SDK 补全去重。三个方向分别验收，合入后再跑同一套门槛。 [协作规则](../../AGENTS.md) · [第一阶段结项](2026-11-30-phase1-memory-optimization.md#用户确认结项)

唯一对拍基线为第一阶段最终 Windows x64 Release `target/release/rs-gopls.exe`，2026-11-30 实读 SHA-256 为 `aa31f7f4dee9aacf92cb3a573c20c3b1849916ae1e97a5c83069a3a82e15891e`。LocalChat 最终版的单次内存抽验在第 240 次声明编辑、关闭 15 s 分别为 76.910、71.133 MiB Commit。旧 `c5fb36d` 的文本池和较早候选 `30d952ce…` 的 x/text 冷峰 271.68 MiB、关闭后 111.30 MiB，只用于定位热点和设计采样。用最终版重采两套语料及分项的绝对基线。 [最终哈希][phase1-hash] · [最终内存抽验][phase1-memory] · [旧版内存探针][memory-report] · [x/text 历史对照](2026-11-30-phase1-memory-optimization.md#xtext-冷态与稳态)

## 验收标准

- [x] **进程内存。** 相对上述最终版，以每种场景至少五对交错回放的主进程 Commit 跨轮中位数判定。开文档空闲 30 s 及关闭确认后 15 s 两个稳态点各自达到对应目标。冷窗口从进程创建至固定符号屏障和图／首轮 postings 就绪后 1 s，以两者中较晚者为准，并单列旧脚本符号屏障后 1 s 的可比峰值。环境、输入、操作和采样窗口定义固定。 [采样口径](#内存与归因)

| 主进程 Commit 降幅 | LocalChat | x/text |
| --- | ---: | ---: |
| 空 Stub 冷窗口峰值 | ≥ 8 MiB | ≥ 5 MiB |
| 打开及关闭后两个稳态点 | 各 ≥ 10 MiB | 各 ≥ 8 MiB |

- [ ] **分项内存。** 以空 Stub 回放的两个稳态点分别判定。LocalChat 的 `Files.cached` 总正文容量下降 ≥ 60%，x/text 下降 ≥ 40%。两套语料中只经由批量扫描访问的 GOROOT／GOMODCACHE 文件，在热文本池新增条目为 0，按所有者去重后的该类源码常驻容量下降 ≥ 80%。两套语料的 `TypePostings` 独占结构容量下降 ≥ 45%，`InterfaceIndex` 候选及桶开销下降 ≥ 30%（方法签名等语义载荷单列）。`Workspace` 及 SDK 补全去重后的联合容量下降 ≥ 25%，其中 `Workspace` 自身下降 ≥ 20%。报告 B、MiB、条数、比例及移入共享池的容量，单列在途峰值和旧／新代重叠。
- [ ] **速度。** 每个语料、请求方法、阶段和规定缓存条件下，候选的 P50、P95 均 ≤ 同口径基线。冷启动至首个正确补全及启动首个补全请求往返分别判定。实现首次建表、声明编辑后的重建、实现查询同样逐段比较 P50/P95。图构建及 SDK 枚举和匹配子集的 P50/P95 也须通过。对于已经可用、凭据验证通过且覆盖所需字段的声明／展示产物，首次查询新增的 Go 正文读取为 0。Stub 强凭据命中时的纯 postings 探测也读取 0 份 Go 正文。必须读取正文的路径按实际命中、缺失和回退独立对拍，任何新增同步读须在读者链中解释，只有通过对应首查门槛的准入策略可交付。 [延迟口径](#结果与延迟)
- [ ] **结果 100% 一致。** 两个 Release 对拍全部固定输入和编辑检查点。导航、层级、引用和实现核对原始条数、URI、完整目标集合、UTF-16 标识符范围及预期空值。Hover、签名、补全和 resolve 核对完整内容及顺序。符号、诊断、语义 Token 保持现有结果及协议关系，诊断不透明 ID 跨会话按逐文档双射与请求关联核对。GoLand 对照用相同搜索范围和实际现场样本，既有范围差异逐项复核且新增差异为 0。 [历史结果口径](2026-11-30-phase1-memory-optimization.md#导航结果及延迟)
- [x] **失效与并发。** 覆盖首次读取与热命中、外部重写／同大小时间戳、弱凭据和损坏记录、缺失或非法 UTF-8、未保存及语法不完整源码、取消、晚到发布、构建组及测试图切换。验证扫描与前台同路径并发的合并、优先级和快照隔离。关闭、撤销、旧代完成后按所有者探针确认可回收，保留第一阶段的 overlay、声明／展示／包索引驻留边界和持久 v3 互读。
- [x] **构建与回归。** 完成受影响包的 Cargo 检查、相关回归、Release、stdio 对拍及两套语料的完整回放，保存实际命令、二进制哈希、原始数据和分项结论。 [命令与语料](#构建和回归)

## 实现依据

### GoLand 安装包与取证范围

安装根为 `E:/Apps/goland-2026.3.0.1.win`。本次读得 `build.txt` 为 `GO-263.7307.354`，产品版本为 2026.3.0.1。核对 VFS、Core、Go 插件及 Indexing JAR 与既有 REA 记录的 SHA-256，并核对表中各 class 的安装位置。VFS、Go 搜索及模块根的 class 摘要与字节码归档相符，`ValueContainerImpl` 与用于反汇编的归档 class 字节相同。下列结论限于静态可见的存储、索引和搜索路径。实际查询是否加载正文、堆占用及延迟由现场回放验证。 [产品元数据][goland-product] · [REA VFS][rea-vfs] · [REA Go][rea-go] · [REA Indexing][rea-index] · [Stub 类清单][stub-manifest]

| 安装包与方法 | 静态观察及 Rust 取舍 |
| --- | --- |
| `lib/intellij.platform.vfs.impl.jar` 中 `VirtualFileSystemEntry.getId/getName/getNameId`、`FSRecordsImpl.getNameId/getNameByNameId`、`PersistentFSLoader.createFileNamesEnumerator`，以及 `lib/intellij.platform.util.io.storages.jar` 中 `DurableStringEnumerator.openAsync` | 文件整数 ID 与名称 ID 独立，经 VFS 记录和字符串枚举器关联。Rust 用包图内的 `FileId`、`PackageId` 及共享路径、字符串表，同一名称可用于不同的文件、包和构建视图。图内 ID 随持有者生效。 [VFS 条目][vfs-entry] · [名称枚举][vfs-loader] |
| `lib/intellij.platform.vfs.impl.jar` 中 `PersistentFSLoader.createContentStorage`、`FSRecordsImpl.readContent/readContentById`、`VFSContentStorageOverMMappedFile.storeRecord/readStream` | 正文独立于文件／名称记录，通过整数内容记录和映射存储访问。Rust 保留现有文件验证、持久 Stub 和前台文本 LRU，采用按调用目的准入的短命扫描缓冲。本阶段沿用现有 Rust 存储方式。 [VFS 内容接入][vfs-content-init] · [内容存储][vfs-content] |
| `lib/intellij.platform.lang.impl.jar` 中 `StubTreeLoaderImpl.readOrBuild/readFromVFile`，`lib/intellij.platform.indexing.impl.jar` 中 `StubUpdatingIndex`，以及 Go 模块 JAR 中 `GoLightStubBuilder.shouldSkipChildProcessing` | 首先尝试已序列化 Stub，缺失时按现有构建路径处理。Go 轻量构建会跳过指定子树。Rust 继续优先使用现有 v3 和包级精确索引提供的声明、位置及可用展示数据，并验证需要正文的降级路径。 [Stub 读取][stub-reload] · [Stub 存储][stub-storage] · [Go 构建器][stub-go] |
| `lib/util-8.jar` 中 `ValueContainerImpl.storeFileSet`，`lib/intellij.platform.lang.impl.jar` 中 `StubIndexImpl` | 二级索引用文件整数 ID 关联产物，集合序列化为单 ID 或按升序写数量及增量。Rust 使用排序的内存整数切片，仍由精确语义与作用域校验候选。序列化方式的观察不能用于推断 Java 驻留布局。 [整数集合编码][value-container] · [Stub 二级索引][stub-secondary] |
| `plugins/go-plugin/lib/modules/intellij.go.impl.jar` 中 `GoMethodFingerprintIndex.process`、`GoMethodSpecFingerprintIndex.process`、`GoGotoUtil.processMethodStructs/processMethodInterfaces/processInheritedTypes` | 通过带搜索范围的 Stub 方法指纹召回候选，继承走独立索引，后续处理同名方法及候选。Rust 保留粗筛的未知 arity、嵌入／别名扩展和精确签名匹配，采用连续方法桶与衍生邻接。 [方法索引][go-method-index] · [候选入口][go-goto] · [继承入口][go-inherited] |
| 同一 Go 模块 JAR 中 `VgoDependencyWorkspaceFileIndexContributor.registerFileSets`、`VgoModuleCacheWorkspaceFileIndexContributor.registerFileSets` | 依赖按实体注册。整模块缓存目录注册受 `go.scan.entire.module.cache` 控制，传给 `Registry.is` 的缺省回退为 `false`。Rust 的活动包图及独立 SDK 目录保留现行范围，去重沿用既有包选择和构建组，现场搜索条件仍逐项核验。 [实际依赖注册][go-module-roots] · [整模块缓存开关][go-module-switch] |

### P1-1 磁盘文本的扫描与交互准入

**冷正文驻留的来源。** LocalChat 旧 `c5fb36d` 探针末次编辑后记录 1,866 项、21,429,594 B（20.44 MiB）。其中 GOROOT 1,228 份、13,621,360 B（13.62 MB／12.99 MiB，含另外访问的 `builtin.go`），GOMODCACHE 478 份、6,629,414 B（6.63 MB／6.32 MiB，排除 GOROOT），项目 150 份、1,145,558 B，生成测试文件 10 份、33,262 B。对历史声明编辑、注释和内存探针三份日志复核，每轮首个 `postings_build` 都涵盖 1,865 份输入，前置 123 个 `postings_probe` 提取批次中实际读出 1,715 份磁盘文本。现行 2,048 项／64 MiB 容量足以留住这些只用一次的文本。x/text 历史活动测试图是 362 份项目、1,321 份 GOROOT、127 份模块缓存文件的另一组输入，实际文本驻留和峰值阶段按最终版重采。 [历史分布与活动图][memory-report] · [声明编辑原始事件][memory-events] · [文本池预算](../../src/semantic/shared_disk.rs#L56) · [源码 Arc 重叠][memory-arc]

| 调用链 | 当前正文访问与拟议边界 |
| --- | --- |
| 实现 `postings_build`，以及前台同步推进 postings | 后台候选探测优先尝试已验证的 Stub，命中并含 spellings 时可直接取词形和文件凭据。缺失时经 `read_for_prefilter` 进入共享读取，成功读盘直接写入 `Files.cached`。同步分支经 `indexes.navigation_text` 同样会走文本缓存。批量遍历同一代已经去重的活动文件，大部分只产生 spellings、落点与凭据。按这一步的用途显式传递扫描准入，同步和后台采用同一规则。真正的实现候选精确解析仍按交互使用。Windows NTFS 的强 USN 凭据命中可跳过 Go 正文，弱凭据校验的流式摘要读盘单计。 [后台探测](../../src/semantic/implementation/candidates/probe.rs#L245) · [同步扫描](../../src/semantic/implementation/candidates.rs#L294) · [文本发布](../../src/semantic/shared_disk.rs#L1608) · [强弱校验](../../src/semantic/shared_disk/persistent/stamp.rs#L116) |
| 工作区符号与共享声明预建 | 符号索引遍历项目文件和合格的未落盘草稿，批量取声明、展示并建名称投影。现行磁盘分支可以命中声明 Stub，展示仍可能回读，项目声明也会为后续交互预热。先保留项目有意预热，按文件实测其后续命中。对于可证明只在批量投影内消费的条目，用正文无关持久或内存产物，检查展示缺失时的读取和解析，再扩大绕过范围。 [符号范围](../../src/semantic/workspace_symbols.rs#L257) · [符号加载](../../src/semantic/workspace_symbols.rs#L549) · [批量声明装载](../../src/semantic/shared_disk/foreground.rs#L808) |
| SDK 目录及未导入补全 | SDK 原生 inventory 直接读取文件头部形成包名和候选路径，命令回退以 `go list` 为准。补全预筛与 postings 共用 `read_for_prefilter`，预筛产物可为仅名称、匹配正文或预解析声明，选中正文有界交给请求，resolve 有独立的验证读取。各调用者显式选择准入，保持补全现有批次、预算、发布条件和第一阶段启动优先级。 [SDK 目录](../../src/semantic/completion/sdk.rs#L544) · [文件头](../../src/semantic/completion/sdk.rs#L681) · [名称预筛](../../src/semantic/completion/prefilter.rs#L369) · [补全 resolve](../../src/semantic/completion/mod.rs#L389) |
| 定义、类型定义、Hover、签名、引用与诊断 | 定义和类型定义可经 `FileIndex`、包索引和带位置的声明落点回答。Hover 的 `presentation_source` 在取得声明后会先取正文再查展示，Stub 命中也可能如此。签名存在 `reference_source`／AST 路径。包注释、正文、行表、引用命中验证及诊断活跃源码均需核对实际读取。保留已打开文档、请求捕获版本、候选验证和真实前台读取的热准入。将引用的宽范围负命中词法筛选与候选命中后精确分析分开。诊断分别计量导入／声明投影和完整正文。 [位置解析](../../src/semantic/resolver.rs#L259) · [Hover 目标读取](../../src/semantic/index.rs#L3114) · [签名正文](../../src/semantic/signature_help.rs#L414) · [大文件引用](../../src/semantic/references/large_file.rs#L275) · [诊断声明](../../src/semantic/diagnostics/declarations.rs#L798) |
| 现有包遍历及直接读文件 | 前台声明批次窗口还承担有序包查找的预取，按被实际消费与推测后缀分别测量，保留读者顺序和快照语义。图安装及诊断的 `DiskPackageSelection` 直接读正文，保留包头、导入和构建字段。编辑器闭文件读取以及 rename 的源码验证也有直接访问，分别由请求或图安装拥有，计入实际 I/O 和在途开销。 [前台批次](../../src/semantic/shared_disk/batch.rs#L56) · [磁盘文件选择](../../src/semantic/disk_selection.rs#L31) · [高亮读盘](../../src/semantic/editor/highlight_request.rs#L199) · [重命名校验](../../src/semantic/rename/mod.rs#L479) |

**所有者追踪。** `Files.cached → Arc<TextRevision> → NavigationText.text → Arc<String>` 是一条所有链。`FileReadTicket` 只含路径、观测值、指纹、代次、捕获及可选持久凭据。postings 探测交付的 `CachedNavigationText` 是 `Weak<String>` 加凭据，`Files.package_names`、`DiskIndex` 文本表和引用观察表也弱持正文。旧探针在文本、声明、AST 和展示池跨池去重后有 24.85 MiB 源码分配容量，约 3.76 MiB 被多池重复计重。只有文本池持有的有 1,572 个源码缓冲、18,639,822 B，提供了旧语料的节省上界参考。 [修订和凭据](../../src/semantic/shared_disk.rs#L299) · [弱磁盘表](../../src/semantic/index.rs#L275) · [引用观察表](../../src/semantic/references.rs#L65) · [扫描证明的校验](../../src/semantic/index.rs#L1268) · [历史重叠][memory-arc]

| 正文所有链 | 审计及处理 |
| --- | --- |
| 磁盘声明、AST、展示和引用词法缓存键 | 这些投影共用 `ContentKey::Disk { fingerprint, text: Arc<String> }`，对应这里讨论的磁盘声明键和展示键。普通／大对象声明、完整 AST、展示及各 flight 的键均可强持文本。`ReferenceIdentifiers` 值本身只有名称、偏移、导入和完整性，作为全局 LRU 键的 `ContentKey` 仍持全文。批量正文绕过热池后，还须对这些入口逐一限制带正文的长期准入。键替换保留原语义，现有按指纹加完整字节相等的路径可作为回退。 [键与各池](../../src/semantic/shared_disk.rs#L446) · [声明在途键](../../src/semantic/shared_disk/parsing.rs#L496) · [展示键](../../src/semantic/shared_disk/presentation.rs#L21) · [引用键](../../src/semantic/shared_disk.rs#L1324) · [引用值](../../src/semantic/index/reference_identifiers.rs#L22) |
| 解析产物与持久 Stub | `SharedDeclarations`、`SharedPresentation` 和包声明索引拥有自己的结构和摘录。由持久 v3 解出的 `PreparedDeclarations.text = None`，文件／包记录无需常驻整份源码。现读解析可返回 `PreparedDeclarations.text = Some`，准备 Stub 写入的队列闭包持有正文以验证、生成 spellings。现有队列有界，回放须观察落盘、置换、拒收、取消及退出排空后释放。已解析且可验证的产物继续用已有凭据及字段粒度复用。 [声明结构](../../src/semantic/shared_disk/declarations.rs#L15) · [准备对象](../../src/semantic/index.rs#L90) · [持久读取](../../src/semantic/shared_disk/persistent.rs#L661) · [写入闭包](../../src/semantic/shared_disk/persistent.rs#L400) · [写入队列](../../src/semantic/shared_disk/persistent/store.rs#L20) · [包记录](../../src/semantic/shared_disk/persistent/package.rs) |
| 前台与在途任务 | `Source`、`IndexedSource` 及快照、共享读取 flight、请求 memo 与预取表、诊断已交付预览可拥有正文。按真实生命周期保留，检查编辑和关闭后旧键撤销、在途请求结束后 `Weak` 不可升级。只在批处理用到的临时正文按文件或有界并发批次释放。 [文本和 AST](../../src/semantic/source.rs#L281) · [请求及 flight](../../src/semantic/shared_disk/foreground.rs#L96) · [局部预取](../../src/semantic/index.rs#L1002) · [诊断预览](../../src/semantic/diagnostics/retention.rs#L14) |

**拟议准入与首查保护。** 先验证 postings 专用的最窄改动。扫描可无晋升地借读已有热项，新读到的扫描正文由当前文件或有界并发批次暂持。真正读盘时按路径／观测／代次合并同一份在途读取，前台订阅可在凭据重验后晋升。沿用读取发布时的包视图版本观测、失效的名称及旧 flight 清理，并保留前台在无关全局代变化时的同修订验证。详细对拍显示需要短期交接时再评估独立扫描槽，候选上界 1 MiB／8 项且超限文件随用随放。优先复用带文件和修订证明的 Stub、包索引及无正文投影。批量路径若发布无正文投影，按规范路径、完整可验证修订及内容摘要关联结果，保留解析上下文和 generation 校验。仅在证明与现行语义等价时走快速路径，失配、弱证明或缺失回退到原验证和正文相等条件。捕获快照继续使用自己的字节。以修订到投影的映射保持弱指针失效后的名称和声明命中，避免诊断和内置定义仅因正文脱离热池而回退。 [读取发布与校验](../../src/semantic/shared_disk.rs#L1608) · [既有无正文凭据](../../src/semantic/shared_disk.rs#L937) · [持久声明校验](../../src/semantic/shared_disk/persistent.rs#L300) · [前台验证](../../src/semantic/shared_disk/foreground.rs#L1054)

首查优先验明声明或展示数据是否已包含位置、签名和文档并从索引回答。需要新数据时只加载候选已收窄的真实目标。分别测量从未打开的标准库／第三方目标，覆盖 Stub 强命中、弱校验、空 Stub、postings 完成前与刚完成后、正文确需读盘及重复命中。缓存缺失可能增加首次 I/O，需用目标的读盘次数、耗时和端到端 P50/P95 证实。若最窄方案仍在实测首查回退，按证据调整保留范围（如只留确有交接收益的小槽或保留特定使用入口），逐项重测后再扩大。如果速度和收益门槛无法同时满足，停止扩大并记录阻塞条件。 [前台读取路径](../../src/semantic/shared_disk/foreground.rs#L495) · [包热视图](../../src/semantic/shared_disk/package_views.rs)

### P2-1 实现倒排和候选连续存储

`TypePostings` 当前用两个 `name → Option<Arity> → HashSet<TypeKey>` 表，`TypeKey` 是导航包序号和拥有所有权的类型名字。同一个 key 还进入声明落点 `Vec<PathBuf>` 及衍生邻接集合。第一阶段把旧倒排移到后台回收前，单次同步析构中位数约 3.9–6.6 ms。最终版已使用后台退役。第二阶段应重测后台析构、队列饱和回退、构建临时容量和代际重叠。历史 `postings_build` 计的是最终构表段，源探测与发布另量。 [现有布局](../../src/semantic/implementation/candidates.rs#L50) · [第一阶段析构实测](2026-11-30-phase1-memory-optimization.md#编辑后定义延迟修复) · [后台构建入口](../../src/semantic/implementation/candidates/probe.rs)

- 使用 postings 代持有的连续名字池、`TypeId`、`MethodId` 和 `FileId`。类型身份是完整包变体及名字，嵌入或别名所指的无本地声明端点仍可分配 ID。共享当前 Workspace 的选入文件表。未选入的草稿、生成文件等按现行语义使用本代补充文件槽。方法按名字和独立 arity 桶归类，未知 arity 有单独桶，查询已知 arity 时取精确桶与未知桶并集，仅知名字时遍历该名各桶。声明落点和衍生边用有序去重的整数切片，优先试连续缓冲加偏移。保留旧表示的等价宽索引回退，检查窄整数和偏移转换，arity 范围沿用现有格式。 [构建和未知输入](../../src/semantic/implementation/candidates.rs#L676) · [桶读取](../../src/semantic/implementation/candidates.rs#L851)
- 保留同一构建组内按不同包数找最稀锚点、alias 双向和 embedding 从目标到持有者的边、跨包传递后再按组及私有包作用域筛选。不可读源码、无法解析的限定符、不完整源码、dot import、测试变体、预声明 `error` 和本地类型继续走现行覆盖与回退。压平按桶及时释放构建临时存储，分批检查取消，避免两份完整构建图并存。小请求避免每次扫描或清零全图大小的工作区。 [分组筛选及传播](../../src/semantic/implementation/candidates.rs#L926) · [类型层级候选](../../src/semantic/implementation/candidates.rs#L430)
- `InterfaceIndex` 是分包及 hierarchy 键上的精确索引，继续每个接口只选现有规则确定的锚点。用一个 `Arc<InterfaceIndex>` 所有连续的 `IndexedInterface` 条目及桶的整数索引，搜索持有该 Arc 和游标，把 ID 映射回现有精确签名、源码范围和匹配结果。精确签名含嵌入、合成和错误恢复的方法，方法池须支持词法粗筛中未出现的形状。按既有语义核对指针方法集、泛型约束、未导出方法的包归属、方法／类型查询及结果排序去重。 [精确接口索引](../../src/semantic/implementation/interface_index.rs#L10) · [包搜索与匹配](../../src/semantic/implementation.rs#L835) · [精确方法匹配](../../src/semantic/implementation/method_sets.rs)
- 只发布完成且当前的不可变代，由旧查询继续持有旧图和对应 ID 池。即使 Workspace 的代相同，声明编辑也可能产生新 postings 代。引用的接口契约、类型层级、调用层级、重命名及实现请求继续通过既有入口，缓存保留精确索引所需的声明、位置失效、取消与编辑复用行为。对拍原表示的候选集合、中间计数和最终 LSP 行为。 [实现缓存](../../src/semantic/implementation.rs#L79) · [实现 worker](../../src/semantic/implementation/worker.rs#L250) · [引用的接口契约](../../src/semantic/references.rs#L491) · [层级](../../src/semantic/hierarchy/type_hierarchy.rs#L350)

### P2-2 Workspace 与 SDK 补全去重

- `BTreeMap<String, Package>` 的键和 `Package.id`、文件所有者和 stat 的规范键、各包 `files`、每组别名、导入映射、反向依赖和 `for_test` 当前持有重复路径或字符串。加载期间的组间复用、替代 ID、导入改写也可能产生临时副本。用每代 Workspace 拥有的原路径及规范键池、包字符串池和稠密表，关系边使用 `FileId` 或 `PackageId`。文件归属和 stat 在同一记录，保留未选入与已选入但无 stat 的不同状态。目录和冲突路径只在现有相等条件下归并，保留原路径用于 I/O、URI 及外部证明。包迭代维持现有词典序，文件、导入和补全的可观察顺序随原规则。 [图结构](../../src/workspace.rs#L59) · [加载与包复用](../../src/workspace.rs#L287) · [图关系](../../src/workspace.rs#L1169)
- 保留 Windows 现有 `path_key` 的分隔符、大小写及 extended disk／UNC 前缀处理，非 Windows 使用原路径。相同规范键可共享归属和 stat，各成员原始拼写仍保留用于 I/O、URI 与持久证明。继续按构建组与 Go 环境解析导入，覆盖 build tag、`go.work`、vendor／replace、cgo、生成的 test main、同目录生产／内部测试／外部测试变体、只有身份字符串的 `for_test`、未解析映射和重载错误。反向边保持相关普通包和已选择测试变体，生产图提升到测试图时以实际图对象标识数字 ID 的有效范围。按现有包 ID、构建上下文及文件证明跨代复用，持久 Stub、LSP、诊断身份及跨代缓存继续使用稳定身份。 [现行规范键](../../src/workspace.rs#L1357) · [依赖解析](../../src/workspace.rs#L638) · [反向边](../../src/workspace.rs#L1294) · [图安装](../../src/semantic/workspace_install.rs#L280) · [持久上下文](../../src/workspace/stub_context.rs#L122)
- SDK 的目录、规范键、文件、导入路径及包名在 Catalog、`Importable` 和 `SdkMatches` 之间重复克隆，预筛名称的 stamp 和观测值也随文件复制。目录项持有共享的路径／文本或整数 ID，匹配子集保存父条目和连续成员索引，全量匹配复用原切片。名称表以目录条目和已验证观测为准，watched 的覆盖规则同时适用于活动图中的 SDK 包。Workspace 与 SDK 目录共享池结构和经证明确属同一对象的 `Arc<Path>`／`Arc<str>`，数字 ID 由各自所有者解释。目录覆盖超出活动图的 SDK 文件，保留分立字典和现有目录生命周期、根及构建输入、watch/disk generation、后台发布身份和测试图提升的合法复用。复用子集时核对目录身份、观测代次、实际成员和匹配条件。 [SDK 条目](../../src/semantic/completion/imports.rs#L197) · [匹配子集](../../src/semantic/completion/imports.rs#L297) · [预筛名称](../../src/semantic/completion/prefilter.rs#L22) · [watched 文件](../../src/semantic/completion/imports.rs#L1048) · [目录状态与发布](../../src/semantic/completion/sdk.rs#L114) · [缓存代次](../../src/semantic/completion/worker.rs#L216)
- 迁移先保留包和文件借用访问器，再分批更换内部消费者。核查前台／后台快照、包声明及精确索引、WorkspaceSymbols、导航和解析、引用／实现／层级、诊断、补全、动作与重命名、LSP 图刷新和 CLI。核对序列化数据、文件顺序、图内语义以及旧图退役后内存。 [Workspace 接口](../../src/workspace.rs#L638) · [查询快照](../../src/semantic/snapshot.rs) · [Workspace 回归](../../tools/check_workspace_updates.py)

**补充项取舍。** `LineIndex` 和 `ReferenceIdentifiers` 的数据布局留第三阶段，第二阶段只单列内存并处理引用词法键的正文准入。`LineIndex` 的 `u32` 可将 64 位平台的行起点元素容量约减半，实际收益取决于活跃索引。改动涉及共享 COW、增量编辑、取消及 UTF-16／CRLF 转换，后续方案应保留 Arc 共享，并在文件或编辑越过 `u32::MAX` 时提升到 `usize`。引用词法值的字符串和 `Vec<usize>` 可再压缩，LocalChat 历史探针此池为 0，且需单独验证大文件阈值、词法完整性、未完成语法回退与首次引用速度。 [行索引](../../src/semantic/source.rs#L1211) · [词法索引](../../src/semantic/index/reference_identifiers.rs#L22) · [大的引用文件](../../src/semantic/references/large_file.rs) · [旧回放][memory-report]

## 实施步骤

1. 用户确认后将状态改为「进行中」。在覆盖 Release 前归档当前同哈希产物，冻结输入、Go 环境、Stub 种子和现场 GoLand 语料。重新采集两套语料的绝对基线、源码所有权、延迟分布和在途峰值。
2. 以相同基线先对拍 P1-1 最窄改动，验证后台及同步 postings 的读盘、热准入与强引用释放，以及首次 SDK／依赖查询。根据所有者探针逐个迁移合适的批量调用和无正文投影，并对比有、无有界交接的首查和驻留。
3. 为 P2-1 实现代内 ID、方法桶、落点和邻接，独立对拍词法候选及精确接口缓存。记录首次建表、编辑重建、精确实现查询、重叠峰值和旧代退役的耗时及内存。先以同代文件表适配，P2-2 到位后复用集中路径表。
4. P2-2 先保持访问器和稳定外部身份，替换图内关系及 SDK 补全子集的所有权，再迁移直接消费者。验证图刷新、test promotion、路径与依赖替换、旧快照和首个补全启动。
5. 每项保留可对拍的 Release 和独立收益记录。合并后重跑构建、行为、分项及进程内存、延迟和 GoLand 现场对照，核对新增差异。凡影响范围或验收口径的变更，更新本计划并重新确认。

## 验证计划

### 内存与归因

- 固定同一 Windows x64 主机、Rust `1.95.0`、`x86_64-pc-windows-msvc`、默认 Release、Go 1.27.4 windows/amd64、Go 环境及构建组。LocalChat 固定 `532228d3d36bd9f0fffb4bda35c180485b2eadd6:server`，x/text 固定 `v0.36.0` 的可写副本并核对源码哈希。使用独立空 Stub 冷启动和从同一 v3 种子复制出的暖启动，记录系统文件缓存状态、先后次序及 SDK 路径。 [历史环境及语料][memory-report]
- 通过 Win32 `K32GetProcessMemoryInfo(PROCESS_MEMORY_COUNTERS_EX2)` 取 `PrivateUsage` 作为 Commit，同时记录 PWS、WS、主进程和进程树峰值。目标 25 ms 采样，报告实际间隔和双方关键时间点。固定屏障、首查、重复、声明编辑、打开空闲 30 s 及关闭后 15 s。计时与进程内存回放关闭详细遥测，额外独立回放采集结构计数和读盘归因。
- 分别报告 LRU 容量和条数、按 Arc 分配地址去重的源码容量及所有者、Windows 堆忙块、Commit 和工作集。把文件按来源及是否被交互访问计数。记录 Stub 强／弱命中、真源文件打开、实际正文读取次数／字节／用时、文本准入和请求、写线程暂存。单列冷阶段 postings 构建临时空间、定稿容量、退役重叠及 drop，图记录原路径、规范键、正反边、组别名、SDK 目录及匹配子集。共享池在合计中只计一次。第一阶段结构探针旧偏移按本轮 PDB 或结构化统计重新验证。 [历史分项口径][memory-report]

### 结果与延迟

- 同一语料依次覆盖启动至首个正确结果、索引就绪后首次查询、重复、未保存编辑后首条与第二条单独计时。定义、类型定义、Hover、签名、引用（含／不含声明）、实现（双向及方法）、工作区符号、补全及 resolve、诊断 Pull／Push 均独立统计。首查至少覆盖标准库、第三方及本项目目标，位置和 doc 可从投影取得以及必须读正文的回退各有固定锚点。补全单列未导入的 SDK／依赖、已导入成员、空前缀及匹配子集。引用单列宽范围首查和大文件。实现单列探测、构表、发布、候选、精确匹配、退役，以及避免结果缓存后的查询。
- 固定请求集合，交错基线与候选顺序。每个稳定方法／场景／阶段每版至少 5 个独立会话并累计 ≥ 100 个有效样本。仅一次的冷启动、独立冷首查、首建表或重建锚点每版至少 20 个配对样本，小样本 P95 单列。保证首查锚点未被前一请求隐式预热，或以读取轨迹证明状态。P50 取中位数，P95 取最近秩，按方法分别比较各会话分位数的跨轮中位数，一次性指标按配对样本合并计算。统计使用完整结果通过的样本，任何结果差异先按一致性验收处理，延迟噪声时追加预先固定数量的完整配对轮次并保留原轮次。
- 读取计数和耗时另开遥测回放，区分 Stub 访问、弱凭据流式校验、正文消费和各自的文件读时间。对可能退化的冷锚点在相同 OS 缓存条件下重复，用 Windows 文件／磁盘 I/O 轨迹判断正文由系统缓存还是物理读服务。缺少物理读样本时记录限制并补采相关对照。耗时采用客户端从发送到解码的往返，启动从创建进程前至完整正确响应，服务端阶段计时用于归因。Push 沿用通知至正确版本发布，单列预览与正式报告。
- 运行 GoLand `GO-263.7307.354` 对拍同 SDK、项目副本、固定查询范围及编辑序列，先核对 Smart Mode。记录真实导航和可对照的 Hover／补全样本、目标及坐标，再记录动作到完整结果的时间和 UI 是否计入。对结果一致且计时起止点可比的样本分别报告 P50/P95、样本数、差值和比值。既有范围差异继续逐项注明。现场样本缺失或项目信任挡住采集时记录阶段、原因及恢复条件。阶段一已接受的 x/text 现场补采暂缓作为历史结项说明，本期现场条件按实际情况重新核验。 [导航性能对照](../PLANS.md#导航性能对照) · [第一阶段现场记录](2026-11-30-phase1-memory-optimization.md#导航结果及延迟)

### 构建和回归

先运行 `cargo check -p rs-gopls --locked`，再运行相关测试。覆盖 `semantic::shared_disk`、`semantic::implementation`、`workspace`、SDK 补全、引用及诊断的失效路径。验收运行 `cargo test -p rs-gopls --locked`、`cargo build -p rs-gopls --release --locked`、`git diff --check` 及 `python -B tools/check_workspace_updates.py target/release/rs-gopls.exe`。使用仓库对应 `tools/check_goland_*.py` 及固定负载完整回放，附等价候选对拍、大包实现性能及阶段一 LocalChat 240 次声明与 60 次注释／函数体回放，x/text 同语料冷启动和编辑回放。Cargo 沿用环境产物目录、原 toolchain、profile、features 与 target。 [大包基准](../../tools/benchmark_large_package_navigation.py) · [stdio 检查](../../tools/check_workspace_updates.py) · [历史回放](2026-11-30-phase1-memory-optimization.md#回放与性能判定)

## 完成记录

- 2026-11-30 起草，核验第一阶段最终 Release 哈希、当前源码调用链和已有 GoLand 静态取证。计划待确认。内存比例、绝对降幅及性能门槛均为拟议验收值，基线补采与实现验证待确认后进行。

- 2026-11-30 用户确认第二阶段。第一阶段本地提交为 `116b3cf`（`116b3cf3bc20b197f36494fbeb98eb5f8389d0e4`）。冻结基线为 `C:/Users/rick/AppData/Local/Temp/rs-gopls-phase2-20261130/rs-gopls-phase2-baseline.exe`，复制前后实读 SHA-256 均为 `aa31f7f4dee9aacf92cb3a573c20c3b1849916ae1e97a5c83069a3a82e15891e`。

### P1-1 独立验收

- 同步及后台 postings 共用磁盘扫描准入，热项借读保持其 LRU 顺序。冷读与前台共享同路径 flight，订阅者按凭据或字节验证后晋升。postings 结果只交付词形和文件凭据，SDK 补全名称筛选交付名称投影，匹配的正文通过既有有界请求批次交接。
- 展示和引用词法投影可用规范路径、文件修订和 SHA-256 作为无正文键。仅有弱观测时核对正文，已捕获版本继续使用其原字节。当前请求已校验的 Stub 或重新验证的强凭据可直接命中已就绪展示。签名帮助需要投影中缺少的参数标签、替换后的泛型渲染和文档时走前台 AST。工作区符号的项目声明预热和真正需要载入源码的查询各自使用交互准入。
- 预览版曾把引用宽范围预筛迁入扫描准入，现有三项回归测得重复查询增加正文读取。定稿对这类交互引用保留热准入，词法键有完整凭据时采用无正文形式。实现查询的回归现分别验证明确持有的捕获正文可跨盘面变化复用，以及扫描正文释放后凭据失配会舍弃旧代并重试。
- 现场 GoLand 为 `GO-263.7307.354`，当前项目是合成导航语料。冻结的 LocalChat 和 x/text 根尚未获得 GoLand 项目信任。当前已信任的另一个 LocalChat 工作树修订为 `b8b2ffec`，存在本地改动。现场同语料导航延迟仍待打开两份冻结语料、确认 Go SDK 和 Smart Mode 后采集。
- stdio `reference-interface-contracts` 发现，原有引用观测会把无正文的有效声明 Stub 记成文件缺失，造成文件变化重试。改为从真实正文或已验证的声明票据记录同一修订，随后重跑全量构建、测试及 stdio 回归。
- `cargo check -p rs-gopls --locked`、`cargo test -p rs-gopls --locked` 和 `cargo build -p rs-gopls --release --locked` 通过。测试共 636 项通过、1 项忽略。首轮重跑中 `stale_and_damaged_file_records_rebuild_and_restart` 曾缺少一份重建记录，源码相同的全量重试通过。候选归档为 `C:/Users/rick/AppData/Local/Temp/rs-gopls-phase2-20261130/rs-gopls-p1-1-candidate.exe`，与 `target/release/rs-gopls.exe` 的实读 SHA-256 均为 `6f9dcd4dd724664b6c94beae341a2703e903381e3ab379602acdccc4d3aecc14`。 [Cargo 最终日志](C:/Users/rick/AppData/Local/Temp/rs-gopls-phase2-20261130/cargo-test-delivery-retry.log)
- `python -B tools/check_workspace_updates.py target/release/rs-gopls.exe` 的 61 案例全部通过，包含接口契约引用、Hover／签名、补全、诊断与图刷新。`git diff --check` 通过。 [stdio 日志](C:/Users/rick/AppData/Local/Temp/rs-gopls-phase2-20261130/workspace-updates.log)

#### 启动、重复和编辑后回放

同一 Windows x64 主机，Rust 1.95.0、Go 1.27.4，LocalChat `532228d:server` 和 x/text `v0.36.0`。每套语料先跑五对交错会话，另加十五对启动会话。两套语料各 3,540 个完整响应一致且符合锚点预期。下表汇总每版每项 20 个固定请求序列的首次请求，单位为客户端往返毫秒。重复与编辑后各阶段每版各 100 个样本，取五轮会话 P50／P95 的中位数。固定序列中的后续请求可复用前置请求产物。单独启动并等待 postings 就绪的独立冷 Hover 隔离追踪每个锚点各一对。 [输入和环境](C:/Users/rick/AppData/Local/Temp/rs-gopls-phase2-20261130/formal-first/inputs.json) · [全部分位数](C:/Users/rick/AppData/Local/Temp/rs-gopls-phase2-20261130/formal-first/summary.json)

| 语料 | 首查 | 基线 P50／P95 ms | 候选 P50／P95 ms |
| --- | --- | ---: | ---: |
| LocalChat | SDK 定义 | 426.808／471.916 | 424.462／452.771 |
| LocalChat | 第三方定义 | 424.803／439.926 | 419.643／444.170 |
| LocalChat | SDK Hover | 3.514／4.686 | 3.446／4.990 |
| LocalChat | 第三方 Hover | 2.579／3.016 | 2.542／3.041 |
| LocalChat | 补全首请求 | 435.229／481.920 | 435.948／470.645 |
| LocalChat | 进程创建至首个正确补全 | 446.779／491.303 | 445.341／480.007 |
| x/text | SDK 定义 | 711.163／760.897 | 699.757／765.380 |
| x/text | 第三方定义 | 708.393／766.951 | 712.401／797.078 |
| x/text | SDK Hover | 6.088／6.820 | 6.301／7.104 |
| x/text | 第三方 Hover | 2.169／2.443 | 2.200／2.717 |
| x/text | 补全首请求 | 726.368／770.882 | 718.306／766.584 |
| x/text | 进程创建至首个正确补全 | 738.408／781.315 | 728.033／775.812 |

本批严格速度门槛未通过。LocalChat 46 个方法／阶段中有 32 个、x/text 46 个中有 30 个至少一项分位数增加。独立的空 Stub、postings 就绪后 Hover 追踪中，四个锚点的完整结果一致。双方包 Stub 均未命中，解析的声明文件数相同，候选每次新增正文读取都对应一次冷声明解析。累计读段为各工作线程读段的和。 [请求及读取轨迹](C:/Users/rick/AppData/Local/Temp/rs-gopls-phase2-20261130/formal-hover-trace/read-summary.json)

| 语料 | Hover 目标来源 | 基线／候选正文读取 flight | 候选累计读段 ms |
| --- | --- | ---: | ---: |
| LocalChat | SDK | 0／16 | 2.604 |
| LocalChat | 第三方 | 0／6 | 0.961 |
| x/text | SDK | 0／5 | 0.928 |
| x/text | 第三方 | 0／4 | 0.828 |

LocalChat SDK 的 16 份正文同时超过拟议交接槽的 8 项上限。追踪中 Hover 与 postings 发布相隔约 1 秒，目标包成员能否命中最近扫描的交接项仍无证据。保持当前候选的已发布正文生命周期，继续测量降幅和可用 Stub／展示命中的读盘。Windows 内核 ETW 查询被拒绝，读取轨迹采用服务端正文读取事件，物理读和系统文件缓存命中仍未分辨。

从相同 v3 种子重放四个隔离 Hover，各阶段 16 个完整结果一致。首次正文读取 flight 在 LocalChat SDK 为 1→8（候选七份冷声明正文及一份展示正文），另外三个锚点均为 1→1。四个包级 Stub 检查均未命中，本组只覆盖文件 Stub 部分命中。立即重复、编辑后首查和编辑后重复中双方均为零正文读取。 [暖态轨迹](C:/Users/rick/AppData/Local/Temp/rs-gopls-phase2-20261130/formal-warm-hover-trace/read-summary.json)

#### 主进程 Commit 回放

空 Stub 双方各五次交错回放。两套语料分别对拍 10,280 和 635 个完整响应，全部一致。冷窗口终点取首次测试图、首次 postings 发布和固定工作区符号响应三者最晚时刻后 1 秒。旧口径的符号响应后 1 秒峰值与下表中位数相同。Win32 EX2 实际采样间隔 P50 为 46.4–46.5 ms，P95 为 53.0–53.4 ms。 [Commit 样本、就绪标记及完整结果](C:/Users/rick/AppData/Local/Temp/rs-gopls-phase2-20261130/formal-memory/summary.json)

| 语料 | 主进程 Commit | 基线 MiB | 候选 MiB | 下降 MiB |
| --- | --- | ---: | ---: | ---: |
| LocalChat | 冷窗口峰值 | 58.402 | 37.742 | 20.660 |
| LocalChat | 开文档 30 s | 75.711 | 57.871 | 17.840 |
| LocalChat | 关文档 15 s | 71.227 | 52.383 | 18.844 |
| x/text | 冷窗口峰值 | 271.988 | 236.828 | 35.160 |
| x/text | 开文档 30 s | 112.309 | 93.828 | 18.480 |
| x/text | 关文档 15 s | 112.316 | 93.797 | 18.520 |

六项 Commit 降幅均达到 P1-1 验收目标。进程大小和采样口径在原始数据中记录。速度门槛仍未通过。

LocalChat 独立 240 次声明编辑回放核对 2,716 个完整响应，双方各通过 120 次插入和 120 次撤销的诊断检查。候选在第 60／120／180／240 次的 Commit 为 55.977／57.523／56.078／55.613 MiB，基线为 76.785／76.809／76.844／76.844 MiB。四个检查点的极差为 0.059→1.910 MiB，均处于第一阶段 ≤5 MiB 驻留边界内。关文档 15 秒为 72.262→51.707 MiB。 [声明编辑原始数据](C:/Users/rick/AppData/Local/Temp/rs-gopls-phase2-20261130/formal-churn/summary.json)

#### 源码所有权

独立启用详细遥测回放，按已核对的 LRU 条目步长、权重和实际源码字节识别 `Files.cached`、普通／大声明、AST、展示和引用词法池的所有关系。跨池按正文 `Arc` 分配地址去重。两套语料的开文档 30 秒及关文档 15 秒数值各自相同。仅扫描组用基线交互前的 SDK／模块缓存热正文路径，剔除任一版本在稳态已进入声明、AST、展示或引用词法池的路径。所有池均无归属无法核对的分配。 [所有权探针及归因](C:/Users/rick/AppData/Local/Temp/rs-gopls-phase2-20261130/formal-ownership/ownership-summary.json)

| 语料 | 容量口径 | 基线条目／分配数 → 候选 | 基线 → 候选 B（MiB） | 降幅 |
| --- | --- | ---: | ---: | ---: |
| LocalChat | `Files.cached` | 1,866 → 294 | 21,429,594（20.437）→ 2,789,772（2.661） | 86.98% |
| LocalChat | GOROOT／GOMODCACHE 去重 | 1,706 → 144 | 20,250,774（19.313）→ 1,644,214（1.568） | 91.88% |
| LocalChat | 仅扫描组去重 | 1,562 → 0 | 18,606,560（17.745）→ 0 | 100% |
| x/text | `Files.cached` | 1,858 → 370 | 41,886,082（39.946）→ 25,301,383（24.129） | 39.59% |
| x/text | GOROOT／GOMODCACHE 去重 | 1,448 → 8 | 16,587,009（15.819）→ 65,791（0.063） | 99.60% |
| x/text | 仅扫描组去重 | 1,440 → 0 | 16,521,218（15.756）→ 0 | 100% |

交互前，基线热池分别持有 1,705 和 1,448 份 SDK／模块缓存源码，候选在全部受审计池均为 0。稳态仅扫描组热条目为 0。LocalChat 热正文门槛通过，x/text 两个稳态点均低于 40% 门槛约 0.405 个百分点。

#### P1-1 验收结论

- [x] 构建、Rust 测试、stdio 回归、所测请求完整响应一致。
- [x] 两套语料主进程 Commit 门槛、仅扫描组正文降幅、240 次声明编辑驻留边界。
- [ ] x/text 热源码总容量。两处稳态均须达到 40% 降幅。
- [ ] 冷首查和各阶段速度。已有充分证据确认冷声明装载的读盘差异与严格分位数门槛失守。独立冷锚点的 20 对样本、完整包 Stub 命中回放和 GoLand 同语料现场仍待补齐。

P1-1 独立验收受阻。当前候选和输入归档可复验。恢复条件为 x/text 热正文和冷首查在同一候选上达到门槛，并补齐隔离样本和现场对照。第二阶段总状态保持「进行中」。

### P2-1 独立验收

- `TypePostings` 代内持有包及名字池和文件表，按整包变体和类型名分配 ID，方法桶、声明落点和衍生边采用有序整数 CSR。窄表示检查 ID、偏移和 arity，超限时使用等价的宽表示。传播继续使用稀疏访问集，快照和后台回收沿用原持有关系。
- `InterfaceIndex` 以一个 Arc 持有连续精确接口条目、去重的源码路径和整数锚点桶。搜索以游标遍历 ID 并核对精确方法集。签名、约束与位置失效按既有规则处理。
- 最终候选的 `cargo check -p rs-gopls --locked`、`cargo test -p rs-gopls --locked --bin rs-gopls semantic::implementation`、`cargo test -p rs-gopls --locked`、`cargo build -p rs-gopls --release --locked` 均通过。定向测试 62 项通过，全量 643 项通过、1 项忽略。Release 与归档 `C:/Users/rick/AppData/Local/Temp/rs-gopls-phase2-20261130/rs-gopls-p2-1-candidate.exe` 的 SHA-256 均为 `9668fc299319901d2f5384a80b19ef973ad644f631df47b57640b93a75186f10`。 [Cargo 检查](C:/Users/rick/AppData/Local/Temp/rs-gopls-phase2-20261130/p2-1-tuned-cargo-check.log) · [定向测试](C:/Users/rick/AppData/Local/Temp/rs-gopls-phase2-20261130/p2-1-tuned-cargo-test-implementation.log) · [全量测试](C:/Users/rick/AppData/Local/Temp/rs-gopls-phase2-20261130/p2-1-tuned-cargo-test-all.log) · [Release 构建](C:/Users/rick/AppData/Local/Temp/rs-gopls-phase2-20261130/p2-1-tuned-cargo-release.log)
- `python -B tools/check_workspace_updates.py target/release/rs-gopls.exe` 的 61 项 stdio 案例全部通过。定向测试还以候选包、声明名和文件集逐项核对未知 arity、跨包别名及嵌入传播、未导出方法、构建组、源码回退和旧代 Arc 生命周期。 [stdio 回归](C:/Users/rick/AppData/Local/Temp/rs-gopls-phase2-20261130/p2-1-tuned-workspace-updates.log)
- `tools/check_goland_implementations.py` 通过 LocalChat 已采集的 20 个锚点和合成项目的 29 个锚点。运行中的 GoLand `GO-263.7307.354` 在 Smart Mode 下重新采集合成项目，29 个选定锚点的目标及范围与固定样本一致。两份冻结语料仍缺少 GoLand 项目信任，本轮现场采样覆盖已信任的合成项目。 [LocalChat](C:/Users/rick/AppData/Local/Temp/rs-gopls-phase2-20261130/p2-1-final-goland-localchat.json) · [候选合成回放](C:/Users/rick/AppData/Local/Temp/rs-gopls-phase2-20261130/p2-1-final-goland-synthetic.json) · [GoLand 现场记录](C:/Users/rick/AppData/Local/Temp/rs-gopls-phase2-20261130/p2-1-goland-live/summary.json)

#### 独占结构和构建临时容量

旧布局探针保留 P1-1 的原结构，候选探针保留 P2-1 的最终布局。两版按所有者统计容器实际容量，`TypePostings` 的共享磁盘凭据另计。精确接口的候选位置与方法桶计入结构，精确签名载荷单列。构建峰值计 postings 构建线程实际请求的分配字节最大值，进程 Commit 单独采样。两个探针只用于归因。 [结构原始数据](C:/Users/rick/AppData/Local/Temp/rs-gopls-phase2-20261130/p2-1-final-layout/summary.json) · [旧布局代码](C:/Users/rick/AppData/Local/Temp/rs-gopls-phase2-20261130/prepare_p2_1_legacy_probes.py) · [构建分配探针](C:/Users/rick/AppData/Local/Temp/rs-gopls-phase2-20261130/p2_1_allocations.rs)

| 语料 | 开文档 30 s 的常驻结构 | P1-1 B（MiB） | P2-1 B（MiB） | 降幅 |
| --- | --- | ---: | ---: | ---: |
| LocalChat | `TypePostings` | 6,529,913（6.227） | 717,280（0.684） | 89.02% |
| LocalChat | `InterfaceIndex` 候选及桶 | 34,151（0.033） | 13,405（0.013） | 60.75% |
| x/text | `TypePostings` | 5,406,950（5.156） | 588,131（0.561） | 89.12% |
| x/text | `InterfaceIndex` 候选及桶 | 38,889（0.037） | 19,476（0.019） | 49.92% |

LocalChat 共有 5,402 个类型、5,798 个方法名和 1,090 个文件 ID，名字池 135,753 B，文件路径 104,999 B。x/text 共有 4,333 个类型、5,026 个方法名和 989 个文件 ID，名字池 96,394 B，文件路径 101,961 B。这些容量归本代索引所有，移入跨代共享池的容量为 0 B。LocalChat 和 x/text 的 `InterfaceIndex` 分别含 109 个候选、98 个桶和 125 个候选、102 个桶。两版对应语料的签名载荷分别为 562,176 B 和 197,114 B，包含已占用方法记录及其子缓冲。首次测试视图构建峰值 LocalChat 为 6,529,198→2,455,422 B，x/text 为 5,406,114→2,249,664 B。

关闭文档 15 s 后，LocalChat 的 `TypePostings` 为 6,529,392→717,147 B，x/text 为 5,406,429→587,998 B。两版两套语料的精确接口缓存均回收到 0。结构回放的 LocalChat 60 条和 x/text 18 条完整响应一致。发布追踪中的旧代均在新代发布前退出。并发单元测试由旧读者持有旧代直到新代就绪，并在读者退出后验证旧代可回收。按实测发布容量计算，两代同时持有时的独占结构合计为 LocalChat 1,434,427 B、x/text 1,176,129 B。

#### 首轮性能追踪与调整

首轮隔离追踪每套语料、每版 20 个会话。LocalChat 1,200 条和 x/text 360 条实现响应在冻结基线、P1-1 和初版 P2-1 三方一致。x/text 编辑后构表的 P50／P95 从 P1-1 的 14.650／17.998 ms 增至 15.250／20.212 ms。为减少构建临时分配，单项声明和方法行在构建器内直接暂存，字符串与文件 ID 插入只查找一次。单方法请求直接使用该形状作为锚点。初版及配对样本归档供复验。 [首轮追踪](C:/Users/rick/AppData/Local/Temp/rs-gopls-phase2-20261130/p2-1-formal-trace/summary.json) · [初版候选](C:/Users/rick/AppData/Local/Temp/rs-gopls-phase2-20261130/rs-gopls-p2-1-initial.exe)

#### 最终候选的构表与首查

最终候选重新完成每套语料、每版 20 个空 Stub 隔离会话。LocalChat 1,200 条、x/text 360 条实现结果与两份冻结 Release 完全一致。候选包数、精确解析的候选文件和候选类型计数一致。下表均为 P50／P95 毫秒，建表采用后台构建段，首查从客户端发出请求到完整响应。 [最终追踪](C:/Users/rick/AppData/Local/Temp/rs-gopls-phase2-20261130/p2-1-final-trace/summary.json) · [服务端分段及中间计数](C:/Users/rick/AppData/Local/Temp/rs-gopls-phase2-20261130/p2-1-final-trace/stage-summary.json)

| 语料 | 指标 | 阶段一冻结版 | P1-1 | P2-1 |
| --- | --- | ---: | ---: | ---: |
| LocalChat | 首次构表 | 13.268／16.720 | 13.201／16.901 | 10.647／13.318 |
| LocalChat | 声明编辑后构表 | 12.709／16.894 | 12.422／16.207 | 9.651／11.437 |
| LocalChat | Store 首查候选筛选 | 0.251／0.366 | 0.215／0.574 | 0.174／0.274 |
| LocalChat | Store 首查往返 | 241.868／257.398 | 351.316／383.046 | 348.827／402.046 |
| x/text | 首次构表 | 11.582／14.987 | 11.933／14.974 | 9.837／12.347 |
| x/text | 声明编辑后构表 | 13.619／17.657 | 14.152／16.989 | 11.478／15.510 |
| x/text | Transformer 首查候选筛选 | 0.364／0.693 | 0.395／0.541 | 0.279／0.391 |
| x/text | Transformer 首查往返 | 1,273.158／1,438.396 | 1,446.305／1,554.309 | 1,438.705／1,569.580 |

两套语料的首次构表和声明编辑后构表均达到严格门槛。Store 和 Transformer 的候选筛选也通过。完整首查仍落后于阶段一冻结版。按阶段一冻结版、P1-1、P2-1 的顺序，冷声明装载 P95 在 Store 为 234.881／363.195／381.378 ms，在 Transformer 为 1,421.760／1,538.700／1,550.629 ms。此阶段解释了首查耗时增量的大部分，最终候选的两个首查 P95 也高于 P1-1。

空 Stub 和同一 v3 Stub 种子各独立回放。两种缓存条件下每版每套语料均有 5 个会话，每个稳定锚点在重复、编辑首查和编辑重复阶段各有 100 个样本。每种缓存条件各完成 LocalChat 6,100 条、x/text 1,830 条完整响应，三方一致。加上启动至首个正确响应，LocalChat 和 x/text 分别有 81 项和 25 项端到端指标。空 Stub 相对冻结版有 72／81、20／25 项至少一个分位数增加，相对 P1-1 有 73／81、13／25 项。暖 Stub 相对冻结版为 79／81、24／25 项，相对 P1-1 为 68／81、19／25 项。两种缓存条件的严格速度门槛均未通过。 [空 Stub 样本](C:/Users/rick/AppData/Local/Temp/rs-gopls-phase2-20261130/p2-1-final-query/summary.json) · [暖 Stub 样本](C:/Users/rick/AppData/Local/Temp/rs-gopls-phase2-20261130/p2-1-final-warm-query/summary.json)

仓库 640 文件大包基准每版 20 个会话，100 个实现与引用目标集均符合同一预期。三版均通过 20 条 Hover 非空检查。P50／P95 毫秒如下。 [大包基准](C:/Users/rick/AppData/Local/Temp/rs-gopls-phase2-20261130/p2-1-final-large/summary.json)

| 大包指标 | 阶段一冻结版 | P1-1 | P2-1 |
| --- | ---: | ---: | ---: |
| 首次实现查询 | 65.246／84.951 | 291.394／327.893 | 290.549／319.148 |
| 并发实现查询 | 1.479／1.489 | 39.256／39.269 | 40.290／40.297 |
| 首次构表 | 0.327／0.438 | 0.336／0.434 | 0.337／0.408 |

合成项目每版 3,045 条完整响应一致。GoLand Smart Mode 的内部查询记录不含 UI，rs-gopls 用客户端请求往返。以结果集合一致的 Reader 声明和 PointerReader 上级接口为例，GoLand 每项 10 个暖样本的 P50／P95 分别为 8.644／10.795 ms 和 3.254／5.232 ms，候选每项 100 个暖样本分别为 0.151／0.267 ms 和 0.148／0.202 ms。 [合成项目三方回放](C:/Users/rick/AppData/Local/Temp/rs-gopls-phase2-20261130/p2-1-final-synthetic/summary.json) · [GoLand 现场计时](C:/Users/rick/AppData/Local/Temp/rs-gopls-phase2-20261130/p2-1-goland-live/summary.json)

#### 主进程 Commit

每套语料、每版各 5 个串行交错会话。空 Stub、固定测试图、首次 postings 和符号响应就绪后 1 秒定义冷窗，原口径符号响应后 1 秒的冷峰中位数也相同。两套语料均加入正反向实现锚点，以固定操作触发两种索引。Win32 EX2 实际采样间隔的逐轮 P50 为 45.476–46.622 ms，P95 为 47.497–55.603 ms。LocalChat 10,640 条和 x/text 825 条完整响应三方一致。 [输入及环境](C:/Users/rick/AppData/Local/Temp/rs-gopls-phase2-20261130/p2-1-final-memory/inputs.json) · [配对 Commit 与完整响应](C:/Users/rick/AppData/Local/Temp/rs-gopls-phase2-20261130/p2-1-final-memory/summary.json)

| 语料 | 主进程 Commit 中位数（MiB） | 阶段一冻结版 | P1-1 | P2-1 |
| --- | --- | ---: | ---: | ---: |
| LocalChat | 冷峰 | 58.125 | 38.551 | 33.395 |
| LocalChat | 开文档 30 s | 101.664 | 87.090 | 79.020 |
| LocalChat | 关文档 15 s | 94.586 | 81.355 | 75.234 |
| x/text | 冷峰 | 272.371 | 236.109 | 231.332 |
| x/text | 开文档 30 s | 122.590 | 106.012 | 103.176 |
| x/text | 关文档 15 s | 122.594 | 106.016 | 103.535 |

两套语料的冷峰及两个稳态点均达到相对冻结版的 Commit 门槛。相对 P1-1，LocalChat 的三个观察点各下降 5.156、8.070、6.121 MiB，x/text 各下降 4.777、2.836、2.480 MiB。

#### 后台退役

旧布局和最终布局的诊断版各对每套语料回放 20 次声明编辑。LocalChat 1,220 条和 x/text 366 条完整响应一致。所有计时样本均在后台释放且没有活跃读者。队列饱和回退在这组负载中未触发。P50／P95 毫秒如下。 [退役及队列记录](C:/Users/rick/AppData/Local/Temp/rs-gopls-phase2-20261130/p2-1-final-retire/summary.json)

| 语料 | 指标 | P1-1 布局 | P2-1 布局 |
| --- | --- | ---: | ---: |
| LocalChat | 释放 | 6.799／9.353 | 0.160／0.167 |
| LocalChat | 排队 | 0.073／0.098 | 0.070／0.083 |
| x/text | 释放 | 4.823／6.421 | 0.145／0.271 |
| x/text | 排队 | 0.058／0.093 | 0.057／0.081 |

按构表持续时间回推开始时刻，旧布局两套语料的 20 次编辑均存在释放与新构建时间重叠，最长分别为 8.037 和 5.655 ms。最终布局在本组各 20 次采样中均无此重叠。两版的旧代都在新代发布前释放。 [时间重叠计算](C:/Users/rick/AppData/Local/Temp/rs-gopls-phase2-20261130/p2-1-final-retire/overlap-summary.json)

#### 连续编辑与验收结论

LocalChat 独立回放 240 次声明编辑、60 次注释编辑和 60 次函数体编辑，完整协议响应分别为 2,704、2,164、2,164 条，三版全数一致。候选在第 60／120／180／240 次声明编辑后的 Commit 为 50.895／50.895／51.313／51.313 MiB，极差 0.418 MiB。第 240 次时冻结版、P1-1、P2-1 分别为 76.547、59.148、51.313 MiB。候选注释与函数体回放相对编辑前的最大增长分别为 0.730 和 0.746 MiB。 [连续编辑原始数据](C:/Users/rick/AppData/Local/Temp/rs-gopls-phase2-20261130/p2-1-final-churn/summary.json)

- [x] 最终候选完成 Cargo 检查、Release、62 项定向测试、643 项全量测试和 61 项 stdio 回归。`git diff --check` 通过。
- [x] 两套语料的常驻结构容量、构建临时容量、主进程 Commit 及后台释放已采集。独占结构和 Commit 门槛通过，首次构表和声明编辑后构表通过。
- [x] 三个正式 Release 在主要回放中各完成 32,030 次响应或目标集核对，另外各通过 7,032 次连续编辑响应核对。一致率为 100%。结构及释放使用独立诊断版，结果一致。并发测试验证旧代由读者持有，查询结束后可释放。
- [ ] 空 Stub 和暖 Stub 的端到端严格速度门槛。冷声明装载占首查差距的大部分，部分重复与并发查询的分位数也增加。恢复条件为在同一候选上按现有固定负载重新配对，通过各自的 P50 和 P95 门槛。
- [ ] 两套冻结语料的 GoLand 同根现场计时。恢复条件为在 GoLand 信任对应项目并进入 Smart Mode 后采样。合成项目已完成现场对照。

P2-1 实现及独立回放已完成，严格端到端速度与冻结语料 GoLand 现场验收仍受阻。第二阶段计划状态保持「进行中」。

### P2-1 冷实现首查回退修复

2026-11-30 用户确认在 P1-1／P2-1 范围内修复三处回退。冻结版为 `aa31f7f4…`，修复前 P2-1 为 `9668fc29…`。先重放冻结版、P1-1 和 P2-1 的 20 对归档样本，再用原始 Release 对新会话采集逐路径文件句柄和服务器阶段。项目路径优先归类，GOROOT 优先于包含它的 GOMODCACHE。下表的增量读次数为首次实现请求的正文生产数，来源来自同一请求内的文件路径。 [归档归因](C:/Users/rick/AppData/Local/Temp/rs-gopls-phase2-20261130/p2-1-final-cold-attribution.json) · [分路径记录](C:/Users/rick/AppData/Local/Temp/rs-gopls-phase2-20261130/p2-1-fixed-before-io-summary.json)

| 锚点 | 新增正文文件 | 工作区／GOROOT／GOMODCACHE | 声明装载 P50／P95，冻结版 → P2-1（ms） | 声明装载占往返增量的逐对中位数 |
| --- | ---: | --- | ---: | ---: |
| 640 文件大包 | 640 | 640／0／0 | 61.716／80.816 → 286.506／313.921 | 99.79% |
| LocalChat `Store` | 224 | 104／53／67 | 219.514／234.880 → 329.260／381.378 | 100.88% |
| x/text `Transformer` | 177 | 90／64／23 | 1256.931／1421.760 → 1423.558／1550.629 | 98.94% |

三处新增打开路径在首查前均已打开。请求的声明产物生产数为 640／224／167，`PackageDeclIndex` 构建数为 2／16／42，构建涉及 641／262／238 份文件，三版一致。互斥等待增量 P50 为 0.099／0.080／0.063 ms，首查没有声明 metadata 验证或 Stub 包验证。扫描绕过 `Files.cached` 使 postings 持有的正文弱引用失效，精确查找重新打开和读取文件，声明装载阶段还承担额外的读取调度和文件观测。大包并发请求没有新增正文生产，但丢失了超限文件的 `captured_large` 声明复用，每个查询重做一次约 39 ms 的声明投影。两处真实语料的同位置重复请求命中结果缓存，后续不同位置的精确查询在修复前仍做了额外的热正文查找和 live 文件观测。 [逐阶段与缓存计数](C:/Users/rick/AppData/Local/Temp/rs-gopls-phase2-20261130/p2-1-fixed-before-io-attribution.json)

在另一组各两对交错会话中，用 QPC 记录 `CreateFileW` 和 `NtReadFile` 的时间区间。冻结版三处首查读取正文的路径数均为 0。P2-1 的 640／224／177 个正文路径全部与同会话首查前的正文读取路径重合。`CreateFileW` 次数含文件观测、正文读取及 Stub 后台验证。下表取会话中位数，合并时间先对跨线程区间取并集。探针会增加执行开销。Windows 内核 ETW 启动返回 `0x5`，这组记录的口径是用户态文件调用。 [原生文件调用与归因](C:/Users/rick/AppData/Local/Temp/rs-gopls-phase2-20261130/p2-1-fixed-before-native2-summary.json)

| 锚点 | `CreateFileW` 次数，冻结版 → P2-1 | `NtReadFile` 次数，P2-1 | 两种调用并集（ms） | 占探针往返 | 占探针往返增量 |
| --- | ---: | ---: | ---: | ---: | ---: |
| 640 文件大包 | 3 → 3203 | 1348 | 153.393 | 37.14% | 44.89% |
| LocalChat `Store` | 1 → 1257 | 631 | 77.039 | 18.20% | 45.17% |
| x/text `Transformer` | 1 → 1180 | 1082.5 | 75.946 | 5.26% | 38.41% |

恢复工作区源码按现有 LRU 预算准入，同步和后台 postings 用同一个判定，标准库和版本化模块依赖保持扫描准入。修订相符时复用交互查询已缓存的正文与超限声明投影。仅调整工作区准入和热复用的试验使用四对样本，640 文件首次查找从 640 次重读降至 0，冷首查冻结版／候选为 65.255／69.796 与 70.936／71.831 ms，并发为 1.396／1.406 与 1.427／1.438 ms。`Store` 尚有 120 份外部重读，`Transformer` 尚有 87 份。扫描阶段的词形索引不能独立提供所有候选的精确签名和位置，外部包也分散在多处目录，按最近文件暂存正文的命中范围有限。第二版在精确装载时先尝试可验证的 Stub，再复用 postings 观测和校验后的同修订正文，用实现工作线程现有解析器就地生成小文件的声明，沿用共享 flight 和取消检查。 [工作区准入试验](C:/Users/rick/AppData/Local/Temp/rs-gopls-phase2-20261130/p2-1-fixed-workspace-trace/summary.json) · [大包与并发](C:/Users/rick/AppData/Local/Temp/rs-gopls-phase2-20261130/p2-1-fixed-workspace-large/summary.json)

精确查询在访问外部包的候选文件和构建包声明索引时，使用现有读队列并行预读每窗最多 8 份文件、512 KiB。文件须有当前 postings 的扫描票据，已有正文、可用 Stub 和在途读取继续复用。Stub 写入沿用原队列，在实现工作期间延后执行。无 `func` 字节串的声明文件直接解析完整源码，仍经语法树可靠性检查及原回退。旧 `Transformer` 逐文件轨迹包含简体中文、繁体中文、日语、韩语及字符映射的五份生成表，这组正文约 3.53 MiB，均无需查找函数体。 [外部包窗口试验](C:/Users/rick/AppData/Local/Temp/rs-gopls-phase2-20261130/p2-1-fixed-batch-trace/summary.json) · [候选文件预读试验](C:/Users/rick/AppData/Local/Temp/rs-gopls-phase2-20261130/p2-1-fixed-candidates-trace/summary.json)

归档的中间候选 `rs-gopls-p2-1-no-body-scan-candidate.exe` 的 SHA-256 为 `c383a912f99cb864a7c35f113d3308ebfe319375d78828449aa827c8118ebb1e`。20 对首查显示大包从 63.59／65.21 ms 降至 53.12／54.63 ms，`Store` 从 230.58／241.24 ms 降至 209.19／219.44 ms，`Transformer` 从 1223.93／1249.27 ms 增至 1226.64／1249.60 ms。后续候选复用 postings 或精确装载已做过的同修订 Stub 探测，在本次精确解析前只在有新的可用或在途 Stub 时重新尝试。 [中间候选的首查对照](C:/Users/rick/AppData/Local/Temp/rs-gopls-phase2-20261130/p2-1-fixed-formal/trace/summary.json) · [中间候选的大包对照](C:/Users/rick/AppData/Local/Temp/rs-gopls-phase2-20261130/p2-1-fixed-formal/large/summary.json)

修复候选 `rs-gopls-p2-1-fixed-candidate.exe` 的 SHA-256 为 `e1937b05a7564a03ac14b543fd6a1d8d7b3c0ed69ade00ca39554fa5baa40de3`，冻结版复核为 `aa31f7f4dee9aacf92cb3a573c20c3b1849916ae1e97a5c83069a3a82e15891e`。命令 `cargo check -p rs-gopls --locked`、`cargo test -p rs-gopls --locked`、`cargo build -p rs-gopls --release --locked`、`python -B tools/check_workspace_updates.py target/release/rs-gopls.exe` 与 `git diff --check` 全部通过。Rust 共 644 项通过、1 项忽略，stdio 共 61 项通过。 [哈希记录](C:/Users/rick/AppData/Local/Temp/rs-gopls-phase2-20261130/p2-1-fixed-verified-hashes.json) · [正式交错命令与版本](C:/Users/rick/AppData/Local/Temp/rs-gopls-phase2-20261130/p2-1-fixed-verified/run.json)

| 锚点 | 历史冻结版 P50／P95（ms） | 修复前 P2-1 | 本轮冻结版 | 修复候选 |
| --- | ---: | ---: | ---: | ---: |
| 640 文件大包首查 | 65.25／84.95 | 290.55／319.15 | 63.84／66.09 | 52.34／55.04 |
| 640 文件大包并发 | 1.48／1.49 | 40.29／40.30 | 1.43／1.44 | 1.42／1.42 |
| LocalChat `Store` 首查 | 241.87／257.40 | 348.83／402.05 | 233.15／245.16 | 202.28／209.34 |
| x/text `Transformer` 首查 | 1273.16／1438.40 | 1438.71／1569.58 | 1223.75／1255.34 | 1218.50／1245.47 |

三处冷首查各 20 对，记录同批测试图和空 Stub。真实语料分别核对 1,200 及 360 条完整结果，全部一致。大包每版 20 会话核对符合预期的 100 个实现／引用结果集及 20 条 Hover。三处正文生产数从修复前的 640／224／177 分别降至 0／120／87，余下的是进入精确声明解析的外部依赖。相比同轮冻结版，`Store` 声明装载 P50／P95 从 212.65／223.08 ms 降至 184.92／190.53 ms，`Transformer` 从 1210.53／1240.06 ms 降至 1205.47／1232.27 ms。候选用短窗口重叠真实外部读盘及声明工作，精确解析仍按凭据判定。 [首查结果](C:/Users/rick/AppData/Local/Temp/rs-gopls-phase2-20261130/p2-1-fixed-verified/trace/summary.json) · [大包结果](C:/Users/rick/AppData/Local/Temp/rs-gopls-phase2-20261130/p2-1-fixed-verified/large/summary.json) · [声明阶段及读取次数](C:/Users/rick/AppData/Local/Temp/rs-gopls-phase2-20261130/p2-1-fixed-verified/cold-attribution.json)

两套语料分别完成五对串行交错内存回放。LocalChat 10,640 条、x/text 825 条完整响应在两版逐条一致。LocalChat 第四对的初次冻结版会话的首个 postings 晚于预定静置屏障，按原冷窗校验规则单独归档，并重新执行该冻结版会话。主进程 Commit 采用 Win32 EX2，全部六点通过用户指定降幅。恢复工作区准入后，x/text 冷峰高于修复前 P2-1，仍比同轮冻结版低 25.09 MiB。 [五对 Commit 及完整响应](C:/Users/rick/AppData/Local/Temp/rs-gopls-phase2-20261130/p2-1-fixed-verified/memory/summary.json) · [未覆盖冷窗的原始会话](C:/Users/rick/AppData/Local/Temp/rs-gopls-phase2-20261130/p2-1-fixed-verified/memory/partial/localchat-baseline-4)

| 语料 | Commit 观测点（MiB） | 修复前 P2-1 | 本轮冻结版 | 修复候选 | 降幅／门槛 |
| --- | --- | ---: | ---: | ---: | ---: |
| LocalChat | 冷峰 | 33.395 | 57.977 | 33.148 | 24.828／8 |
| LocalChat | 开文档 30 s | 79.020 | 101.715 | 78.895 | 22.820／10 |
| LocalChat | 关文档 15 s | 75.234 | 95.082 | 75.168 | 19.914／10 |
| x/text | 冷峰 | 231.332 | 272.328 | 247.242 | 25.086／5 |
| x/text | 开文档 30 s | 103.176 | 123.441 | 102.672 | 20.770／8 |
| x/text | 关文档 15 s | 103.535 | 123.445 | 103.191 | 20.254／8 |

独立正文所有者回放逐条核对 LocalChat 2,056 条和 x/text 127 条完整响应。冷索引就绪时，冻结版有 1,705／1,448 份仅扫描的外部正文，容量分别为 20,237,218／16,587,009 B，修复候选均为 0 B。按冻结版该组文件继续跟踪，开文档 30 s 和关文档 15 s 的结果相同。 [所有者去重记录](C:/Users/rick/AppData/Local/Temp/rs-gopls-phase2-20261130/p2-1-fixed-verified/ownership/ownership-summary.json)

| 语料 | 冻结版初始扫描依赖（份／B） | 修复候选索引就绪（份／B） | 修复候选开／关稳态（份／B） | 稳态降幅 |
| --- | ---: | ---: | ---: | ---: |
| LocalChat | 1705／20,237,218 | 0／0 | 143／1,630,658 | 91.94% |
| x/text | 1448／16,587,009 | 0／0 | 8／65,791 | 99.60% |

稳态按所有者去重的全部外部正文另计，LocalChat 从 20,250,774 B 降至 1,644,214 B（GOROOT 1,480,045 B、GOMODCACHE 164,169 B），x/text 从 16,587,009 B 降至 65,791 B（均为 GOROOT）。`Files.cached` 全文容量稳态降幅为 86.98%／39.595%，x/text 距整阶段计划的 40% 指标差 0.405 个百分点。本次要求的 Commit 与仅扫描依赖正文门槛通过。 [所有者分类及缓存容量](C:/Users/rick/AppData/Local/Temp/rs-gopls-phase2-20261130/p2-1-fixed-verified/ownership/ownership-summary.json)

#### 重复、并发和启动

空 Stub 与同一 v3 暖 Stub 种子分别执行五对会话，逐条核对 LocalChat 6,100 条及 x/text 1,830 条标准回放响应。每个重复锚点每版 100 个样本。另用同一标识符的三个新位置发起并发重复请求，以避开已有结果缓存。每套语料、每种缓存条件每版 30 个并发往返样本，15 组请求都由单个 worker 查询合并完成，135 条结果与冻结版一致。 [空 Stub 标准回放](C:/Users/rick/AppData/Local/Temp/rs-gopls-phase2-20261130/p2-1-fixed-verified/query/summary.json) · [暖 Stub 标准回放](C:/Users/rick/AppData/Local/Temp/rs-gopls-phase2-20261130/p2-1-fixed-verified/warm-query/summary.json) · [空 Stub 并发](C:/Users/rick/AppData/Local/Temp/rs-gopls-phase2-20261130/p2-1-fixed-verified/concurrent/summary.json) · [暖 Stub 并发](C:/Users/rick/AppData/Local/Temp/rs-gopls-phase2-20261130/p2-1-fixed-verified/warm-concurrent/summary.json)

| 锚点 | Stub | 查询 | 冻结版 P50／P95（ms） | 修复候选 |
| --- | --- | --- | ---: | ---: |
| `Store` | 空 | 同位置重复 | 0.234／0.331 | 0.243／0.372 |
| `Store` | 空 | 编辑后重复 | 0.281／0.468 | 0.333／0.434 |
| `Store` | 空 | 并发 | 8.596／10.582 | 8.964／13.340 |
| `Store` | 暖 | 同位置重复 | 0.248／0.384 | 0.250／0.398 |
| `Store` | 暖 | 编辑后重复 | 0.254／0.433 | 0.276／0.441 |
| `Store` | 暖 | 并发 | 13.581／16.329 | 14.525／16.542 |
| `Transformer` | 空 | 同位置重复 | 0.302／0.534 | 0.415／0.637 |
| `Transformer` | 空 | 编辑后重复 | 0.432／0.739 | 0.590／0.869 |
| `Transformer` | 空 | 并发 | 5.686／6.910 | 7.255／9.074 |
| `Transformer` | 暖 | 同位置重复 | 0.400／0.645 | 0.365／0.589 |
| `Transformer` | 暖 | 编辑后重复 | 0.473／0.735 | 0.596／0.869 |
| `Transformer` | 暖 | 并发 | 11.032／13.894 | 12.181／14.966 |

空 Stub 的 `Transformer` 并发 worker 沿用相同的 85 个声明命中和 42 个包索引复用，正文及声明生产数均为 0。脱离扫描正文的外部票据多用 54 次热正文命中，声明装载 P50 从 0.245 ms 增至 0.372 ms，postings 候选筛选从 0.327 ms 降至 0.197 ms，匹配从 3.380 ms 增至 4.334 ms。暖 Stub 下同样多出约 54 次热正文命中，匹配却从 4.458 ms 降至 4.316 ms，访问次数不足以单独解释差距。将 Stub 写入推迟覆盖到 worker 空闲间隙的试验增加了请求等待，已撤回。 [并发追踪](C:/Users/rick/AppData/Local/Temp/rs-gopls-phase2-20261130/p2-1-fixed-verified/concurrent) · [写入推迟试验](C:/Users/rick/AppData/Local/Temp/rs-gopls-phase2-20261130/p2-1-fixed-burst-concurrent/summary.json)

包含进程启动、图加载与首次 postings 的 `Store` 首个正确结果耗时为 1494.46／1549.84 → 1587.07／1622.71 ms，`Transformer` 为 3003.55／3062.11 → 3029.34／3125.94 ms。首次测试视图完成前的后台扫描提取累计中位耗时从 699.37／770.42 ms 增至 831.75／910.80 ms，构表本身仍更快。该口径单独保留，索引就绪后的三个首查均按独立门槛通过。 [启动及构表阶段](C:/Users/rick/AppData/Local/Temp/rs-gopls-phase2-20261130/p2-1-fixed-verified/trace/summary.json)

另外两组诊断各跑五对。关闭遥测时，两组并发请求仍都逐条返回完整结果，合并情况没有事件记录。`Store` 并发从 8.844／11.556 ms 变为 8.933／10.731 ms，`Transformer` 从 5.611／9.120 ms 变为 6.224／8.526 ms。关闭 Stub 存储且保留遥测时，每版均验证 15 组请求合并。`Store` 从 8.865／10.035 ms 变为 9.106／12.280 ms，`Transformer` 从 6.516／8.824 ms 变为 5.979／8.192 ms。x/text 的差距随 Stub 条件变化，LocalChat 仍有差距，不能用持久写入或遥测解释所有剩余差距。 [关闭遥测的对照](C:/Users/rick/AppData/Local/Temp/rs-gopls-phase2-20261130/p2-1-fixed-native-concurrent-no-trace/summary.json) · [关闭 Stub 的对照](C:/Users/rick/AppData/Local/Temp/rs-gopls-phase2-20261130/p2-1-fixed-native-concurrent-no-stub/summary.json)

相同空 Stub 并发回放与单独的 P1-1 再做五对。`Store` 从配对冻结版 7.961／10.484 ms 增至 15.432／17.762 ms，`Transformer` 从 6.328／11.263 ms 增至 16.039／18.289 ms，两者的大幅并发回退在稠密倒排前已出现。尝试只省略精确查询重新排队的文件 Stub 写入，两套同位置重复均通过，但 `Store` 并发 P95 仍为 11.413 ms 对 11.157 ms，`Transformer` 并发为 6.327／8.516 ms 对 5.595／7.593 ms。已撤回该试验，Release 与已完成全套回放的 `e1937b05…` 候选一致。 [P1-1 并发对拍](C:/Users/rick/AppData/Local/Temp/rs-gopls-phase2-20261130/p2-1-fixed-p1-concurrent/summary.json) · [略过精确读取的 Stub 写入试验](C:/Users/rick/AppData/Local/Temp/rs-gopls-phase2-20261130/p2-1-fixed-captured-only-concurrent/summary.json)

- [x] 三处索引就绪后冷首查及 640 文件大包并发均达到同轮冻结版的 P50／P95，完整目标与标识符范围一致。
- [x] 两套语料五对 Commit 及仅扫描外部正文均达到本次门槛，构建、测试和归档完成。
- [ ] 真实语料严格重复及并发门槛。机器验收合计 17 项通过、11 项未达。剩余匹配和等待开销缺少可复核的独立归因，恢复条件是在通过完整结果对拍的同一候选上消除该开销，再执行两种 Stub 条件的全部门槛。 [逐项验收](C:/Users/rick/AppData/Local/Temp/rs-gopls-phase2-20261130/p2-1-fixed-verified/acceptance.json)
- [ ] 启动到首个正确结果及 GoLand 同根现场计时。前者仍有后台扫描提取开销差距，后者需两份冻结语料在现场 GoLand 进入 Smart Mode。

### P2-2 独立验收

2026-12-01 执行已确认的 P2-2。Workspace 使用代内 `FileId`／`PackageId` 保存选入文件、包视图、构建组别名和正反向依赖。文件归属和 stat 共用规范键记录，原始路径和持久 Stub 身份保留原有字节及顺序。SDK 目录项与补全搜索共享路径、名称和预筛观测，筛选结果保存父条目和有序成员索引，全量复用原成员切片。与包图共享的路径以同 SDK、包身份、目录及路径拼写验证，postings 持有经验证的共享路径。

- [x] `cargo check -p rs-gopls --locked`、`cargo test -p rs-gopls --locked`、`cargo build -p rs-gopls --release --locked`。Go 1.27.4 下 649 项通过、0 失败、1 忽略，复用配置的 Cargo 产物目录。覆盖 Windows disk／UNC 键和原始拼写、缺失 stat、测试变体及提升、cgo 和合成测试入口、缺失依赖、vendor、build tag、SDK 子集和 watched 规则、旧图释放。 [测试日志](C:/Users/rick/AppData/Local/Temp/rs-gopls-phase2-20261130/p2-2-test-delivery.log)
- [x] `python -B tools/check_workspace_updates.py target/release/rs-gopls.exe` 的 61 项 stdio 回归及 `git diff --check` 通过。 [stdio 日志](C:/Users/rick/AppData/Local/Temp/rs-gopls-phase2-20261130/p2-2-workspace-updates.log) · [diff 检查](C:/Users/rick/AppData/Local/Temp/rs-gopls-phase2-20261130/p2-2-diff-check.log)
- [x] 候选归档 `rs-gopls-p2-2-candidate.exe`，SHA-256 `ac259f010f7576c437875dfed0391c18a0cb5947e1482d6c07ee70f27690f434`。冻结版 `aa31f7f4…` 与前一棒 `e1937b05…` 实读哈希均与原归档一致。 [二进制哈希](C:/Users/rick/AppData/Local/Temp/rs-gopls-phase2-20261130/p2-2-hashes.json)
- [x] 两套语料在开文档 30 s 及关文档 15 s 均超过 Workspace ≥ 20% 和联合 ≥ 25% 的结构容量门槛。两组结构回放的 30 条完整响应逐条一致。 [结构汇总](C:/Users/rick/AppData/Local/Temp/rs-gopls-phase2-20261130/p2-2/final-layout-summary.json)
- [x] 冻结、P2-1 和 P2-2 三方各完成两套空 Stub 语料的五轮 Commit 回放，六个采样点均通过冻结基线内存门槛。 [Commit 汇总](C:/Users/rick/AppData/Local/Temp/rs-gopls-phase2-20261130/p2-2/formal-verified/memory/summary.json)
- [x] 归档对拍 50,210／50,210 条完整响应一致，另有 560／560 条内部阶段探针对拍和 170／170 条补采响应一致。
- [ ] 严格速度门槛有未达项，补采及归因见下。
- [ ] GoLand 同根现场计时仍待冻结语料进入 Smart Mode。

#### 生产图建立及测试图提升

结构回放以只加入容量观测的 `116b3cf` Release 探针重采原表示，容量按分配请求的 B 计入，联合口径按分配地址只计算一次。两套语料在测试图提升前后的完整请求结果一致。 [探针和原始数据](C:/Users/rick/AppData/Local/Temp/rs-gopls-phase2-20261130/p2-2/final-layout-promote)

| 语料 | 图 | Workspace（B） | 降幅 | Workspace ＋ SDK（B） | 降幅 |
| --- | --- | ---: | ---: | ---: | ---: |
| LocalChat | 生产 | 1,696,946 → 888,168 | 47.66% | 7,355,084 → 4,760,885 | 35.27% |
| LocalChat | 测试 | 2,138,495 → 982,372 | 54.06% | 7,818,407 → 5,321,657 | 31.93% |
| x/text | 生产 | 1,710,704 → 887,728 | 48.11% | 6,213,861 → 3,511,926 | 43.48% |
| x/text | 测试 | 2,503,582 → 1,022,928 | 59.14% | 7,012,380 → 4,105,558 | 41.45% |

LocalChat 在测试图定稿前采到旧图加 staging 容量 2,033,512 B，两份完成图重叠 1,870,540 B，旧图在新图建立后 3.99 ms 退役。x/text 分别为 2,088,208 B、1,910,656 B 和 4.42 ms。退役指 Workspace 图释放，SDK 和 postings 按各自生命周期保留仍引用的共享路径。 [退役事件](C:/Users/rick/AppData/Local/Temp/rs-gopls-phase2-20261130/p2-2/final-layout-promote)

#### 稳态结构容量

开文档 30 s 与关文档 15 s 的容量相同。Workspace 计入其持有的池，联合列扣除共享容量。LocalChat 严格独占 501,732 B、共享 480,640 B，x/text 严格独占 560,688 B、共享 462,240 B。语料分别包含 352／454 个包和 1,865／1,858 个选入文件。SDK 各有 1,629 个文件、356 个目录项，worker 分别有 2,159／1,889 个名称条目。 [稳态回放与逐项分配](C:/Users/rick/AppData/Local/Temp/rs-gopls-phase2-20261130/p2-2/final-layout-summary.json)

| 语料 | Workspace B（MiB）及降幅 | Workspace ＋ SDK B（MiB）及降幅 | 相对 P2-1 联合布局推算 |
| --- | --- | --- | --- |
| LocalChat | 2,138,495（2.039）→ 982,372（0.937），−54.06% | 7,845,863（7.482）→ 4,816,927（4.594），−38.61% | 9,025,511 B → 4,816,927 B，−46.63% |
| x/text | 2,503,582（2.388）→ 1,022,928（0.976），−59.14% | 7,011,132（6.686）→ 3,585,212（3.419），−48.86% | 8,190,780 B → 3,585,212 B，−56.23% |

P2-1 Workspace 仍用原图布局。联合推算以冻结版实测的表容量和 P2-1 `FileNames` 元素大小为依据，P2-1 归档本身的实际进程 Commit 由三方回放另测。 [容量口径与探针](C:/Users/rick/AppData/Local/Temp/rs-gopls-phase2-20261130/p2-2/final-layout-summary.json)

#### 启动、首查与编辑回放

三份归档在相同 Go 1.27.4 和相同语料交错执行。空 Stub 与同一 v3 暖种子分别测量。启动由进程创建直至首个正确补全，另计首个请求往返，每个语料和 Stub 条件各 20 轮。首查与各 100 次重复／编辑结果在测试图就绪后测量，使用真实测试文件的 `testing.T` 定义作为屏障。两组分别逐条核对 160／160 和 25,760／25,760 条完整响应。 [启动](C:/Users/rick/AppData/Local/Temp/rs-gopls-phase2-20261130/p2-2/formal-verified/startup/summary.json) · [首查与编辑](C:/Users/rick/AppData/Local/Temp/rs-gopls-phase2-20261130/p2-2/formal-verified/first-repeat/summary.json)

每格按冻结版 → P2-1 → P2-2 给出 P50／P95，单位 ms。

| 语料／Stub | 启动到正确补全 | 启动请求往返 | SDK 子集首查 `tar.NewRea` |
| --- | --- | --- | --- |
| LocalChat／空 | 473.578／489.841 → 471.908／485.342 → 469.607／494.723 | 463.261／480.215 → 461.527／476.219 → 457.866／484.129 | 33.974／37.355 → 34.653／36.795 → 33.285／35.491 |
| LocalChat／暖 | 520.632／539.168 → 516.758／533.269 → 516.265／531.063 | 510.666／529.132 → 505.885／523.336 → 506.505／521.434 | 83.587／99.577 → 81.842／92.535 → 82.008／90.661 |
| x/text／空 | 776.640／816.154 → 764.062／793.692 → 764.663／816.118 | 758.134／805.076 → 754.382／784.979 → 753.766／806.383 | 13.580／15.348 → 14.201／15.921 → 12.670／14.467 |
| x/text／暖 | 762.868／846.481 → 765.120／790.839 → 750.967／791.919 | 752.831／838.052 → 754.708／774.485 → 741.350／783.297 | 14.253／15.715 → 14.736／15.795 → 13.157／15.089 |

SDK 子集首查四组均通过冻结门槛。启动到正确结果的 P50 四组降低，LocalChat 冷态 P95 高 4.88 ms。冷态请求往返 P95 分别高 3.91 和 1.31 ms。宽前缀 `NewRea` 的首查和重复仍超过冻结版。LocalChat 空 Stub 重复为 13.479／15.488 → 145.576／155.217 → 151.017／160.913 ms。P2-1 已出现的扫描证据重验，涉及 `SourceProbe` 打开文件及强／弱凭据验证。试跑中重复匹配子集约 0.04 ms，主要差距出现在 `plan_batch` 和 `candidate_expansion`。 [启动逐轮差值](C:/Users/rick/AppData/Local/Temp/rs-gopls-phase2-20261130/p2-2/formal-verified/startup/paired-spread.json) · [重复归因追踪](C:/Users/rick/AppData/Local/Temp/rs-gopls-phase2-20261130/p2-2/test-barrier-recovery)

启动补采预先固定追加 20 轮，保留原数据并合并为每组 40 轮。新增 160／160 条完整响应一致。两套空 Stub 的往返 P95 均低于冻结版，LocalChat 暖态启动和往返 P95 仍高 3.08 和 1.94 ms。x/text 空 Stub 启动和往返 P95 比 P2-1 高 12.94 和 11.92 ms。不同样本组的尾部差距所在场景有变化，严格速度门槛仍未全部通过。 [40 轮启动统计](C:/Users/rick/AppData/Local/Temp/rs-gopls-phase2-20261130/p2-2/followups/startup-combined.json)

LocalChat 第一阶段的 `local-inferred` 首条补全另用原光标与符号屏障重放 20 轮。80／80 条响应一致。启动到正确响应为 1767.944／1804.992 → 3205.628／3241.693 → 3223.357／3312.239 ms，请求往返为 1245.553／1276.803 → 2684.039／2717.943 → 2691.578／2798.240 ms。相对冻结版的大部分差距在 P2-1 已出现，候选的 P50／P95 仍高于 P2-1。 [历史锚点复测](C:/Users/rick/AppData/Local/Temp/rs-gopls-phase2-20261130/p2-2/formal-verified/localchat-history/summary.json)

单独追加五对 P2-1／P2-2 的 `local-inferred` 追踪，10／10 条完整结果一致。往返 P50／P95 为 2712.702／2751.809 → 2752.689／2813.760 ms，逐对差值中位数 +0.88 ms。尾部差距集中于候选展开，逐对中位数 +9.53 ms。两版均报告 471 次读盘、463 次预筛读取、2 次完整解析、3 次声明解析和 69 次正文交接。构图、目录关联和批次规划均更快，候选展开内的具体额外开销仍需归因。 [候选展开追踪](C:/Users/rick/AppData/Local/Temp/rs-gopls-phase2-20261130/p2-2/followups/history-attribution/stage-attribution.json)

#### 构图与 SDK 枚举

冻结归档和 P2-1 可共同观测的构图窗口自 `go list` 完成至图构造完成。每组 20 轮，生产和测试图的 160／160 和 1,120／1,120 条归档对拍响应一致。空 Stub 文件持久命中为 0，暖 Stub 同种子文件数 LocalChat 319、x/text 491。本轮测试图追踪中，文件持久命中数中位数分别为 91.5／84／81 和 1／1／1。 [生产图追踪](C:/Users/rick/AppData/Local/Temp/rs-gopls-phase2-20261130/p2-2/formal-verified/startup-trace/summary.json) · [测试图追踪](C:/Users/rick/AppData/Local/Temp/rs-gopls-phase2-20261130/p2-2/formal-verified/trace/summary.json)

| 语料／Stub | 生产图，P50／P95 ms | 测试图，P50／P95 ms | 生产图会话 SDK 枚举，P50／P95 ms |
| --- | --- | --- | --- |
| LocalChat／空 | 60.719／65.364 → 60.057／62.764 → 60.310／64.045 | 62.154／68.766 → 62.465／71.972 → 61.712／66.519 | 89.436／94.098 → 90.815／97.432 → 90.736／100.379 |
| LocalChat／暖 | 60.788／75.083 → 59.778／65.332 → 59.105／64.677 | 62.446／65.576 → 61.225／65.413 → 61.525／65.000 | 91.194／99.987 → 91.877／97.239 → 91.326／96.394 |
| x/text／空 | 56.427／63.611 → 58.238／61.603 → 54.833／58.916 | 62.866／75.764 → 62.114／67.768 → 59.215／66.313 | 89.629／96.666 → 90.322／96.960 → 90.117／96.509 |
| x/text／暖 | 57.736／60.733 → 56.476／60.423 → 55.643／60.677 | 60.352／66.044 → 60.465／67.997 → 59.281／65.387 | 90.717／99.858 → 92.807／99.156 → 92.764／108.651 |

生产和测试图的八组构图 P50／P95 均达到冻结门槛。生产会话 SDK 枚举 P50 增幅为 0.13–2.05 ms，LocalChat 空 Stub 和 x/text 暖 Stub 的 P95 分别高 6.28 和 8.79 ms。四组启动请求内 `import_catalog` 的 P50／P95 均低于两个对照归档。

匹配子集的内部计时在旧源码探针和归档候选之间各取 20 个配对样本，560／560 条完整响应一致。全量匹配 `lzw.` 四组均通过。`tar.NewRea` 的 LocalChat 空 Stub P50 从 5.20 µs 变为 5.65 µs，P95 降低。宽前缀的子集阶段四组均更快。单计图装配与定稿时，x/text 暖 Stub 的 P95 为 66.698 → 67.492 ms，其余三组通过。 [内部阶段原始数据](C:/Users/rick/AppData/Local/Temp/rs-gopls-phase2-20261130/p2-2/formal-verified/exact-trace/summary.json)

| 语料／Stub | 宽前缀 SDK 匹配，旧表示 → P2-2 P50／P95 ms |
| --- | --- |
| LocalChat／空 | 1.047／1.254 → 0.695／0.809 |
| LocalChat／暖 | 1.042／1.283 → 0.659／0.781 |
| x/text／空 | 0.989／1.260 → 0.619／0.753 |
| x/text／暖 | 0.989／1.251 → 0.579／0.722 |

GoLand 现场进程为 `GO-263.7307.354`，打开的是合成导航语料。两份冻结根均未登记项目信任，可比的现场导航计时仍需在两根进入 Smart Mode 后采集。 [GoLand 现场状态](C:/Users/rick/AppData/Local/Temp/rs-gopls-phase2-20261130/p2-2/goland-live-state.json)

#### 主进程 Commit

每份语料按交错顺序执行五个三方轮次，共 30 个会话。完整响应 22,930／22,930 条一致。按 Windows `PrivateUsage` 取主进程 Commit，表中为跨轮中位数。实际采样间隔中位数约 46.5 ms，P95 约 49.5–49.8 ms。冷窗口使用固定符号屏障及图和 postings 就绪，旧符号屏障后 1 s 的可比峰值在这批会话中得到相同中位数。 [逐轮响应、采样和环境](C:/Users/rick/AppData/Local/Temp/rs-gopls-phase2-20261130/p2-2/formal-verified/memory/summary.json)

| 语料 | 采样点 | 冻结版 MiB | P2-1 MiB | P2-2 MiB | 较冻结版／P2-1 下降 MiB |
| --- | --- | ---: | ---: | ---: | ---: |
| LocalChat | 冷峰 | 58.152 | 32.734 | 31.016 | 27.137／1.719 |
| LocalChat | 开文档 30 s | 101.562 | 78.371 | 76.355 | 25.207／2.016 |
| LocalChat | 关文档 15 s | 94.727 | 75.625 | 72.754 | 21.973／2.871 |
| x/text | 冷峰 | 273.355 | 247.918 | 245.219 | 28.137／2.699 |
| x/text | 开文档 30 s | 122.668 | 104.004 | 102.859 | 19.809／1.145 |
| x/text | 关文档 15 s | 122.820 | 104.398 | 102.863 | 19.957／1.535 |

P2-2 的实现、归档及独立回放已完成。结构容量、进程内存及已回放响应一致性通过。严格速度仍有未达项，集中于 SDK 枚举、部分启动百分位及宽前缀。恢复速度验收需进一步归因候选展开并针对同一输入重放。计划保持「进行中」。 [验收明细与命令](C:/Users/rick/AppData/Local/Temp/rs-gopls-phase2-20261130/p2-2/formal-verified/acceptance.json) · [三方回放命令](C:/Users/rick/AppData/Local/Temp/rs-gopls-phase2-20261130/p2-2/formal-verified/commands.jsonl)

### 合并后总验收（2026-12-01）

冻结版 SHA-256 为 `aa31f7f4dee9aacf92cb3a573c20c3b1849916ae1e97a5c83069a3a82e15891e`。工作区 Release 与归档合并候选 SHA-256 均为 `ac259f010f7576c437875dfed0391c18a0cb5947e1482d6c07ee70f27690f434`。LocalChat 固定为 `532228d:server`，x/text 固定为 `v0.36.0`，均使用 Go 1.27.4 windows/amd64。补全使用通过相同 155 份文件摘要校验的干净 CRLF 检出。回放固定了 Go 环境，按用例新建空 Stub 或复制既定的 v3 暖种子。 [哈希与语料](C:/Users/rick/AppData/Local/Temp/rs-gopls-phase2-20261130/merge-acceptance/lsp/inputs.json) · [回放配置](C:/Users/rick/AppData/Local/Temp/rs-gopls-phase2-20261130/merge-acceptance/lsp/workload.json)

#### 主进程 Commit

合并候选既有双语料回放的哈希与本次交付完全一致。每个语料五轮串行交错，三版共 30 个会话。Win32 EX2 `PrivateUsage` 采样间隔 P50 约 46.5 ms。冷窗截至测试图、首次 postings 发布和工作区符号响应三者中最晚者之后 1 s，旧符号屏障后 1 s 的峰值中位数相同。 [完整 Commit 回放及响应](C:/Users/rick/AppData/Local/Temp/rs-gopls-phase2-20261130/p2-2/formal-verified/memory/summary.json)

| 语料 | 冷峰 MiB | 开文档 30 s MiB | 关文档 15 s MiB |
| --- | ---: | ---: | ---: |
| LocalChat | 58.152 → 31.016，↓27.137（46.66%，门槛 3.39×） | 101.562 → 76.355，↓25.207（24.82%，2.52×） | 94.727 → 72.754，↓21.973（23.20%，2.20×） |
| x/text | 273.355 → 245.219，↓28.137（10.29%，5.63×） | 122.668 → 102.859，↓19.809（16.15%，2.48×） | 122.820 → 102.863，↓19.957（16.25%，2.49×） |

#### 第一阶段编辑驻留边界

固定 LocalChat 各运行一对无详细遥测的空 Stub 回放。声明插入和撤销各 120 次，注释和函数体均为 30 次插入及 30 次撤销。每次诊断均校验声明插入出现预期错误、撤销及两类对照维持空报告。三个序列的 7,032 条导航和 Pull 响应全数一致。 [原始时间点、操作及对拍](C:/Users/rick/AppData/Local/Temp/rs-gopls-phase2-20261130/merge-acceptance/churn/summary.json)

| 编辑场景 | 编辑结束 Commit MiB | 关文档 15 s Commit MiB | 合并版检查点 |
| --- | ---: | ---: | --- |
| 240 次声明 | 78.828 → 49.398，↓29.430 | 70.234 → 46.629，↓23.605 | 第 60／120／180／240 次 49.078／49.582／49.500／49.398 MiB，极差 0.504 MiB（冻结版 1.883 MiB） |
| 60 次注释 | 73.168 → 46.391 | 71.969 → 45.266 | 第 15／30／45／60 次相对重复查询结束最大增长 0.430 MiB |
| 60 次函数体 | 73.684 → 46.605 | 71.270 → 44.852 | 四检查点相对重复查询结束最大增长 0.398 MiB |

声明编辑四检查点的极差低于 5 MiB，开文档 30 s 的 Commit 为 78.828 → 49.398 MiB。两类对照均低于第一阶段相对零点增长 2 MiB 的门槛。 [逐点采样与完整响应](C:/Users/rick/AppData/Local/Temp/rs-gopls-phase2-20261130/merge-acceptance/churn)

#### 分项内存

分项正文容量使用本次同哈希所有者探针，两套语料各一对，开文档 30 s 与关文档 15 s 的下列两列数值相同。严格仅扫描组排除随后因真实交互进入其他缓存的正文，按所有者地址去重。合并版两套语料的该组热池条目和去重常驻容量均为 0。 [本次逐所有者归属](C:/Users/rick/AppData/Local/Temp/rs-gopls-phase2-20261130/merge-acceptance/ownership/ownership-summary.json) · [仅扫描组逐文件核对](C:/Users/rick/AppData/Local/Temp/rs-gopls-phase2-20261130/merge-acceptance/ownership/scan-only-summary.json)

| 语料 | 结构 | 份数 | 冻结版 → 合并版 B（MiB） | 降幅 |
| --- | --- | ---: | ---: | ---: |
| LocalChat | `Files.cached` | 1,866 → 294 | 21,429,594（20.437）→ 2,789,772（2.661） | 86.982% |
| LocalChat | 仅扫描外部源码 | 1,562 → 0 | 18,606,560（17.745）→ 0 | 100% |
| x/text | `Files.cached` | 1,858 → 370 | 41,886,082（39.946）→ 25,301,383（24.129） | 39.595% |
| x/text | 仅扫描外部源码 | 1,440 → 0 | 16,521,218（15.756）→ 0 | 100% |

x/text 的 `Files.cached` 低于 40% 门槛 0.405 个百分点。恢复工作区准入后，两版稳态均保留 362 份工作区正文、25,235,592 B，合并版另有 8 份交互过的 GOROOT 正文、65,791 B。该工作区正文容量本身即超过门槛允许的 25,131,649.2 B。若保留随后进入交互的原始冷扫描组，LocalChat 20,237,218 → 1,630,658 B（↓91.94%），x/text 16,587,009 → 65,791 B（↓99.60%）。 [源码所有者和路径分组](C:/Users/rick/AppData/Local/Temp/rs-gopls-phase2-20261130/merge-acceptance/ownership/scan-only-summary.json)

Workspace 两个稳态点容量相同，相同合并哈希对照冻结源码的布局探针。联合容量按所有者去重。LocalChat 有 352 包、1,865 份文件和 480,640 B 共享池，x/text 有 454 包、1,858 份文件和 462,240 B 共享池。两套 SDK 均为 1,629 份文件及 356 个目录项。图提升时，旧图与 staging 峰值分别为 2,033,512 和 2,088,208 B，两份完成图重叠分别为 1,870,540 和 1,910,656 B，旧图分别于 3.99 和 4.42 ms 退役。 [配对探针、共享地址及两代重叠](C:/Users/rick/AppData/Local/Temp/rs-gopls-phase2-20261130/p2-2/final-layout-summary.json)

| 语料 | Workspace B（MiB） | Workspace ＋ SDK B（MiB） |
| --- | ---: | ---: |
| LocalChat | 2,138,495（2.039）→ 982,372（0.937），↓54.06% | 7,845,863（7.482）→ 4,816,927（4.594），↓38.61% |
| x/text | 2,503,582（2.388）→ 1,022,928（0.976），↓59.14% | 7,011,132（6.686）→ 3,585,212（3.419），↓48.86% |

配对结构容量以旧布局诊断探针与同哈希合并 Release 核对。两套语料 78 条响应均与旧探针对齐。开文档 30 s 的检查点保留一个声明 overlay，关闭 15 s 已释放。合并版独占容量扣除借用的 Workspace 路径，后者两套语料分别为 126,248／121,312 B。稳态类型／方法／文件数分别为 LocalChat 5,400／5,797／1,090 和 x/text 4,331／5,025／989。 [结构探针与原始响应](C:/Users/rick/AppData/Local/Temp/rs-gopls-phase2-20261130/merge-acceptance/interface-layout/compare-layout.json)

| 语料及结构 | 开文档 30 s B（MiB） | 关文档 15 s B（MiB） |
| --- | ---: | ---: |
| LocalChat `TypePostings` 独占 | 6,529,913（6.227）→ 612,297（0.584），↓90.623% | 6,529,392（6.227）→ 612,164（0.584），↓90.624% |
| x/text `TypePostings` 独占 | 5,406,950（5.156）→ 486,186（0.464），↓91.008% | 5,406,429（5.156）→ 486,053（0.464），↓91.010% |
| LocalChat `InterfaceIndex` 候选和桶 | 34,151（0.033）→ 13,405（0.013），↓60.748% | 0 → 0 |
| x/text `InterfaceIndex` 候选和桶 | 38,889（0.037）→ 19,476（0.019），↓49.919% | 0 → 0 |

`InterfaceIndex` 开文档时的索引／候选／桶为 LocalChat 14／109／98、x/text 28／125／102。签名等语义载荷分别为 562,176 和 197,114 B，配对一致，关闭后均为 0。P2-1 的配对诊断中，首次构表在途峰值分别为 6,529,198 → 2,455,422 和 5,406,114 → 2,249,664 B，双代独占峰值为 1,434,427 和 1,176,129 B。当前同哈希所有者回放也核对了 postings 旧代退役事件。 [在途容量及两个索引布局](C:/Users/rick/AppData/Local/Temp/rs-gopls-phase2-20261130/p2-1-final-layout/summary.json) · [合并版两稳态点](C:/Users/rick/AppData/Local/Temp/rs-gopls-phase2-20261130/merge-acceptance/interface-layout/compare-layout.json)

#### 全方法结果和速度

LocalChat 空 Stub 的全方法主回放串行执行 AB、BA、AB、BA、AB。首查为构图屏障后的固定请求序列，一次性专用启动与冷实现另按独立会话记录。首查分位数合并五轮，重复和编辑后分位数按每轮取值再取跨轮中位数。P95 使用最近秩。每格为冻结版 → 合并版，单位 ms。星号表示该组至少一个分位数高于冻结版。 [逐方法、逐锚点和逐阶段数据](C:/Users/rick/AppData/Local/Temp/rs-gopls-phase2-20261130/merge-acceptance/lsp/method-and-case-summary.json)

| 方法 | 首查 P50／P95 | 重复 P50／P95 | 编辑后 P50／P95 | 一致／对拍 |
| --- | ---: | ---: | ---: | ---: |
| `definition` | 0.207／3.243 → 0.202／3.658 * | 0.175／0.358 → 0.171／0.360 * | 0.193／0.526 → 0.183／0.433 | 1,100／1,100 |
| `typeDefinition` | 0.239／7.551 → 0.226／7.425 | 0.182／0.412 → 0.173／0.313 | 0.181／0.672 → 0.180／0.552 | 1,870／1,870 |
| `references` | 4.611／103.286 → 4.272／107.870 * | 3.503／16.346 → 3.484／16.827 * | 3.327／16.497 → 3.354／17.117 * | 1,870／1,870 |
| `implementation` | 6.076／146.589 → 6.949／138.706 * | 0.111／0.211 → 0.121／0.209 * | 5.388／22.950 → 5.524／25.176 * | 1,100／1,100 |
| `completion` | 7.853／33.707 → 4.907／1685.388 * | 2.706／28.341 → 2.441／1548.643 * | 2.880／20.749 → 2.988／1504.191 * | 1,210／1,210 |
| `completionItem/resolve` | 0.347／0.605 → 0.384／0.551 * | 0.308／0.586 → 0.303／0.639 * | 0.323／0.589 → 0.323／0.611 * | 1,155／1,155 |
| `diagnostic` | 10.660／103.684 → 10.073／111.013 * | 0.112／0.187 → 0.116／0.171 * | 207.357／215.400 → 207.427／215.266 * | 900／900 |
| `Hover` | 0.254／5.518 → 0.198／5.822 * | 0.166／0.290 → 0.155／0.312 * | 0.167／1.849 → 0.172／1.789 * | 1,155／1,155 |
| `signatureHelp` | 1.086／12.185 → 1.159／12.351 * | 0.678／1.736 → 0.675／2.187 * | 0.682／2.002 → 0.746／2.007 * | 715／715 |
| `semanticTokens/full` | 6.686／35.055 → 6.684／33.858 | 6.760／33.087 → 6.517／32.309 | 6.912／34.122 → 6.966／32.877 * | 1,100／1,100 |
| `documentHighlight` | 0.392／0.811 → 0.403／0.826 * | 0.216／0.510 → 0.212／0.506 | 0.733／1.582 → 0.766／1.570 * | 1,100／1,100 |
| `inlayHint` | 2.469／10.276 → 2.378／12.034 * | 2.332／10.996 → 2.314／10.989 | 2.718／11.735 → 2.737／11.365 * | 1,100／1,100 |
| `foldingRange` | 0.870／2.729 → 0.764／2.496 | 0.790／2.608 → 0.819／2.407 * | 1.206／3.311 → 1.294／3.413 * | 1,100／1,100 |

独立冷首查和构表回放每套语料各 20 对。首查等待测试图 postings 发布，没有前置实现请求。两个冷锚点和两套语料的首建、编辑重建 P50／P95 均通过冻结门槛。五对真实语料并发回放共核对 270 条完整响应。每套语料每版 15 对重复请求均合并，真实语料的并发或重复延迟仍有未达项。 [20 对首查与构表](C:/Users/rick/AppData/Local/Temp/rs-gopls-phase2-20261130/merge-acceptance/implementation-trace/summary.json) · [真实语料并发](C:/Users/rick/AppData/Local/Temp/rs-gopls-phase2-20261130/merge-acceptance/concurrent/summary.json)

| 负载 | 阶段 | 冻结版 → 合并版 P50／P95 ms |
| --- | --- | ---: |
| LocalChat `Store` | 独立冷首查 | 243.175／247.846 → 207.284／215.605 |
| x/text `Transformer` | 独立冷首查 | 1198.606／1246.742 → 1184.273／1235.937 |
| LocalChat | 首建表／编辑重建 | 13.534／17.588 → 10.999／13.881；12.221／14.024 → 9.919／13.223 |
| x/text | 首建表／编辑重建 | 10.962／15.013 → 10.046／12.273；9.868／12.793 → 8.877／10.533 |
| LocalChat `Store` | 并发／重复 | 9.631／11.545 → 9.968／12.072 *；0.244／0.379 → 0.263／0.404 * |
| x/text `Transformer` | 并发／重复 | 6.232／8.573 → 6.580／7.753 *；0.407／0.608 → 0.401／0.622 * |
| 640 文件大包 | 首次实现／并发 | 64.959／67.500 → 54.608／57.490；1.527／1.534 → 1.872／1.878 * |

640 文件大包先以 20 对独立会话核对目标集合和服务端计时，冷首查通过，并发 P50／P95 高于冻结版 0.345／0.344 ms。大包首建表为 0.345／0.442 → 0.343／0.419 ms。 [两版隔离大包回放](C:/Users/rick/AppData/Local/Temp/rs-gopls-phase2-20261130/merge-acceptance/large-isolated/summary.json)

进程启动到正确 `Store` 的 P50／P95 为 1552.771／1662.870 → 1656.831／1700.806 ms。同期进程会话到首次 postings 发布为 1286.077／1384.947 → 1421.871／1462.686 ms，构表和发布等待计时降低，差距发生在可发起独立首查之前。`Transformer` 的进程启动到正确结果为 3072.218／3141.956 → 3062.614／3135.939 ms。另在已经完成前置导航的五对复合负载中，`Transformer` 首次实现 P95 为 86.482 → 116.398 ms。该组候选首轮声明装载 102.478 ms、同轮冻结版 73.956 ms，其余候选四轮完整往返为 78.263–81.971 ms。 [独立首查分段](C:/Users/rick/AppData/Local/Temp/rs-gopls-phase2-20261130/merge-acceptance/implementation-trace/summary.json) · [复合负载首查分段](C:/Users/rick/AppData/Local/Temp/rs-gopls-phase2-20261130/merge-acceptance/archived-postings-rebuild-summary.json)

同哈希所有者日志在两套语料各记录 20 个后台 postings 释放事件。释放 P50／P95 为 LocalChat 0.024／0.038 ms、x/text 0.023／0.031 ms，释放时均无读者，两套均在下一代构建开始前结束。冻结 Release 缺少同口径退役事件，相对降幅使用原配对诊断版。P2-1 原始冷首查归因中，大包、`Store`、`Transformer` 的新增正文生产请求为 0／120／87，后两处来自需要正文的依赖精确声明装载。纯 postings 强凭据和可用展示产物的原读取取证按命中与回退场景保留。 [合并版所有者日志](C:/Users/rick/AppData/Local/Temp/rs-gopls-phase2-20261130/merge-acceptance/ownership) · [冷首查读者链](C:/Users/rick/AppData/Local/Temp/rs-gopls-phase2-20261130/p2-1-fixed-verified/cold-attribution.json)

20 轮三方同批次大包回放保存每轮的首次实现、重复引用、并发实现和 Hover 等 6 条完整响应。冻结版／合并版、P2-1 修复版／合并版各 120／120 条一致。首查在合并后仍通过冻结门槛，相对 P2-1 的 P95 高 0.185 ms。并发两分位数高于 P2-1 与冻结版。首建表的相对 P2-1 两个分位数通过，冻结门槛在本批次未过。最早大包试跑与 stdio 回归重叠，正式门槛取隔离二版和三版回放，早一批结果另行保留。 [三方同批次原始数据](C:/Users/rick/AppData/Local/Temp/rs-gopls-phase2-20261130/merge-acceptance/large-three/direct-comparison.json) · [早期试跑](C:/Users/rick/AppData/Local/Temp/rs-gopls-phase2-20261130/merge-acceptance/large/summary.json)

| 640 文件大包阶段 | 冻结版 P50／P95 ms | P2-1 修复版 P50／P95 ms | 合并版 P50／P95 ms |
| --- | ---: | ---: | ---: |
| 首次实现 | 64.723／66.639 | 54.446／56.619 | 53.194／56.804 |
| 并发实现 | 1.557／1.563 | 1.502／1.512 | 1.722／1.731 |
| 首次 postings 构表 | 0.351／0.433 | 0.374／0.511 | 0.365／0.467 |

三版并发请求每次均只执行一轮匹配，请求的正文生产数均为 0。P2-1 至合并版并发主请求排队中位数 1.376 → 1.554 ms，匹配中位数 0.810 → 0.948 ms。差距已定位到等待和匹配阶段，具体实现开销仍待进一步归因。 [并发分段与计数](C:/Users/rick/AppData/Local/Temp/rs-gopls-phase2-20261130/merge-acceptance/large-three/duplicate-timing-attribution.json)

五对全方法矩阵有 9／39 个方法阶段的两个分位数均通过。补全的合并版共有 110 次超过 1 s，集中在 `local-inferred`（`no`）和 `local-same-package`（`NewI`），两者均返回局部候选及多包自动导入候选。`local-inferred` 的首查、重复、编辑后 P50／P95 分别为 1244.239／1281.631 → 2714.487／2990.023、114.400／121.046 → 1379.455／1548.643、117.964／122.184 → 1428.988／1504.191 ms。`local-same-package` 依次为 27.014／30.602 → 1640.347／1685.388、12.128／19.065 → 1636.147／1712.970、12.340／14.502 → 1621.749／1663.502 ms。二者的补全与 resolve 内容逐条一致。 [逐锚点往返分位数](C:/Users/rick/AppData/Local/Temp/rs-gopls-phase2-20261130/merge-acceptance/lsp/method-and-case-summary.json)

追加一对带分段遥测的相同补全序列，55／55 条完整请求与响应一致。候选展开是两个锚点的主要增量，SDK 文件匹配最多 1.175 ms，图等待为 0。首条 `no` 的正文读取 44 → 471、预筛读取 43 → 463，`NewI` 的正文读取 2 → 7、预筛读取 2 → 6，解析数相同。重复和编辑后两个锚点均无新增正文读或解析，候选展开内部的进一步开销尚未细分。下表是单次归因样本，分位数仍取五对无详细遥测的主回放。 [逐阶段、请求与计数](C:/Users/rick/AppData/Local/Temp/rs-gopls-phase2-20261130/merge-acceptance/completion-attribution/summary.json)

| 锚点 | 首查候选展开 ms | 重复候选展开 ms | 编辑后候选展开 ms |
| --- | ---: | ---: | ---: |
| `local-inferred` | 1107.107 → 2575.780 | 95.731 → 1536.147 | 100.684 → 1361.141 |
| `local-same-package` | 9.764 → 1538.766 | 1.124 → 1619.564 | 1.216 → 1621.037 |

已绑定合并候选的正式归档中，生产和测试图自 `go list` 完成至构图完成的八组 P50／P95 均通过。四组宽前缀内部 SDK 匹配均通过，例如 LocalChat 空 Stub 为 1.047／1.254 → 0.695／0.809 ms，x/text 暖 Stub 为 0.989／1.251 → 0.579／0.722 ms。四组 `tar.NewRea` 完整补全首查均通过。P2-1 诊断版退役释放分别为 LocalChat 6.799／9.353 → 0.160／0.167 ms、x/text 4.823／6.421 → 0.145／0.271 ms。 [构图和 SDK 分项](#构图与-sdk-枚举) · [SDK 子集匹配](C:/Users/rick/AppData/Local/Temp/rs-gopls-phase2-20261130/p2-2/formal-verified/exact-trace/summary.json) · [退役追踪](C:/Users/rick/AppData/Local/Temp/rs-gopls-phase2-20261130/p2-1-final-retire/summary.json)

- 40 轮启动汇总中，LocalChat 暖态首个正确补全 P95 为 555.178 → 558.259 ms，首请求往返 P95 为 546.490 → 548.434 ms。LocalChat 空 Stub 启动 P50 为 474.731 → 475.333 ms，两套空 Stub 首请求往返均通过。历史 `local-inferred` 的启动和往返为 1767.944／1804.992 → 3223.357／3312.239 ms、1245.553／1276.803 → 2691.578／2798.240 ms。主要差距在 P2-1 出现，P2-1 至合并版的追踪显示候选展开逐对中位数增加 9.53 ms，两版正文和解析计数相同。 [40 轮启动](C:/Users/rick/AppData/Local/Temp/rs-gopls-phase2-20261130/p2-2/followups/startup-combined.json) · [历史首查与候选展开](#启动首查与编辑回放)
- SDK 枚举 P50 在四组增加 0.132–2.047 ms，LocalChat 空 Stub 和 x/text 暖 Stub 的 P95 增加 6.281、8.793 ms。精确探针的 x/text 暖态测试图装配 P95 为 66.698 → 67.492 ms。`tar.NewRea` 内部匹配 P50 在 LocalChat 空 Stub 为 5.050 → 5.550 µs，x/text 空 Stub 为 5.000 → 5.150 µs，两者 P95 均下降。 [分项门槛](C:/Users/rick/AppData/Local/Temp/rs-gopls-phase2-20261130/p2-2/formal-verified/acceptance.json)
- 宽前缀 `NewRea` 的端到端完整请求仍超门槛。LocalChat 空 Stub 重复为 13.479／15.488 → 151.017／160.913 ms。重复匹配子集约 0.04 ms，额外耗时主要出现在 `plan_batch` 与 `candidate_expansion`，涉及扫描证据的 `SourceProbe` 打开与凭据验证。 [首查和重复](C:/Users/rick/AppData/Local/Temp/rs-gopls-phase2-20261130/p2-2/formal-verified/first-repeat/summary.json) · [宽前缀追踪](C:/Users/rick/AppData/Local/Temp/rs-gopls-phase2-20261130/p2-2/test-barrier-recovery)
- 五对空 Stub 复合内存负载的重建样本合并后，x/text P95 为 12.485 → 13.132 ms。六次高尾部均来自候选首轮，构表发布等待 P95 为 0.0584 → 0.0579 ms。按会话分位数取跨轮中位数，重建为 9.202／11.624 → 8.657／11.285 ms。样本口径和尾部差异保留。 [构表与发布分位数](C:/Users/rick/AppData/Local/Temp/rs-gopls-phase2-20261130/merge-acceptance/archived-postings-rebuild-summary.json)

#### 完整响应与 GoLand 锚点

本次直接冻结版／合并版对拍 27,670／27,670 条完整响应，新增差异 0。分项为五对全方法 15,475、连续编辑 7,032、所有者回放 2,183、独立构表及实现 1,560、真实语料并发 270、空及交叉 v3 种子 530、GoLand 归档检查器 445、三方大包中的冻结／合并边 120、补全归因 55。计数以每个完整请求的一对响应为单位，按特定目标集合校验或同版冷暖检查另记。既有同哈希正式归档另有 25,185／25,185 条直接冻结／合并对拍，含启动补采 80 条。累计此两份 Release 的独立对拍为 52,855／52,855。P2-1 对照边和布局诊断版另行归档。 [既有直接对照分项](C:/Users/rick/AppData/Local/Temp/rs-gopls-phase2-20261130/p2-2/formal-verified/acceptance.json) · [启动补采](C:/Users/rick/AppData/Local/Temp/rs-gopls-phase2-20261130/p2-2/followups/startup-supplement/summary.json)

五对固定 LocalChat 全方法共有 15,475／15,475 条完整响应一致，含补全 1,210 条、resolve 1,155 条。保留原 URI、UTF-16 范围、返回条数、完整目标及列表顺序。Pull 的 900 个请求按逐文档双射核对 `resultId`，同时检查请求的 `previousResultId` 与对应 full／unchanged 报告，结果内容逐条一致。 [五对完整 stdio 数据和分位数](C:/Users/rick/AppData/Local/Temp/rs-gopls-phase2-20261130/merge-acceptance/lsp)

仓库 GoLand 检查器复核 445／445 条完整双版响应，新增差异为 0。定义按 19 个精确匹配和 1 个 GoLand 包对象处理，类型定义 32 精确、2 预期空，引用含／不含声明共 34 例，真实及合成实现分别 20／29 例，保留 3 个既有范围排除。Hover 的 21 例、签名的 13 例及编辑／关闭／取消验证、诊断的 11 例和恢复验证、编辑器的 89 个请求、层级和符号均复核。补全 GoLand 检查器两版均因原 3 个范围差异用例退出 1，137 个缺项记录逐条与历史报告一致。编辑器的 107 个已约定投影差异照原口径保留。 [逐检查器报告和原始响应](C:/Users/rick/AppData/Local/Temp/rs-gopls-phase2-20261130/merge-acceptance/goland-checkers/summary.json)

GoLand `GO-263.7307.354` 已归档的 LocalChat 和合成实现锚点均通过，两份固定语料根的项目信任限制使 Smart Mode 的同范围现场采样待补。既有合成项目 Reader 声明和 PointerReader 上级接口的现场 P50／P95 为 8.644／10.795 和 3.254／5.232 ms，继续作为历史锚点。 [历史 Smart Mode 样本](C:/Users/rick/AppData/Local/Temp/rs-gopls-phase2-20261130/p2-1-goland-live/summary.json) · [现场信任状态](C:/Users/rick/AppData/Local/Temp/rs-gopls-phase2-20261130/p2-2/goland-live-state.json)

#### 失效、并发与构建回归

已分别验证首次读取、热命中、外部同大小改写／恢复时间戳、弱凭据、损坏记录、缺失与非法 UTF-8、取消和晚到发布，以及构建组、测试图、快照与前台扫描并发。五对真实语料并发回放验证当代请求合并，所有者日志验证旧代回收。三个编辑场景均用匹配 Release PDB 的独立进程探针检查活跃修订、索引键和所有者。声明回放第 60／120／180／240 次的声明和展示增量均为 0，精确索引少 1 项、213,132 B。第 1／239 次活跃插入的声明仅增加 474 B。注释和函数体对照复用原包索引。关闭后普通／大对象声明、展示、精确包索引四个 overlay 池均为 0 项、0 B，预览与活动登记也为 0。关闭后的三次磁盘定义返回正确位置并复用原磁盘索引键与指针。 [逐池探针](C:/Users/rick/AppData/Local/Temp/rs-gopls-phase2-20261130/merge-acceptance/overlay-probe/summary.json) · [并发回放](C:/Users/rick/AppData/Local/Temp/rs-gopls-phase2-20261130/merge-acceptance/concurrent/summary.json)

持久 v3 双向互读覆盖文件和包 Stub。LocalChat 冻结版写出 294／26 个文件／包记录，合并版写出 294／22 个。互换后合并版、冻结版分别记录 306／4 和 305／4 次文件／包命中。独立包夹具在持有复制种子的写锁时验证两向均在负查找返回前命中原种子包记录，种子校验和在查询期间一致。两版各自冷／暖共核对 524 条 LocalChat 响应，跨 Release 空 Stub 与交叉种子另核对 530／530 条完整响应，包含最小包夹具。 [种子校验和与命中](C:/Users/rick/AppData/Local/Temp/rs-gopls-phase2-20261130/merge-acceptance/stub-interop/summary.json) · [跨 Release 完整响应](C:/Users/rick/AppData/Local/Temp/rs-gopls-phase2-20261130/merge-acceptance/stub-interop/cross-release-summary.json)

`cargo check --locked`、`cargo test --locked` 原配置重跑、`python -B tools/check_workspace_updates.py target/release/rs-gopls.exe` 和 `git diff --check` 通过，Rust 共 649 项通过、1 项忽略，stdio 61 项通过。首轮测试仅 Windows 同大小改写恢复 mtime 的目录摘要断言失败。该轮 USN 拒绝旧目录记录的断言已通过，原配置全套重跑通过，保留两次日志。相同 SHA-256 的 Release 构建日志归档齐全。工作区 `src/` 沿用交付时已有变更，本次验收只更新计划。 [命令与哈希](C:/Users/rick/AppData/Local/Temp/rs-gopls-phase2-20261130/merge-acceptance/commands-and-sha256.json) · [首轮测试](C:/Users/rick/AppData/Local/Temp/rs-gopls-phase2-20261130/merge-acceptance/cargo-test.log) · [全量重跑](C:/Users/rick/AppData/Local/Temp/rs-gopls-phase2-20261130/merge-acceptance/cargo-test-retry.log) · [stdio](C:/Users/rick/AppData/Local/Temp/rs-gopls-phase2-20261130/merge-acceptance/workspace-updates.log) · [Release 构建](C:/Users/rick/AppData/Local/Temp/rs-gopls-phase2-20261130/p2-2-release-delivery.log) · [回归退出码](C:/Users/rick/AppData/Local/Temp/rs-gopls-phase2-20261130/merge-acceptance/regression-exits.json)

#### 未勾选项及恢复条件

- **分项内存**仍差 x/text 两个稳态点的 `Files.cached` 门槛。实际降幅 39.595%，比 40% 低 0.405 个百分点。恢复条件为在保留必要的工作区首查准入前提下，按相同所有者口径达到门槛，或由架构师与用户确认接受差额。
- **速度**仍有严格分位数未达项。全方法矩阵的 30／39 个方法阶段至少一个分位数超限，主要退化集中在补全宽范围候选，此外有 SDK 枚举、启动、图装配和并发尾部差距。恢复条件为按同输入、同窗口重跑通过相应门槛，并补齐可比条件下的 GoLand 现场计时与其余正文读取证据，或由架构师与用户确认放行。
- **结果 100% 一致**中的现场 GoLand 对照尚缺。固定 LocalChat 与 x/text 根的项目信任限制阻止了 Smart Mode 下同范围采样，既有锚点按归档复核。恢复条件为用户手动处理项目信任并进入 Smart Mode，再采集和核对同语料样本。 [GoLand 现场状态](C:/Users/rick/AppData/Local/Temp/rs-gopls-phase2-20261130/p2-2/goland-live-state.json)

### 补全长尾修复（2026-12-01）

#### 二分与根因

Go 1.27.4 windows/amd64、固定 CRLF 检出、空 Stub。四份归档先按原 22 例首查顺序回放，再重放重点锚点的重复和编辑后请求。四版各 55 条请求参数和完整响应一致。下表为单次带分段遥测的服务端完成时间，单位 ms。 [四版哈希、完整响应和分段](C:/Users/rick/AppData/Local/Temp/rs-gopls-phase2-20261130/completion-regression-bisect/summary.json)

| 归档版本 | `local-inferred` 首查／重复／编辑后 | `local-same-package` 首查／重复／编辑后 |
| --- | ---: | ---: |
| 冻结版 | 1269.278／102.657／116.056 | 25.820／12.882／10.293 |
| P1-1 | 2794.983／1538.228／1436.606 | 1751.740／1699.326／1787.312 |
| P2-1 修复版 | 2804.662／1555.516／1348.348 | 1699.631／1644.855／1703.235 |
| P2-2 合并版 | 2799.484／1593.823／1457.851 | 1660.871／1774.325／1764.121 |

P1-1 的匹配预筛把正文交接为 `captured` 且 `scanned` 的快照。`presentation_key` 排除了捕获快照的 SHA-256 键，扫描来源也不能回退到持有正文的精确键。同一候选之后再次展开时，每次都可能构建和解析展示投影。P1-1 的展示生产为 664 次，冻结版为 391 次，声明生产均为 258 次，完整 AST 生产均为 2 次。只允许捕获快照按其自身已验证的摘要复用展示投影后，分段试跑的 `local-same-package` 重复从 1.7 s 降为 61.549 ms。Stub 在按当前磁盘路径交付时仍独立验证活性。 [展示修复隔离样本](C:/Users/rick/AppData/Local/Temp/rs-gopls-phase2-20261130/completion-regression-projection-only/summary.json)

扫描名称和正文已释放的导出缓存原先逐文件重开 `SourceProbe`。Windows I/O 追踪中，`local-same-package` 重复的文件 USN 请求从 1 增至 446 次，涉及 407 个路径，多数在 GOMODCACHE。新增目录批次对每个文件核对路径绑定和元数据摘要，让同目录共享已验证的 USN 区间。跨请求复用有容量限制的目录摘要和文件 ID，回包前重查目录身份和本请求的 USN 增量，覆盖恢复时间戳写入和硬链接别名。目录批次不可用、凭据弱或观察过期时继续逐文件验证。 [系统调用计数和归因](C:/Users/rick/AppData/Local/Temp/rs-gopls-phase2-20261130/completion-regression-io/summary.json)

`completionItem/resolve` 从借用的 JSON 反序列化。前台自行生产的热正文读取已完成元数据核对，省去重复的扫描晋升等待。加入已有扫描飞行的读取仍校验并晋升。大包复用已捕获索引时，在同一遍遍历核对选入路径和原修订，优先比较原始路径字节并保留路径语义比较。

Windows 偶发测试为 `batch_detects_same_length_rewrite_and_restored_mtime`。原失败日志中，USN 已拒绝旧游标。同长度写入、恢复 mtime 后目录枚举可能仍返回相同摘要。测试现核对实际正文、长度、mtime 以及原批次和重新打开批次对旧游标的拒绝。新增目录复用测试覆盖同大小改写后拒绝跨请求重用。

#### 修复候选回放

归档 `rs-gopls-phase2-final-candidate.exe` 与工作区 Release 的 SHA-256 均为 `55951b1610032a5df51f3ea7287ccb2f407d42c93749907b0533e6a2366790ec`。重新读取冻结版 SHA-256 为 `aa31f7f4dee9aacf92cb3a573c20c3b1849916ae1e97a5c83069a3a82e15891e`。 [归档与哈希](C:/Users/rick/AppData/Local/Temp/rs-gopls-phase2-20261130/final-fix/sha256.json)

LocalChat 固定 22 例，空 Stub，交错次序 AB、BA、AB、BA、AB。首查按五轮合并、重复和编辑后按单轮分位数取中位数。单位 ms。1,210 条补全和 1,155 条 resolve 的请求参数、完整响应及条目顺序全部一致。 [逐方法及锚点](C:/Users/rick/AppData/Local/Temp/rs-gopls-phase2-20261130/final-fix/lsp/method-and-case-summary.json)

| 请求／阶段 | 历史合并版 P50／P95 | 本轮冻结版 P50／P95 | 修复候选 P50／P95 |
| --- | ---: | ---: | ---: |
| 补全／首查 | 4.907／1685.388 | 7.869／34.675 | 4.905／34.185 |
| 补全／重复 | 2.441／1548.643 | 2.724／26.681 | 2.601／23.086 |
| 补全／编辑后 | 2.988／1504.191 | 2.955／20.459 | 3.065／20.150 |
| resolve／首查 | 0.384／0.551 | 0.359／0.560 | 0.319／0.524 |
| resolve／重复 | 0.303／0.639 | 0.309／0.524 | 0.307／0.532 |
| resolve／编辑后 | 0.323／0.611 | 0.304／0.521 | 0.309／0.538 |

补全三阶段 P95 均低于同轮冻结版。`local-inferred` 首查 P95 为 1295.218 → 1292.555 ms，重复及编辑后分别为 125.021 → 118.684 和 122.023 → 118.381 ms。`local-same-package` 首查、重复及编辑后 P95 依次为 29.346 → 30.234、19.319 → 14.561、14.099 → 14.502 ms。原 110 次秒级样本在修复后剩 5 次，均为冻结版也超过 1 s 的五次 `local-inferred` 首查。补全编辑后 P50 高 0.110 ms，resolve 重复 P95 高 0.008 ms，编辑后 P50／P95 高 0.005／0.017 ms。 [请求级原始数据](C:/Users/rick/AppData/Local/Temp/rs-gopls-phase2-20261130/final-fix/lsp)

最终候选的 640 文件大包跑 20 对，100 条完整结果一致。首查实现 P50／P95 为 64.638／77.574 → 49.897／56.575 ms，并发实现为 1.549／1.567 → 1.443／1.449 ms。首次 postings 构表分段为 0.325／0.405 → 0.344／0.445 ms，分段门槛仍未通过。 [大包原始回放](C:/Users/rick/AppData/Local/Temp/rs-gopls-phase2-20261130/final-fix/large/summary.json)

`cargo check -p rs-gopls --locked`、`cargo test -p rs-gopls --locked`、`cargo build -p rs-gopls --release --locked`、`python -B tools/check_workspace_updates.py target/release/rs-gopls.exe` 和 `git diff --check` 通过。Rust 650 通过、1 忽略，stdio 61 通过。Windows 目录测试组四项连续 20 轮共 80 次通过。 [Rust 测试](C:/Users/rick/AppData/Local/Temp/rs-gopls-phase2-20261130/final-fix/cargo-test.log) · [Windows 复跑](C:/Users/rick/AppData/Local/Temp/rs-gopls-phase2-20261130/final-fix/windows-directory-20.log) · [stdio](C:/Users/rick/AppData/Local/Temp/rs-gopls-phase2-20261130/final-fix/workspace-updates.log)

内存回放结束后按预先固定的五对补采同一 LocalChat 负载。十对共 4,730 条完整响应一致。合并样本的补全首查和重复两分位数通过。编辑后 P50 为 2.9081 → 2.9042 ms，P95 为 19.6353 → 19.7665 ms。resolve 首查和重复通过，编辑后 P50／P95 为 0.3057／0.5335 → 0.3081／0.5344 ms。两批原始数据独立保留。 [补采五对](C:/Users/rick/AppData/Local/Temp/rs-gopls-phase2-20261130/final-fix/lsp-supplement/method-and-case-summary.json) · [十对合并](C:/Users/rick/AppData/Local/Temp/rs-gopls-phase2-20261130/final-fix/lsp-combined.json)

#### 修复候选内存

LocalChat 和 x/text 各五对，沿用 Win32 EX2 `PrivateUsage` 和图、postings、符号三重冷窗屏障。各点为主进程 Commit 跨轮中位数，单位 MiB。相同 SHA-256 的候选全程执行 10,640 条 LocalChat 和 825 条 x/text 完整对拍，结果逐条一致。 [五对原始内存和响应](C:/Users/rick/AppData/Local/Temp/rs-gopls-phase2-20261130/final-fix/memory/summary.json) · [Commit 中位数](C:/Users/rick/AppData/Local/Temp/rs-gopls-phase2-20261130/final-fix/memory/medians.json)

| 语料 | 冷峰 冻结版 → 修复候选 | 开文档 30 s 冻结版 → 修复候选 | 关文档 15 s 冻结版 → 修复候选 |
| --- | ---: | ---: | ---: |
| LocalChat | 57.867 → 31.262，↓26.605 | 101.758 → 76.117，↓25.641 | 94.367 → 74.637，↓19.730 |
| x/text | 271.824 → 245.098，↓26.727 | 122.699 → 104.035，↓18.664 | 122.445 → 104.043，↓18.402 |

六点均通过原定主进程 Commit 门槛。相比前一轮合并版归档，LocalChat 关文档后中位数增加 1.883 MiB，x/text 两个稳态点分别增加 1.176 和 1.180 MiB。本轮冻结版中位数也有变化，两轮保留各自独立对照。 [历史合并版内存](#主进程-commit)

LocalChat 240 次声明编辑另跑五对，13,520 条完整响应一致，每进程均核对 120 次插入和 120 次撤销。Commit 的跨轮中位数为编辑结束 78.059 → 48.539 MiB，开文档 30 s 为 78.059 → 48.512 MiB，关文档 15 s 为 71.602 → 46.414 MiB。修复候选在第 60／120／180／240 次的中位数为 48.684／48.742／48.645／48.539 MiB。每轮四点极差的中位数为 1.086 → 0.285 MiB。 [声明编辑中位数](C:/Users/rick/AppData/Local/Temp/rs-gopls-phase2-20261130/final-fix/declaration-churn/medians.json) · [原始声明编辑结果](C:/Users/rick/AppData/Local/Temp/rs-gopls-phase2-20261130/final-fix/declaration-churn/summary.json)

同哈希候选在两套语料的开文档 30 s、关文档 15 s 两个点与原合并候选逐字节一致。结构回放的 78 条实现和 16 条补全响应均一致。下表单位 B，稳态容量相同的结构合并两点。相对冻结布局的降幅与合并验收相同。 [结构容量逐项比较](C:/Users/rick/AppData/Local/Temp/rs-gopls-phase2-20261130/final-fix/structure-comparison.json)

| 语料 | `TypePostings` 独占，开／关 | `InterfaceIndex` 候选及桶，开／关 | `Workspace` | `Workspace` ＋ SDK |
| --- | ---: | ---: | ---: | ---: |
| LocalChat | 612,297／612,164 | 13,405／0 | 982,372 | 4,816,927 |
| x/text | 486,186／486,053 | 19,476／0 | 1,022,928 | 3,585,212 |

#### 修复验收状态

- [x] 四份归档二分、源码归因及 Windows 失效测试。
- [x] 补全新增秒级长尾消除。五对完整补全及 resolve 一致，640 文件首查和并发通过冻结门槛。
- [x] 两套语料各五对 Commit、LocalChat 五对 240 次声明编辑及同哈希结构容量复测。
- [x] Cargo、Release、stdio、差异检查及冻结版哈希复核。
- [ ] 严格速度。十对合并的编辑后补全 P95 高 0.131 ms，resolve 编辑后 P50／P95 高 0.0024／0.0009 ms。恢复条件为固定语料和同一分位数口径下达到门槛。整个阶段还保留合并验收中的其他速度、x/text `Files.cached` 及 GoLand 同根现场采样未达项，状态为「受阻」。

#### 用户确认结项

2026-12-01 用户确认第二阶段验收并结项，认可 P1-1、P2-1、P2-2 及补全长尾修复取得的进程与分项内存收益、核心查询提速，以及两版已完成对拍的结果 100% 一致。用户接受为保留工作区热准入，`x/text` 的 `Files.cached` 实测降幅为 39.595%，距 40% 门槛差 0.405 个百分点，也接受已记录的个别亚毫秒级统计微差。受 GoLand 项目信任安全弹窗限制，用户同意暂缓对临时副本进行同根现场补采。各项严格门槛的核验结果按此前实测记录。

[phase1-hash]: C:/Users/rick/AppData/Local/Temp/rs-gopls-phase1-tail-probe-20261130/final-replay-hashes.json
[phase1-memory]: C:/Users/rick/AppData/Local/Temp/rs-gopls-phase1-tail-probe-20261130/final-memory-summary.json
[memory-report]: C:/Users/rick/AppData/Local/Temp/rs-gopls-memory-baseline-20261130/report.md
[memory-events]: C:/Users/rick/AppData/Local/Temp/rs-gopls-memory-baseline-20261130/localchat-churn.jsonl
[memory-arc]: C:/Users/rick/AppData/Local/Temp/rs-gopls-memory-baseline-20261130/localchat-churn-source-overlap.json
[goland-product]: E:/Apps/goland-2026.3.0.1.win/product-info.json
[rea-vfs]: C:/Users/rick/AppData/Local/Temp/goland-263-rea-ccd4186f/vfs.rea.json
[rea-go]: C:/Users/rick/AppData/Local/Temp/goland-263-rea-ccd4186f/go-impl.rea.json
[rea-index]: C:/Users/rick/AppData/Local/Temp/goland-263-rea-ccd4186f/index.rea.json
[vfs-entry]: C:/Users/rick/AppData/Local/Temp/goland-263-rea-ccd4186f/vfs-storage.bytecode.txt#L1021
[vfs-loader]: C:/Users/rick/AppData/Local/Temp/goland-263-rea-ccd4186f/vfs-loader.bytecode.txt#L39
[vfs-content-init]: C:/Users/rick/AppData/Local/Temp/goland-263-rea-ccd4186f/vfs-loader.bytecode.txt#L60
[vfs-content]: C:/Users/rick/AppData/Local/Temp/goland-263-rea-ccd4186f/vfs-storage.bytecode.txt#L718
[stub-manifest]: C:/Users/rick/AppData/Local/Temp/goland-stub-evidence-2wcauhfh/manifest.tsv
[stub-reload]: C:/Users/rick/AppData/Local/Temp/goland-stub-evidence-2wcauhfh/EV-STUB-RELOAD.txt#L6
[stub-storage]: C:/Users/rick/AppData/Local/Temp/goland-stub-evidence-2wcauhfh/EV-STUB-STORAGE.txt#L1068
[stub-go]: C:/Users/rick/AppData/Local/Temp/goland-stub-evidence-2wcauhfh/EV-STUB-GO.txt#L198
[value-container]: C:/Users/rick/AppData/Local/Temp/goland-263-index-bytecode/com.intellij.util.indexing.impl.ValueContainerImpl.txt#L987
[stub-secondary]: C:/Users/rick/AppData/Local/Temp/goland-263-index-bytecode/com.intellij.psi.stubs.StubIndexImpl.txt
[go-method-index]: C:/Users/rick/AppData/Local/Temp/rea-goland-resolve-263-7307-354/interface.txt#L793
[go-goto]: C:/Users/rick/AppData/Local/Temp/rea-goland-resolve-263-7307-354/goto.txt#L229
[go-inherited]: C:/Users/rick/AppData/Local/Temp/rea-goland-resolve-263-7307-354/goto.txt#L16
[go-module-roots]: C:/Users/rick/AppData/Local/Temp/goland-263-rea-ccd4186f/mod-roots.bytecode.txt#L32
[go-module-switch]: C:/Users/rick/AppData/Local/Temp/goland-263-rea-ccd4186f/mod-roots.bytecode.txt#L124
