# 实施状态

更新：2026-12-17（v0.1.8）

本文是“现在完成到什么程度”的权威入口。`architecture.md` 描述设计边界与约束，
不把临时修复写成架构；`fix-history.md` 按时间倒序保留故障、根因和验证过程。

## 当前结论

- 代码层面：阶段一至阶段四的实现项已完成。2026-12-07 至 12-11 又补上 Finalizing 卡死修复、
  设置页滚动与语言切换文案、游戏类型筛选、Windows 体积提示、任务错误行、进度写盘节流和
  类型标签两行布局；2026-12-12 本地 `fmt` / `check` / Clippy / 全量测试 / Release 构建均通过
  （证据见下方“验证证据”）。
- 真机层面：匿名下载、停止进程树、本机启动/空闲资源、首启/语言切换、单实例、收藏、
  旧关闭最小化、Release ZIP 首启、真实 Release 资产查询/下载/校验已有实测证据；
  2026-12-06 还用真实窗口验证了恢复面板推荐标签、悬停说明与取消不改盘，以及已结束任务的移除。
- 本轮（2026-12-12）只做了代码核对、单测、Clippy 和 Release 构建，没有启动 GUI；2026-12-07
  之后新增或调整的界面（设置页滚动、语言切换文案、类型两行标签、体积提示、任务错误行）
  仍需真实窗口复验。
- 未完成：更新时配置冲突场景与异常退出后恢复、普通桌面会话托盘菜单点击、2026-12-07 之后界面的
  真实窗口复验，以及两项专项单测（启动过滤 Completed journal、恢复队列写失败时保留 journal）。
  这些项目不以“代码已写”或“单元测试通过”代替真机验收。
- 2026-12-15 按全面审阅优先级完成功能与架构修复：自定义安装目录恢复模型、真实进度节流、
  队列/设置/恢复状态一致性、未来 schema 只读保护、更新失败反馈、Job Object 无竞态启动、
  双语文案、磁盘预检、10 分钟停滞提示、Steam 客户端确认与同目录恢复门闩；
  `cargo test` 193 个单元测试 + 2 个 `fake_steamcmd` 集成测试通过，Clippy 无告警。
- 暂缓：账号登录 + Steam Guard（需真实账号凭据，按用户决定暂缓）、干净 Windows 运行库
  （需干净环境，按用户决定暂缓）、中文输入法人工输入（按用户决定暂缓）。私有 Beta 真机
  下载实测暂缓，降级为“代码链路 + 单元测试”口径：Beta 密码只经 stdin、不写命令行、
  不落盘、日志脱敏，验收结论只覆盖代码层。
- 2026-12-16（v0.1.7）：新增“目录源”声明式清单订阅（远程目录扩展）。`catalog.json` 增加
  `sources`/`remote`（`schemaVersion` 仍为 1，`serde(default)` 兼容旧文件）；设置页新增
  “目录源”区（添加源/刷新/全部刷新/启停/删除/启动自动检查开关）与首次风险提示；
  列表远程条目带来源徽标；`cargo fmt --check`、`cargo clippy --all-targets`、
  `cargo test`（205 单元 + 2 集成）与 Release 构建全部通过；真实 https 清单
  （httpbin base64 托管的本项目 schema）实测启动自动拉取成功并落盘，真机窗口截图确认
  中英文设置页目录源区无重叠、下载页远程条目徽标显示正确。
- 2026-12-16（推荐目录源自动生成）：新增 `scripts/update-catalog-manifest.py` 与
  `.github/workflows/catalog-manifest.yml`，每天从 `catalog/curated-servers.json`、
  `WindowsGSM/SteamAppInfo`、`LinuxGSM` 重建 `catalog/community-servers.json` 并提交，
  生成结果 438 条；Python 6 个用例与 `build.ps1 -Test`（208 单元 + 2 集成）通过。
- 2026-12-17（v0.1.8）审阅修复“下载不需要动脑子”：目录 `notes` 在详情区显示
  （游戏本体条目的提示此前从未可见）；选中条目与启动恢复时按 `loginHint` 自动切换
  登录方式；`LoginHint::Unknown` 不再显示 `—` 而显示“登录方式待确认”；匿名登录被
  `No subscription` 拒绝时给出“切换到 Steam 账号”的可操作提示并写入任务错误行；
  任务失败原因写入任务行（此前只进瞬时 notice）。`cargo test` 210 单元 + 3 集成通过。
  磁盘预检“existing + estimated”经复核是正确的（下载时旧目录与暂存同时占盘），未改，
  仅抽出 `required_free_bytes` 并加回归单测。

## 2026-12-17 审阅修复：下载体验（v0.1.8）

