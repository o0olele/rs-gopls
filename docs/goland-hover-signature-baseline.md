# GoLand Hover 与 SignatureHelp 基线

[合成提示模块](../tools/fixtures/hover-signature)覆盖 14 组 Hover 和 19 组签名提示。归档记录光标、预期内容和高亮参数范围。[提示基线](../tools/fixtures/hover-signature/goland-hover-signature.json)

- GoDoc 覆盖组内常量、类型别名、字段注释和结构体标签。编译器指令由 Hover 过滤。
- 泛型调用以实参替换提示中的类型参数。分组形参展开，超出固定形参数的变参调用继续高亮末尾变参。
- 方法表达式包含显式接收者，函数值和具名函数类型显示其底层签名。光标位于复合字面量或函数字面量内时，保留内外层调用的区分。

## 重放

构建发布版后，将 `$server` 指向可执行文件，从仓库根目录运行下列命令。[构建说明](../README.md)

~~~powershell
$workspace = 'tools/fixtures/hover-signature'
$fixture = Join-Path $workspace 'goland-hover-signature.json'
python -B tools/check_goland_hover.py $server --workspace $workspace --fixture $fixture
python -B tools/check_goland_signature_help.py $server --workspace $workspace --fixture $fixture
~~~

在 GoLand 打开同一模块，使用 **Quick Documentation** 和 **Parameter Info** 核对相同位置。比较签名、说明文本、当前参数与 UTF-16 范围，记录可见差异。
