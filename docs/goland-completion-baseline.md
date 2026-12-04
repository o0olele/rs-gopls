# GoLand 上下文代码补全基线

[合成补全模块](../tools/fixtures/completion)包含 126 个查询，覆盖局部作用域、选择器、嵌入成员、结构体字面量、导入与包可见性。GoLand 2026.3.0.1 对该模块的归档包含 3,122 条候选，以及选择候选后得到的 26 份文档。[查询清单](../tools/fixtures/completion/completion-queries.json) · [归档](../tools/fixtures/completion/goland-completion.json)

## 正确性与差异

历史发布版通过 126 个合成样本。58 个样本的核对字段完全一致，余下 68 个按已记录的差异验收。检查包含候选名称、种类、来源、过时标记、顺序、插入和替换范围，以及选中补全后的实际编辑。

| 样本 | 检查内容 |
| --- | --- |
| 作用域和选择器 | 局部遮蔽、嵌入深度、方法集、可寻址性、泛型成员类型替换。 |
| 包和导入 | 可见工作区包、生产与测试包的区别、vendor 可见性、自动导入后的注释与 cgo 保护。 |
| 字面量和编辑 | 不完整结构体字面量、已有键、显式导入别名、带非 BMP 字符的 UTF-16 编辑与 CRLF 保留。 |

## 共同样本延迟

下表为 GoLand 2026.3.0.1 和当时的 rs-gopls 发布版在 `go1.27.4 windows/amd64` 上记录的合成共同样本。双方在索引就绪后测每项首查，预热 5 次后复查 30 次，再测未保存首行编辑后的首查。GoLand 计入候选查询和呈现结果，rs-gopls 计 stdio 往返。单位为毫秒。

| 场景 | 每侧共同样本数 | GoLand P50 / P95 | rs-gopls P50 / P95 |
| --- | ---: | ---: | ---: |
| 首查 | 58 | 78.7436 / 139.6909 | 1.2855 / 4.6605 |
| 复查 | 1,740 | 31.3772 / 95.6739 | 0.5360 / 2.6349 |
| 编辑后首查 | 58 | 32.4451 / 106.7794 | 0.6852 / 2.4879 |

## 重放

构建发布版后，将 `$server` 指向可执行文件，从仓库根目录运行下列命令。[构建说明](../README.md)

~~~powershell
$workspace = 'tools/fixtures/completion'
python -B tools/check_goland_completion.py $server --workspace $workspace --fixture (Join-Path $workspace 'goland-completion.json')
~~~

在 GoLand 中通过基础代码补全执行同一合成清单的查询。对接收候选的样本，同时检查整个文档和导入变更。[导航性能对照](PLANS.md#导航性能对照)
