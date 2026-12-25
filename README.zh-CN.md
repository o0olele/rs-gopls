<h1 align="center">rs-gopls</h1>

<p align="center">用 Rust 编写的高性能 Go 语言服务器，支持代码导航与编辑。</p>

<p align="center"><a href="README.md">English</a> | 简体中文</p>

<p align="center">
  <a href="https://github.com/o0olele/rs-gopls/actions/workflows/ci.yml"><img src="https://github.com/o0olele/rs-gopls/actions/workflows/ci.yml/badge.svg?branch=main" alt="CI"></a>
  <a href="https://github.com/o0olele/rs-gopls/releases"><img src="https://img.shields.io/github/v/release/o0olele/rs-gopls?sort=semver" alt="Release"></a>
</p>

<p align="center">
  <a href="#安装">安装</a> · <a href="#性能基准">性能基准</a> · <a href="#ide-配置">IDE 配置</a>
</p>

## 安装

运行服务端需要 Go SDK。安装启动器需要 Go 1.22 或更新版本，从源码构建需要 Rust 工具链和 C 编译器。

```sh
go install github.com/o0olele/rs-gopls/cmd/rs-gopls@latest
rs-gopls version
```

将 Go 的 bin 目录加入 `PATH`。轻量启动器按 tag 和平台下载对应的 Release，校验 `SHA256SUMS` 后缓存可执行文件。使用 `@vX.Y.Z` 固定版本。版本探测支持离线运行。

