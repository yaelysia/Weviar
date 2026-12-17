<!-- Managed by Claude Workbench -->

# 命令、终端与任务

普通操作用 run_command 或 start_background_command。需要交互输入、持续查看屏幕时用 create_terminal，用户可以稍后接管。用户要求在桌面打开终端，或确实需要用户在窗口里操作时，保留前台窗口。不要用窗口标题、进程名或全局隐藏规则拦截终端。

## 短命令与持久任务

run_command(device,command,cwd?,shell?,timeout_seconds?,output_limit?) 在实际执行账户运行短命令；远端带当前 connection。native 使用 Unix /bin/sh 或 Windows PowerShell，cwd 必须是实际绝对目录。默认超时 15 秒，最大 30 秒，stdout/stderr 分离并报告截断和 exit_code。非零 exit_code 是命令结果。目标缺少新版 helper 时显式选择 shell="ssh"（不另传 cwd）；SSH 255/超时可能表示远端结果未知，不自动重试。

长命令使用 start_background_command：事先生成并保存 32 位小写十六进制 request_id，指定真实 device、command 和 cwd；远端带当前 connection。timeout_seconds=0（默认）不限定执行时长。同一提交重试必须复用原 ID 和原参数。保存返回的 task。执行账户持久进程服务独立持有 Worker，控制端失联后可接回。

持久服务确认 Worker 未能启动时，原任务记录为 `error`，`message` 说明启动失败原因，`exit_code` 为 `null`。启动结果无法确认时，通过原任务引用查询。

工作流：选择设备及环境 → 通过短命令核对真实目录及 Git 状态 → start_background_command → get_task → get_task_output(stream="stdout" / "stderr",offset=...) → 按实际退出状态决定后续步骤。使用 next_offset 翻页；format="base64" 可无损读取字节。不要用 PTY 可见屏幕当作完整命令日志。

## 持久交互终端

list_terminals 查询实际执行账户的会话；create_terminal 可指定 cwd、rows、cols，返回 session.id。read_terminal 返回当前屏幕及修订号，不抢占已有查看器；write_terminal 的 input 是实际 UTF-8 输入，执行命令需包含回车（JSON 中用 \r 表示）；accepted 仅代表入队。terminal.session.resize 修改 PTY 尺寸；close_terminal 关闭真实会话。远端创建、输入、调整及关闭保留当前 connection，既有会话保留 owner_account。CLI attach 可接回同一终端，需交互式 TTY。

`list_terminal_shells(device, connection?)` 返回执行账户安装的 `wsl_distributions`，以及持久服务支持 WSL 的 `persistent_wsl`。通过 `create_terminal(..., wsl_distribution="具体发行版")` 显式选择其中一项。省略该参数使用原生系统终端。WSL 省略 cwd 时从所选发行版的 Linux 用户主目录启动。显式 cwd 填 Windows 执行账户可访问的绝对目录，由 WSL 解析。结构化命令的 `shell="native"` 在 Windows 上使用 PowerShell，可在命令中显式调用 `wsl.exe`。

旧持久服务未报告 terminal.agent.v1 时保留现有终端及后台进程，不强制重启服务来获取新操作。CLI 可继续使用原有终端能力。

## 统一任务访问

list_tasks(owner_device,kind) 按实际所有者及类型筛选：command、transfer、management、codex、github。get_task 接收原 task 对象；get_task_output 按类型和返回的 streams 选择输出；cancel_task 在支持 cancel 时使用原引用，远端取消另传当前 connection。管理任务只保存当前记录，更新等没有稳定任务 ID 的流程仍查对应管理状态。

任务引用记录 owner_device/owner_account/kind/id（管理另含 category），不包含临时连接代次。读取按实际原账户查询；失联后恢复同一 SSH 账户再读原任务。queued、running、waiting_input、waiting_event、unknown 都不是完成。管理任务和其他种类的日志分页语义不同，按实际 Schema/返回值使用。