- 现象：内置目录有 3 条 `common.type = Game` 的条目（686810 人间地狱、258550 腐蚀、
  427520 异星工厂），`catalog.rs` 早就给它们写了 `notes` 提示，但 UI 从未绑定 `notes`，
  用户选到它们时看不到“该条目为游戏本体”的说明。实测 App 730（CS 1.6，非专用服务器）
  匿名下载会拉取整个游戏 66.89 GB 后才被用户发现。
- 现象：`login-mode` 只由用户手动切换，`on_select_game` 与启动恢复都不按条目的
  `loginHint` 同步；选了需要账号的条目仍会以匿名下载，失败原因只有一行
  `SteamCMD failed with exit code …`。
- 改动：
  - `ui/main.slint`：`GameItem.note` 字段；详情区新增 `selected-note` 单行 Hint（16px，
    elide，避免把“登录方式”分段控件挤出可视区）。
  - `src/app.rs`：`update_selection` 写 `selected-note`；新增 `sync_login_mode(ui, hint)`
    并在 `update_selection` 里调用（覆盖列表点击与启动恢复两条路径）；手动 App ID 显式
    回到匿名；`BackendEvent::Finished` 增加 `anonymous_rejected` 标志；`finish()` 在
    `Failed` 时用 `queue.fail` 把原因写进任务行；`on_select_game` 内联逻辑删除。
  - `src/installer.rs`：新增 `AnonymousLoginRejected` 错误类型与 `anonymous_rejected()`
    识别（仅当匿名任务且 `ProcessEvent::Error` 文本含 `no subscription`）；
    `required_free_bytes()` 抽出并加单测。
  - `src/i18n.rs`：新增 `task.login_unknown`、`error.anonymous_rejected`（zh/en）。
  - `examples/fake_steamcmd.rs`：`FAKE_STEAMCMD_ANONYMOUS_REJECTED` 模式。
  - `tests/install_integration.rs`：`no_subscription_is_labelled_by_login_mode`
    （匿名 → `AnonymousLoginRejected`；账号 → 不被误判），用 `tokio::sync::Mutex`
    串行化 `FAKE_STEAMCMD_*` 环境变量。
- 验证：`cargo fmt --all -- --check`、`cargo clippy --offline --all-targets -- -D warnings`、
  `cargo test --offline`（210 单元 + 3 集成）全部通过；`cargo build --offline --release`。
  真机窗口：选中异星工厂显示 note 且“登录方式”完整可见；`loginHint: account` 的自定义
  条目启动恢复后自动切到“Steam 账号”；真实点击“开始下载”后 `tasks.json` 的 `error` 为
  `该服务端不允许匿名下载。请把登录方式切换为「Steam 账号」，输入账号信息后新建任务。`

## 2026-12-16 推荐目录源自动生成（GitHub Action）

- 新增 `scripts/update-catalog-manifest.py`（仅标准库）：按顺序合并
  `catalog/curated-servers.json`（人工精选 10 条）→ `WindowsGSM/SteamAppInfo` 的
  `apps.json`（449 条，丢弃名称含 Beta / Test 的 23 条）→ `LinuxGSM` 的
  `lgsm/config-default/config-lgsm/*/_default.cfg`（113 个配置、100 个唯一 appid，
  取 `appid` 与 `gamename`），按 App ID 去重并剔除内置 `SEEDS` 的 47 条，输出
  `catalog/community-servers.json`：438 条 / 38180 字节（上限 2000 条 / 1 MiB）。
- 新增 `.github/workflows/catalog-manifest.yml`：每天 `17 3 * * *`（UTC）与
  `workflow_dispatch` 运行转换脚本，`git diff` 有变化才由 `github-actions[bot]` 提交并推送
  （`permissions: contents: write`）；脚本 `--check` 可在本地判断清单是否过期。
- 原 10 条人工精选移到 `catalog/curated-servers.json`；推荐源 URL 不变，仍是
  `catalog/community-servers.json`，`RECOMMENDED_SOURCE_URL` 与测试无需改动。
- 验证：`python scripts/test_update_catalog_manifest.py` 6 个用例通过；
  `build.ps1 -Test` 208 单元 + 2 集成通过（含推荐源清单 `include_str!` 解析与
  “不与内置重复”断言）；本机用 PowerShell 下载的 `apps.json` 与 LinuxGSM tarball 经
  `--windowsgsm-file` / `--linuxgsm-file` 实跑生成 438 条，`--check` 返回已是最新。
