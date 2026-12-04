# Steamserver-Downloader 代码审查与修复计划

## 1. 结论与验证基线

审查日期：2026-12-04。

已完整审查 Rust 核心模型、SteamCMD/进程/安装、更新/凭据/日志/诊断、Slint 界面与应用桥接，并核对设计文档。现有工程可以编译，但存在数据覆盖、任务永久挂起、目录误删和更新链路未接通等真实缺陷。

本轮验证：

- `cargo test --locked --offline`：102 passed，0 failed。
- `cargo check --all-targets --locked --offline`：通过，无警告。
- 审查期间未修改源码。
- 当前目录不是 Git 仓库，实施前先建立源码备份；`.codegraph/` 存在但索引为空。

严重度：

- P0：可能造成数据丢失、主程序损坏或核心功能完全不可用。
- P1：核心流程错误、永久卡死、恢复失效。
- P2：功能不符合约定、异常路径不一致、可维护性或可访问性问题。

## 2. 总体修复目标与不变量

1. 持久化失败不得让内存与磁盘进入不同状态，也不得删除唯一旧副本。
2. 每个任务事件绑定任务 ID，旧任务事件不得修改新任务。
3. 停止、超时、根进程退出后，SteamCMD 整棵进程树必须在有界时间内真正退出。
4. 半完成安装只能执行明确的恢复动作，恢复失败不得删除唯一可用版本。
5. 更新必须完成下载、校验、助手替换、ready 健康检查、提交或回滚闭环。
6. 账号、Beta、Guard 和排队任务重启后有确定的凭据处理策略，秘密绝不落盘。
7. 用户可见设置与界面行为一致，设置保存失败有明确反馈。

保持现有 Rust + Slint、单 EXE、`data/` 便携布局、单任务 FIFO 队列与 SteamCMD 后端。

## 3. P0/P1 核心修复

### 3.1 持久化与目录安全

证据：

- `src/updater.rs:630-660`、`src/diagnostics.rs:244-271`、`src/credentials.rs:195-242`：发布失败后恢复失败仍删除备份。
- `src/tasks.rs:429-457`：所有加载错误都进入隔离，备份失败仍返回空队列。
- `src/tasks.rs:490-493`：暂停状态写盘失败后内存未回滚。
- `src/app.rs:424-429`、`src/app.rs:1177-1186`：自定义目录保存失败后内存不回滚。
- `src/catalog.rs:219-226`：单个坏 metadata 导致整份目录回退。
- `src/catalog.rs:385-404`：未来时间戳永久阻止缓存更新。
- `src/tasks.rs:243-253`：路径和 App ID 校验不足。

实施：

1. 在 `config.rs` 收敛统一原子替换工具，供设置、任务、目录、诊断和凭据复用。
2. 新文件已发布后才删除旧备份；旧文件恢复后才删除临时文件；恢复失败保留备份并报告路径。
3. 队列加载改为显式 Result；仅明确损坏才隔离，I/O、未来 schema、隔离失败向上报告。
4. `set_paused` 增加快照回滚；目录变更保存成功后提交内存。
5. entries 与 metadata 分层校验，坏缓存跳过并记录 warning。
6. 统一 App ID 与路径校验，拒绝根目录、NUL、`..`、设备路径、保留名和非法 staging 关系。
7. `fetched_at > now` 视为无效或 Stale，允许后续合法响应修复。

验收：发布/恢复故障、队列不可读、未来 schema、目录回滚、坏缓存、未来时间戳、非法路径均有测试。

### 3.2 任务事件与生命周期

证据：

- `src/app.rs:57-65`、`src/app.rs:855-877`：Stage/Progress 无任务 ID。
- `src/app.rs:1246-1252`、`src/app.rs:1294-1299`：退出无 worker 停止/join 屏障。
- `src/app.rs:350-383`：worker panic 不发送 Finished。
- `src/app.rs:321-347`：start_next 后 manager 失败可能残留 Preparing。
- `src/app.rs:1049-1065`、`src/app.rs:1195-1207`：异步命令使用列表 index。

实施：

1. Stage、Progress、Finished 统一携带 task_id。
2. 仅接受 ID 匹配当前 active task 的事件，状态只允许单调推进。
3. 所有 worker 增加 panic 边界，保证终态事件。
4. 启动前完成可失败校验；启动后错误必须使当前任务进入终态。
5. 命令 worker 独占队列状态，UI 发送命令与快照，避免锁内同步磁盘 I/O。
6. 退出流程包含停止接收、暂停持久化、请求停止、有界等待、超时标记 Interrupted、最终持久化。
7. Remove/Retry/Delete 使用稳定 ID，Start 使用 UUID 或单调序列。

