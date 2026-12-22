<!-- Managed by Claude Workbench -->

# Codex 派单与交互

## 查找原生会话

执行节点公布 `agent.codex.history.v1` 时，通过现有 `call_capability` 查询，无需启动模型。先选执行设备，远端带当前 connection。

- 执行端公布 `agent.codex.limits.v1` 时，按需调用 `agent.codex.limits`，传 `device` 和当前远端 `connection`，可指定 `owner_account` 核对账户。返回的 `windows` 包含窗口分钟数、已用百分比和重置时间（Unix 秒）。窗口随登录方式和当前账户变化。查询失败不能视为额度用尽。
- `agent.codex.sessions` 传 `device`，可选 `query`（原生正文检索）、`archived`（仅归档）、`limit`（默认 25，最多 50）。从 `sessions` 选择 thread_id 和 workspace，保留响应中的 owner_account。
- `agent.codex.history` 传 `device,owner_account,thread_id`，可选 `limit`（默认 6，最多 20）。返回最近一页轮次，页内正序，仅呈现用户与助手对话。两种查询均把 next_cursor 原样作为 cursor 翻页，切换账户或条件后重新开始。
- 续接时用 `delegate_to_codex`，传原 workspace、owner_account、`session={action:"resume",thread_id}`、新 task 和新的 24 位 request_id。分叉用 fork。先确认原客户端没有在同一会话执行，浏览历史不代表接管。非 Git 目录需明确 skip_git_repo_check。未知结果先按原任务号查询。

## 普通 MCP 的执行节点所有权

list_codex_devices 发现支持接单的节点；get_device_status 确认账户及当前连接；list_codex_models(device,workspace?) 查询实际模型目录。不启动模型轮次来探测。必要时通过 get_environment 和 run_command 核对工作树与 Git HEAD。

delegate_to_codex 的普通 Schema 需要 device 和调用方保存的 24 位小写十六进制 request_id；新轮次提供执行节点实际绝对 workspace 与 task。远端提交带当前 connection；默认只读，明确授权才 write=true。worktree、cwd、model、reasoning_effort、expect_head、review、images、output_schema 等按实际 Schema 填写；固定目标 review 不同时提供普通 task。原生审查与写入任务的约束由执行端校验。

保存返回的 task 引用。request_id 对应 codex_ 前缀任务 ID，同一提交重试复用 ID 和参数；不要把连接丢失或未知状态当作任务失败。执行节点持有 Worker、原生线程、问题和日志，控制节点重启不需重新派单。list_tasks(owner_device,kind="codex") 也可查已有任务。

## 织域项目绑定

按 [projects.md](projects.md) 选择执行设备和主目录后，delegate_to_codex 增加 `weviar_project={project_id,directory_id,working_directory,member,incarnation}`。路径及成员身份来自同一个当前目录登记，执行端严格核对。此模式省略 workspace/worktree/cwd；旧 `project` 字符串仍仅作关联标签。默认 write=false，不继承项目页面启动时的写入选择；非 Git 目录显式选择 skip_git_repo_check。model、reasoning_effort、review、images、output_schema、ephemeral、web_search、expect_head 等继续按本次任务填写。

桌面派单默认使用工作区写入和 Auto Review。MCP 仍默认只读。明确获准写入时，可在 `write=true` 下传 `approvals_reviewer="auto_review"` 或 `"user"`，省略时沿用执行账户配置。审批方式不会扩大沙箱范围。

同一 request_id 的重试必须保持完整派单参数和绑定选择一致；已受理的原请求返回原任务，不因目录随后移动、移除而启动第二份任务。新轮次重新读取项目定义并使用新 request_id。`list_project_agent_sessions(device,project_id,agent="codex")` 返回可恢复的已结束会话及 task 引用；活跃任务用 list_tasks。恢复时保留原 owner_account，原生线程和目录不能跨执行账户替换。

## 跟进、问答、恢复

- get_task(task) 查看 phase 和 record.pending；get_task_output(task,stream="result"/"events"/"stderr",offset=...) 按字节分页。完整结果及日志留在执行账户。
- respond_to_task(task,request_id,answers) 使用 pending 的真实问题 ID 与实际选项；普通问题按问题 ID 填写，审批按实际 decision 选项；null 表示跳过/拒绝。审批需依据用户已有授权，不自动批准。远端回答和取消另传当前 connection。
- 接回运行任务只读取原引用；原生新轮次续接使用新 request_id 和 session={action:"resume" 或 "fork",task_id:原任务ID}，普通 task_id 续接要求原任务 completed 且有原生线程；项目绑定任务也允许已有原生线程的 cancelled/failed。也可用 session.thread_id 接回同一执行账户的原生线程：普通未绑定项目模式提供真实 workspace；带 weviar_project 时仍省略 workspace/worktree/cwd，由当前绑定确定目录。这是在原线程上开始新轮次。
- cancel_task 仅请求取消，查询实际结束状态。执行节点管理页的 Agent 区域也可查看和取消实际任务。

## 受管 Claude 会话

如果 tools/list 的 delegate_to_codex 是会话专有票据版，使用其真实 Schema；通过 tasks/get 跟进，按交接的 request_id 使用 answer_codex_question，get_codex_output 查看输出，tasks/cancel 取消。需要完整 weviar_project 参数时用 call_capability(id="agent.codex.submit",arguments=...)，结果通过普通 get_task/get_task_output 跟进。新派单仍由执行节点持有，旧任务通过原有票据读取。不要把普通 task 对象和旧 taskId 混用。
