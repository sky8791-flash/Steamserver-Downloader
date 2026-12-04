# 修复计划与执行记录（2026-12-04）

## 第四轮（2026-12-05 收尾审计）：「退出并安装更新」的 helper 提前超时

### 根因

更新资产完成校验后，GUI 立即启动 helper；helper 只等待主进程退出 30 秒。用户继续使用应用或等待下载任务时，helper 会先把会话标成失败，按钮随后无法可靠安装更新。

### 改动

- `UpdateReady` 只保存已验证的会话，不启动 helper。
- 无活动任务时，用户点击「退出并安装更新」才启动 helper 并退出。
- 有活动任务时显示三项选择：等待当前任务、停止全部并更新、取消。
- 等待与停止都会暂停队列；活动任务结束并产生终态事件后，自动启动 helper。
- 新增 `PrepareUpdate` 命令与回归测试，验证队列暂停、待安装标记和停止开关。
- 若活动任务恰在确认框打开期间结束，`PrepareUpdate` 会发出内部安装事件，不会让待安装状态悬空。

### 后续

发布前仍需在真实 GitHub Release 上跑一次「下载 → 退出 → 替换 → ready → 回滚」端到端链路；更新器现已指向 `sky8791-flash/Steamserver-Downloader`。

## 第三轮（20:11 反馈）：「查看日志」打不开，提示 `os error 5`

### 现象

点底栏「查看日志」，提示行显示：

```
打开失败：系统外壳拒绝了打开请求（拒绝访问。 (os error 5)）
```

`data/logs/app.log` 同时记下 8 条同样的 `WARN … shell open refused path=…\data\logs`，
路径存在、可读、无 ACL 问题。

### 根因：进程被装进了低完整性（Low IL）+ Job 的受限容器

`ShellExecuteEx("open", 目录)` 并不是「自己打开目录」，而是把请求交给**已经在运行的
explorer**（DDE / IShellWindows COM）。这条链路要求调用方与 shell 处在同一会话、同一
用户、且完整性级别不低于 shell。窗口消息无法从 Low IL 发往 Medium IL 的窗口，于是
Win32 直接返回 `ERROR_ACCESS_DENIED (5)`。

同一台机器、同一路径、同一组标志，实测对照（`examples/shell_probe.exe`）：

| 宿主 | 进程上下文 | `open_folder` 结果 |
| --- | --- | --- |
| 交互式会话（资源管理器/终端双击启动） | `session=1 in_job=false integrity=medium shell_window=yes` | `Ok(())` |
| 由受限宿主拉起的构建产物 | `session=1 in_job=true integrity=low shell_window=yes` | `Err(… os error 5 …)` |

同一容器还有第二个指纹：它**不能在 `%TEMP%` 建目录**（同样是 `os error 5`），把 `TMP`
指到工作区后 134 个单测全部通过 —— 说明被限制的是整个进程，不是某一条路径。

因此这次失败与「日志路径」无关，与「谁启动了它」有关。两条侧面证据：

- 报错时的日志写在 `target\release\data\logs\app.log`，说明跑的是 `target\release`
  构建（由受限宿主拉起的那个实例），而不是 `dist\Steamserver-Downloader.exe`；
- `dist\data\logs\app.log` 至今仍是 17:48 的旧文件，说明没有人双击过 `dist` 里的 EXE。

### 设计缺陷（为什么一个环境问题会变成「按钮坏了」）

1. 按钮打开的是**目录**，除了 shell 没有任何备用路径；
2. 错误文案不带上下文，`os error 5` 无法区分「路径错 / ACL 错 / 宿主受限」；
3. 日志本身是可读文件，程序明明有能力自己把它打开。

### 改动

