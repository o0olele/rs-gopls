# 多行列表缺少尾逗号与非法换行的语法诊断

| 项目 | 内容 |
| --- | --- |
| 状态 | 已完成 |
| 创建日期 | 2026-12-24 |
| 用户确认 | 已确认（2026-12-24；采用方案 1 与方案 A，覆盖 6 组多行列表与分隔符 ASI 检查及空列表孤立逗号，高亮触发 ASI 的完整叶词元，沿用 syntax.error，同一断点仅报 1 条） |
| 更新日期 | 2026-12-24 |
| 完成日期 | 2026-12-24 |

## 目标与范围

在 Go 文件中输入下列代码，第 9 行的 `1` 后缺少逗号。Go 1.24.3 在 CRLF 文件中报告 `9:10: syntax error: unexpected newline in composite literal; possibly missing comma or }`。修复前的基线 `83ab71f` 对此处报告 **0 条 `syntax.error`**。按已确认方案，打开文件后应在 `1` 上看到 **1 条 Error**，补上逗号后这一条消失，撤销后恢复，无需保存或等待包图加载。

```go
package main

type S struct {
	val uint32
}

func main() {
	a := S{
		val: 1
	}
}
```

第 9 行以两个制表符开头。原样打开时，已有包上下文的完整分析还可能提示 `a` 未使用。保留该独立诊断。另用 `_ = S{` 替换第 8 行的 `a := S{`，作为验证报告总数 `1 → 0 → 1` 的样本。