**预编译归档。** [GitHub Releases](https://github.com/o0olele/rs-gopls/releases) 提供 Linux（GNU，x64 和 ARM64）、macOS（Apple Silicon，ARM64）及 Windows（MSVC，x64 和 ARM64）归档。核对 `SHA256SUMS` 后解压 `rs-gopls-<target>-<tag>.tar.gz`，Windows 使用 `.zip`。

**Cargo。** 在仓库检出中运行 `cargo install --locked --path .`。也可从已发布的 tag 安装，运行 `cargo install --locked --git https://github.com/o0olele/rs-gopls --tag vX.Y.Z rs-gopls`。Intel Mac 可用上述命令从源码构建。首个 Release 发布前可用本地检出安装。

<details>
<summary>启动器环境变量</summary>

| 变量 | 用途 |
| --- | --- |
| `RS_GOPLS_BIN` | 直接运行指定的本地服务端。 |
| `RS_GOPLS_VERSION` | 覆盖选定的 tag，例如 `v0.1.3`。 |
| `RS_GOPLS_CACHE_DIR` | 覆盖系统用户缓存下的 `rs-gopls` 目录。 |
| `RS_GOPLS_RELEASE_BASE_URL` | 设置镜像基础地址，启动器会追加 `<tag>/<asset>`。 |
| `RS_GOPLS_DOWNLOAD_ONLY` | 设为 `1` 可预下载并校验，缓存路径输出到 stderr。 |
| `HTTP_PROXY`, `HTTPS_PROXY`, `NO_PROXY` | 配置 Release 下载代理。 |
| `GITHUB_TOKEN` | 凭据仅发往 GitHub 官方 HTTPS 域。跨源重定向会移除认证头。 |

</details>

## 性能基准

### 结果一致的查询对照

合成 Go 项目的归档实测，单位为**毫秒（P50 / P95）**。每行只比较结果一致的样本。首查在索引就绪后执行，复查在预热后执行，编辑后查询使用未保存内容。

| 查询 | 场景 | 每端样本数 | rs-gopls | GoLand |
| --- | --- | ---: | ---: | ---: |
| 补全 | 首查 | 58 | **1.2855 / 4.6605** | 78.7436 / 139.6909 |
| 补全 | 复查 | 1,740 | **0.5360 / 2.6349** | 31.3772 / 95.6739 |
| 补全 | 编辑后 | 58 | **0.6852 / 2.4879** | 32.4451 / 106.7794 |
| 工作区符号 | 首查 | 27 | **0.0946 / 0.1398** | 79.1728 / 152.3131 |
| 工作区符号 | 复查 | 810 | **0.0903 / 0.1543** | 60.5495 / 125.1907 |
| 工作区符号 | 编辑后 | 27 | **0.4729 / 0.8037** | 74.4624 / 133.5104 |
| 实现 / 超类型跳转 | 首查 | 6 | 0.7198 / 973.9047 | 10.6565 / 665.7074 |
| 实现 / 超类型跳转 | 复查 | 180 | **0.2069 / 0.3177** | 3.5610 / 7.5607 |
| 实现 / 超类型跳转 | 编辑后 | 6 | **0.2596 / 0.4091** | 7.6169 / 21.1977 |
| 调用与类型层级 | 首查 | 12 | **1.6411 / 70.6945** | 2.2250 / 225.4815 |
| 调用与类型层级 | 复查 | 360 | 0.2987 / 0.6628 | 0.2310 / 53.5711 |
| 调用与类型层级 | 编辑后 | 360 | 4.9546 / 9.4070 | 2.7195 / 76.5874 |

成对计时覆盖补全 58/126 项、工作区符号搜索 27/36 项、实现跳转计时归档中的 6 项，以及层级 12/20 项。基线另行记录已知差异。归档环境为 Windows x64、GoLand 2026.3.0.1 和 Go 1.27.4，实现跳转使用 Go 1.27.0。GoLand 计入 IDE 操作与结果收集，rs-gopls 统计 stdio 往返。 [补全](docs/goland-completion-baseline.md#共同样本延迟) · [工作区符号](docs/goland-symbols-baseline.md#索引就绪后的延迟) · [实现跳转基线](docs/goland-implementation-baseline.md)及[计时归档](tools/fixtures/rename/goland-implementation-timings.json) · [层级](docs/goland-hierarchy-baseline.md#同-sdk-层级计时)

### 服务端编辑请求与启动

发布版在 Windows x64、Go 1.26.3 环境下的 stdio 延迟，单位为**毫秒（P50 / P95）**。 [诊断](docs/goland-diagnostics-baseline.md#性能实测发布版) · [格式化与代码操作](docs/goland-actions-baseline.md#性能实测发布版)

| 查询 | 样本数（首查 / 复查 / 编辑后） | 首查 | 复查 | 编辑后 |
| --- | ---: | ---: | ---: | ---: |
| 拉取诊断 | 11 / 330 / 330 | 0.3256 / 26.8146 | 0.1588 / 0.2048 | 0.4134 / 0.9804 |
| 文档格式化 | 2 / 60 / 60 | 27.0987 / 127.6176 | 25.8410 / 29.0452 | 24.8124 / 27.8888 |
| 整理导入 | 2 / 60 / 60 | 2.7014 / 37.2133 | 0.1972 / 0.2480 | 0.5032 / 0.6109 |
| 快速修复 | 5 / 150 / 150 | 0.4956 / 1.1497 | 0.3924 / 0.4956 | 0.7895 / 1.0168 |

另一组独立层级实验使用 Go 1.24.3、120 包图，采样 30 次。从进程启动到就绪探针为 **448.7054 / 493.2175 ms**，就绪后首次展开 `Reader` 子类型为 **29.6240 / 35.3380 ms**，较早期 rs-gopls 构建提速 **31.82× / 27.79×**。进程树采样峰值工作集为 **46.47 MiB**。 [启动与子类型实验](docs/goland-hierarchy-baseline.md#reader-子类型独立进程首查)

### 结果校验

| 套件 | 校验结果 |
| --- | --- |
| [定义](docs/goland-definition-baseline.md) | 124/124 个声明落点符合预期。 |
| [类型定义](docs/goland-type-definition-baseline.md) | 24/24 个落点与 GoLand 归档一致。 |
| [引用](docs/goland-references-baseline.md) | 5/5 项工作区回归通过。 |
| [实现跳转](docs/goland-implementation-baseline.md) | 29/29 项与归档结果集一致，共 95 个目标。 |
| [悬停与签名帮助](docs/goland-hover-signature-baseline.md) | 14 项悬停与 19 项签名检查通过。 |
| [诊断](docs/goland-diagnostics-baseline.md) | 11/11 项夹具检查通过，57 个正常标准库文件均无诊断。 |
| [重命名](docs/goland-rename-baseline.md) | 9 组编辑通过逐字节核对和 Go 测试，3 个冲突用例被拒绝。 |
| [编辑器能力](docs/goland-editor-baseline.md) | 85/85 项语义标记、文档高亮、内联提示和折叠检查通过。 |

<details>
<summary>本地复现</summary>

从仓库根目录运行，需 Python 3.10 或更新版本。构建后，将 `$server` 指向 Cargo 配置产物目录中的 Rust 发布版可执行文件。使用归档记录的 Go SDK 时，层级重放才会配对归档数据。 [测量口径](docs/PLANS.md#导航性能对照)

```sh
cargo build -p rs-gopls --release --locked
python -B tools/compare_definitions.py "$server" --iterations 60
python -B tools/compare_hierarchy.py "$server" --workspace tools/fixtures/hierarchy --fixture tools/fixtures/hierarchy/goland-hierarchy.json
python -B tools/compare_diagnostics.py "$server"
```

</details>

## IDE 配置

将 `<RS_GOPLS_EXECUTABLE>` 替换为可执行文件路径。Windows 上需包含 `.exe`，JSON 路径可用正斜杠或转义后的反斜杠。

### VS Code

使用官方 Go 扩展，在 VS Code 中加入下列设置，再运行 **Go: Restart Language Server**。Windows 上的 `golang.go` 0.58.0 可能在 Go 输出窗口将版本字段显示为 `undefined/undefined`。可运行 `rs-gopls version` 核对。

```json
{
  "go.alternateTools": { "gopls": "<RS_GOPLS_EXECUTABLE>" }
}
```

### Zed

添加到 `.zed/settings.json`。

```json
{
  "languages": { "Go": { "language_servers": ["gopls"] } },
  "lsp": { "gopls": { "binary": { "path": "<RS_GOPLS_EXECUTABLE>" } } }
}
```

### Neovim

在 Neovim 0.11 或更新版本中使用下列配置，并停用已为 Go 缓冲区启用的其他语言服务器。

```lua
vim.lsp.config('rs_gopls', {
  cmd = { 'rs-gopls' },
  filetypes = { 'go' },
  root_markers = { 'go.work', 'go.mod', '.git' },
})
vim.lsp.enable('rs_gopls')
```

### Helix

添加到 `.helix/languages.toml`。

```toml
[language-server.rs-gopls]
command = "rs-gopls"

[[language]]
name = "go"
language-servers = ["rs-gopls"]
```

**其他客户端。** 通过 stdio 无参启动 `rs-gopls`。工作区根目录可使用 Go 模块、`go.work` 所在目录或 GOPATH 项目。

**日志。** 在服务端启动环境中将 `RS_GOPLS_LOG_FILE` 指向可写路径。设置 `RS_GOPLS_LOG_VERBOSE=1` 可增加日志详情。

**测试包预热。** 默认在后台预热测试包，仅 `0` 关闭。可在启动时设置 `RS_GOPLS_PREWARM_TESTS=0`，也可在 `initializationOptions.env` 或 `workspace/didChangeConfiguration` 的 `settings.env` 中将同名变量设为字符串 `"0"`，传 `"1"` 重新启用。未传此项时沿用当前设置。关闭后可减少后台工作，首次查找引用或访问测试文件可能需要等待加载。单独切换此项不会重载工作区或中断前台查询。

**大文件内存。** 在服务端启动环境中设置 `RS_GOPLS_LARGE_FILE_MEMORY_OPT=1`。默认关闭，只有 `1` 会启用。该选项可减少处理至少 512 KiB 的 Go 文件时的内存占用，例如省略符合条件且主体至少 256 KiB 的标量数组或切片字面量内部的语法节点，适合生成的字节表等数据。
