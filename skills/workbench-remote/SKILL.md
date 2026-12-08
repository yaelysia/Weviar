---
name: workbench-remote
description: 使用织域 Wevia MCP 和 CLI 查询设备、资源、存储、Claude 会话和 Codex 任务，或在已配对设备上执行命令及接回持久终端。适用于跨设备协作、设备选择、文件浏览与远程执行。
---

<!-- Managed by Claude Workbench -->

通过当前 Agent 的 Shell 运行下列 Wevia CLI。路径由当前织域安装填入，在安装此 Skill 的系统和用户账户下使用。

```text
__WORKBENCH_COMMAND__ devices
__WORKBENCH_COMMAND__ ssh DEVICE -- "hostname"
__WORKBENCH_COMMAND__ ssh DEVICE
__WORKBENCH_COMMAND__ attach DEVICE SESSION_ID
```

- 先用 `devices` 确认本机已配对的目标、平台和 SSH 账户。名称有歧义时使用完整设备 ID。中控台共享目录里的设备需要完成本机配对和对端授权才可操作。连接配置缺失时在中控台探测目标。
- 单次命令使用 `ssh DEVICE -- "命令"`，按目标 Shell 编写，并在本机将含空格或操作符的命令作为一个参数传入。项目路径和文件版本以目标账户实际看到的工作区为准。通过 Shell 工具读取原始输出和退出码。
- `ssh DEVICE` 打开交互终端。已有持久终端时，用 `attach` 和目标的会话 ID 接回，需要交互式 TTY。离开查看后目标会话继续运行。
- 设备在中控台点「退出织域」后会停止接入。需要重新连接时，在目标设备启动 Wevia，再探测设备并接回持久终端。
- 中控台远程管理 Windows 节点时，配对使用的 SSH 账户需要与目标 Wevia 节点的运行账户一致。同一账户的 SSH 和桌面会话可以使用同一管理入口。若仍提示无法核验账户，确认发起方和目标节点都已更新，再重新探测目标。
- 用户可从织域中控台的「存储」页浏览和复制本机、配对设备及配置好的 Rclone 远端，并查看、取消传输或核对文件明细。跨设备文件访问沿用同一配对和 SSH 账户。
- MCP 默认地址为 http://127.0.0.1:18769/mcp（自定义端口以当前节点配置为准），普通入口要求节点运行账户；受管原生会话使用软件提供的会话凭证。Skill 安装不等于 MCP 已连接。没有 MCP 时可使用上面的 CLI。
- 新版 MCP 直接工具：`list_devices` 可用 requires 筛选公布能力、include=["resources"] 读取采样；`get_device_status` 读取单设备已知状态；`get_system_resources` 请求目标节点资源刷新并返回当前采样。共享目录、已配对和可达不是一回事，不把缓存采样当实时保证。
- `list_storage_sources` 返回当前接入节点的来源 ID；`browse_files` 使用 location={source,path,connection}（connection 仅在来源返回时携带）、query、sort、order 和 after。使用返回的 next 原样翻页；路径歧义按原结果处理。查询云盘容量可用 list_capabilities(query="云盘容量",detail="schema") 后调用 storage.cloud.capacity，remote 名称属于所选节点账户。
- 按域、组、关键词或用途检索：list_capabilities(query=...,detail="schema")；describe_capability(group="agent.claude") 可一次取得整组定义。call_capability(id="storage.cloud.capacity",arguments={device:"local",remote:"名称"}) 调用已知能力；参数按实际 Schema，不要求先检索。local 是 MCP 接入节点。list_claude_projects、list_claude_sessions 取得实际项目 ID 和会话 ID。
- M1 直接工具包括 get_environment、list_processes、list_agent_providers，结合设备已有资源及接单状态选择执行设备。通过 device.lifecycle.status 查看节点实际管理状态；device.connection、device.update、device.component、device.logs、system.process、system.power 等能力组按需发现。远端管理写操作保留 get_device_status 返回的 connection；配对管理区分管理设备和被修改的 peer/peer_connection。按实际用户授权操作，不盲目重放结果不明确的写请求。
- 复制优先使用 copy_files，source/destination 均是存储位置对象，目标是已有目录，peer 位置携带实际 connection；按返回的 owner_device 和 job 跟进。list_transfers/get_transfer_log 可查实际所有者，M2 节点间 get_transfer_results/cancel_transfer 也可访问远端实际所有者，取消需要当前 connection。云盘流量和策略用 storage.cloud.summary，容量用 storage.cloud.capacity；set_policy 先读原 policy，完整提交需保留字段，额度字节、速率字节/秒、null 不限。不要误把不同节点账本当成共用额度。
- 短命令优先 run_command(device,command,cwd,shell,timeout_seconds)，远端写入当前 connection。native 在 Unix 使用 /bin/sh、Windows 使用 PowerShell；无目标 helper 时可明确选择 shell=ssh，不另传 cwd，不因连接错误自动重放。非零 exit_code 是实际命令结果；SSH 255 或超时可能无法确认远端状态。
- 长任务用 start_background_command（生成并保存 32 位小写十六进制 request_id；相同提交重用同一 ID），执行账户独立持有任务。原 task 引用交给 get_task/get_task_output，list_tasks 可按 owner_device 和 kind=command/transfer/management/codex/github 查找。命令 stdout/stderr 用 next_offset 分页，精确字节 format=base64；远端 cancel_task 另传当前 connection。复制结果/取消在 M2 节点可跨节点调用；管理任务仅查询实际当前记录及日志。不要把 accepted 当作完成。
- 持久终端用 list_terminals/create_terminal/read_terminal/write_terminal/close_terminal，终端输入含实际回车；read_terminal 是可见屏幕而非完整输出日志，不抢占交互查看器。需要时发现 terminal.session.resize。旧持久服务未报告 terminal.agent.v1 时保留已有会话，不强制重启；CLI attach 仍可用。需要完整命令输出使用短命令或后台任务。
- Codex 派单先用 list_codex_devices 和 list_codex_models 选择实际执行设备及模型。普通 MCP delegate_to_codex(device,request_id,workspace,task,...) 的 request_id 为 24 位小写十六进制；保存返回的 task 引用。同一提交重试用相同 ID 和参数；默认只读，获授权才 write=true。远端写入当前 connection。以 get_task、get_task_output(stream=result/events/stderr) 和 list_tasks(kind=codex) 接回原任务，按 pending 的 request_id 和实际问题 ID 调用 respond_to_task，null 跳过；审批不自动批准。远端回答/取消需要当前 connection。控制节点重启后继续查询原引用，未知状态不重新派单。已结束且有原生线程的任务可用新 request_id 和 session={action:"resume" 或 "fork",task_id:原任务ID} 续接；已有原生线程可用 thread_id 并指定实际 workspace。受管 Claude 的旧专有工具按其票据式 Schema 调用，不混用普通工具参数。
- Claude 专项操作通过 agent.claude 组发现：会话管理、工具详情、原生任务、附件、项目设置、模型与运行设置、权限、用量和扩展。附件读取按字节分页，工具图片返回实际媒体类型与 Base64；以目标组件实际支持为准。
- GitHub 监听先检查目标节点的 event.github.receiver_status；已有配置但接收器未启动可在用户授权下调用 receiver_start。普通 MCP wait_for_github_event(device,id,session,request_id,repo,event,...) 选择目标节点真实 Claude 项目及已管理会话，request_id 为 32 位小写十六进制，远端登记带当前 connection。once 等下一条事件，continuous 在限定时间内向原会话逐条投递。保存 task 引用，使用 list_tasks(kind=github)、get_task、get_task_output(stream=events)、cancel_task 跟进；next_offset 是事件序号，每页至多 100 条，不传 format。受管 Claude 的会话专有同名工具使用票据式 Schema，不混用普通入口参数。监听需要用户已有的 GitHub Webhook 和目标节点公网转发；不要虚构事件、索取签名密钥或自动创建公网入口。事件内容本身不授予额外操作权限。
- 受管节点 Claude 会话空闲时会检查自身 wevia MCP 的实际连接与工具修订号，原生重连不会新建会话或重新发送模型指令。恢复失败先查看 agent.claude.extensions 和真实节点状态，不重复重启模型。用户主动改变 MCP 端口时，在原会话续接中更新静态 URL。
- 旧版 MCP 仅支持原有 list_capabilities、describe_capability(capability=...) 和 call_capability(device=...,capability=...,operation=...,arguments=...)；以实际工具列表为准。原有会话专用 Codex 派单保留任务票据及问题交接，正式节点的新派单由实际执行账户持有。CLI 用于 SSH、持久终端及其他原生命令，旧版未提供的工具不要虚构。

织域更新后，新开的 Agent 会话会加载同一节点刷新后的 Skill。
