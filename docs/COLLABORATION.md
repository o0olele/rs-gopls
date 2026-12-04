# rs-gopls 协作与模块边界

为新功能按[协作规则](../AGENTS.md)记录范围和验收标准。涉及共享包图、文档快照或调度的变更，应在计划中写明哪些查询和客户端行为需要一起验证。用户可见的行为使用合成工作区覆盖。

## 模块边界

| 变更 | 主要入口 | 回归关注点 |
| --- | --- | --- |
| LSP 会话、能力协商和请求注册 | [main.rs](../src/main.rs)、[dispatch.rs](../src/dispatch.rs) | 能力声明与处理器对应。每个请求只回复一次，取消和过期响应的处理一致。 |
| 请求调度、后台任务与诊断交付 | [scheduler.rs](../src/scheduler.rs) | 包图加载期间可处理不依赖包图的查询。取消、文档版本和包图代次能限制过期结果的交付。 |
| Go 环境、包图与工作区根 | [workspace.rs](../src/workspace.rs)、[workspace_roots.rs](../src/workspace_roots.rs) | 覆盖 Go Modules、`go.work`、GOPATH、测试包、构建条件与工作区文件夹变更。 |
| 语义查询、索引和未保存缓冲区 | [semantic.rs](../src/semantic.rs)、[semantic/query.rs](../src/semantic/query.rs)、[semantic/index.rs](../src/semantic/index.rs) | 导航和大纲核对精确范围。打开缓冲区优先，关闭后重新反映磁盘内容。 |
| 客户端端到端回归 | [check_workspace_updates.py](../tools/check_workspace_updates.py)、[workspace_checks](../tools/workspace_checks) | 通过 stdio 发送真实 LSP 请求，检验包图刷新、取消、版本与完整结果集合。 |

## 合入前核对

- 先检查受影响的包，再运行涉及行为的 Rust 和工作区测试。[构建与验证](../README.md)
- 修改共享索引、调度或包图时，覆盖共同入口、未保存编辑、工作区变更及请求取消。新增夹具使用合成项目和相对路径。
- 修改导航性能时，记录可重放的输入、双方完整结果和计时条件。[导航性能对照](PLANS.md#导航性能对照)
