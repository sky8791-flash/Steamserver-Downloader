# 实施状态

更新：2026-12-04

## 阶段一：工程与核心模型

- [x] Rust + Slint 工程、GPL-3.0-only、优化后的 Release 配置。
- [x] EXE 同级 `data/` 便携布局（catalog / locales / logs / servers / steamcmd / updates / updater）。
- [x] 设置原子替换、损坏文件隔离后移除原文件、目录可写探测。
- [x] 精选/自定义目录、App ID 精确匹配、7 天元数据缓存、迟到响应不回退缓存。
- [x] 状态机（仅 Finalizing 可完成）、FIFO 单任务队列、暂停、持久化、启动时活动任务转 Interrupted。
- [x] 中英文、外部语言包覆盖与中文回退、20 MiB 日志滚动、脱敏（含 JSON/引号键/`sessionId`）。
- [x] 自定义条目可单独删除（列表行内 `×`），删除后立即持久化，内置精选不可删。
- [x] 应用日志 `data/logs/app.log`（tracing + `RUST_LOG` 覆盖）。
- [x] 审查修复：队列仅隔离真正的 JSON 损坏，未来 schema 与 I/O 错误保留原文件并报错。
- [x] 首启四步向导；仅 `settings.json` 不存在的全新目录触发，旧用户升级不弹窗。
- [x] 单一 exe 实例；同名同步对象按可执行路径隔离，第二次启动恢复并聚焦已有窗口。
- [x] 窗口尺寸/最大化、上次页面、上次服务端持久化。
- [x] 目录“全部 / 精选 / 收藏”筛选、行内星标收藏、收藏与筛选状态持久化。
- [x] 审查修复：暂停/目录变更先写盘后提交内存，写盘失败完整回滚。
- [x] 审查修复：坏缓存元数据逐条剔除，不再导致整份目录回退、自定义条目丢失。
- [x] 审查修复：未来时间戳视为 Stale 并可被新响应修复。
- [x] 审查修复：任务路径/App ID 校验拒绝根目录、`..`、保留设备名与重叠 staging。

## 阶段二：下载与安装

- [x] SteamCMD 官方 ZIP、原子发布、更新标记、手动模式不覆盖用户副本。
- [x] 临时脚本、匿名/账号/Beta/Guard；密钥只走 stdin 与内存 provider。
- [x] 增量输出解析、两种 progress 行格式、结构化事件、SecretRedactor。
- [x] Job Object KILL_ON_JOB_CLOSE、真实退出码、bootstrap exit 7 后继跟踪、超时。
- [x] 暂存安装、ACF token 级校验、配置冲突保护、切换与恢复 journal。
- [x] 审查修复：终止 Job 后等待进程树真正停止，再清理暂存目录。
- [x] 审查修复：根进程退出后的输出排空有界，停止/超时不再被继承管道拖住。
- [x] 审查修复：successor 跟踪补齐查询权限，exit 7 后立即并行跟踪。
- [x] 审查修复：Beta 分支密码经受控提示走 stdin，脚本与日志不含明文。
- [x] 审查修复：Finalizing 各提交点检查取消，停止后不再静默完成发布。
- [x] 审查修复：ACF 要求唯一顶层 AppState、无重复键、已安装 StateFlags 与非零大小。
- [x] 审查修复：恢复 marker 仅接受 UUID 会话，路径 canonical 后限制在服务端根内并拒绝 reparse。
- [x] 审查修复：KeepPrevious 在 previous 缺失时于任何删除前失败，成功安装不再被误删。
- [x] 审查修复：预建空目标目录先 journal 化移走再发布；配置大小先预检再读取。
- [x] 任务页新增“完成切换 / 恢复旧版 / 清理暂存”，成功后撤销 journal 并解除重试门闩。
- [x] 失败发生在首次不可逆切换前时清理无意义 journal，避免下次启动误报恢复项。
- [x] 审查修复：安装根路径校验误把“当前路径”当文件系统根，导致暂存目录全部被拒绝；已修正并补回归测试。
- [x] 审查修复：真实中文 SteamCMD 输出的 `[xx%] 正在下载更新 (已下载 …，共 … KB)` 不能命中英文进度正则；新增本地化进度、状态与错误解析。
- [x] 下载状态带按进度采样估算实时速度，并在本地化数据指标中显示。
- [x] 审查修复：bootstrap exit 7 无 successor 时优先报告真实 Fatal/网络错误，不再只显示断言尾行。