- 推送后手动触发 `catalog-manifest` 两次均成功（最近一次 run 49791078327，6s；
  Converter tests / Regenerate catalog manifest / Commit manifest 全通过），
  Actions 实时抓取结果与本地一致（`builtin=47 curated=10 windowsgsm=407/449
  linuxgsm=21/100 total=438 bytes=38180`），无变化时不产生提交；
  `raw.githubusercontent.com` 的推荐源 URL 返回 200 / 38180 字节 / 438 条。
- 未验证：定时 `cron` 触发（首次定时为下一个 UTC 03:17）；本机 Python 直连
  `raw.githubusercontent.com` 被重置，本地用 PowerShell 下载的文件实跑。

## 2026-12-16 远程目录源（v0.1.7）

- 数据层（`src/catalog.rs`）：`CatalogSource`、`parse_manifest()` 白名单解析与校验
  （单清单 ≤ 2000 条、≤ 1 MiB、同源 `appId` 重复整份拒绝、字段错误指出条目序号），
  `add_source`/`remove_source`/`set_source_enabled`/`apply_source_entries`/
  `note_source_unchanged`/`record_source_error` 全部走“先写盘再发布快照”的事务模式。
- 优先级：用户自定义 > 内置精选 > 远程源；远程只补内置没有的 App ID；多源同 App ID
  先添加者优先；停用只隐藏条目并保留快照与 ETag，重新启用不重拉；删除源同时清理其条目。
- 网络层（`src/catalog_source.rs`）：`ManifestClient` 复用 `reqwest`，10 秒超时、仅 https、
  条件请求（`If-None-Match`/`If-Modified-Since`，304 复用快照），错误分网络 / JSON /
  字段校验三类，失败保留上次成功快照。
- 设置（`src/config.rs`）：`catalogSourcesAutoCheck`（默认 true）、
  `catalogSourcesNoticeAcknowledged`（默认 false）。
- UI（`ui/main.slint` + `src/app.rs` + `src/i18n.rs`）：设置页“目录源”区、添加源弹窗、
  首次第三方内容提示弹窗、条目来源徽标（`GameItem.badge`）、zh-CN/en-US 全部新增文案。
- 验证：见“当前结论”最后一条；截图保存在 `target/ui-check-sources/`（不入库）。

## 2026-12-16 审阅修复与推荐目录源（v0.1.7）

- 审阅结论：目录源实现与三轮确认的方案一致（白名单解析、优先级、事务写盘、304 复用、
  失败保留快照），无阻断问题。修了 5 个边界：
  - `ManifestClient` 响应体改为按块流式读取并在 1 MiB 硬截断，不再只依赖 `Content-Length`
    （原先无长度头的分块响应会先整段读进内存再由 `parse_manifest` 拒绝）。
  - 同一 URL 不允许重复添加（`CatalogError::DuplicateSourceUrl`，中英文提示）。
  - 拉取在途时源被删除：结果到达后静默丢弃，不再弹“保存目录源失败”。
  - 启用一个从未拉取过的源（推荐源初始停用）会立即触发一次拉取。
  - 清理未使用的 i18n key `catalog.source.notice.refresh_failed`。
- 推荐源：`RECOMMENDED_SOURCE_URL` 指向本仓库 `catalog/community-servers.json`（10 条，
  经 `api.steamcmd.net` 核对为 Tool 类型的专用服务器，均不在内置 47 条里）。首次启动以
  **停用**状态写入 `catalog.json`，并置 `settings.catalogRecommendedSeeded=true`，删除后
  不会再被加回；是否启用由用户决定。未采用第三方仓库：GitHub 上没有发布本项目清单 schema
  的知名仓库（最接近的 `dgibbs64/SteamCMD-AppID-List` 15 星，纯文本列表、格式不兼容）。
- 验证：`cargo fmt --all -- --check` 退出 0；`cargo clippy --locked --all-targets --offline
  -- -D warnings` 退出 0；`cargo test --locked --offline` 208 单元 + 2 集成通过（新增 3 个：
  分块超限截断、重复 URL 与停用源持久化、仓库清单 `include_str!` 解析）；
  `cargo build --locked --offline --release` 成功。
- 真实运行（隔离目录首启）：`data/catalog/catalog.json` 出现推荐源且 `enabled=false`、
  `lastFetchedAt=null`；`data/settings.json` 的 `catalogRecommendedSeeded=true`。
  自动检查开启但源停用 → 不发起任何请求（`lastFetchedAt` 仍为 null）。
