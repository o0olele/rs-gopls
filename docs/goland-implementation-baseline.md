# GoLand 接口与实现跳转基线

[合成实现导航模块](../tools/fixtures/implementation-navigation)保留 29 个查询，覆盖 GoLand **Go to Implementation** 和 **Go to Super** 的 95 个目标。归档中的位置使用工作区相对路径和零基 UTF-16 半开区间。[实现跳转语料](../tools/fixtures/implementation-navigation/goland-implementations.json)

- `Reader` 的类型候选包含值与指针接收者、提升实现、别名和扩展接口。方法查询将多个提升路径归并到实际声明，同深度嵌入的歧义和同名异签名被排除。
- 外包嵌入 `Secret` 的类型可以满足其原接口。另一包自己声明的同名非导出方法具有不同的身份。
- 泛型方法的用法定位到原泛型声明。整数转换器和可实例化的泛型转换器参与约束校验。空接口和无实现接口在这组导航样本中返回空结果。

## 与 GoLand 直接对照

打开同一合成模块并配置相同的 Go SDK。用界面发起实现或超类型导航，记录完整目标集合和范围。分别测量就绪首查、重复查询及未保存编辑后的首查。计时范围和缓存状态按[导航性能对照](PLANS.md#导航性能对照)记录。

构建发布版后，将 `$server` 指向可执行文件，从仓库根目录重放归档。工作区回归补充接口变更、关闭文档恢复和查询取消。[构建说明](../README.md)

~~~powershell
python -B tools/check_goland_implementations.py $server --workspace tools/fixtures/implementation-navigation --fixture tools/fixtures/implementation-navigation/goland-implementations.json
python -B tools/check_workspace_updates.py $server
~~~

另有 [Notifier 跨包夹具](../tools/fixtures/implementation-navigation/notifier-implementations.json)，可通过相同脚本的 `--fixture` 参数选取。
