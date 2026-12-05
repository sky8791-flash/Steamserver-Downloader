# Steamserver-Downloader

Windows 绿色便携的 SteamCMD 服务端下载工具。Rust + Slint，GPL-3.0-only。

源码仓库：<https://github.com/sky8791-flash/Steamserver-Downloader>

<p align="center">
  <img src="assets/icon-128.png" width="96" alt="Steamserver-Downloader 图标">
</p>

内部设计、实施状态和修复记录见 [docs/README.md](docs/README.md)；该目录仅保留在本机，
不随发布 ZIP 分发。

## 已实现

- 便携 `data/` 目录、原子设置/任务持久化、损坏文件隔离与恢复。
- 47 条离线精选服务端（App ID 与官方名称逐条核对）、中英文名称/缩写/App ID 搜索、手动 App ID、
  自定义条目、7 天元数据缓存、公共分支 build id 版本列与 6 小时版本缓存。
- 目录支持“全部 / 精选 / 收藏”筛选，列表右侧星标即时收藏并持久化。
- 单任务队列、整体暂停、重复 App ID 防护、停止与失败重试、启动时中断恢复。
- 首次运行四步向导（欢迎 / SteamCMD 来源 / 服务端目录 / 完成），单实例启动并聚焦已有窗口。
- 官方 SteamCMD ZIP 自动下载/解压、手动 `steamcmd.exe` 模式、更新检查。
- 目录/文件使用系统对话框选择；「打开」经 `ShellExecuteEx` 交给已运行的 shell，
  不再拉起 `explorer.exe`（旧实现的 `0xc0000142` 模态框由此而来）。
- 设置改动即时生效并落盘（无「保存设置」按钮）；窗口可自由缩放/最大化，布局跟随。
- 匿名与账号登录、Beta 分支、Steam Guard，密码/Guard 仅经 stdin 传递。
- stdout/stderr 增量解析（CR/LF/CRLF、跨包 UTF-8）、结构化进度、20 MiB 滚动日志与脱敏。
- Windows Job Object 进程树管理、真实退出码、bootstrap exit 7 后继进程快照与整树等待。
- 暂存安装、ACF 清单校验、`.previous` 保留、配置冲突保护（`.downloader-new`）、恢复 journal。
- 中断安装在任务页提供“完成切换 / 恢复旧版 / 清理暂存”三个明确动作，不自动猜测。
- DPAPI 当前用户凭据保存（默认不保存）、中英文与外部语言包、诊断 JSON 导出。
- 网络代理可分别用于版本元数据、SteamCMD 下载和程序更新；更新通道支持稳定版 / 预览版，
  设置页可直接测试代理，下载期间显示检查、下载、校验状态与字节进度。
- 原生 Windows 托盘提供“显示主窗口 / 退出”；受限桌面宿主无法注册托盘时自动回退到任务栏最小化。
- 更新资产就绪后按钮切换为“退出并安装更新”；有任务运行时提供“等待当前任务 / 停止全部并更新 / 取消”。
- GitHub Release 查询、流式 SHA-256 校验、同一 EXE 启动的独立 helper 进程、ready 标记健康检查与回滚。
- 记住窗口尺寸/最大化、上次页面和上次服务端；应用日志按 30 天保留并滚动。
- 每个任务可直接打开独立日志；全局日志用于应用诊断。
- 纸白墨色安静控制台界面（下载 / 任务 / 设置三页 + 常驻状态日志带）。

## 构建

前置：Rust 1.85+、Visual Studio 2022/2026 C++ Build Tools、Node.js 18+、Git for Windows。

```powershell
# 首次：生成锁文件并下载依赖（经本地 HTTP 桥接，绕过本机 schannel 故障）
.\scripts\bootstrap-dependencies.ps1

# 测试与构建
.\build.ps1 -Test
.\build.ps1 -Mode release

# 生成发布 ZIP + SHA-256
.\scripts\package-release.ps1
```

输出：`target/release/steamserver-downloader.exe`（单文件，约 17 MB）。程序数据写入 EXE 同级 `data/`，不写注册表。
发布脚本输出 `dist/Steamserver-Downloader-<version>-win-x64.zip` 与对应 `.sha256` 文件，
同时刷新 `dist/Steamserver-Downloader.exe`；包内包含 EXE、README、GPLv3 文本和第三方许可说明。