- 真实 https 拉取（推送后，用 release EXE 在隔离目录、设置页代理 `127.0.0.1:7897`）：
  `https://raw.githubusercontent.com/sky8791-flash/Steamserver-Downloader/main/catalog/community-servers.json`
  返回 200 / 10 条；应用把源改为启用后启动，`remote` 落盘 10 条、`etag` 写入、
  `lastError` 清空、`lastFetchedAt` 更新，全部 `windowsVerified=false`。再次启动后
  `lastFetchedAt` 更新而 `remote` 仍为 10 条、ETag 不变（与 304 复用快照的路径一致；
  该次运行没有单独记录响应状态码）。
  手工清空 `sources`/`remote` 模拟删除后再启动，源没有被加回（`catalogRecommendedSeeded=true`）。
- 未做真机验证的只有“在窗口里点启用后立即拉取”这一条 UI 点击路径；它调用的
  `spawn_source_fetch` 与添加源 / 刷新 / 启动自动检查是同一函数，后三条已实测。

## 2026-12-12 回写

本次按 `git log 2026-12-06..HEAD` 与当前源码核对，补齐 2026-12-07 至 12-11 的 6 个提交：

- `a491e7c`：bootstrap exit 7 后，Job 中只剩过期非 SteamCMD helper 时不再无限等待，
  改为查询 Job 进程列表并核对 `steamcmd.exe` 映像；设置页 ScrollView 给出明确宽高，
  队列 pill 自适应，主题/语言/更新通道标签改 `min-width`，语言切换后重建设置与更新文案。
- `1bdf84f`：新增游戏类型筛选、Windows 体积提示、任务错误行和进度写盘节流。
- `8e75176`：类型标签拆两行时分别绑定两个数组，避免 `visible: false` 仍占位。
- `29401cf` / `c0f68b0`：版本提升到 v0.1.2 / v0.1.3。
- `68b3329`：重写根目录 `README.md`。

本轮（2026-12-12 晚）补充四项真机验收并修复三处更新链路真机 bug（详见 fix-history.md
第九、十轮）：1 万行日志交互；配置保护读取时机；真实 GitHub Release 升级
（v0.1.3 → v0.1.4、v0.1.4-fixed → v0.1.5 两次，配置与收藏逐字段保留）；健康检查失败
回滚（`rolled_back`、EXE 哈希还原、备份按设计保留）。`fmt --check`、Clippy 与
全量测试（173 passed）通过。

2026-12-12 实测：`fmt`、`check`、Clippy、`cargo test`（172 passed）和 Release 构建全部通过；
版本为 v0.1.3。未补造截图或真机结论，相关缺口继续保留 `[ ]`。

## 2026-12-06 复核（历史）

该轮从代码审阅出发修复了 7 项问题，并补了 4 个回归测试：

- 恢复 journal：成功安装立即退役；启动时只保留队列仍门闩的 Completed journal；
  `Command::Recover` 先写队列再删 journal，删除失败只告警。
- 恢复动作：`available_actions()` 与 `recover()` 的真实前置条件对齐；会话 id 先校验再拼路径；
  新增不可发布目标的提前失败。
- 任务门闩：`remove_task()` 拒绝 active / recovery-gated 任务；`mark_recovery_resolved()` 只接受
  Completed / Failed / Stopped。
- 确认面板：推荐标签改用独立索引；悬停说明优先于预选项，离开后复位；状态栏文案改走 i18n。
- 文档同步：更新 `architecture.md`、`ui-design.md`、`fix-history.md`、`docs/README.md`、本文档和
  根目录 `README.md`。

该轮没有补造截图、外部测试结果或真机验收结论；仍未验收的项目保持 `[ ]` 并注明缺口。

## 阶段一：工程与核心模型

- [x] Rust + Slint 工程、GPL-3.0-only、优化后的 Release 配置。
- [x] EXE 同级 `data/` 便携布局（catalog / locales / logs / servers / steamcmd / updates / updater）。
- [x] 设置原子替换、损坏文件隔离后移除原文件、目录可写探测。
- [x] 精选/自定义目录、App ID 精确匹配、7 天元数据缓存、迟到响应不回退缓存。
- [x] 47 条离线精选服务端、公共分支 build id 版本列与 6 小时缓存。
- [x] 状态机（仅 Finalizing 可完成）、FIFO 单任务队列、暂停、持久化、启动时活动任务转 Interrupted。
- [x] 进度写盘节流：`update_progress()` 仍逐条更新内存，但仅在百分比变化至少 0.5 或距离上次
      持久化满 1 秒时重写 `tasks.json`；真实 SteamCMD 每行都会变化的字节/速度不再绕过节流。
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
- [x] 审查修复：bootstrap exit 7 后 Job 中只剩过期非 SteamCMD helper 时不再无限等待；
      通过 `QueryInformationJobObject` 取进程列表并用 `QueryFullProcessImageNameW` 核对
      `steamcmd.exe` 映像，避免下载已完成却永久停在 Finalizing（a491e7c，含回归测试）。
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
- [x] 任务页恢复入口改为「处理…」确认面板：列出“应用新版本 / 回退到更新前 / 清理暂存”三个单选项、
      后果说明、推荐标记与取消，悬停显示详细后果，成功后撤销 journal 并解除重试门闩。
