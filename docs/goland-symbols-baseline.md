# GoLand 文档符号与工作区符号基线

[合成符号工作区](../tools/fixtures/symbol-navigation)通过 `go.work` 加载两个模块，包括同名包、分文件声明、内部与外部测试包、嵌入字段和接口。GoLand 基线使用项目搜索范围，大纲记录源位置，搜索结果按文件与标识符范围合并重复落点。[查询清单](../tools/fixtures/symbol-navigation/symbol-queries.json) · [符号归档](../tools/fixtures/symbol-navigation/goland-symbols.json)

## 结构视图和工作区搜索

- 文档符号在嵌套和扁平模式中核对类型、字段、接口、方法、两处独立的 `init()`、源码顺序与零基 UTF-16 范围。
- 工作区符号覆盖导出名、接收者限定名、驼峰、同名跨模块符号和测试声明。工作区结果按活动包视图过滤。
- 对照记录 GoLand 与 LSP 的范围差异，例如跨文件方法在 IDE 树中可按接收者组织，LSP 按请求文档输出当前文件中的方法。

历史对照通过 5 个文档各自的两种大纲模式和 36 项搜索。27 项搜索的物理目标集合一致，已记录的行为差异也逐项校验。

## 索引就绪后的延迟

下表为 GoLand 2026.3.0.1 和当时的 rs-gopls 发布版在 `go1.27.4 windows/amd64` 上记录的合成共同样本。每项在同一已索引会话中先查一次、预热 5 次后复查 30 次，再查未保存首行编辑。单位为毫秒。

| 请求 | 场景 | 每侧样本数 | GoLand P50 / P95 | rs-gopls P50 / P95 |
| --- | --- | ---: | ---: | ---: |
| 文档大纲 | 首查 | 3 | 3.3816 / 4.4413 | 0.2248 / 0.2481 |
| 文档大纲 | 复查 | 90 | 0.3862 / 0.5862 | 0.1872 / 0.3088 |
| 文档大纲 | 编辑后 | 3 | 3.7816 / 5.5206 | 0.2228 / 0.2766 |
| 工作区符号 | 首查 | 27 | 79.1728 / 152.3131 | 0.0946 / 0.1398 |
| 工作区符号 | 复查 | 810 | 60.5495 / 125.1907 | 0.0903 / 0.1543 |
| 工作区符号 | 编辑后 | 27 | 74.4624 / 133.5104 | 0.4729 / 0.8037 |

## 重放

构建发布版后，将 `$server` 指向可执行文件，从仓库根目录运行下列命令。[构建说明](../README.md)

~~~powershell
$workspace = 'tools/fixtures/symbol-navigation'
python -B tools/check_goland_symbols.py $server --workspace $workspace --fixture (Join-Path $workspace 'goland-symbols.json')
~~~

在 GoLand 中查看 **Structure** 和 **Go to Symbol** 的可见结果，固定项目范围并记录同一组查询的完整目标。[导航性能对照](PLANS.md#导航性能对照)
