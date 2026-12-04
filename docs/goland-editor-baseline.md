# GoLand 编辑器功能基线

[合成编辑器模块](../tools/fixtures/editor)覆盖语义高亮、文档高亮、内联提示和折叠范围。GoLand 归档记录同一输入的范围与显示结果，rs-gopls 检查器核对 LSP 投影和已知行为差异。所有位置使用零基 UTF-16 半开区间。[查询清单](../tools/fixtures/editor/editor-queries.json) · [归档](../tools/fixtures/editor/goland-editor.json)

| 请求 | 查询数 | 覆盖内容 |
| --- | ---: | --- |
| `semanticTokens/full` | 5 | 同包跨文件、外部库、点导入、泛型、声明遮蔽和不完整源码。 |
| `textDocument/documentHighlight` | 69 | 普通读写、右边缘光标、局部遮蔽、控制流跳转、返回值和空结果。 |
| `textDocument/inlayHint` | 7 | 常量值、实参提示、默认初始值类型、变参和收窄请求范围。 |
| `textDocument/foldingRange` | 4 | 折叠类型、嵌套结构、CRLF、区域标记和缺失收尾标记。 |

2026-12-01 的发布版重放通过 85/85 项。在语义高亮样本中，先等待包图可用，再检查同包跨文件以及跨包引用的标记类别与范围。Go 源码字符串的 `len` 按 UTF-8 字节计算，LSP 光标和结果坐标按 UTF-16 计算。

## 重放

构建发布版后，将 `$server` 指向可执行文件，从仓库根目录运行下列命令。[构建说明](../README.md)

~~~powershell
python -B tools/check_goland_editor.py $server
python -B tools/check_workspace_updates.py $server --module editor
~~~

在 GoLand 打开相同的合成模块，等待索引完成并使用查询清单定位。记录用户可见的高亮类别、标识符范围、提示文字和可折叠区域。两种界面呈现可能使用不同的类别名，比较时按 LSP 请求语义归一化。