- [x] 恢复动作执行后弹出结果提示，并按“应用新版本 / 回退到更新前 / 清理暂存”把任务分别标记为
      完成或停止；队列中的可删除记录扩展到排队中与已结束任务，运行中的任务拒绝删除。
- [x] 恢复动作可用性按磁盘状态判定（`RecoveryState::available_actions`）：面板不再提供
      journal 已无法执行的选项，推荐项在自身前提消失时回退到仍可执行的动作。
- [x] 失败发生在首次不可逆切换前时清理无意义 journal，避免下次启动误报恢复项。
- [x] 审查修复：成功安装后立即退役 Completed journal；启动时只保留队列仍门闩的记录，
      避免已完成安装被误判为需要恢复；journal 路径先校验会话 id 再生成。
- [x] 审查修复：`Command::Recover` 改为先持久化队列再删 journal；删除失败只告警，
      队列写失败时保留 journal，操作员可重试而不是卡在恢复门闩里。
- [x] 审查修复：`available_actions().complete_switch` 与 `recover()` 的真实发布前置条件一致，
      目标已存在且无法挪到 `.previous`、或暂存消失时不再提供无法执行的动作。
- [x] 审查修复：安装根路径校验误把“当前路径”当文件系统根，导致暂存目录全部被拒绝；已修正并补回归测试。
- [x] 审查修复：真实中文 SteamCMD 输出的 `[xx%] 正在下载更新 (已下载 …，共 … KB)` 不能命中英文进度正则；新增本地化进度、状态与错误解析。
- [x] 下载状态带按进度采样估算实时速度，并在本地化数据指标中显示。
- [x] 审查修复：bootstrap exit 7 无 successor 时优先报告真实 Fatal/网络错误，不再只显示断言尾行。
- [x] 审查修复：正式下载链路通过 Windows 进程快照发现 bootstrap successor，等待整棵进程树结束并保留 successor 真实退出码。
- [x] 审查修复：ACF 统一优先读取 SteamCMD 实际写入的 `steamapps/appmanifest_<AppID>.acf`，同时兼容旧根目录布局。

## 阶段三：桌面应用

- [x] 下载 / 任务 / 设置三页 + 常驻状态日志带；主题集中在「设置 · 外观」。
- [x] UI 与后端事件通道、命令队列、队列续跑、设置与凭据联动。
- [x] 启动冒烟：进程存活并创建完整 `data/` 布局（`cargo build --release` 后实测）。
- [x] 审查修复：Stage/Progress/Line 事件绑定 task id，迟到事件不再污染下一条任务。
- [x] 审查修复：任务与命令 worker 增加 panic 边界，panic 转为终态事件。
- [x] 审查修复：退出先停止、join 命令 worker、有界等待任务收尾，再持久化队列。
- [x] 审查修复：启动前解析 manager，失败不再残留 Preparing 死任务。
- [x] 审查修复：命令参数改用稳定任务 ID；Start 使用 UUID 并在回调内复核 `can_start`。
- [x] 审查修复：关闭按钮改为询问“完全退出 / 隐藏窗口”，避免误关；隐藏时优先托盘恢复，
      托盘不可用时回退到任务栏最小化。
- [x] 审查修复：设置页补齐语言、SteamCMD 来源/路径、服务端根目录，保存后生效。
- [x] 审查修复：空密码保存不再覆盖已存密码；保存密码需与保存用户名同时勾选。
- [x] 审查修复：可访问性激活只保留一条路径，键盘/读屏不再重复触发。
- [x] 关闭窗口改为 `KeepWindowShown` + 确认面板；界面不再显示独立退出按钮，托盘菜单仍可退出。
- [x] 主界面文案统一通过 `UiText` 绑定 i18n；中英文切换会同步目录名称、版本状态和操作按钮。
- [x] 审查修复：恢复面板推荐标签使用独立索引，不再随选中项移动；悬停说明优先显示悬停项，
      离开后回到当前选中项，真实窗口已验证。
- [x] 审查修复：任务行「移除」对排队与已结束任务生效，运行中或带恢复门闩的任务拒绝移除，
      真实窗口验证点击后 `tasks.json` 任务数 1 → 0。