验收：迟到事件、worker panic、manager 失败、下载中退出、模型变化后命令均有回归测试。

### 3.3 SteamCMD 进程树管理

证据：

- `src/process.rs:477-498`、`src/steamcmd.rs:414-433`：根进程退出后等待 EOF 可越过 timeout/stop。
- `src/process.rs:400-419`、`src/process.rs:534-538`：终止 Job 后未等待进程树真正停止。
- `src/process.rs:651-665`、`src/process.rs:724-730`：successor 重复 Assign 失败且退出码权限不足。
- `src/steamcmd.rs:447-456`：exit 7 后 successor 跟踪过晚。
- `src/steamcmd.rs:339-345`、`src/steamcmd.rs:509-527`：Beta 密码未发送。
- `src/installer.rs:667-748`：Finalizing 阶段取消被忽略。
- `src/process.rs:438-449`：spawn 与 Job assignment 间存在逃逸窗口。

实施：

1. 根进程退出后的输出排空使用独立 deadline，到期终止并等待 Job。
2. 统一 terminate_and_wait，确认进程树停止后再清理目录。
3. successor 复用原 Job，补齐查询权限，exit 7 后立即并行跟踪。
4. Beta 密码按真实受控提示协议发送，不进入脚本、命令行或日志。
5. 不可逆切换前与关键提交点检查取消。
6. 使用 CREATE_SUSPENDED，Assign 成功后恢复线程。
7. 受限宿主 Job 提供结构化错误或受限运行模式。

验收：根退出后代休眠、独占句柄、exit 7、Beta 提示、Finalizing 取消、立即派生后代均有测试。

### 3.4 安装恢复与安装校验

证据：

- `src/installer.rs:308-309`、`src/installer.rs:379-389`：成功更新后 KeepPrevious 删除唯一可用版本。
- `src/installer.rs:265-284`、`src/installer.rs:317-389`：恢复 marker 未接线且路径未校验。
- `src/installer.rs:421-488`：ACF 接受额外根对象、重复键、错误嵌套和未完成状态。
- `src/tasks.rs:627-652`：中断任务可直接重试并清除恢复标记。
- `src/tasks.rs:217-221`：模型 staging 路径与实际执行路径不一致。
- `src/installer.rs:580-594`、`src/installer.rs:733-738`：预建空目标目录在 Windows 发布失败。
- `src/installer.rs:226-234`：配置大小限制在完整读取之后才检查。
- `src/installer.rs:194-207`、`src/installer.rs:541-558`：staging 符号链接可导致越界操作。

实施：

1. 完成切换后清空 previous_dir，Completed 为终态；KeepPrevious 删除前验证 previous。
2. 启动扫描 journal 并关联任务，恢复 marker 的 session 仅允许 UUID，路径 canonical 后限制在允许根内。
3. 拒绝 reparse/symlink，校验 target、staged、previous 的祖先关系。
4. ACF 要求唯一顶层 AppState、无重复键、严格数值域、非空 installdir。
5. RecoveryRequired 任务禁止普通重试，先完成显式恢复。
6. 模型与执行层使用同一 staging 字段。
7. 空目标目录先 journal 化移走或移除再发布；非空无 manifest 仍拒绝。
8. 配置大小先 metadata 预检，再限额流读取。
9. marker 写失败不得吞掉，终态同步清理引用并保证恢复幂等。

验收：previous 存在/缺失、越界 marker、恶意 ACF、空目录、超大配置、symlink、恢复幂等均有测试。

## 4. 更新链路修复

证据：

- `src/main.rs:3-7`、`src/app.rs:274-299`：CLI、下载、会话、助手未接入，auto_update 无运行调用。
- `src/updater.rs:1060-1078`、`src/updater.rs:1155-1169`：健康检查等待新程序退出，正常持续运行反而回滚。
- `src/updater.rs:1050-1059`、`src/updater.rs:1135`：直接覆盖 EXE，备份仅检查存在性。

实施：

