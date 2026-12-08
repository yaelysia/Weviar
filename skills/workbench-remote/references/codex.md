<!-- Managed by Claude Workbench -->

# Codex 派单与交互

## 普通 MCP 的执行节点所有权

list_codex_devices 发现支持接单的节点；get_device_status 确认账户及当前连接；list_codex_models(device,workspace?) 查询实际模型目录。不启动模型轮次来探测。必要时通过 get_environment 和 run_command 核对工作树与 Git HEAD。

delegate_to_codex 的普通 Schema 需要 device 和调用方保存的 24 位小写十六进制 request_id；新轮次提供执行节点实际绝对 workspace 与 task。远端提交带当前 connection；默认只读，明确授权才 write=true。worktree、cwd、model、reasoning_effort、expect_head、review、images、output_schema 等按实际 Schema 填写；固定目标 review 不同时提供普通 task。原生审查与写入任务的约束由执行端校验。

保存返回的 task 引用。request_id 对应 codex_ 前缀任务 ID，同一提交重试复用 ID 和参数；不要把连接丢失或未知状态当作任务失败。执行节点持有 Worker、原生线程、问题和日志，控制节点重启不需重新派单。list_tasks(owner_device,kind="codex") 也可查已有任务。

## 跟进、问答、恢复

- get_task(task) 查看 phase 和 record.pending；get_task_output(task,stream="result"/"events"/"stderr",offset=...) 按字节分页。完整结果及日志留在执行账户。
- respond_to_task(task,request_id,answers) 使用 pending 的真实问题 ID 与实际选项；普通问题按问题 ID 填写，审批按实际 decision 选项；null 表示跳过/拒绝。审批需依据用户已有授权，不自动批准。远端回答和取消另传当前 connection。
- 接回运行任务只读取原引用；原生新轮次续接使用新 request_id 和 session={action:"resume" 或 "fork",task_id:原任务ID}，原任务须已结束且有原生线程。也可使用 session.thread_id 并提供真实 workspace（包括历史原生会话）。不是重新启动原任务。
- cancel_task 仅请求取消，查询实际结束状态。执行节点管理页的 Agent 区域也可查看和取消实际任务。

## 受管 Claude 会话

如果 tools/list 的 delegate_to_codex 是会话专有票据版，使用其真实 Schema；通过 tasks/get 跟进，按交接的 request_id 使用 answer_codex_question，get_codex_output 查看输出，tasks/cancel 取消。新派单仍由执行节点持有，旧任务通过原有票据读取。不要把普通 task 对象和旧 taskId 混用。
