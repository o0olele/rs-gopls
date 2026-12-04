# GitHub 开源发布准备

| 项目 | 内容 |
| --- | --- |
| 状态 | 已完成 |
| 创建日期 | 2026-12-04 |
| 用户确认 | 已确认（2026-12-04） |
| 更新日期 | 2026-12-04 |
| 完成日期 | 2026-12-04 |

## 已确认决策

1. 采用 `MIT OR Apache-2.0` 双许可证，提供两份完整许可证文本，并同步 Cargo 元数据。
2. Go 安装采用方案 A。在根 Go 模块的 `cmd/rs-gopls` 提供仅使用 Go 标准库的启动器，支持 `go install github.com/o0olele/rs-gopls/cmd/rs-gopls@latest` 和指定 tag 安装。
3. 移出来自私有项目的语料、调用 IDE 内部接口的采集脚本，以及记录本机路径或内部取证的历史开发计划。公开仓库使用合成回归夹具和黑盒验证文档。
4. 全部改动验证通过后，另建干净的首发分支，以无父提交保存经复扫的快照。阶段 A-1 仅准备文件。

## 目标与范围

- **脱敏和仓库卫生。** 清理工具、文档、注释和测试中的个人机器标识、私有项目数据和静态取证记录，保留合成夹具的重放入口。提供许可证、贡献指南、安全披露流程和本地产物忽略规则。
- **公开文档。** README 覆盖定位、功能、安装、源码构建、验证及 VS Code、Zed 和通用 stdio LSP 接入。公开性能记录标明固定环境、结果核对方式和计时口径。
- **Go 安装。** 启动器根据 Go 构建信息识别具体 tag，按系统和架构从 GitHub Releases 获取归档，以 `SHA256SUMS` 校验后写入用户缓存，再委托给原生服务端。提供代理、镜像、预下载和离线版本探测。Unix 和 Windows 保持 stdio、退出码与进程生命周期的服务端行为。
- **CI 和发布。** 检查锁定的 Cargo 依赖和根 Go 模块。通过版本 tag 或手动选择同一 tag 触发发布，构建 Linux、macOS 和 Windows 的 x64、ARM64 归档，附带校验清单和发布说明。发布权限仅授予发布作业。
- **首发快照。** 脱敏、文档、启动器和发布工作流验收通过后，创建并复扫单提交的首发快照。

## 实现依据