| 位置 | 改动 |
| --- | --- |
| `src/shell.rs` | 新增 `context()`：`session / in_job / integrity / shell_window` 四项，`Display` 成一行；`ShellExecuteEx` 失败文案带上它：`系统外壳拒绝了打开请求（拒绝访问。 (os error 5)）[session=1 in_job=true integrity=low shell_window=yes]` |
| `src/shell.rs` | `open_file` 在 shell 拒绝后回退 `CreateProcess("notepad.exe", 文件)`——完全不碰 shell，低完整性容器里也能打开日志 |
| `src/shell.rs` | 新增 `copy_text()`：把路径写进剪贴板（Win32 剪贴板，无新依赖） |
| `src/app.rs` | 「查看日志」改为 `open_logs()`：先开 `app.log` → 再开目录 → 都失败才提示，并把失败路径复制进剪贴板、写进提示行 |
| `src/app.rs` | 统一的 `report_open_failure()`：失败提示包含错误、上下文决定的建议动作与完整路径 |
| `examples/shell_probe.rs` | 新增 `open-file`、`context` 两个模式，用于区分「路径问题」和「宿主问题」 |
| `Cargo.toml` | `windows-sys` 增加 `Win32_System_DataExchange`、`Win32_System_Memory`、`Win32_System_RemoteDesktop` |

### 验证

```text
cargo check --offline --release --all-targets   → 通过（仅 examples/layout_probe.rs 的既有 Slint edition 警告）
cargo test  --offline --release --lib           → 134 passed, 0 failed（新增 shell::context 用例）
cargo build --offline --release                 → target/release/steamserver-downloader.exe
```

在**同一个受限容器**里（`in_job=true integrity=low`）：

```text
$ target\release\examples\shell_probe.exe context
context = session=1 in_job=true integrity=low shell_window=yes

$ target\release\examples\shell_probe.exe open <…>\data\logs
open_folder(...) = Err(系统外壳拒绝了打开请求（拒绝访问。 (os error 5)）[session=1 in_job=true integrity=low shell_window=yes])

$ target\release\examples\shell_probe.exe open-file <…>\data\logs\app.log
open_file(...) = Ok(())          # 回退 notepad，日志窗口正常出现
```

结论：目录打开在该容器里仍然必然失败（这是 Windows 的规则，不是缺陷），但「查看日志」
不再依赖它 —— 日志文件现在在任何上下文里都能打开。

## 第二轮（18:40 起）反馈与改动

| 反馈 | 处理 |
| --- | --- |
| 左右不能拖动窗口；放大后界面分布不匹配 | 根因是 `Window` 下的布局与容器互相推导尺寸（Slint 直接报 `binding loop`），布局退回「首选宽度」850px，窗口放大后右侧整块留白。改为：`Rectangle` 铺满窗口 → 主列 `Rectangle` 明确承担宽度 → 每个页面是带 `x/y/width/height` 的 `Rectangle`，布局在其内部铺开；下载页右栏宽度由 `page-download.width` 推导。现在拖动/最大化后布局跟随（1500×900 与 1100×760 均已截图核对）。 |
| 搜索要中英文都能命中同一服务端 | `CatalogEntry` 新增 `aliases`，`search_terms()` 汇总「英文全名 / 去掉 Dedicated Server 的简称 / 中文名 / 去掉“专用服务器”的中文名 / 别名」；匹配时忽略大小写与空格。`Palworld`/`幻兽帕鲁`/`帕鲁`/`pal`/`2394010`、`cs2`/`反恐精英`/`740`、`rust`/`腐蚀` 等都有单测覆盖。 |
| 打开日志访问失败 | 与第一轮同源：旧 `explorer.exe` 裸启动。现在「打开日志目录」也是 `shell::open_folder`，失败只写提示行；本轮在非受限会话实测 `ShellExecuteEx` 调用成功、日志无 `shell open refused`。 |
| 修改设置应即时生效，不需要「保存设置」 | 新增 `settings-changed` 回调，来源下拉、路径输入（回车）、三个复选框、语言下拉都即时提交：先写 `settings.json`，再写凭据；**两者解耦**——凭据失败不会再让设置悄悄丢掉（这正是“勾了保存用户名却没生效”的原因）。「保存设置」按钮已删除。 |
| 右上角不需要「退出」 | 已移除该按钮（窗口关闭按钮仍是最小化到任务栏）。 |

## 第一轮：0xc0000142 与版本列

本轮处理三个问题：