1. main 在 GUI 前解析 updater CLI，分发 Run、MarkReady、Rollback。
2. 更新命令完成查询、流式下载、SHA-256/大小校验、session、HelperPlan、停止任务、启动助手与退出。
3. 主窗口初始化成功后 mark_ready。
4. 健康检查使用合法 marker 加最短稳定运行窗口，持续运行即成功。
5. 新 EXE 与备份使用同目录临时文件、sync_all、校验后原子发布，记录哈希。
6. 启动识别未完成 session，支持继续或回滚，回滚前验证备份。
7. auto_update 启动节流检查并记录最后检查时间。
8. 增加下载并安装更新 UI、进度、失败原因和回滚状态。

验收：本地 fixture 全链路、持续运行、立即退出、助手中断、残缺备份、autoUpdate 节流。

## 5. 设置、凭据、界面与本地化修复

证据：

- `src/app.rs:751-761`、`ui/main.slint:992-1076`：语言、SteamCMD 来源/路径、服务端根目录控件缺失。
- `ui/main.slint` 大量硬编码中文；`src/i18n.rs:85-115` 外部包忽略 code。
- `src/app.rs:1125-1155`：空密码保存覆盖已保存密码。
- `src/app.rs:1231-1243`：关闭只隐藏，无托盘恢复入口。
- `src/app.rs:1068-1100`：目录选择只打开资源管理器，编辑后打开旧路径。
- `src/app.rs:780-800`、`src/logging.rs:147-167`：应用日志无滚动，write_bytes 绕过脱敏。
- `src/diagnostics.rs:206-219`：探针超时不终止进程，目录遍历无预算。

实施：

1. 增加语言、SteamCMD 来源/手动路径、服务端根目录控件并即时刷新。
2. 用户可见文案统一本地化，外部包按 code 选择，明确回退策略。
3. 凭据保存区分保持、清除、替换；空密码且用户名匹配时保留。
4. 实现原生文件/目录选择或明确改为打开目录；编辑目录同步 selection。
5. 实现托盘显示与退出，或关闭时最小化。
6. 秘密使用专用包装类型并清零，退出清空 UI secret，排队秘密不持久化。
7. app.log 接入有界滚动和统一脱敏，write_bytes 改为私有或先脱敏。
8. 诊断探针使用 Tokio Command，超时终止进程树；遍历设置深度、条目数和时限。
9. 日志增量追加，提供滚动历史；搜索与通知刷新去重。

验收：英文切换、外部包隔离、密码保持、路径保存、托盘恢复、日志滚动与脱敏、探针无残留。

## 6. 数据流、API 与兼容性变更

- TaskQueue 加载改为显式 Result。
- BackendEvent 统一携带 task_id。
- Task::new 接收 staging root，执行层以显式字段为准。
- 新增 RecoveryRequired、恢复命令与恢复 UI。
- Settings 保持现有 JSON camelCase 兼容，新字段提供默认值。
- 更新 CLI 成为正式入口，mark-ready/rollback 在 GUI 前分发。
- 旧 tasks.json、catalog.json、settings.json 继续可读，未来 schema 只报告并保留。

## 7. 实施顺序与交付

1. 阶段 A：备份源码，保存本计划，统一原子写，修复队列/目录持久化与输入校验。
2. 阶段 B：事件绑定 ID、worker panic 边界、退出屏障、稳定命令 ID。
3. 阶段 C：进程树终止、successor、Beta 密码、Finalizing 取消、恢复防护。
4. 阶段 D：更新 CLI、助手、健康检查、原子替换与回滚。
5. 阶段 E：设置控件、本地化、凭据、托盘、日志与诊断。
6. 阶段 F：单元/集成测试、Windows 真机流程、更新故障注入、GUI 冒烟。

每阶段完成后运行：

```powershell
cargo test --locked --offline
cargo check --all-targets --locked --offline
cargo build --release --locked --offline
```

最终验收补充真实匿名下载、账号 + Guard + 私有 Beta、停止/超时/重启进程树检查、更新成功/健康失败/助手中断测试，并更新 README.md 与 IMPLEMENTATION.md。

## 8. 假设与暂缓项

- 保持 Windows 10/11 x64 目标，不新增跨平台下载能力。
- SteamCMD 官方 ZIP 是否包含必须同步更新的配套 DLL 尚未验证，先检查实际 ZIP 清单。
- Slint accessible-action 与键盘处理是否重复触发需真机验证，先统一激活入口。
- 真实 SteamCMD、GitHub Release、断电注入和干净 Windows 运行库验收在修复后执行。
