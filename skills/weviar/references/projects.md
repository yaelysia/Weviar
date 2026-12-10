<!-- Managed by Claude Workbench -->

# 织域项目登记与 Agent 绑定

织域项目是跨设备目录登记，不是某个 Claude 原生项目 ID。登记保存在织域名册中，文件保存在目录所属设备，Agent 会话和任务保存在实际执行账户。

## 查找和登记

1. `list_projects()` 返回项目、目录及可登记设备的完整 `device_id/member/incarnation`，包括离线成员。`call_capability(id="device.mesh.status",arguments={})` 返回当前接入节点的织域诊断；写登记时使用其中 `local=true` 成员的 `incarnation` 作为 `local_incarnation`。
2. 在线选目录：从 `list_storage_sources` 取得位置与当前 `connection`，用 `browse_files(location,project_directory=true)` 核验所选目录。响应的非空 `native_path` 是可登记的系统原生绝对路径；`null` 表示未能确认，不从显示名称拼接路径。需要新目录时先 `create_directory(location,name)`，再确认返回的位置。
3. `create_project(name,device_id,member,incarnation,path,local_incarnation,request_id)` 创建项目和首个目录登记；`add_project_directory(project_id,device_id,member,incarnation,path,local_incarnation,request_id)` 增加登记。`device_id` 必须是完整设备 ID，不能填 `local`。两项 `request_id` 都是调用方生成并保存的 **32 位小写十六进制**字符串，重试使用原 ID 和相同参数。

登记允许设备离线，也允许已知路径当前尚不存在；它不创建或检查物理目录。Agent 启动时才在执行账户重新核验实际目录。不能将云盘路径作为项目主目录。

其他登记操作通过 `call_capability`：

| 能力 ID | arguments 中的字段 |
| --- | --- |
| `project.workspace.rename` | `project_id,name,local_incarnation` |
| `project.workspace.remove` | `project_id,local_incarnation` |
| `project.directory.update` | `project_id,directory_id,device_id,member,incarnation,path,local_incarnation` |
| `project.directory.remove` | `project_id,directory_id,local_incarnation` |

更新和移除只改变登记，不移动或删除磁盘文件。最后一个有效目录不能单独移除；确需移除整项登记时使用项目移除。被移除或已修改登记的旧创建请求不能恢复原登记。身份代次失效时重新读取名册；不要仅替换代次重放已失去原语义的请求。

## 选择实际执行目录

调用 `get_project_workspace(project_id,execution_device,directory_id)`，其中 execution_device 是实际执行设备 ID，directory_id 是选中的主目录登记。它返回最新目录集合和访问方式；省略 directory_id 可读取整张目录表。

执行设备上的目录标为 `access=local`；其他有效成员的目录标为 `weviar_mcp`，其非空 `storage_location` 相对于 MCP 接入节点；location 为 null 时当前不能通过存储访问。浏览时原样传递 location（包括首个请求的 native_path 标记），再使用响应中的存储路径翻页或进入子目录。离线目录仍保留登记，身份失效的目录为 unavailable。连接失效后重新查询，不把旧 connection 写进长期会话引用。

首次启动必须明确选择执行设备及其主目录。保存该目录的 `id,path,member,incarnation`；不要拿另一个成员的相同路径代替。目录被改动或设备重新入域时，执行端会拒绝旧选择。

## 启动与恢复

| 场景 | 调用方式 |
| --- | --- |
| 项目 Codex 新轮次 | `delegate_to_codex(device,request_id,task,weviar_project={project_id,directory_id,working_directory,member,incarnation},...)`；working_directory 取所选目录 path |
| 项目 Claude 新草稿 | `open_project_claude_session(device,project_id,main_directory,working_directory,member,incarnation,request_id)`；main_directory 取所选目录 id |
| 查询可恢复会话 | `list_project_agent_sessions(device,project_id,agent="codex" 或 "claude")` |

启动所用 request_id 为 **24 位小写十六进制**，与登记用的 32 位 ID 不同。远端提交附当前 connection；恢复保留返回的 owner_account。目标节点须公布 `project.agent.mcp.v1`，旧节点需先更新。

Codex 默认只读，获准修改才传 write=true；项目模式不再填写 workspace/worktree/cwd。普通 project 字符串仅是关联标签，不能替代 weviar_project 绑定。模型、思考、审查、输出 Schema 等仍按普通派单 Schema 选择；非 Git 目录需按实际意图显式传 skip_git_repo_check=true。保存返回 task；读取和取消使用原引用。已结束、已有原生线程的会话可用新 request_id 加 session={action:"resume" 或 "fork",task_id:原任务ID} 开始新轮次。活跃 Codex 任务用 list_tasks 查询，不要求出现在可恢复会话列表中。详见 [codex.md](codex.md)。

Claude 打开返回 session_ref={device,owner_account,id,session}、draft、phase 和 model_turn_enqueued=false。新草稿不会开始模型轮次；恢复已有会话可能继续原待发消息，但本次打开不添加消息。模型/思考设置用 runtime_apply，发送第一条消息才开始新交互；恢复时传原 session 与当前项目选择。不要把织域 project_id 填进 Claude 原生 id。后续按 [claude.md](claude.md) 使用 session_ref。

若受管 Claude 的同名 delegate_to_codex 是 Tasks 票据 Schema，继续使用原票据流程；需要上述完整项目绑定时，使用 `call_capability(id="agent.codex.submit",arguments=...)` 的普通任务引用流程。不要混用 task 与 Tasks 的 taskId。