1. 「打开所在目录」「打开」「选择…」等按钮弹出 `explorer.exe - Application Error
   (0xc0000142)`。
2. 「服务器安装目录选择」不是选择器，而是打开资源管理器，且同样报错。
3. 默认精选列表条目少、且看不到服务端版本信息。

下面按「现象 → 根因 → 改动 → 验证」记录，最后是已知限制。

---

## 1. 现象与根因

### 1.1 现象

点击任意与目录相关的按钮，前台弹出模态框：

```
explorer.exe - Application Error
应用程序无法正常启动(0xc0000142)。请单击 确定 关闭应用程序。
```

### 1.2 根因

旧实现只有一行：

```rust
// src/app.rs（修复前）
fn open_path(path: &std::path::Path) {
    #[cfg(windows)]
    let _ = std::process::Command::new("explorer.exe").arg(path).spawn();
}
```

`Command::spawn` 走的是裸 `CreateProcess`。这样启动的 `explorer.exe` 必须自己把整套
shell 栈初始化起来；一旦初始化失败，Windows 就以 `STATUS_DLL_INIT_FAILED`
（`0xC0000142`）弹模态错误框，而调用方拿不到任何错误码——只能看着一个和本程序毫无
关联的 `explorer.exe` 错误框。所以每一个「打开/选择」按钮看起来都坏了。

同一台机器上实测复现（同一会话）：

| 调用方式 | 结果 |
| --- | --- |
| `[Diagnostics.Process]::Start(explorer.exe, dir)`, `UseShellExecute=$false` | 进程退出码 `-1073741502` = `0xC0000142` |
| `[Diagnostics.Process]::Start(explorer.exe, dir)`, `UseShellExecute=$true`（ShellExecuteEx） | 启动成功 |
| `ShellExecuteExW("open", dir)`，`SHOpenFolderAndSelectItems` | 返回 `FALSE`，`GetLastError()=5`（拒绝访问），**没有**模态错误框 |

结论：问题不在 SteamCMD 或安装逻辑，而在「用 `CreateProcess` 拉起 shell」这一手段本身。
正确做法是交给已经在运行的 shell：`ShellExecuteEx` 或 `SHOpenFolderAndSelectItems`；
失败时把错误码显示在程序自己的提示行里。

> 本次复现使用的宿主进程处于受限令牌/作业对象下，因此 `ShellExecuteEx` 本身返回
> `ERROR_ACCESS_DENIED`（5）。这只影响「在这类受限宿主里启动的实例」：正常桌面双击
> 启动时 `ShellExecuteEx` 是标准且可用的路径。修复后无论哪种环境都不会再弹
> `0xc0000142`，受限环境只是把 `拒绝访问。 (os error 5)` 写进提示行。

---

## 2. 改动

### 2.1 新增 `src/shell.rs`：只走 shell，不再 spawn `explorer.exe`

| 能力 | 实现 |
| --- | --- |
| 打开目录 | `ShellExecuteExW("open", path)`，`SEE_MASK_FLAG_NO_UI` 禁止 shell 自己弹框 |
| 打开文件 | 同上，默认处理器 |
| 定位文件（在文件夹中选中） | `ILCreateFromPathW` + `SHOpenFolderAndSelectItems`，失败回退打开父目录 |
| 选择目录 | `IFileOpenDialog`（`FOS_PICKFOLDERS`），失败回退 `SHBrowseForFolderW` |
| 选择文件 | `IFileOpenDialog`（`FOS_FILEMUSTEXIST`） |

要点：

- 对话框跑在独立的 STA 线程（`CoInitializeEx(APARTMENTTHREADED)`），因为它内部是嵌套
  消息循环；放在 UI 线程会把窗口冻住。
- `windows-sys` 不投影 COM 接口，`IFileOpenDialog` 的 vtable 按下标手写；下标已对着
  SDK 头文件 `ShObjIdl_core.h` 逐个核对：`Show`=3、`SetOptions`=9、`GetOptions`=10、
  `SetFolder`=12、`SetTitle`=17、`GetResult`=20、`IShellItem::GetDisplayName`=5、
  `Release`=2。