- Cargo workspace 的 `rs-gopls` 可执行文件通过 stdio 提供 LSP。原生构建使用各目标可用的 C 编译器，以构建 Tree-sitter 及 Go 语法。 [Cargo.toml](../../Cargo.toml) · [服务端入口](../../src/main.rs)
- `rs-gopls version -json` 提供版本和模块标识。版本探测与直连 LSP 分别覆盖无需输入的短命令和长连接。 [版本探测测试](../../tests/cli_version.rs)
- `go install` 构建 Go 主包。启动器通过 `runtime/debug.ReadBuildInfo` 读取解析后的模块版本，并以同名 tag 寻找发布资产。开发构建、伪版本和缺失资产应给出明确错误。 [Go 模块安装规则](https://go.dev/ref/mod#go-install) · [Go 构建元数据](https://pkg.go.dev/runtime/debug#ReadBuildInfo)
- 发布归档采用 `rs-gopls-<target>-vX.Y.Z.(tar.gz|zip)`，供启动器、手动下载和 Cargo 相关安装渠道一致定位。 [cargo-binstall 归档约定](https://github.com/cargo-bins/cargo-binstall/blob/main/SUPPORT.md#defaults)

## 验收标准

### 阶段 A-1

- [x] 移除私有语料、内部采集脚本和敏感历史计划。复扫本阶段负责的文档、工具、Rust 代码和测试，逐项核对路径、个人标识、私有项目名和内部取证命中项。
- [x] 提供完整的 `LICENSE-MIT`、`LICENSE-APACHE`、`CONTRIBUTING.md` 和 `SECURITY.md`。验证根 `.gitignore` 拦截本地配置、日志和基准产物，公开夹具和取样配置可正常跟踪。
- [x] 公开合成夹具和保留的工具入口通过受影响的回归，Rust 包检查和测试通过。

### 发布集成

- [x] Cargo 元数据、两份许可证和双语 README 一致。安装与构建说明、编辑器配置和贡献入口已核对，文档相对链接与锚点有效。
- [x] Go 单测验证模块版本解析、校验失败、并发缓存、离线预下载复用和 Windows 的 stdio、退出码及子进程回收。临时启动器配合本机发布归档完成回环下载和校验，在 stdin 保持打开时完成版本探测。
- [x] CI 和 Release 工作流通过 `actionlint`，正式 tag 语法和 Cargo 版本校验通过正反例检查。六个目标的归档名、顶层目录、可执行文件路径和校验清单格式一致。本机 Windows x64 原生归档通过版本和 LSP 会话验证。
- [x] Rust 格式、锁定依赖的包检查和测试通过。Go 启动器通过 vet、测试和临时构建。
- [x] 复扫拟发布文件，确认首发快照分支、备份分支及提交身份。交付时核对暂存清单、单个无父提交和原历史引用。

## 实施与验证

1. 完成阶段 A-1，复核公开文档链接、合成夹具的重放入口和忽略规则。在现有 Cargo 产物目录运行 `cargo check -p rs-gopls` 和 `cargo test -p rs-gopls`。
2. 完成启动器、双语说明、Cargo 元数据、CI 与 Release 工作流。用 `go test -v ./cmd/...` 覆盖版本解析、下载和校验、并发缓存、离线及进程生命周期。用 `actionlint` 核对两份工作流。
3. 运行 Rust 格式和锁定依赖的全量验证。用既有 Cargo 产物目录进行本机发布版构建，验证版本探测、stdio 会话、归档及 `SHA256SUMS`。正式 tag 推送后再验证远端原生矩阵。
4. 汇总验证结果，随后生成并复扫首发快照。

## 完成记录

- 2026-12-04 用户确认四项决策，阶段 A-1 开始实施。
- 2026-12-04 阶段 A-1 验收通过。移出 30 份历史计划、9 份私有语料、11 份 IDE 内部采集脚本和 1 份采集包装器。完成双许可证、贡献指南、安全策略和忽略规则。复扫负责范围，真实本机路径、已知个人和私有项目标识、内部取证标记零命中，120 份保留夹具均可跟踪，公开文档的相对链接和锚点通过。
- `cargo check -p rs-gopls --locked` 和 `cargo test -p rs-gopls --locked` 通过，Rust 共 722 项通过、1 项忽略。
- Python 工具单测共 51 项、跳过 9 项，其余通过。合成重放通过定义 124 项、类型定义 24 项、实现 29 项、Hover 14 项、签名 19 项、补全 126 项、编辑器 85 项、层级 20 项及引用回归 5 项。补全和层级重放的预期差异均符合基线。
- 2026-12-04 完成双语 README、Cargo 双许可证与 binstall 元数据、纯 Go 启动器、三平台 CI 及六目标 Release 工作流。按 CI 的版本补充源码构建要求，Rust 格式化仅涉及此前已有差异的 6 个源码文件。
- 最终审计覆盖 379 个拟发布文件。实际本机路径、个人用户名、私有项目标识、IDE 内部证据、个人邮箱、密钥和令牌均零命中，未跟踪的非忽略产物零命中。21 份 Markdown 的 142 条相对链接和锚点全部有效。
- 本机使用 Rust 1.95.0 和 Go 1.24.3。`cargo fmt --all -- --check`、`cargo check -p rs-gopls --locked`、`cargo test -p rs-gopls --locked` 全部通过，Rust 最终仍为 722 项通过、1 项忽略。
- `go vet ./cmd/...`、`go test -v ./cmd/...`、`go test -count=1 ./cmd/...` 和临时目录内的 `go build -o <temp> ./cmd/rs-gopls` 通过。Go 共 13 项顶层测试及 21 项子测试通过，临时可执行文件已清理。
- `actionlint` 1.7.12 校验两份工作流通过。经 `cargo build -p rs-gopls --release --locked --target x86_64-pc-windows-msvc` 构建的原生服务端通过版本 JSON、LSP initialize、shutdown 和 exit。对本机归档和 5 份合成资产运行校验清单生成逻辑，并以本机归档验证启动器预下载、校验和离线缓存。
- 本地首发分支为 `release/public-init`，历史备份分支为 `backup/pre-oss-history`。首发提交使用项目维护者的 GitHub noreply 地址，交付时核对单个无父提交、两个原历史引用和工作树状态。
- 2026-12-04 参考 [OpenIDEA 双语 README](https://github.com/l0ng-ai/openidea) 重排双语首页，突出安装、脱敏基准与编辑器配置，核对两版数据、链接、锚点和脱敏扫描。

## 正式发布后验证

正式 tag 推送后，在 GitHub 核对 Linux、macOS、Windows 的 x64 和 ARM64 共 6 项原生 Release 构建、归档、冒烟测试及校验清单，并从公开地址验证 `go install` 指定版本和 `@latest`。远端验收独立于本地快照验收。