`.github/workflows/ci.yml` 在 Windows 上执行格式检查、Clippy、全量测试、Release 构建和发布包生成。

### 本机环境说明

Cargo 自带的 libcurl 使用 Windows schannel，在本机无法获取 TLS 凭证（`SEC_E_NO_CREDENTIALS`）。
`scripts/crates-proxy.mjs` 用 Node 的 OpenSSL 在 `127.0.0.1:8765` 做纯 HTTP → crates.io 的桥接，
`.cargo-home/config.toml` 把 crates-io 指向该桥接；依赖下载完成后即可离线构建。
`build.ps1` 另外设置 `CARGO_PROFILE_*_DEBUG=0`：`cl.exe` 会拒绝 ring 的超长 `/Z7` 调试记录。

## 验证状态

```text
cargo check --all-targets   → 0 error, 0 warning
cargo clippy --all-targets -- -D warnings → 通过
cargo test --lib            → 154 passed, 0 failed
cargo build --release       → target/release/steamserver-downloader.exe
actionlint 1.7.12            → 通过
GUI 启动冒烟                → 进程存活，按文档创建 data/{catalog,locales,logs,servers,steamcmd,updates,updater}
版本扫描冒烟                → 47 条精选条目全部取到 public build id 并落盘 catalog.json
首启 / 英文界面             → 隔离 data 目录实测，四步向导与中英文主界面渲染正常
收藏筛选                    → App 740 收藏后“收藏”页仅显示该条目并保持星标
单实例 / 关闭行为           → 第二次启动退出码 0 且窗口数保持 1；关闭后 visible=true、minimized=true
启动 / 空闲资源             → 3 次实测 633 ms / 45 ms / 47 ms；峰值 Working Set 29.5 MiB
匿名下载探针                → 2026-12-05 实测 App 90（Half-Life Dedicated Server）完整下载约 906 MB、校验、提交并发布；manifest `StateFlags=4`
停止进程树                  → 探针触发 stop 后 SteamCMD/探针进程均为 0，暂存目录与空 journal 清理完成
Release ZIP 冒烟            → 解压后首启正常；关闭后进程存活，visible=true、minimized=true
更新下载集成测试            → 本地 fixture 与真实 GitHub Release `v0.1.0` 均通过查询、流式下载与 SHA-256 校验
```

尚未在真机验收的项目包括：SteamCMD 账号登录与 Steam Guard、私有 Beta 分支、干净 Windows
运行库、Windows 平台中文输入与窗口行为、更新助手完整链路和性能目标。匿名真实下载已完成
App 90 的下载、校验、提交与发布实测。

自动更新指向 `sky8791-flash/Steamserver-Downloader`。真实 `v0.1.0` Release 的查询、API asset
下载和 SHA-256 校验已联调；替换 EXE、健康检查与失败回滚仍需在后续版本发布时做升级实测。

## 运行边界

程序只下载、更新和校验服务端文件，不启动服务端，不管理防火墙、插件或存档。

内置精选条目是离线种子，不代表 Valve 当前始终允许匿名下载；实际结果以 SteamCMD 输出和本地安装状态为准。

## 目录

- `src/config.rs`、`catalog.rs`、`tasks.rs`、`i18n.rs`、`logging.rs`：核心模型，不依赖 Slint。
- `src/steamcmd.rs`、`process.rs`、`installer.rs`：下载后端与进程/安装管理。
- `src/credentials.rs`、`updater.rs`、`diagnostics.rs`：平台能力。
- `src/app.rs`：Slint 事件桥与应用装配；`src/tray.rs`：原生 Windows 托盘窗口与菜单。
- `examples/download_probe.rs`：复用正式安装链路的匿名 SteamCMD 下载探针。
- `examples/update_probe.rs`：复用正式更新器查询、下载并校验真实 GitHub Release。
- `examples/recover_probe.rs`：对真实中断任务执行与应用相同的恢复动作，便于清理探针产物。
- `ui/main.slint`：界面与交互布局。
- `assets/`：应用图标（`app.ico` 由 `build.rs` 编入 EXE，另附 SVG 与各尺寸 PNG）。
- `scripts/make-icon.py`：图标生成脚本，改设计后重跑即可。