- 所有返回都有 `Result`，UI 侧统一落到 `notice` 提示行，绝不出现系统模态框。

### 2.2 `src/app.rs`：按钮语义修正

- `open_path(ui, path)`：改为 `shell::open_folder`，失败写 `notice`（下载页）与
  `settings_hint`（设置页）两条提示行：`打开失败：…（拒绝访问。 (os error 5)）`。
- 「打开所在目录」（SteamCMD 区）：`steamcmd.exe` 存在时用「在文件夹中选中」，
  不存在时打开目录。
- 「选择…」（安装目录）：真正的目录选择器；选中后写入设置并立即持久化。
- 安装目录输入框：`Enter` 提交（`install-dir-accepted`）。逐键持久化会把半截路径
  当成错误反复报错，所以只在回车时校验并保存。
- 设置页「已有 steamcmd.exe」新增「浏览…」，直接选可执行文件（仍由「保存设置」校验落盘）。
- 「打开」（安装目录）：未安装时给提示，不再对一个不存在的目录发起打开。
- 「打开日志目录」：先 `create_dir_all` 再打开。

### 2.3 `src/config.rs`：记住每个 App 的安装目录

新增 `Settings.installOverrides: BTreeMap<String, PathBuf>`（`installOverrides`，
serde 默认值，旧配置文件可直接读）。`AppState::selection_for` 优先用它，否则用
「服务端根目录 + 目录名」。没有它，用户手选的目录会在下一次选择服务端时被默认值覆盖。

### 2.4 版本信息：`src/steamapi.rs` + 目录缓存

- 数据源：公共 app-info 镜像 `https://api.steamcmd.net/v1/info/<appid>`
  （官方 `api.steampowered.com` 在部分网络下不可达，镜像返回同一份 appinfo）。
- 取 `depots.branches.public.buildid` / `timeupdated`，以及 `common.name`、`config.installdir`。
- `CachedMetadata` 增加 `latestBuildId` / `latestBuildTime`；`Catalog::cache_app_info`
  只补充、不覆盖已有的名称与安装目录。
- 缓存窗口 `VERSION_TTL_SECONDS = 6h`；启动时只补「缺失或过期」的条目，一个都不缺时
  不发请求。手动「刷新版本信息」为强制全量。
- 并发 4、单请求 15s 超时；失败静默保留上次结果，绝不阻塞下载。

### 2.5 精选列表：47 条，且每条都校验过

- 旧列表 20 条里有错配：`232250` 标成 Left 4 Dead 2（实为 Team Fortress 2）、
  `258550` 标成 The Forest（实为 Rust）、`403055` 根本不存在、`222860` 与 `343050`
  的名字互换等。
- 新列表 47 条，App ID 与官方名称逐条对照 app-info 镜像核对后写入；`displayName`
  为中文名（搜索同时匹配中英文与 App ID）。
- 新增 `FEATURED_REVISION = 2` 与快照字段 `featuredRevision`：精选列表属于程序代码，
  加载到旧代数的 `catalog.json` 时自动替换（自定义条目与仍在用的元数据保留），否则
  修好的列表永远到不了已安装过的用户。
- 「该条目为游戏本体、服务端文件随之安装」的条目（人间地狱、叛乱：沙漠风暴、
  僵尸毁灭工程、异星工厂、潜渊症）在 `notes` 里标明。

### 2.6 界面 `ui/main.slint`

- 列表副行：`App 740 · build 12426148`。
- 搜索框下新增「刷新版本信息」。
- 选中面板新增两行：`最新 build N · <本地时间>`、`本地 build N · 可更新/已是最新` /
  `本地未安装`（本地值读 `steamapps/appmanifest_<appid>.acf` 的 `buildid`，
  见 `installer::installed_build_id`）。
- 设置页「浏览…」；`GameItem` 增加 `version` 字段。

---

## 3. 验证

```text
cargo check --offline --all-targets   → 0 error / 0 warning
cargo test --offline                  → 132 passed, 0 failed（新增 15 个用例）
cargo build --release --offline       → target/release/steamserver-downloader.exe
```

