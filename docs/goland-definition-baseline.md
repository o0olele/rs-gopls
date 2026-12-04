# GoLand 定义跳转基线

`textDocument/definition` 从使用位置定位绑定的声明。公开回归覆盖局部声明与遮蔽、同包声明、导入别名、结构体字段、方法、函数返回值和泛型调用。声明位置使用零基 UTF-16 半开区间。

## 对照当前语言服务器

构建发布版后，将 `$server` 指向可执行文件，从仓库根目录运行下列命令。[构建说明](../README.md)

~~~powershell
python -B tools/check_definitions.py $server --stage 6
python -B tools/check_workspace_updates.py $server
~~~

阶段 6 检查生成的自包含 Go 模块，工作区检查补充包图刷新、测试包和未保存缓冲区。测试按目标 URI 与标识符范围核对落点。

## 性能对照

`compare_definitions.py` 生成调用方与依赖方，计时前后核对目标范围。附加 `--stdlib` 在同一 Go SDK 中增加 `net/http` 标准库场景。

~~~powershell
python -B tools/compare_definitions.py $server --iterations 60
~~~

做黑盒对照时，可从[实现导航夹具](../tools/fixtures/implementation-navigation)的 `navigation.go` 选取 `Reader` 的使用位置，在 GoLand 中执行 **Go to Declaration or Usages**。在 LSP 客户端对同一位置执行定义跳转，记录打开文件、搜索范围、索引状态，以及首次查询、重复查询和未保存编辑后的结果。仅对齐完整目标的样本可进入双方计时对照。[导航性能对照](PLANS.md#导航性能对照)