## 阶段三：桌面应用

- [x] 下载 / 任务 / 设置三页 + 常驻状态日志带；主题集中在「设置 · 外观」。
- [x] UI 与后端事件通道、命令队列、队列续跑、设置与凭据联动。
- [x] 启动冒烟：进程存活并创建完整 `data/` 布局（`cargo build --release` 后实测）。
- [x] 审查修复：Stage/Progress/Line 事件绑定 task id，迟到事件不再污染下一条任务。
- [x] 审查修复：任务与命令 worker 增加 panic 边界，panic 转为终态事件。
- [x] 审查修复：退出先停止、join 命令 worker、有界等待任务收尾，再持久化队列。
- [x] 审查修复：启动前解析 manager，失败不再残留 Preparing 死任务。
- [x] 审查修复：命令参数改用稳定任务 ID；Start 使用 UUID 并在回调内复核 `can_start`。
- [x] 审查修复：关闭按钮最小化而非隐藏，窗口始终可从任务栏恢复。
- [x] 审查修复：设置页补齐语言、SteamCMD 来源/路径、服务端根目录，保存后生效。
- [x] 审查修复：空密码保存不再覆盖已存密码；保存密码需与保存用户名同时勾选。
- [x] 审查修复：可访问性激活只保留一条路径，键盘/读屏不再重复触发。
- [x] 关闭窗口改为 `set_minimized(true)` + `KeepWindowShown`，任务栏入口保留；设置页和页眉均可主动退出。
- [x] 主界面文案统一通过 `UiText` 绑定 i18n；中英文切换会同步目录名称、版本状态和操作按钮。
- [x] 原生 Windows 托盘窗口与菜单（显示主窗口 / 退出）；受限宿主无法注册图标时回退到任务栏最小化。
- [ ] 普通桌面双击会话下的真实托盘显示与菜单点击；2026-12-05 经 Shell COM 重试后进程仍是 low integrity，`Shell_NotifyIconW(NIM_ADD)` 返回 `ERROR_ACCESS_DENIED`。
- [ ] Windows 中文输入法人工验收；截图与关闭最小化已实测。

## 阶段四：平台能力

- [x] DPAPI 凭据（默认不保存、仅当前用户、幂等删除、拒绝非普通文件目标）。
- [x] 诊断 JSON（系统/内存/工具链/SteamCMD/目录统计，可选探针）。
- [x] GitHub 更新查询、流式 SHA-256、校验和资产下载、同一 EXE 的独立 helper 进程、ready 标记会话校验、回滚。
- [x] 审查修复：`main` 在 GUI 前分发 updater CLI（Run / MarkReady / Rollback）。
- [x] 审查修复：健康检查改为 ready marker + 最短稳定窗口，持续运行即成功、崩溃即回滚。
- [x] 审查修复：EXE 与备份均先写临时文件、校验后原子发布，回滚前再次验证备份哈希。
- [x] 审查修复：窗口创建成功后写 ready marker，UI 起不来仍会回滚。
- [x] 审查修复：更新下载/校验/会话生成接入“检查更新”，助手在退出后替换 EXE。
- [x] 审查修复：autoUpdate 启动时按天节流检查。
- [x] 审查修复：诊断探针超时真正终止 SteamCMD，目录遍历有深度/条目/时间预算。
- [x] 审查修复：应用日志接入滚动 writer 与统一脱敏；`write_bytes` 不再绕过脱敏。
- [x] 审查修复：DPAPI 明文缓冲清零；凭据文件尽力收紧 DACL。
- [x] 应用图标：纸白方块 + 墨色储运块 + 青灰蓝下载箭头，8 档尺寸，`app.ico` 编入 EXE 资源。
- [x] 应用图标：标题栏/任务栏图标在首帧显式设置（winit 窗口类不带图标）。
- [x] 代理地址校验并接入版本元数据、SteamCMD 自动下载和 GitHub 更新请求。
- [x] 设置页代理连接测试（通过版本元数据接口验证实际出站链路）。
- [x] 稳定版 / 预览版更新通道；预览版从已发布 Release 列表选择最新非 draft 条目。
- [x] 更新检查 / 下载 / SHA-256 校验状态及下载字节进度条。
- [x] 更新就绪后按钮切换为“退出并安装更新”，并阻止重复启动更新助手。
- [x] 审查修复：helper 只在用户确认退出时启动，不再因下载完成后的 30 秒等待超时误报失败。
- [x] 有任务运行时提供“等待当前任务 / 停止全部并更新 / 取消”；等待与停止都会先暂停队列，任务收尾后再自动启动 helper。
- [x] 清理元数据缓存按钮；仅清理缓存，精选与自定义条目保留。
- [x] 应用/任务日志 30 天保留清理，普通日志滚动上限 20 MiB。
- [x] 任务行可直接打开对应任务日志，全局日志仍用于应用诊断。
- [x] `scripts/package-release.ps1` 生成发布 ZIP、包内 EXE 校验和及 ZIP SHA-256。
- [x] GitHub Actions Windows CI：fmt、Clippy `-D warnings`、全量测试、Release 构建与发布包产物。
- [x] CI 工作流通过 `actionlint 1.7.12` 校验。
- [ ] 真实 GitHub Release 资产联调。