- [x] 审查修复：Notice 与恢复完成提示的状态栏文案改走 i18n，不再硬编码中文。
- [x] 原生 Windows 托盘窗口与菜单（显示主窗口 / 退出）；受限宿主无法注册图标时回退到任务栏最小化。
- [x] 托盘注册失败只记录诊断与提示，主程序继续运行；`Shell_NotifyIconW(NIM_ADD)` 返回 `ERROR_ACCESS_DENIED` 时已实测回退。
- [x] 目录新增游戏类型筛选：`Catalog::genres()` 汇总并剔除通用 `dedicated-server` 标记，
      空值表示“全部”；切类型时重算可见列表，自定义条目无类型，筛选时隐藏（1bdf84f，含单测）。
- [x] 选中服务端显示 Windows 体积提示：按 depot 的 `config.oslist` 拆分 windows 与未标注平台
      的 shared 体积；App 90 的 windows 合计与实测 `SizeOnDisk=84036925` 一致，界面按确定值/
      区间显示并声明为估算（1bdf84f，含 5 个解析单测与 i18n 文案测试）。
- [x] 任务行展示 `TaskItem.error`，失败原因不必打开日志才能看到（1bdf84f）。
- [x] 审查修复：设置页 ScrollView 明确宽高，底部按钮可达；队列 pill 随文案伸缩；
      主题/语言/更新通道标签改 `min-width`，英文不再截断（a491e7c）。
- [x] 审查修复：语言切换后重新生成设置页与更新状态文案，四处硬编码中文提示改走 i18n（a491e7c）。
- [x] 审查修复：类型标签分两行时分别绑定 `catalog-genres-first` / `catalog-genres-second`，
      避免 `visible: false` 仍占布局把第二行挤出列宽（8e75176）。
- [ ] 普通桌面双击会话下的真实托盘显示与菜单点击；2026-12-05 经 Shell COM 重试后进程仍是 low integrity，`Shell_NotifyIconW(NIM_ADD)` 返回 `ERROR_ACCESS_DENIED`。
- [ ] Windows 中文输入法人工验收；截图与旧版关闭最小化已实测，新关闭确认面板待复验。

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
- [x] 真实 GitHub Release 资产联调：查询 `v0.1.0`、经 GitHub API asset 端点下载 EXE，SHA-256 校验通过。

## 2026-12-15 全面审阅修复

- [x] 恢复 journal 与目标目录解耦：每个目标父目录使用独立 `.staging/.recovery`，默认目录、
  自定义安装目录、自定义 `servers_root` 均通过集成安装测试；marker 写失败清理新暂存目录。
- [x] 进度写盘只在百分比变化 ≥ 0.5 或满 1 秒时发生，真实字节/速度变化仍实时留在内存。
- [x] `Queued -> Failed` 配置失败路径、设置写盘失败事务回滚、恢复清理失败不留下幽灵门闩、
  运行中任务失败后即时重载 journal、同目录未恢复时禁止新任务与重试。
- [x] 设置/目录未来 schema 保留原文件并进入只读；损坏设置显示原备份路径；更新 helper 的
  前置校验与终态写入统一收口，启动后显示一次更新成功/回滚/失败结果。
- [x] 账号任务隐藏无意义重试并返回明确原因；Managed 模式不被失效的手动 SteamCMD 旧路径阻断；
  Steam 客户端运行弹 440px 确认面板，默认取消；英文模式不再出现 `app.rs` 硬编码中文提示。
- [x] 磁盘预检计入目标已用空间、下载预估和 1 GiB 余量；10 分钟无进展提示一次；删除未使用的
  `minimize_to_tray` 字段；Job Object 改为 `CREATE_SUSPENDED` 分配后再恢复线程。
- [x] P3 清理：大小写无关的孤儿备份与改名程序备份、统一原子替换工具、诊断写失败保留备份、
  Windows 保留设备名/ADS/大小写路径重叠、空目标目录清理、`script-*` 清理、旧下载清理、
  顶层隐藏托盘窗口、`--help` 不启动 GUI、HTTP 读取/总超时、校验和响应 1 MiB 实际限流、
  类型化停止状态。
- [x] 架构与测试：后台任务执行提取到 `src/app_worker.rs`；设置、目录、凭证、诊断、更新与
  安装统一使用 `src/fsutil.rs`；新增设置/恢复/队列/路径/更新/进程与完整安装回归测试。

## 验证证据

