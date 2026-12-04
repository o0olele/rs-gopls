# rs-gopls 项目愿景

用 Rust 实现 Go 语言服务器，为 Zed、VS Code 等 LSP 客户端提供准确、低延迟的代码导航。即使编辑尚未保存，用户也能跳到正确的声明或类型，并找到绑定到同一符号的引用。

## 设计原则

- 按 Go 语言规范和 LSP 契约实现语义能力，用合成夹具固定声明落点、结果范围与编辑行为。
- Rust 负责增量解析、声明索引和语义解析，Go 工具链提供包图和构建元数据。编辑器中的未保存缓冲区优先于磁盘内容。
- 功能验收参照 GoLand 在固定合成工作区中的外显行为，核对实际落点、完整结果集合和编辑提示，记录已知差异。
- 性能直接对照 GoLand 的实际查询。用相同项目、Go SDK 和导航样本核对完整目标，再分场景比较启动、已索引查询和编辑后耗时。新能力应满足已有导航的正确性和响应速度要求。[导航性能对照](PLANS.md#导航性能对照)

## 当前能力与方向

已交付的 Go LSP 能力覆盖 Go Modules、`go.work`、GOPATH 和内外测试包。

- 声明跳转、类型定义跳转和查找引用已在 Zed 隔离配置中验证。[声明跳转基线](goland-definition-baseline.md) · [类型定义基线](goland-type-definition-baseline.md) · [引用基线](goland-references-baseline.md)
- 接口与实现之间的双向导航。[实现跳转基线](goland-implementation-baseline.md)
- 安全重命名支持 `textDocument/prepareRename` 与 `textDocument/rename`，校验重命名后的引用绑定和接口契约，并向支持版本化编辑的客户端返回工作区改动。[安全重命名基线与重放](goland-rename-baseline.md)
- 悬停提示（Hover）与函数签名提示（SignatureHelp）。[Hover 与 SignatureHelp 基线](goland-hover-signature-baseline.md)
- 单文件嵌套与扁平大纲（DocumentSymbol），以及项目符号搜索（WorkspaceSymbol）。[文档与工作区符号基线](goland-symbols-baseline.md)
- 工作区语义高亮（SemanticTokens）可识别同包其他文件和导入包中的声明。文档高亮（DocumentHighlight）、内联提示（InlayHint）与折叠范围（FoldingRange）使用当前文档。[编辑器基线](goland-editor-baseline.md)
- 上下文补全覆盖作用域、成员和可导入符号，支持补全项解析及自动导入。[补全基线](goland-completion-baseline.md)
- 实时诊断覆盖语法、包加载、名称和类型错误，支持诊断推送与拉取。[诊断基线](goland-diagnostics-baseline.md)
- 层级查询覆盖调用者、被调用者、接口关系与结构体嵌入。客户端可在会话中增减工作区文件夹。具体类型冷反查复用接口方法名索引，接口子类型查找按方法签名指纹与嵌入反向记录筛选候选，再核对完整方法集。[层级与多工作区基线](goland-hierarchy-baseline.md)
- 格式化对未保存缓冲区运行 `gofmt`。代码操作支持整理导入，以及修复缺失或未使用的导入、未使用变量和短声明。[格式化与代码操作基线](goland-actions-baseline.md)

后续扩大公开项目与合成工作区的回归覆盖。[安装和编辑器配置](../README.md)

## 层级专项校验与基准

构建发布版并将 `$server` 指向其可执行文件。从仓库根目录校验层级结果并重放 GoLand 归档计时。复现原始计时条件时，使用归档记录的 Go SDK 版本和目标架构。[构建说明](../README.md) · [层级计时条件](goland-hierarchy-baseline.md#现场条件)

```powershell
python -B .\tools\check_goland_hierarchy.py $server --workspace .\tools\fixtures\hierarchy --fixture .\tools\fixtures\hierarchy\goland-hierarchy.json
python -B .\tools\compare_hierarchy.py $server --workspace .\tools\fixtures\hierarchy --fixture .\tools\fixtures\hierarchy\goland-hierarchy.json
```