## 验证证据

```text
cargo fmt --all -- --check  → 通过
cargo check --all-targets   → 0 error / 0 warning
cargo clippy --all-targets -- -D warnings → 通过
cargo test --lib            → 146 passed; 0 failed
cargo build --release       → target/release/steamserver-downloader.exe
actionlint 1.7.12            → 通过
package-release.ps1         → dist/Steamserver-Downloader-0.1.0-win-x64.zip + .sha256
GUI 冒烟                    → 进程存活，data/{catalog,locales,logs,servers,steamcmd,updates,updater} + logs/app.log
图标校验                    → EXE 内嵌 7 档 ICO；WM_GETICON 返回有效句柄；标题栏渲染正确
首启 / 英文界面              → 隔离目录实拍通过
收藏筛选                    → 收藏页仅显示 App 740，星标与持久化正常
单实例                      → 第二次启动退出码 0，活动进程数保持 1
窗口关闭                    → 进程存活，窗口 visible=true、minimized=true
托盘不可用回退              → `Shell_NotifyIconW(NIM_ADD)` 返回 ERROR_ACCESS_DENIED，主程序继续运行
启动 / 空闲资源             → 3 次实测 633 / 45 / 47 ms，峰值 Working Set 29.5 MiB
匿名下载探针                → App 90 进入 SteamCMD 自更新，网络端 Fatal Error 中止；暂存目录与空 journal 已清理
停止进程树                  → 探针触发 stop 后 SteamCMD/探针进程均为 0，暂存与空 journal 清理完成
Release ZIP 冒烟            → 解压后首启正常；关闭后进程存活，visible=true、minimized=true
更新下载集成测试            → 本地 Release API 查询、校验和资产、流式下载与 SHA-256 校验通过
```

## 仍需真机验收（design.md §15.2 / §18）

- [ ] 匿名真实下载一个 Windows 服务端（含进度行格式与速度字段）。2026-12-05 重试时 SteamCMD 静态 ZIP 返回 200，但 Steam 更新/登录 HTTPS 仍超时。
- [ ] 账号登录 + Steam Guard 的 stdin 交互实测。
- [ ] 私有 Beta 分支 + Beta 密码的提示交互实测。
- [x] 停止后 Job Object 内无残留子进程（真实 steamcmd 启动后触发 stop，残留进程为 0）。
- [ ] 更新时配置保留、异常退出后恢复、`.previous` 清理。
- [ ] 更新助手替换 EXE、健康检查与失败回滚的端到端链路。
- [ ] 干净 Windows 10/11 上是否仍需附带运行库 DLL。
- [x] 冷/热启动与空闲内存达标（本机 release 实测 633/45/47 ms，峰值 Working Set 29.5 MiB）。
- [ ] 1 万行真实日志下的鼠标/键盘交互人工验收；有界 500 行缓冲与脱敏回归已通过。

## 实现说明

“单 EXE”指用户分发一个主程序，程序文件不写注册表。首次构建需要 C++ 工具链与依赖：
`scripts/bootstrap-dependencies.ps1` 通过 `scripts/crates-proxy.mjs`（Node OpenSSL，环回 HTTP）拉取 crates.io，
并把依赖固化到 `.cargo-home`，之后可完全离线构建。

完整审查结论与修复计划见 [CODE_REVIEW_PLAN.md](<CODE_REVIEW_PLAN.md>)。

