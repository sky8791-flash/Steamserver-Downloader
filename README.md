<div align="center">
  <img src="https://raw.githubusercontent.com/sky8791-flash/Steamserver-Downloader/main/assets/icon-128.png" width="112" alt="Steamserver Downloader 图标">
  <h1>Steamserver Downloader</h1>
  <p>Windows 绿色便携的 SteamCMD 专用服务器下载工具</p>
  <p>下载、更新、校验 Steam 专用服务器文件，不启动或托管服务器。</p>

  <p>
    <a href="https://github.com/sky8791-flash/Steamserver-Downloader/releases/latest">
      <img src="https://img.shields.io/github/v/release/sky8791-flash/Steamserver-Downloader?display_name=tag" alt="最新版本">
    </a>
    <a href="https://github.com/sky8791-flash/Steamserver-Downloader/actions/workflows/ci.yml">
      <img src="https://github.com/sky8791-flash/Steamserver-Downloader/actions/workflows/ci.yml/badge.svg" alt="CI">
    </a>
    <a href="LICENSE.txt">
      <img src="https://img.shields.io/badge/license-GPL--3.0--only-blue.svg" alt="GPL-3.0-only">
    </a>
    <img src="https://img.shields.io/badge/platform-Windows%20x64-0078D4?logo=windows" alt="Windows x64">
  </p>
</div>

> [!IMPORTANT]
> Steamserver Downloader 只负责下载、更新和校验服务端文件。它不会启动服务端，也不管理防火墙、插件、存档或服务器进程。

## 目录