```text
cargo fmt --all -- --check  → 通过（2026-12-15）
cargo clippy --all-targets --locked --offline -- -D warnings → 通过（2026-12-15）
cargo test --locked --offline → 193 单元 + 2 集成 passed; 0 failed（2026-12-15，v0.1.6；需 build.ps1 的 CARGO_PROFILE_DEV_DEBUG=0）
pwsh -File build.ps1 -Mode release → target/release/steamserver-downloader.exe（2026-12-15）
release --help → 输出用法帮助并 exit 0，不启动 GUI
恢复 journal 生命周期      → 成功退役、写队列优先、不可发布目标、运行中重载、同目录门闩与
                              清理失败故障注入均有回归测试
Finalizing exit 7 修复      → `bootstrap_exit_without_live_successor_does_not_hang_the_job` 通过
进度写盘节流                → `sub_step_progress_advances_memory_without_rewriting_the_file` 覆盖真实字节变化与 1 秒兜底
自定义目录安装              → `install_integration` 覆盖默认目录、自定义目录、自定义 servers_root 与 marker 失败清理
Steam 客户端确认面板        → 真实窗口 440px 居中，无重叠；取消后无 tasks.json/任务记录
类型筛选 / 体积解析         → `genre_filter_narrows_and_never_offers_the_generic_marker`、
                              `windows_size_matches_the_measured_size_on_disk` 等相关单测通过
actionlint 1.7.12            → 通过
package-release.ps1         → 2026-12-06 生成 dist/Steamserver-Downloader-0.1.0-win-x64.zip + .sha256（v0.1.3 未重跑）
GUI 冒烟                    → 进程存活，data/{catalog,locales,logs,servers,steamcmd,updates,updater} + logs/app.log
恢复面板真实窗口            → 推荐标签、悬停说明与离开复位正常；取消后 settings/tasks/journal 哈希不变
已结束任务移除              → 任务行显示「移除」，点击后 tasks.json 任务数 1 → 0
图标校验                    → EXE 内嵌 7 档 ICO；WM_GETICON 返回有效句柄；标题栏渲染正确
首启 / 英文界面              → 隔离目录实拍通过
收藏筛选                    → 收藏页仅显示 App 740，星标与持久化正常
单实例                      → 第二次启动退出码 0，活动进程数保持 1
窗口关闭                    → 旧版实测为进程存活、visible=true、minimized=true；新确认弹窗待复验
托盘不可用回退              → `Shell_NotifyIconW(NIM_ADD)` 返回 ERROR_ACCESS_DENIED，主程序继续运行
启动 / 空闲资源             → 3 次实测 633 / 45 / 47 ms，峰值 Working Set 29.5 MiB
匿名下载探针                → 2026-12-05 App 90 完整下载约 906 MB、校验、提交并发布；manifest `StateFlags=4`
停止进程树                  → 探针触发 stop 后 SteamCMD/探针进程均为 0，暂存与空 journal 清理完成
Release ZIP 冒烟            → 解压后首启正常；新关闭确认弹窗待复验
更新下载集成测试            → 本地 fixture 与真实 GitHub Release `v0.1.0` 均通过查询、流式下载与 SHA-256 校验；EXE 替换、ready 与回滚仍待真实升级实测
更新助手失败回滚探针        → 2026-12-06 `target/acceptance-update/updater/update-session.json` phase=rolled_back，旧 EXE 哈希与备份一致，ready marker 缺失后回滚
运行库导入表                → `dumpbin /DEPENDENTS` 显示 Release EXE 导入 VCRUNTIME140.dll 与 api-ms-win-crt-*；干净 Windows 仍需实测
```

直接运行 `cargo test --locked` 而不设置 `CARGO_PROFILE_DEV_DEBUG=0` 会命中本机
`ring` 的 `cl.exe D8050`（超长 `/Z7` 调试记录），这不是项目回归；
`build.ps1` 已设置该环境变量，上面的测试命令是在该前提下执行的。

## 仍需完成的专项测试

- [ ] 启动加载时忽略“无待恢复任务”的 Completed journal。`load_pending_recoveries()` 已实现该过滤，
      但当前只有 `completed_journal_can_be_retired` 覆盖 helper，尚未单独覆盖启动路径。
- [ ] `Command::Recover` 队列持久化失败时 journal 保留的故障注入测试。当前代码顺序已改为
      “先写队列、再删 journal”，但没有模拟 `persist()` 失败的专项用例。

这两项是代码已修但测试未闭环的缺口，不以现有全量测试通过代替。

## 仍需真机验收（architecture.md §15.2 / §18）

- [x] 匿名真实下载一个 Windows 服务端（含进度行格式与速度字段）。2026-12-05 实测 App 90（Half-Life Dedicated Server）：下载约 906 MB、校验、提交并发布到目标目录；`steamapps/appmanifest_90.acf` 为 `StateFlags=4`、`SizeOnDisk=84036925`，探针输出 `completed App 90`。
- [ ]（暂缓）账号登录 + Steam Guard 的 stdin 交互实测：需真实账号凭据，按用户决定暂缓。
- [ ]（降级口径）私有 Beta 真机下载实测暂缓：降级为验证“Beta 密码只经 stdin、不写命令行、
      不落盘、日志脱敏”的代码链路与单元测试，不覆盖真机提示交互。
