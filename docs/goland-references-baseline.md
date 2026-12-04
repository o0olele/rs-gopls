# GoLand 查找引用基线

`textDocument/references` 通过符号绑定查找用法，覆盖本文件、同包、跨包和测试视图。公开工作区回归检验局部遮蔽、同块短声明重用、接口方法、声明是否纳入结果、未保存缓冲区和取消。

## 检查源码引用

构建发布版后，将 `$server` 指向可执行文件，从仓库根目录运行下列命令。[构建说明](../README.md)

~~~powershell
python -B tools/check_workspace_updates.py $server --case reference-locals --case reference-workspace --case reference-interface-contracts --case reference-cancel --case reference-active-cancel
~~~

每个样本以工作区相对路径和零基 UTF-16 半开区间核对完整引用集合。[引用回归](../tools/workspace_checks/references.py)

## 黑盒对照

在 GoLand 打开[实现导航夹具](../tools/fixtures/implementation-navigation)，等待索引完成。在 `api/notifier.go` 的 `Notifier` 声明上执行 **Find Usages**，固定项目搜索范围并关闭文本搜索。在 LSP 客户端对同一位置查找引用，分别核对含声明与不含声明的完整结果。查询方法时记录界面实际选择的搜索范围，比较结果时区分接口声明与具体方法绑定。[导航性能对照](PLANS.md#导航性能对照)
