# GoLand 类型定义基线

[合成类型导航模块](../tools/fixtures/type-navigation)保留来自 GoLand 可见跳转结果的 24 个类型定义位置。样本覆盖命名类型、别名、命名容器、函数类型、类型参数、实例化后的泛型值、局部类型和内置标量推断。[类型定义语料](../tools/fixtures/type-navigation/goland-types.tsv)

命名容器与别名落在各自的类型声明。合成样本中，`[]Value` 落在 `Value`，`[]*Value` 落在切片的 `[`。泛型字段名落在声明处的类型参数，使用该字段推断的变量落在实例化类型。

## 检查类型定义

构建发布版后，将 `$server` 指向可执行文件，从仓库根目录运行下列命令。[构建说明](../README.md)

~~~powershell
python -B tools/check_goland_definitions.py $server --workspace tools/fixtures/type-navigation --fixture tools/fixtures/type-navigation/goland-types.tsv --method typeDefinition
~~~

在 GoLand 打开同一模块，从清单中的位置执行 **Go to Type Declaration**，比较相对路径与标识符范围。文件位置与区间按零基 UTF-16 行列记录。性能对照先核对全量结果，再分别测首次查询、重复查询和未保存编辑后的查询。[导航性能对照](PLANS.md#导航性能对照)