- [x] 停止后 Job Object 内无残留子进程（真实 steamcmd 启动后触发 stop，残留进程为 0）。
- [ ]（部分完成）更新时配置保留、异常退出后恢复、`.previous` 清理。2026-12-12 用 fake SteamCMD
      完成「已安装 → 更新」流程实测（Finalizing → 配置保护 → switch → publish → completed，
      `.previous` 删除已核对），该流程曾暴露配置保护读取时机 bug，已修复；真实 Release 升级
      后 settings.json（语言、收藏）逐字段核对保留（见下一条）。异常退出后的任务恢复与
      配置冲突场景（受保护文件内容不同）仍待真实样本。
- [x] 更新助手替换 EXE、健康检查与失败回滚的端到端链路。2026-12-12 以真实 GitHub Release
      完成：v0.1.3 → v0.1.4 与 v0.1.4-fixed → v0.1.5 两次成功升级（更新下载、SHA-256 校验、
      helper 替换 EXE、健康检查 ready marker、配置与收藏保留、备份清理、重启后窗口显示新
      版本号），以及一次健康检查失败回滚（注入 ready marker 无法写入，helper 90 秒超时后
      `rolled_back`，EXE 哈希还原为升级前）。回滚路径曾暴露两处真机 bug——配置保护读取时机
      与 helper 自身映像占位 `.old` 导致回滚 ACCESS_DENIED——均已修复并回归
      （见 fix-history.md 第九、十轮）。会话文件随回滚保留 \`rolled_back\` 终态与原因。
- [ ]（暂缓）干净 Windows 10/11 上是否仍需附带运行库 DLL；`dumpbin /DEPENDENTS` 已确认当前 EXE 导入 VCRUNTIME140.dll 与 api-ms-win-crt-*，本机有运行库所以启动正常，不能替代干净机实测。按用户决定暂缓。
- [x] 冷/热启动与空闲内存达标（本机 release 实测 633/45/47 ms，峰值 Working Set 29.5 MiB）。
- [x] 1 万行真实日志下的鼠标/键盘交互验收。2026-12-12 用 `examples/fake_steamcmd.rs`（伪装
      SteamCMD 走真实任务链路）以约 500 行/秒灌入 10000 行（约 20 秒）：灌入期间通过
      PostMessage 驱动「目录 ↔ 任务队列」页面往返切换 2 轮并截图，页面渲染与底部日志带
      （尾部 500 行、最新行贴底）全程正常，采样期间应用进程 CPU 0.3%-0.8%；任务最终
      `completed`，磁盘日志 10002 行，manifest 正常发布。验收产物（驱动脚本、夹具与过程
      截图）保存在 target/logflood/（不入库），探针源码 examples/fake_steamcmd.rs 入库。
- [ ] 普通桌面会话中的托盘图标显示、“显示主窗口”和“退出”菜单点击；受限宿主下仅验证了 `NIM_ADD` 被拒后的回退路径。
- [ ]（暂缓）Windows 中文输入法人工输入；截图、字体回退和旧版关闭最小化已实测，不等于输入法交互已验收。按用户决定暂缓。
- [x] 右上角 `×` 的“完全退出 / 隐藏窗口 / 取消”弹窗与恢复完成弹窗 GUI 交互复验：2026-12-12 用户真机确认通过。
- [ ] 2026-12-07 之后新增/调整界面的真实窗口复验：设置页滚动到底、语言切换文案、
      类型两行标签与选中态、Windows 体积提示、任务错误行；本轮只验证了构建与单测。

## 实现说明

“单 EXE”指用户分发一个主程序，程序文件不写注册表。首次构建需要 C++ 工具链与依赖：
`scripts/bootstrap-dependencies.ps1` 通过 `scripts/crates-proxy.mjs`（Node OpenSSL，环回 HTTP）拉取 crates.io，
并把依赖固化到 `.cargo-home`，之后可完全离线构建。

完整审查结论与修复计划见 [code-review.md](code-review.md)，真实反馈的时间线见
[fix-history.md](fix-history.md)。

## 2026-12-05 文档复核（历史记录）

2026-12-05 以当时源码和仓库证据做过一次复核：`fmt` / `check` / `clippy` / `test` / `release build`
均通过（当时 154 passed），App 90 匿名下载、停止进程树、启动/空闲性能和 Release ZIP 首启的证据有效。
当时发现的文档不一致已在 2026-12-06 修订；测试数量、当前状态和剩余待办统一以本文档上方各节为准，
修复过程见 [fix-history.md](fix-history.md)。