[tree-sitter-go 0.25.0](../../Cargo.lock#L545) 在这里跳过换行，直接把 `}` 解析为 `literal_value` 的结束符。整棵树的 `has_error()` 为 `false`。修复前，语法收集器检查文件顶层结构后提前返回。本次在[共享入口](../../src/semantic/diagnostics/syntax.rs#L225)补查 Go 自动分号插入（ASI）造成的非法换行，让 Stage 1 快速预览和 Stage 2 完整分析给出一致的语法诊断。

### 已确认事项（2026-12-24）

**1. 覆盖范围。** 已采用方案 1。下表中 `\n`、`\r\n` 表示实际行尾，片段放入具有匹配声明的独立 Go 文件中逐例验证。

| 方案 | 本轮覆盖 | 取舍 |
| --- | --- | --- |
| 1（已采用） | 下表全部六组，含两个空列表孤立逗号用例 | 用同一套词元和换行判断覆盖多种列表。需要区分索引和泛型、切片的两个冒号、可变参数展开及嵌套层级 |
| 2（最小范围） | 仅第 1 组 `literal_value` 和 `keyed_element`，含注释、嵌套、分隔符前换行及 `S{,}` | 可独立修复原例。第 2 至 6 组的现有漏报留待后续处理 |

| 组别 | 语法节点 | 需要识别的输入 |
| --- | --- | --- |
| 1. 复合字面量 | `literal_value`、`keyed_element` | 具名和按位置初始化的 struct、slice、array、map、嵌套和省略内层类型的字面量。含行注释、跨行块注释、CRLF、`[]int{1\n,2}`、`S{val\n: 1}` 和 `S{,}` |
| 2. 调用和转换 | `argument_list`、`special_argument_list`（树中别名为 `argument_list`）、`variadic_argument`、`type_conversion_expression` | `f(1\n)`、`make([]int,1\n)`、`new(int\n)`、`[]byte("x"\n)`、`f(1\n,2)`、`f(xs\n...)`。允许 `f(xs...\n)` |
| 3. 签名 | `parameter_list`、`parameter_declaration`、`variadic_parameter_declaration` | `func f(a int\n)`、`func f() (int\n)`、`func f() (a int, b string\n)`、`func (s S\n) F()`、接口方法、函数类型和函数字面量、`func f(a int\n,b int)`、`func f(,){}`、`func f(a\n...int){}`。允许 `func f(a ...\nint){}` |
| 4. 泛型 | `type_parameter_list`、`type_arguments`、`type_instantiation_expression` | `type T[A any\n] struct{}`、`T[int\n]{}`、`f[int, string\n]()`、`f[int, string\n]`，以及类型形参或实参在逗号前换行 |
| 5. 索引和切片 | `index_expression`、`slice_expression` | `x[0\n]`、`f[int\n]()`、切片界限后在 `]` 或 `:` 前的非法换行。允许 `x[0:\n]` 等冒号后换行 |
| 6. 括号表达式 | `parenthesized_expression` | `(1\n)` 等闭合前非法换行。允许 `(\n1)` |

**2. 诊断高亮范围与英文文案。** 已采用方案 A。两种方案均沿用 `source = rs-gopls`、`code = syntax.error`、`severity = Error`。同一处断点只发 1 条语法诊断，独立断点分别报告。GoLand 的 Parser 和 Inspection 同时命中时也只保留一条。

| 方案 | 高亮范围 | 英文消息 |
| --- | --- | --- |
| A（已采用，沿用项目风格） | 触发 ASI 的最后一个有效叶词元。解释型字符串和原始字符串均标记完整字面量（含引号）。原例为 `[8:7, 8:8)` 的 `1`，`S{val: 123\n}` 标记完整 `123`，`S{val: f()\n}` 只标记 `)` | 使用下表，区分缺逗号、分隔符位置错误及不允许逗号的表达式 |
| B（贴合 GoLand Inspection） | 只标记前一有效元素的最后一个字符，按 UTF-16 计列。`123` 只标记 `3`，非 BMP 字符保留整个代理对 | 对应场景采用下文 GoLand 专项文案，例如 `Need a trailing comma before a newline in the composite literal`。其中 `index expression` 的文案也会向普通索引建议添加逗号。无对应专项的场景沿用 A 的消息 |

方案 A 按实际解析出的节点选用下表。两种方案都把孤立逗号标在 `,` 本身。若已经存在同一原因的解析错误，保留原诊断。

| 场景 | 方案 A 的消息 |
| --- | --- |
| 复合字面量 | `Missing ',' before newline in composite literal` |
| 调用，包括 `make`、`new` | `Missing ',' before newline in argument list` |
| 明确的类型转换 | `Missing ',' before newline in type conversion` |
| 形参、返回值、接收者 | `Missing ',' before newline in parameter list` |
| 泛型形参 | `Missing ',' before newline in type parameter list` |
| 明确的泛型实参、实例化 | `Missing ',' before newline in type argument list` |
| 索引、切片或解析成索引的单类型实参 | `Unexpected newline before ']'` |
| 括号表达式 | `Unexpected newline before ')'` |
| 逗号、冒号、展开符前换行 | `Unexpected newline before ','`、`Unexpected newline before ':'`、`Unexpected newline before '...'` |
| 空列表孤立逗号 | `Unexpected ','` |

### 变更边界与非目标

- 本轮只检查选定节点内的分隔符、闭合符以及上述孤立逗号。语句和声明级逗号列表如 `var a\n, b int`、`case int\n, string:` 留作后续增量。保留 `struct{ X int\n}`、`var (a int\n)` 和 `return 1,2\n}` 等合法分号位置。
- 保留共享语法树、补全修复、类型推断、格式化和缓存协议。此次保留现有解析器及 grammar，自动修复另行考虑。保持[公开夹具及清单](../../tools/fixtures/diagnostics/)、[GoLand 诊断基线](../goland-diagnostics-baseline.md)和[共享推断缓存](../../src/semantic/inference_memo.rs)不变。

## 验收标准

以下按已确认的方案 1 与方案 A 验收。除明确要求总数的样本外，逐处按 `syntax.error` 计数，独立核对语义错误和 `package.load`。

### 复现与语法矩阵

- [x] 原例 LF、CRLF 各在 `1` 上报 1 条 `Missing ',' before newline in composite literal`，范围均为 `[8:7, 8:8)`。保留已加载包中独立的 `var.unused`。改用 `_ =` 后总计只报 1 条，插入逗号后清空。
- [x] `S{val: 1\n}`、`S{1\n}`、`[]int{1\n}`、`[1]int{1\n}`、`map[string]int{"a": 1\n}` 各报 1 条。`[][]int{{1}\n}` 标记内层 `}`，`[][]int{{1\n},}` 标记 `1`，`[][]int{{1\n}\n}` 两处各报 1 条，修复其中一处后只剩另一处。
- [x] `S{val: 1 // c\n}`、`S{val: 1 /*a\nb*/}`、连续注释和空行均只标记 `1`。覆盖标识符、整数、浮点、虚数、字符、解释型字符串、原始字符串及以 `)`、`]`、`}` 结束的值。检查 `123`、`f()` 的精确范围。
- [x] `[]int{1\n,2}`、`S{val\n: 1}` 分别标记 `1`、`val`，提示对应分隔符前的换行。`S{,}`、`func f(,){}` 各只标记孤立的逗号。已有解析错误的 `f(,)` 不叠加诊断。
- [x] 调用和转换组逐项核对消息。`f(1\n,2)` 报逗号前换行，`f(xs\n...)` 报展开符前换行，`f(xs...\n)` 为 0 条。
- [x] 签名组逐项核对，另覆盖 `type I interface{ F(a int\n) }`、`type F func(a int\n)`、`func(a int\n){}` 和命名返回值。多个参数和返回值中只标记发生非法换行的词元。
- [x] 泛型组逐项核对，含 `type T[A any\n,B any] struct{}` 和 `f[int\n,string]()`。`T[int\n]{}` 使用类型实参提示，`f[int\n]()` 和 `x[0\n]` 共用 `Unexpected newline before ']'`，普通索引不建议补逗号。
- [x] 下文切片表的非法项分别在界限末词元报 1 条，区分 `:` 与 `]`。`(1\n)` 只在 `1` 上报 `Unexpected newline before ')'`。表内合法项全部通过。

### 合法对照与编辑恢复

- [x] `S{val: 1}`、`S{val: 1,}`、`S{val: 1,\n}`、`S{\n}`、`S{\nval: 1}`、`S{val:\n1}`、`S{val: 1+\n2}`、`S{val: 1 /*c*/}`、`S{val: 1, // c\n}`、`S{/*a\nb*/}` 均为 0 条。单独的 `\r`、原始字符串内部的换行、注释和字符串中的伪代码均不触发检查。
- [x] `f(\n)`、`f(1)`、`f(1,\n)`、`f(xs...\n)`、`func f(a int,\n){}`、`func f() (x int,\n){return}`、`type T[A any,\n] struct{}`、`f[int,\n]()`、`x[0:\n]`、`(\n1)` 以及上述合法分号位置均无误报。匹配声明且无其他错误的完整样本总计 0 条。
- [x] `S{val:\n}`、`S{val: 1` 后到达 EOF、`[]int{1\n2}`、`S{val: 1;\n}` 保留既有解析错误，同一位置不新增尾逗号诊断。另一个完整列表仍可独立报错，完整函数中的 `name.unresolved` 仍可检出。
- [x] 下文补全样本逐项检查候选和编辑范围。补全字段名、冒号后的值、已有冒号前的名称时均保留既有能力。补逗号、撤销、连续编辑、关闭和重开后不残留旧结果。

### 两阶段、协议与回归

- [x] 无包图的 Stage 1、有包图的 Stage 1 与 Stage 2 对同一版本的专项语法诊断集合一致。只编辑另一函数也保留未改动处的错误。首份可用的新报告能反映修复或撤销。正常树、损坏树、深层嵌套和长列表扫描支持取消。
- [x] 旧磁盘解析错误与新 ASI 诊断即使同位置也不会因此生成 `package.load`。另有不相交或仅相邻的 parser 错误时仍过滤。真正相交的 parser 错误、适用的独立依赖加载错误及仅磁盘分析按原有规则处理。
- [x] 真实 stdio Pull 和 Push 均覆盖落盘文件及未保存草稿。用 `_ =` 版检查打开、修复、撤销的 `1 → 0 → 1`，覆盖 LF、CRLF、非 BMP 字符、重复拉取、关闭、同版本预览替换与旧版本丢弃。
- [x] 10 个标准库包合计 0 条诊断。11 个公开夹具的诊断码、数量、范围均符合原断言，两个干净样本仍为 0 条。既有文件结构、表达式、赋值和索引诊断、补全、调度及协议测试无回归。

## 实现依据

### 1. Go 规范与 Go 1.24.3 对照

[自动分号插入规则](https://go.dev/ref/spec#Semicolons)规定，行末的标识符、整数、浮点、虚数、字符和字符串字面量、`break`、`continue`、`fallthrough`、`return`、`++`、`--`、`)`、`]`、`}` 触发 ASI。`,`、`:`、`...`、左括号和二元 `+` 均不触发。按[注释规则](https://go.dev/ref/spec#Comments)，不含换行的块注释等同空格，其他注释等同换行。LF 触发换行，CRLF 中的 CR 不额外计一次。

[复合字面量](https://go.dev/ref/spec#Composite_literals)、[调用](https://go.dev/ref/spec#Primary_expressions)、[转换](https://go.dev/ref/spec#Conversions)、[函数签名](https://go.dev/ref/spec#Function_types)、[泛型形参](https://go.dev/ref/spec#Type_parameter_declarations)和[实参](https://go.dev/ref/spec#Types)允许在非空列表末尾加逗号。原例中整数后的换行使词元流在 `}` 前多出 `;`，该位置只接受逗号或闭合符。省略闭合符前分号的规则不会消除已经插入的分号。[索引](https://go.dev/ref/spec#Index_expressions)、[切片](https://go.dev/ref/spec#Slice_expressions)和[括号表达式](https://go.dev/ref/spec#Operands)中的这类换行应通过移动换行位置解决。

本机 `go1.24.3 windows/amd64` 以标准输入运行 `gofmt -e`，并通过内存管道向 `GOROOT/pkg/tool/windows_amd64/compile.exe` 传入合成源码。核对切片矩阵时，在编译器输入末尾另加未定义名称，让语法合法的样本停在类型检查阶段。仅出现这条预置错误且原始片段通过 `gofmt -e` 时记为语法通过。编译器位置使用一基行列，原例 LF 为 `9:9`、CRLF 为 `9:10`。外部工具只用于对照，服务端运行时不启动 Go 编译器。

切片样本用 `package main`、`var x = []int{1,2,3}`、`var _ = <表达式>`，各占一行，表达式按表插入真实换行。下表两种 Go 工具对合法性判断一致。基线通过 stdio Pull 对表内所有片段均返回 0 条 `syntax.error`。

| 输入 | Go 1.24.3 编译器结果 | 方案 1 与 A |
| --- | --- | --- |
| `x[0:\n]`、`x[:\n]`、`x[\n0:1]`、`x[0:\n1]`、`x[0:1:\n2]`、`x[0:\n1:\n2]` | 语法通过 | 0 条 |
| `x[:1\n]`、`x[0:1\n]`、`x[0:1:2\n]` | `unexpected newline, expected ]` | 分别标记 `1`、`1`、`2`，提示 `]` 前换行 |
| `x[0\n:1]` | `unexpected newline, expected comma, : or ]` | 标记 `0`，提示第一个 `:` 前换行 |
| `x[0:1\n:2]` | `unexpected newline, expected ]` | 标记 `1`，提示第二个 `:` 前换行 |
| `x[0 /*a\nb*/:1]`、`x[:1 //c\n]` | 均为语法错误 | 分别标记 `0`、`1`，提示 `:`、`]` 前换行 |

### 2. GoLand 2026.3.0.1 对照

对照构建为 `GO-263.7307.354`。以下依据来自本次调研提供的插件无头实测和反编译记录，分别核对 Lexer、Parser 和 Inspection。**未启动完整 GoLand GUI**。零宽错误在编辑器中的绘制、重叠下划线的合并以及问题列表最终显示的条数仍待界面核对。

- **Lexer。** `intellij.go.frontback.jar` 中的 `com.goide.lexer._GoLexer` 通过 `MAYBE_SEMICOLON` 状态处理上述 ASI 触发集合，包含解释型字符串和原始字符串，明确排除 `TRIPLE_DOT`（`...`）。触发时发出零长 `SEMICOLON_SYNTHETIC`，显示名为 `new line`。
- **Inspection。** `intellij.go.impl.jar` 中的 `GoMissingTrailingCommaInspection` 注册为 `NON_SWITCHABLE_ERROR`，用 `getRangeOfTheLastSymbol` 定位前一有效元素的最后一个字符。专项消息以 `Need a trailing comma before a newline in the` 开头，按语法结构分别接 `composite literal`、`arguments list`、`parameters list`、`type parameters list`、`type arguments list`、`index expression`。例如 `S{val: 123\n}` 只标记 `3`。
- **Parser。** 复合字面量在行尾还可产生零宽的 after-EOL 错误 `',' or new line expected`。调用和形参经 `GoParserUtil.missingTrailingComma` 产生 `Expected ','`。本计划区分两条来源，同一处只交付 1 条语法诊断。

| 输入或操作 | 插件实测 | rs-gopls 已确认行为 |
| --- | --- | --- |
| 删除 `S{val: 1,\n}` 中的逗号 | Parser 在行尾报错，Inspection 标记 `1` | 只标记 `1`，补回逗号后清空 |
| 输入 `S{val: 1 // c\n}` | Parser 在注释前空白处报错。`isLastElementOnLine` 遇注释返回 false，Inspection 未命中 | 标记 `1`，保留注释 |
| 输入 `S{,}`、`func f(,){}` | 前者报 `<element> expected, got ','`，后者有语法错误 | 标记孤立的 `,` |
| 插入跨行块注释，得到 `S{val: 1 /*a\nb*/}`、`f(1 /*a\nb*/)`、`x[0 /*a\nb*/]` | 前两例未报错，索引由 Inspection 报错 | 三例均按 Go 规则报错。方案 A 对索引只提示 `]` 前换行 |

在所核对的插件路径中，`GoParser.semi` 通过 `GoParserUtil.multilineBlockComment` 补判跨行块注释。随同实测记录提供的 Go 1.24.3 `gofmt -e` 和 `go build` 对这三例都报语法错误。本机编译器和 `gofmt -e` 的复核一致，故本计划以 Go 规范判定合法性。

### 3. LSP 3.17 与可复现合成用例

按 [Diagnostic](https://microsoft.github.io/language-server-protocol/specifications/lsp/3.17/specification/#diagnostic)、[Position](https://microsoft.github.io/language-server-protocol/specifications/lsp/3.17/specification/#position) 与项目[声明的 UTF-16 编码](../../src/main.rs#L847)核对零基、终点排除的范围。沿用[诊断来源](../../src/semantic/diagnostics/model.rs#L235)、[诊断码](../../src/semantic/diagnostics/model.rs#L116)和 [Error 等级](../../src/semantic/diagnostics/model.rs#L258)，协议中 `severity = 1`。

在独立 `go 1.24` 合成模块中先打开原例，再单独打开 `_ =` 版。第 9 行及预期范围如下。编译器字节列、编辑器制表符显示宽度均不能直接用作 LSP 列。

| 行尾 | 第 9 行，`\t` 表示实际制表符 | 方案 A | 方案 B |
| --- | --- | --- | --- |
| LF 或 CRLF | `\t\tval: 1` | `[8:7, 8:8)` | `[8:7, 8:8)` |
| CRLF | `\t\tval: /*🙂*/ 123` | `[8:14, 8:17)` | `[8:16, 8:17)` |

补全和独立错误恢复使用以下样本。每轮只替换 `S{` 和闭合 `}` 之间的内容，保留末尾换行。`¦` 表示请求位置，发送前移除。

```go
package main

type S struct{ val uint32 }
var value uint32

func main() {
	_ = S{
		val: 1
	}
}

func other() { _ = missing }
```

| 操作 | 应观察到的结果 |
| --- | --- |
| 原样打开，补逗号，再将 `missing` 改为 `1` | Stage 2 先有 1 条专项语法错误和独立的 `name.unresolved`，补逗号后仅保留名称错误，最后清空 |
| 依次输入 `va¦`、`va¦: 1` | 候选含字段 `val`。前者可插入 `val: `，后者只替换名称，保留已有冒号 |
| 依次输入 `val: va¦`、`val: ¦` | 候选含 `value`。即使值尚未完成，也能在原始光标位置补全 |
| 只编辑 `other`，再修复、撤销字面量错误 | 未改变的非法换行持续可见。更新诊断不改变补全替换范围或文档内容 |

### 4. Rust 实现与取舍

- **共享入口。** [Stage 1](../../src/semantic/diagnostics/mod.rs#L165) 和 [Stage 2](../../src/semantic/diagnostics/mod.rs#L75) 均在取得诊断包视图前调用 [`collect_syntax_diagnostics`](../../src/semantic/diagnostics/syntax.rs#L225)。在 `!root.has_error()` 早退前加入列表检查。保留 [`file_structure`](../../src/semantic/diagnostics/syntax.rs#L127) 和现有 [`ERROR`、`MISSING` 恢复](../../src/semantic/diagnostics/syntax.rs#L238)。不向树注入错误，不改变声明可靠性或[补全位置识别](../../src/semantic/completion/cursor.rs#L1419)。
- **按实际树形匹配。** [Go grammar](https://github.com/tree-sitter/tree-sitter-go/blob/1547678a9da59885853f5f5cc8a99cc203fa2e2c/grammar.js#L70-L73) 将注释和空白列入 `extras`。[复合字面量](https://github.com/tree-sitter/tree-sitter-go/blob/1547678a9da59885853f5f5cc8a99cc203fa2e2c/grammar.js#L800-L820)和[形参列表](https://github.com/tree-sitter/tree-sitter-go/blob/1547678a9da59885853f5f5cc8a99cc203fa2e2c/grammar.js#L251-L258)都允许可空元素列表后接可选逗号。需显式识别仅有逗号的情况。[调用与索引规则](https://github.com/tree-sitter/tree-sitter-go/blob/1547678a9da59885853f5f5cc8a99cc203fa2e2c/grammar.js#L692-L784)中，`make`、`new` 的参数节点使用别名。本机独立 WASM 语法树追踪中 `f[int\n]()` 的被调用者为 `index_expression`，`f[int, string\n]()` 含 `type_arguments`，无调用括号的 `f[int, string\n]` 为 `type_instantiation_expression`。实现时用项目锁定的 Rust 绑定断言这些树形，按实测分派，避免引入类型解析依赖。
- **词元和间隔。** 用树游标迭代遍历，按当前节点的分隔符层级检查真实的 `,`、`:`、`...`、`)`、`]`、`}`，包括匿名子节点。跳过注释找前一有效叶词元，检查该词元结束至标点开始之间的原始字节，包含注释内部的 LF。用 Go 词元种类判断 ASI，保留标识符别名，字符串按完整字面量判断，定位时包含起止引号和完整内容。不要把原始字符串内容、内层列表或整个元素内部的换行计入末尾间隔。空列表、末尾已有逗号、切片冒号之后、`...` 之后均不会触发 ASI。
- **恢复与范围。** 跳过缺失闭合符、缺失元素、被 `ERROR` 覆盖或跨越恢复区且边界不明确的候选。不能因另一个子树损坏而跳过整文件。以实际断点协调内外层和 parser 诊断，保留彼此独立的错误。复用 [`syntax_error`](../../src/semantic/diagnostics/syntax.rs#L103)、[`visible_range`](../../src/semantic/diagnostics/syntax.rs#L329) 和 [UTF-16 行列换算](../../src/semantic/source.rs#L1483)。[报告排序去重](../../src/semantic/diagnostics/model.rs#L378)不能自动合并消息不同的同因错误。
- **全文件与取消。** [`retention.rs`](../../src/semantic/diagnostics/retention.rs#L125) 不复用上一版 `SyntaxError`，每个被分析版本都要覆盖全文件，不能只扫描 dirty range。单次迭代，避免反复扫描嵌套子树，长列表和长注释分段调用 [`checkpoint(cancelled)`](../../src/semantic/diagnostics/mod.rs#L432)。核对[大字面量裁剪条件](../../src/semantic/large_file.rs#L348)，不跨越被省略的内容推断词元相邻。Stage 2 已在[收集语法诊断前恢复完整树](../../src/semantic/diagnostics/mod.rs#L70)。
- **来源隔离。** [`SyntaxDiagnostics`](../../src/semantic/diagnostics/syntax.rs#L88) 已拆分 `structure`、`parser`。列表检查结果并入 `structure`，通过 `into_items()` 汇总。保留 `parser` 专供现有 Tree-sitter 解析错误。两阶段在[第 89 行](../../src/semantic/diagnostics/mod.rs#L89)和[第 177 行](../../src/semantic/diagnostics/mod.rs#L177)只传 `&syntax.parser` 给 `collect_package_errors`。

**磁盘解析错误的核对边界。** [`package_errors.rs`](../../src/semantic/diagnostics/package_errors.rs#L98) 先通过 [`PackageErrorContext::position`](../../src/semantic/diagnostics/package_errors.rs#L37) 判定错误是否适用及是否定位到本文档。文档有版本、错误满足「`Direct` 或定位到本文档」、消息被 [`is_parse_error`](../../src/semantic/diagnostics/package_errors.rs#L195) 识别，三个条件同时成立时才走下面的过滤分支。

1. `parser_errors` 为空时[直接丢弃](../../src/semantic/diagnostics/package_errors.rs#L121)。文件结构和本轮新增列表错误即便显示为 `syntax.error`，也不能用作佐证。
2. 有当前 parser 错误时，还须能把磁盘位置映射到本文档有效行及列。按一基字节列计算，缺列默认 1，超出行尾则丢弃。经 `visible_range` 转换后，至少一个当前 parser 错误须与其[范围相交](../../src/semantic/diagnostics/package_errors.rs#L145)。[`overlaps`](../../src/semantic/diagnostics/model.rs#L252) 接受相同起点或实际交叠，仅端点相邻不算。
3. 不扩大消息分类。逐行取最后一个 `: ` 之后的内容（无该分隔符则取整行），检查 `expected `、`unexpected ` 等前缀，并检查整行是否含 `syntax error`。单独的 `missing ',' before newline in composite literal` 不匹配现有分类。回归用识别范围内的消息构造包图，另核对未命中该分支的独立加载错误。关闭后的磁盘文件没有打开版本，沿用既有逻辑。

## 实施步骤

1. 用户确认方案 1 与方案 A 后，将计划从「待确认」转为「进行中」并开始实施。若目标、范围或验收条件有实质变化，先更新本计划并重新确认。
2. 在[诊断测试模块](../../src/semantic/diagnostics/tests.rs#L13)旁新增 `src/semantic/diagnostics/tests/trailing_comma.rs`。先固定原例、节点形态、非法与合法矩阵、消息和精确范围。复用 [`first_stage`](../../src/semantic/diagnostics/tests.rs#L1069) 和 [`analyze_file`](../../src/semantic/diagnostics/tests.rs#L20) 对照快慢阶段。
3. 在 `diagnostics/syntax.rs` 的共享收集路径实现选定范围的检查，先验证复合字面量及合法对照，再按确认范围处理其余节点。核对注释、CRLF、嵌套、多处错误、匿名标点、孤立逗号和取消。保留 parser 独立来源。
4. 参照[旧磁盘位置](../../src/semantic/diagnostics/tests/file_structure_package.rs#L440)、[相邻范围](../../src/semantic/diagnostics/tests/file_structure_package.rs#L504)和[修复后再编辑](../../src/semantic/diagnostics/worker.rs#L753)测试，构造合成包图。将旧的 `expected operand, found ')'` 定位在原例 `main.go:9:8`，与当前 `1` 重合。先只留 ASI 错误，再在另一函数制造 parser 错误，两个阶段均不得恢复旧的 `package.load`。另验证当前 parser 错误真正相交的正对照。
5. 新增 `tests/trailing_comma_diagnostics.rs`，复用[真实 stdio 客户端](../../tests/support/mod.rs#L55)。按[既有补全测试](../../src/semantic/completion/tests.rs#L310)补充不完整输入和替换范围断言，检查独立语义错误、编辑、撤销、关闭与重开。
6. 执行下列验证，记录实际测试数、版本、结果、差异和 GUI 核对边界。交付前更新同一计划，逐项勾选已验证标准。全部通过后填写完成日期并标记「已完成」，如遇阻塞则记录原因及恢复条件。

## 验证计划

### Rust 检查与回归

按[协作规则](../../AGENTS.md)复用环境配置的 Cargo 产物目录，沿用项目工具链、profile、features 和 target。禁止传入 `--target-dir`、覆盖 `CARGO_TARGET_DIR` 或 `CARGO_BUILD_BUILD_DIR`，不另建编译目录重试。两轮验证均按下列顺序执行。

```powershell
cargo check -p rs-gopls
cargo test -p rs-gopls --bin rs-gopls semantic::diagnostics::tests::trailing_comma
cargo test -p rs-gopls --test trailing_comma_diagnostics
cargo test -p rs-gopls --bin rs-gopls semantic::diagnostics::tests::file_structure_package
cargo test -p rs-gopls --bin rs-gopls semantic::diagnostics::
cargo test -p rs-gopls --bin rs-gopls semantic::completion::tests::
cargo test -p rs-gopls --bin rs-gopls scheduler::tests::diagnostic_protocol
cargo test -p rs-gopls --bin rs-gopls scheduler::diagnostics::tests::
cargo test -p rs-gopls --test file_structure_package_diagnostics
cargo test -p rs-gopls --test expression_type_diagnostics
cargo test -p rs-gopls --test multi_value_assignment_and_index_diagnostics
cargo test -p rs-gopls --bin rs-gopls clean_standard_library_sources_from_the_installed_graph
cargo test -p rs-gopls --bin rs-gopls real_workspace_matches_every_diagnostics_fixture
cargo fmt --check
git diff --check
```

每个过滤器须命中预期测试且无失败，单独列明忽略项。按[标准库测试](../../src/semantic/diagnostics/tests.rs#L989)记录实际 SDK 版本及文件数，`errors`、`io`、`strings`、`fmt`、`bytes`、`bufio`、`strconv`、`slices`、`reflect`、`sync` 共 10 包合计 0 条。按[公开夹具测试](../../src/semantic/diagnostics/tests.rs#L72)核对清单中的 11 项，沿用原有非 `package.load` 项的数量、诊断码和位置断言，`clean.go`、`clean_test.go` 报告均须为空。

### 真实 stdio 与编辑器对照

参照[已有 stdio 矩阵](../../tests/file_structure_package_diagnostics.rs#L26)，使用 `CARGO_BIN_EXE_rs-gopls` 启动独立会话。将[项目默认的 `base.go`](../../tests/support/mod.rs#L18) 改为仅含 `package main` 的测试输入，由目标文件提供唯一的 `main` 函数。以 `_ =` 版分别组合 Pull / Push、已落盘 / 仅草稿、LF 原例 / 普通 CRLF / CRLF 加 `/*🙂*/ 123` 共 12 组，另单测原样 `a :=` 的 LF 与 CRLF 版本。

- **[Pull](https://microsoft.github.io/language-server-protocol/specifications/lsp/3.17/specification/#textDocument_pullDiagnostics)。** `didOpen` 后请求 `textDocument/diagnostic`，两次 `didChange` 分别补逗号及撤销。逐版核对 `full` 报告及变化的 `resultId`。同一稳定版本带 `previousResultId` 重查应为 `unchanged`，无并行 Push。关闭后重查，落盘样本恢复磁盘结果，未落盘草稿清空。
- **[Push](https://microsoft.github.io/language-server-protocol/specifications/lsp/3.17/specification/#textDocument_publishDiagnostics)。** 在支持版本的客户端核对 URI、版本、来源、错误码、等级、消息及范围。修复后发送当前版本空数组，撤销后重新出现。关闭后按[现有行为](../../src/main.rs#L1151)发送无版本的清空通知。
- **预览与恢复。** 分别复核[带刷新能力的 Pull](../../src/scheduler/tests/diagnostic_protocol.rs#L509)、[同版本 Push 替换](../../src/scheduler/tests/diagnostic_protocol.rs#L582)和[修复与撤销后迟到的旧结果](../../src/scheduler/tests/diagnostic_protocol.rs#L604)。完整结果在预算内返回时允许合并交付。用相同样本请求 `textDocument/completion`，应用候选并检查原文范围。记录客户端、Go SDK、服务端修订、GoLand 构建及实际观察到的差异，将插件无头结果与完整 GUI 核对情况分开记录。

## 完成记录

### 只读调研（2026-12-24）

- 调研时的源码基线 `83ab71f`。已有 release 程序为 `0.1.2`，内嵌提交 `2d83caa`，已核对两者的 `src/` 与 `tests/` 无差异。原例在无有效包上下文的草稿中返回空报告，已加载包中只报 `var.unused`。改用 `_ =` 后，两种上下文均未报告缺少尾逗号。显式写入分号可触发现有 `syntax.error`。
- 首轮 81 个合成输入中，Go 判定 54 个语法非法，其中 45 个未收到 `syntax.error`，另 27 个合法对照均无语法误报。该集合包含本轮非目标及已有恢复用例，验收按最终确认的范围逐项判断。切片换行另行通过内存管道复核，结果见上表。
- 已核对两阶段的 `syntax.parser` 传递及旧磁盘错误的位置过滤。GoLand 依据来自提供的插件实测，未启动完整 GUI。

### 实施与验收（2026-12-24）

用户确认方案 1 与方案 A。基于 `83ab71f` 完成六组语法检查及测试，修订后通过全部 16 项验收。交付文件及对应行为如下。

- [`syntax.rs`](../../src/semantic/diagnostics/syntax.rs#L225) 在 `collect_syntax_diagnostics` 的无解析错误早退前调用列表检查，Stage 1 与 Stage 2 共用同一入口。新增诊断归入 `structure`，`parser` 只保留 Tree-sitter 原生错误。[磁盘错误对照](../../src/semantic/diagnostics/tests/trailing_comma.rs#L356)确认同位置的 ASI 诊断不会使旧的 `package.load` 回流。
- [`syntax/lists.rs`](../../src/semantic/diagnostics/syntax/lists.rs#L19) 迭代扫描全文件，按嵌套层级检查标点前的词元与原始间隔。计入注释内的 LF，排除字符串内部换行。字符串含引号整体高亮，其他词元经 `visible_range` 映射到 UTF-16 范围。跳过裁剪的字面量主体，保留外层可见的闭合符。扫描支持中途取消，共享语法树保持不变。
- [`diagnostics/tests.rs`](../../src/semantic/diagnostics/tests.rs#L18) 接入 [`tests/trailing_comma.rs`](../../src/semantic/diagnostics/tests/trailing_comma.rs#L32)，对照无包图预览、已加载包图的预览和完整分析。覆盖合法与非法输入、错误恢复、嵌套断点、编辑后重算和[大字面量裁剪](../../src/semantic/diagnostics/tests/trailing_comma.rs#L458)。
- [`completion/tests.rs`](../../src/semantic/completion/tests.rs#L2634) 和 [stdio 补全测试](../../tests/trailing_comma_diagnostics.rs#L117)核对 `va¦`、`va¦: 1`、`val: va¦`、`val: ¦` 的字段名与值候选、编辑范围和替换文本。
- [`tests/trailing_comma_diagnostics.rs`](../../tests/trailing_comma_diagnostics.rs#L19) 通过真实 stdio 客户端启动 rs-gopls `0.1.3`。原例 LF、CRLF 均在 `[8:7, 8:8)` 的 `1` 上报 1 条 `syntax.error`，补逗号后只剩 `var.unused`。`_ =` 版组合 Pull / Push、落盘 / 草稿、LF / CRLF / CRLF 加 `/*🙂*/ 123` 共 12 组，打开、修复、撤销均为 `1 → 0 → 1`。带非 BMP 字符时标记 `[8:14, 8:17)`。Pull 重查返回 `unchanged`，关闭后落盘文件恢复磁盘结果、草稿清空。Push 按版本交付，关闭时清空。
- [`scheduler/tests/diagnostic_protocol.rs`](../../src/scheduler/tests/diagnostic_protocol.rs#L582) 核对同版本完整报告加入 `var.unused` 时保留完全相同的 ASI 诊断。修复或撤销后，迟到的旧版 Stage 2 报告均未写回旧缓存或再次推送。

### 验证结果

2026-12-24 首轮实施及评审修订后分别按顺序执行下列 15 条命令。两轮均使用 Go 1.24.3（`windows/amd64`，`CGO_ENABLED=1`）和环境配置的 Cargo 产物目录，全部退出 0，无测试失败。各过滤器覆盖范围有交集，按命令分别计数。

| 顺序 | 命令 | 首轮实施 | 评审修订后 |
| --- | --- | --- | --- |
| 1 | `cargo check -p rs-gopls` | 通过 | 通过 |
| 2 | `cargo test -p rs-gopls --bin rs-gopls semantic::diagnostics::tests::trailing_comma` | 13 通过 | 17 通过 |
| 3 | `cargo test -p rs-gopls --test trailing_comma_diagnostics` | 4 通过 | 4 通过 |
| 4 | `cargo test -p rs-gopls --bin rs-gopls semantic::diagnostics::tests::file_structure_package` | 13 通过 | 13 通过 |
| 5 | `cargo test -p rs-gopls --bin rs-gopls semantic::diagnostics::` | 124 通过，1 忽略 | 128 通过，1 忽略 |
| 6 | `cargo test -p rs-gopls --bin rs-gopls semantic::completion::tests::` | 78 通过，2 忽略 | 78 通过，2 忽略 |
| 7 | `cargo test -p rs-gopls --bin rs-gopls scheduler::tests::diagnostic_protocol` | 14 通过 | 16 通过 |
| 8 | `cargo test -p rs-gopls --bin rs-gopls scheduler::diagnostics::tests::` | 30 通过 | 30 通过 |
| 9 | `cargo test -p rs-gopls --test file_structure_package_diagnostics` | 2 通过 | 2 通过 |
| 10 | `cargo test -p rs-gopls --test expression_type_diagnostics` | 4 通过 | 4 通过 |
| 11 | `cargo test -p rs-gopls --test multi_value_assignment_and_index_diagnostics` | 2 通过 | 2 通过 |
| 12 | `cargo test -p rs-gopls --bin rs-gopls clean_standard_library_sources_from_the_installed_graph` | 1 通过 | 1 通过 |
| 13 | `cargo test -p rs-gopls --bin rs-gopls real_workspace_matches_every_diagnostics_fixture` | 1 通过 | 1 通过 |
| 14 | `cargo fmt --check` | 通过 | 通过 |
| 15 | `git diff --check` | 通过 | 通过 |

- **标准库。** 按夹具工作区 `go list -e -deps -test` 的 `GoFiles` 和 `CgoFiles` 核对生产包文件数。`errors` 3、`io` 3、`strings` 8、`fmt` 5、`bytes` 4、`bufio` 2、`strconv` 14、`slices` 5、`reflect` 11、`sync` 11，10 包合计 66 个文件，两轮均为 0 条诊断。
- **公开夹具。** 11 项全部符合原有数量、诊断码和位置断言，`clean.go` 与 `clean_test.go` 均为 0 条诊断。夹具及清单未修改。
- **忽略项与格式。** 两轮各忽略 3 个既有性能测试，分别为 `stage2_cache_timings_by_ast_size`、`local_candidates_hot_declarations` 和 `expected_weight_hot_method_sets`。Git 仅提示工作副本换行符转换，未报告空白错误。

### 独立评审修订（2026-12-24）

首轮独立评审结论为 **Request Changes**，共 0 项 High、3 项 Medium、1 项 Low。四项修订均已落实。

1. **独立错误恢复（Medium 1）。** [末词元检查](../../src/semantic/diagnostics/syntax/lists.rs#L163)沿最右侧非注释路径下降，遇到 `ERROR` 或 `MISSING` 时放弃该断点。[两阶段对照](../../src/semantic/diagnostics/tests/trailing_comma.rs#L303)中，`map[int]int{x[]: 123\n}`、`S{val: x[] + 123\n}`、`f(x[] + 123\n)` 均保留 `[]` 的原生错误和 `123` 的独立换行错误。Go 1.24.3 的 `gofmt -e` 各报两处，`go tool compile -e` 仅报 `]` 处错误。另核对缺值、缺闭合符及多余分隔符等受损输入，均未叠加同因诊断。
2. **可变参数声明（Medium 2）。** 将 `variadic_parameter_declaration` 纳入分派。[签名测试](../../src/semantic/diagnostics/tests/trailing_comma.rs#L157)确认 `a\n...int` 和 `a /*a\nb*/ ...int` 标记 `a`，`a ...\nint` 合法，`a ...int\n)` 标记 `int`。
3. **扫描中途取消（Medium 3）。** [取消测试](../../src/semantic/diagnostics/tests/trailing_comma.rs#L488)在 `lists::collect` 内分别扫描到长列表中段、长注释间隔、深层末词元路径和受损子树时设置取消标志，断言立即返回取消错误。随后用同一输入正常复跑，确认可检出末尾断点。
4. **验收断言（Low 4）。** 补齐[原例 CRLF](../../tests/trailing_comma_diagnostics.rs#L93)、多返回值、[同版本预览替换](../../src/scheduler/tests/diagnostic_protocol.rs#L582)、[修复及撤销后旧版本丢弃](../../src/scheduler/tests/diagnostic_protocol.rs#L604)，以及[空原始字符串、空解释型字符串和含转义引号的字符串](../../src/semantic/diagnostics/tests/trailing_comma.rs#L107)的回归断言。

### 最终独立复审与完成（2026-12-24）

独立复审结论为 **Approve**。4 项修订全部通过，复审另以 2,900 多组动态组合核对，未发现回归。16 项验收标准全部通过，本计划于 2026-12-24 完成。

**核对边界。** 已核对 GoLand 2026.3.0.1（`GO-263.7307.354`）插件无头实测记录和 rs-gopls 真实 stdio LSP 结果。未启动完整 GoLand 桌面 GUI，零宽错误的绘制、重叠下划线的合并和问题列表最终显示条数尚未核对。

**后续增量候选**

- 复审保留 1 条不阻塞交付的 Low 建议。未优化的 Debug 构建仍会调用测试进度回调的空闭包。如需消除这部分开销，可后续用 `#[cfg(test)]` 限定测试回调，保留运行时取消检查。
- 扩展语句和声明级逗号列表的换行检查，例如 `var a\n, b int` 和 `case int\n, string:`。