- [项目简介](#项目简介)
- [下载](#下载)
- [快速开始](#快速开始)
- [功能](#功能)
- [工作方式](#工作方式)
- [中断恢复](#中断恢复)
- [数据与隐私](#数据与隐私)
- [从源码构建](#从源码构建)
- [验证与质量](#验证与质量)
- [项目结构](#项目结构)
- [已知限制](#已知限制)
- [常见问题](#常见问题)
- [许可证](#许可证)

## 项目简介

Steamserver Downloader 是一个面向 Windows x64 的便携桌面应用，使用 Rust 和 Slint 构建。
它在 SteamCMD 之上提供服务端目录、任务队列、进度与日志、暂存安装、中断恢复和程序更新，
让下载与更新专用服务器不再需要反复手工执行 SteamCMD 命令。

主要特点：

- **绿色便携**：无需安装，不向注册表写入应用数据，程序数据默认保存在 EXE 同级 `data/`。
- **可视化下载**：搜索、筛选并选择服务端，查看进度、速度、错误和任务日志。
- **安全切换**：先在暂存目录下载并校验，再切换为正式安装目录。
- **显式恢复**：更新中断后由用户决定应用新版本、回退或清理暂存，程序不会自动猜测。
- **双语界面**：内置简体中文和 English，并支持外部语言包覆盖。

本项目与 Valve 无隶属关系。SteamCMD 由 Valve 提供，不会随本仓库或发布包分发；
程序会在用户选择自动管理 SteamCMD 时从 Valve 官方地址下载。

## 下载

前往 [Releases](https://github.com/sky8791-flash/Steamserver-Downloader/releases/latest) 下载最新版本。

| 发布资产 | 用途 |
| --- | --- |
| `Steamserver-Downloader-<version>-win-x64.zip` | 推荐。完整便携包，包含 EXE、README、许可证、第三方声明和校验文件 |
| `Steamserver-Downloader.exe` | 单独的主程序，适合已有 `data/` 的用户 |
| `SHA256SUMS.txt` | 发布包内 EXE 的 SHA-256 |
| `Steamserver-Downloader-<version>-win-x64.zip.sha256` | ZIP 文件的 SHA-256 |

下载后建议在解压目录中核对发布包 SHA-256：

```powershell
$zip = Get-ChildItem .\Steamserver-Downloader-*-win-x64.zip | Select-Object -First 1
(Get-FileHash $zip.FullName -Algorithm SHA256).Hash.ToLowerInvariant()
Get-Content "$($zip.FullName).sha256"
```

两个输出中的哈希值应完全一致。

## 快速开始

1. 下载并解压 ZIP 到一个可写目录。不要把程序放在需要管理员权限才能写入的位置。
2. 双击 `Steamserver-Downloader.exe`。
3. 首次运行时完成四步向导：
   - 阅读欢迎说明；
   - 选择自动下载或使用已有的 `steamcmd.exe`；
   - 选择默认服务端目录；
   - 确认设置并进入主界面。
4. 在“下载”页搜索游戏名、中文别名、英文名、缩写或 App ID。
5. 选择服务端、安装目录和登录方式，然后点击“开始下载”。目录已知登录方式时会自动切换；
   服务端若为游戏本体，详情区会给出说明。
6. 在“任务”页查看队列、进度、错误和独立任务日志；完成后可用“打开”进入安装目录。

程序支持手动输入 App ID，也允许把未收录的 App ID 添加为自定义条目。
内置精选条目只是离线种子，最终是否可下载、是否允许匿名访问，以 SteamCMD 的实际结果为准。

### 关闭窗口

点击右上角 `×` 时，程序会询问：

- **完全退出程序**：停止程序并退出；
- **隐藏窗口**：下载任务继续运行，可从系统托盘恢复窗口；
- **取消**：留在当前窗口，不执行任何操作。

如果当前桌面环境无法注册托盘图标，程序会回退到任务栏最小化。

## 功能

| 类别 | 能力 |
| --- | --- |
| 服务端目录 | 内置 47 条离线精选服务端；支持中英文名称、缩写和 App ID 搜索；支持全部、精选、收藏和游戏类型筛选；支持自定义条目 |
| 目录源（扩展） | 在设置页添加 `https://` 清单 URL，从社区维护的服务器仓库补充服务端条目；内置一个默认停用的推荐源（本仓库 `catalog/community-servers.json`），由用户决定是否启用；支持添加、刷新、全部刷新、启用/停用、删除和启动时自动检查；拉取失败保留上次成功快照 |
| 版本信息 | 显示公共分支最新 build id、本地已安装 build id 和 Windows 下载体积提示；元数据与版本信息使用本地缓存 |
| 下载队列 | 单任务 FIFO 队列、整体暂停、停止、失败重试、重复 App ID 防护、进度与速度显示、任务错误状态 |
| SteamCMD | 自动下载官方 SteamCMD ZIP，或使用已有 `steamcmd.exe`；支持匿名登录、Steam 账号、Beta 分支和 Steam Guard |
| 安装保护 | 使用暂存目录下载；校验 App ID、安装目录和 ACF 清单；保护用户修改过的配置；切换时保留可恢复的旧版本 |
| 进程管理 | 使用 Windows Job Object 管理 SteamCMD 进程树；停止任务后等待相关进程真正退出，避免残留进程 |
| 中断恢复 | 使用恢复 journal 记录切换阶段；根据磁盘状态提供可执行动作，并明确展示每个动作的后果 |
| 日志与诊断 | 每个任务提供独立日志；应用日志支持滚动、保留策略和敏感信息脱敏；可导出诊断 JSON |
| 桌面体验 | 下载、任务、设置三页布局；中英文切换；窗口尺寸、最大化、上次页面和上次服务端持久化；原生 Windows 托盘 |
| 程序更新 | 支持稳定版和预览版通道；检查 GitHub Release，下载可暂停/继续（HTTP Range 续传）并校验 SHA-256；更新助手支持健康检查和失败回滚 |
| 网络设置 | 可配置 HTTP/HTTPS 代理（留空使用 Windows 系统代理），用于目录源、版本元数据、SteamCMD 下载和程序更新请求，并可在设置页测试连接 |

### 目录源清单格式

目录源是用户自行添加的 JSON 清单，只提供元数据，不执行任何第三方代码。程序只读取
`appId`、`name`、`displayName`、`aliases`、`categories`、`loginHint`、`notes` 字段；
`windowsVerified`、`verifiedAt`、`source`、`custom`、`protectedPaths` 等字段一律忽略，
远程条目统一视为“未验证”。单份清单最多 2000 条、1 MiB，清单内 `appId` 重复或字段非法时整份拒绝。

```json
{
  "schemaVersion": 1,
  "name": "示例社区服务端仓库",
  "entries": [
    {
      "appId": 999001,
      "name": "Example Dedicated Server",
      "displayName": "示例专用服务器",
      "aliases": ["example"],
      "categories": ["射击"],
      "loginHint": "anonymous",
      "notes": "可选说明"
    }
  ]
}
```

冲突优先级：用户自定义条目 > 内置精选 > 远程目录源；远程条目只补充内置精选没有的 App ID，
多个目录源出现同一 App ID 时按源列表顺序先添加者优先。停用源会立即隐藏其条目但保留快照，
重新启用即恢复，无需重新拉取。

首次启动会在“目录源”列表里预置一个**默认停用**的推荐源，指向本仓库维护的
[`catalog/community-servers.json`](https://raw.githubusercontent.com/sky8791-flash/Steamserver-Downloader/main/catalog/community-servers.json)。
是否启用由用户决定：启用时才会拉取；删除后不会再被加回。同一 URL 不能重复添加。

该清单由 `.github/workflows/catalog-manifest.yml` 每天自动重建并提交：
`catalog/curated-servers.json` 的人工精选条目 + `WindowsGSM/SteamAppInfo` 的
`apps.json`（丢弃名称含 Beta / Test 的服务端）+ `LinuxGSM` 的
`lgsm/config-default/config-lgsm/*/_default.cfg`（`appid` / `gamename`），并剔除与内置
47 条重复的 App ID。生成脚本是 `scripts/update-catalog-manifest.py`，也可在 Actions
页手动触发 `catalog-manifest`。

## 工作方式

一次下载任务会依次经过以下阶段：

1. **选择服务端**：从内置目录选择，或手动输入 App ID。
2. **创建任务**：检查安装路径和重复任务，将任务加入持久化队列。
3. **运行 SteamCMD**：通过受控脚本启动 SteamCMD，密码、Steam Guard 和 Beta 密码只经标准输入传递。
4. **解析输出**：增量处理 stdout/stderr，识别进度、速度、状态、错误和登录提示。
5. **校验暂存结果**：检查 SteamCMD 写出的 manifest、App ID、安装目录和文件状态。
6. **发布安装**：保护用户配置，将旧版本移至 `.previous`，再把暂存目录切换为正式目录。
7. **收尾**：更新任务状态、清理暂存文件和恢复 journal，保留任务日志供排查。

程序不会因为目录中存在旧版本就自动覆盖它。更新前会先准备暂存目录，
只有通过校验后才进入切换阶段；切换中断时则进入显式恢复流程。

## 中断恢复

如果程序在切换安装目录时中断，任务会显示“需要恢复处理”。
点击“处理…”后，程序会根据磁盘上的实际状态提供以下动作：

| 动作 | 结果 |
| --- | --- |
| 应用新版本 | 新版本成为正式目录；从旧版本复制用户修改过的配置，然后删除旧版本。执行后无法回退 |
| 回退到更新前 | 当前目录先移到暂存区，更新前的版本恢复为正式目录；新文件保留，可稍后重新下载 |
| 清理暂存 | 删除未完成的暂存目录，已安装版本保持不变；任务记录保留，可重试或删除 |

程序会标记推荐项，但不会替用户执行。无法在当前磁盘状态下完成的动作会被禁用，
鼠标悬停时会显示该动作的具体后果；选择“取消”不会修改任何文件。

## 数据与隐私

程序数据使用便携式 `data/` 目录，不向注册表写入：

```text
data/
├─ settings.json          设置、收藏、窗口与界面状态
├─ tasks.json             任务队列与恢复状态
├─ credentials.bin        可选，Windows DPAPI 加密凭据
├─ catalog/               服务端目录（内置精选、远程条目、自定义条目、目录源）与元数据缓存
├─ locales/               外部语言包
├─ logs/                  应用日志与任务日志
├─ servers/               默认服务端目录与暂存区
├─ steamcmd/              自动管理的 SteamCMD
├─ updates/               已下载的更新资产
└─ updater/               更新助手会话与状态
```

- 账号和密码默认不保存。
- 用户主动选择保存时，凭据使用 Windows DPAPI 加密，并绑定当前 Windows 用户。
- 密码、Steam Guard 和 Beta 密码不会写入任务文件；传递时只经 SteamCMD 标准输入。
- 日志在写盘前进行敏感信息脱敏，但分享日志或诊断文件前仍应人工检查。
- 设置、任务和目录元数据会持久化到 `data/`；默认服务端目录可由用户改到其他位置。
- 程序更新只替换 EXE，不覆盖 `data/` 和已安装的服务端文件。

## 从源码构建

### 环境要求

- Windows x64
- Rust 1.85 或更高版本，并安装 `rustfmt` 和 `clippy`
- Visual Studio 2022/2026 C++ Build Tools 与 Windows SDK
- Git，用于克隆仓库
- Node.js 18 或更高版本，仅在使用仓库提供的 Windows 构建包装脚本时需要

### 标准 Cargo 构建

在网络和本机工具链正常的环境中，可以直接使用 Cargo：

```powershell
git clone https://github.com/sky8791-flash/Steamserver-Downloader.git
Set-Location .\Steamserver-Downloader

cargo test --locked
cargo build --locked --release
```

Release 可执行文件输出到：

```text
target\release\steamserver-downloader.exe
```

### Windows 构建脚本

仓库还提供 `build.ps1`，用于加载 Visual Studio amd64 开发环境、设置仓库本地
`CARGO_HOME` 与临时目录，并关闭可能触发本机 `cl.exe D8050` 的原生调试信息：

```powershell
.\build.ps1 -Test
.\build.ps1 -Mode release
```

`scripts\bootstrap-dependencies.ps1` 和 `scripts\crates-proxy.mjs` 是为维护者当前
Windows 网络环境准备的依赖引导工具，不应视为所有开发环境的必需步骤。

### 生成发布包

先完成 Release 构建，再运行：

```powershell
.\scripts\package-release.ps1
```

脚本会生成：

- `dist\Steamserver-Downloader-<version>-win-x64.zip`
- `dist\Steamserver-Downloader-<version>-win-x64.zip.sha256`
- `dist\Steamserver-Downloader.exe`

ZIP 内包含主程序、README、GPLv3 许可证、第三方声明和 `SHA256SUMS.txt`。

### 收尾清理

发布打包完成后运行：

```powershell
.\scripts\clean.ps1
```

脚本执行 `cargo clean` 删除 `target\` 下的构建中间产物，并清理 `%TEMP%\steamserver-downloader-probe`
里的探针遗留目录和 `scripts\__pycache__`。`cargo clean` 会一并删除 `target\release`，
所以它必须放在 `package-release.ps1` 之后，不要提前跑。

真实下载探针（`examples\download_probe.rs`）默认把下载内容放在
`%TEMP%\steamserver-downloader-probe\app-<app-id>`，进程退出时自动删除本次创建的目录；
需要保留现场排查时设置 `DOWNLOAD_PROBE_KEEP=1`。

## 验证与质量

提交改动前建议运行：

```powershell
cargo fmt --all -- --check
cargo clippy --locked --all-targets -- -D warnings
cargo test --locked
cargo build --locked --release
```

GitHub Actions 会在 Windows 上自动执行：

1. `cargo fmt --all -- --check`
2. `cargo clippy --locked --all-targets -- -D warnings`
3. `cargo test --locked`
4. `cargo build --locked --release`
5. `scripts/package-release.ps1`
6. 上传 ZIP 与 SHA-256 构建产物

已实测的记录包括匿名下载与停止进程树、Release ZIP 首启、恢复面板取消不改盘、1 万行日志交互、
真实 GitHub Release 升级两次（含 EXE 替换、ready 健康检查、配置与收藏保留）以及健康检查
失败回滚；2026-12-17 还实测了更新检查/下载/暂停/续传与代理测试弹窗。账号登录与 Steam Guard、
私有 Beta、干净 Windows 运行库、普通桌面会话的托盘菜单、中文输入法，以及更新时配置冲突与
异常退出后的恢复仍需进一步真机验收。

需要驱动真实窗口时，可以用 `scripts/slint-probe.ps1` 启动 `target/` 下的临时副本，
按客户端坐标发送 hover/click 并截图：

```powershell
pwsh -File scripts/slint-probe.ps1 `
  -ExePath .\target\ui-check\steamserver-downloader.exe `
  -Hover 220,180 -Click -ShotPath .\target\ui-check\hover.png
```

脚本只清理本次启动（或它交接到的）进程，不会按映像名结束其他实例；但如果已有同名实例在运行，
查找窗口时仍可能选中它，所以请对 `target/` 下的独立副本运行。它依赖交互式桌面，
`CopyFromScreen` 只能截取屏幕可见区域，因此不适合 CI；也不要把 `-ExePath` 指向正在使用的
`data/` 目录。

## 项目结构

```text
Steamserver-Downloader/
├─ src/
│  ├─ main.rs            单实例、更新助手 CLI 分发与启动入口
│  ├─ lib.rs             模块导出与版本常量
│  ├─ app.rs             Slint 事件桥、命令处理与应用装配
│  ├─ app_worker.rs      排队任务的后台执行
│  ├─ catalog.rs         服务端目录、搜索、筛选、目录源与元数据缓存
│  ├─ catalog_source.rs  目录源 HTTPS 拉取
│  ├─ config.rs          设置、便携路径与持久化
│  ├─ tasks.rs           任务状态机与队列
│  ├─ steamcmd.rs        SteamCMD 下载、脚本与输出事件
│  ├─ steamapi.rs        公共 App 信息与下载体积解析
│  ├─ process.rs         Windows 进程树、Job Object 与输出解析
│  ├─ installer.rs       暂存安装、校验、切换与恢复
│  ├─ credentials.rs     Windows DPAPI 凭据
│  ├─ updater.rs         GitHub Release 更新与回滚
│  ├─ diagnostics.rs     诊断信息收集与导出
│  ├─ logging.rs         日志滚动、保留与脱敏
│  ├─ i18n.rs            中英文与外部语言包
│  ├─ fsutil.rs          崩溃安全的原子替换
│  ├─ shell.rs           Windows 文件与目录对话框
│  └─ tray.rs            原生 Windows 托盘
├─ ui/main.slint          界面与交互布局
├─ examples/              下载、更新、恢复、shell 与布局探针
├─ scripts/               依赖引导、发布打包、收尾清理、签名、目录源生成、图标与窗口探针脚本
├─ assets/                应用图标与预览资源
├─ build.ps1              Windows 构建与测试入口
├─ Cargo.toml             Rust 工程配置
└─ THIRD-PARTY-NOTICES.md 第三方组件与许可说明
```

## 已知限制

- 仅面向 Windows x64；当前没有 Linux、macOS 或 ARM 版本。
- 不启动或托管服务端，不管理端口、防火墙、插件、模组、存档和游戏配置。
- 内置目录是手工维护的离线种子，不保证条目永久有效或始终允许匿名下载。
- Windows 下载体积来自公共元数据，可能是范围或估算值，实际大小以 SteamCMD 下载结果为准。
- SteamCMD 账号登录、Steam Guard 和私有 Beta 已实现，但仍缺少完整的真机交互验收。
- 自动更新已验证查询、下载、校验、EXE 替换、健康检查与失败回滚；更新时遇到受保护文件内容不同、异常退出后的恢复仍需真实样本验证。
- 当前 EXE 依赖 Windows 运行库；在没有开发工具的干净 Windows 环境中是否可直接运行仍需验证。

## 常见问题

### 为什么不需要安装？

程序、设置和默认数据都保存在 EXE 所在目录。复制整个目录即可迁移其中保存的普通数据；
使用 DPAPI 保存的凭据绑定当前 Windows 用户，迁移到其他用户或设备后需要重新输入。

### 为什么不直接覆盖旧版本？

直接覆盖会中断正在使用的服务端，也难以处理用户修改过的配置。
程序先在暂存目录完成下载与校验，再切换目录；中断时保留恢复 journal 和旧版本供用户选择。

### 为什么匿名下载会失败？

是否允许匿名下载由 Valve 和具体 App 决定。内置目录只提供 App ID 与名称，
不代表当前一定可以匿名获取。SteamCMD 以 `No subscription` 拒绝时，任务行会提示把
登录方式切换为“Steam 账号”后新建任务；其余失败请查看任务日志和 SteamCMD 输出。

### 会不会自动保存 Steam 密码？

不会。凭据默认不保存，只有用户主动开启保存后才使用 Windows DPAPI 加密，
并且加密数据只允许当前 Windows 用户解密。

## 许可证

Steamserver Downloader 使用 [GPL-3.0-only](LICENSE.txt) 许可证。
运行时和构建依赖保留各自许可证，详见 [THIRD-PARTY-NOTICES.md](THIRD-PARTY-NOTICES.md)。

SteamCMD 是 Valve 的独立软件，不包含在本仓库或发布包中。