新增/更新的用例覆盖：

- `shell`：路径不存在时在调用 shell 之前就报错；宽字符转换。
- `steamapi`：真实响应片段解析（buildid/timeupdated/名称/安装目录）、数字与字符串两种
  取值、缺条目报错、空响应不可用、`app_id = 0` 拒绝。
- `catalog`：app-info 合并后保留种子名称、缺失字段不覆盖已有 build、缓存过期判定、
  旧代数精选列表被替换且自定义条目存活、持久化往返。
- `installer`：`installed_build_id` 读 ACF，App 不匹配/文件缺失/内容损坏都返回 `None`。

手动冒烟（同一台机器）：

1. 启动新构建，窗口正常出现，标题 `Steamserver Downloader`。
2. 列表显示 47 条，副行如 `App 740 · build 12426148`；选中项显示
   `最新 build 12426148 · 2023-10-13 09:45` / `本地未安装`。
3. `data/catalog/catalog.json`：`featured=47`、`featuredRevision=2`、
   `47` 条元数据全部带 `latestBuildId` —— 说明版本扫描在真实网络下跑通。
4. 目录选择器用 `examples/shell_probe.rs` 实测：`IFileOpenDialog` 正常弹出（窗口标题
   按传入字符串显示），取消返回 `None`，进程正常退出 —— COM vtable 下标正确。
5. `open_folder` 在受限宿主下返回 `Err(… 拒绝访问 … os error 5)`，UI 显示提示行，
   **不再出现** `explorer.exe - Application Error` 模态框。

界面实拍（新构建，47 条精选 + 版本列 + 选中项版本行 + 一次真实的打开失败提示）：

![版本列](<assets/version-column.png>)

### 3.1 按钮级联调（用窗口消息驱动真实点击，非模拟截图）

| 操作 | 证据 |
| --- | --- |
| 点「设置」→「打开所在目录」 | `data/logs/app.log` 出现 `WARN … shell open refused path=…\data\steamcmd error=系统外壳拒绝了打开请求（拒绝访问。 (os error 5)）`；回到下载页提示行显示同一句话；全程无 `explorer.exe` 模态框 |
| 点「设置」→「已有 steamcmd.exe」 | 出现 `steamcmd.exe 完整路径` 输入框与「浏览…」，布局正常 |
| 点下载页「选择…」 | 应用进程（同一 PID）弹出窗口 `选择服务端安装目录`，`WM_CLOSE` 取消后正常返回，`installOverrides` 未被写入 |
| 启动后版本扫描 | `catalog.json` 中 47 条全部带 `latestBuildId` |

`examples/shell_probe.rs` 保留为排查工具：

```powershell
cargo run --offline --example shell_probe -- open   D:\Desktop
cargo run --offline --example shell_probe -- reveal D:\Desktop\a.txt
cargo run --offline --example shell_probe -- folder D:\Desktop
```

---

## 4. 已知限制与使用说明

1. **必须用新构建替换正在运行的旧实例。** 旧进程（旧 EXE）里的按钮仍然会弹
   `0xc0000142`；关闭旧窗口，重新运行 `dist\Steamserver-Downloader.exe`。
   屏幕上若还留着之前那个 `explorer.exe - Application Error` 幽灵窗口（其宿主进程已
   退出，无法再关闭），注销或重启一次桌面即可清掉，新构建不会再产生它。
2. **从受限宿主（沙箱/服务/受限令牌）启动时**，Windows 会拒绝 shell 的打开请求
   （`ERROR_ACCESS_DENIED`）。此时提示行会显示「系统外壳没有接受…（拒绝访问）」，
   程序其余功能不受影响。正常双击启动即可真正打开资源管理器。
3. 版本信息来自第三方公共镜像，可能被网络环境拦截；失败时保留上次结果并提示
   「版本信息暂时取不到」，下载与校验逻辑完全不依赖它。
4. 版本号是「公共分支 build id」，与 SteamCMD 实际能下载到的内容之间仍以 SteamCMD
   输出与本地 ACF 为准。
