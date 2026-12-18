<!-- Managed by Claude Workbench -->

# Claude 原生会话与扩展

发现 CLI 可用但缺少 `agent.claude-code.history` 时，先查节点的 Agent 状态。受管会话可通过 `get_claude_session` 读取最近消息。安装官方 SDK 需用户明确同意下载，在支持的节点通过「Agent 状态 → 下载并安装」或 `device.component.agent_cli` 的 `agent=claude-code,mode=install-sdk` 发起，按原管理任务查询并复查能力。CLI 的安装、更新与 SDK 安装独立。

list_claude_projects(device) 和 list_claude_sessions(device,id,refresh?) 返回执行设备上的 Claude 原生项目和会话。refresh 是布尔值，true 请求刷新实际索引。查询关联的织域项目时，使用启动上下文中的织域项目 ID 调用 get_project_workspace。通过 list_capabilities(group="agent.claude",query=...,detail="schema") 按需寻找具体操作，避免加载全部专项定义。

远端规范操作读取时可携带所选设备的 connection，写入时必须携带。用 get_device_status 取得当前代次，本机省略。项目启动和会话列表返回的 session_ref 包含 device、owner_account、id、session，后续会话级操作原样保留这四个字段，再加本次参数及当前 connection；项目级或账户级操作按实际 Schema 摘取相应字段，不额外传入 session 或 id。owner_account 用于拒绝配对账户变化，不传给 Claude HTTP 业务接口。

## 项目草稿、发送和交互

按 [projects.md](projects.md) 的当前目录选择调用 open_project_claude_session。新建只准备草稿，不发消息、不启动模型。恢复原 session 不添加消息，可能继续原本已经排队的消息。返回的 id 是实际 Claude 项目 ID，与织域 project_id 不同。

草稿可用 agent.claude.models/runtime_settings 查询模型配置，runtime_apply(settings={model,effort}) 修改下一轮设置。permission_mode 是对运行中原生会话的操作；不要用它给尚未启动的草稿模拟设置权限。发送与原生审批依据用户实际授权。

| 常用工具 | 用法 |
| --- | --- |
| send_claude_message | 携带 session_ref 字段和 text；返回受理后继续查询，不把受理当完成 |
| get_claude_session | 携带 session_ref 字段读取状态、待交互项 |
| respond_to_claude | 按真实待交互 request_id/response 回应，不编造确认请求 |
| interrupt_claude | 请求中断当前轮次，再查询实际状态 |

这些直接工具与 agent.claude.send/state/respond/interrupt 使用同一规范定义。运行历史、工具详情、任务输出仍按需查询相应规范能力。

## 图片与附件

附件上传返回当前会话的实际附件 ID。发送、预览、读取和移除均使用原 id/session；不能混用跨会话附件。下列操作通过 call_capability 调用：

| 能力 | 结果与限制 |
| --- | --- |
| agent.claude.tool_image | 指定 tool 和可选 index；完整图片至多 2 MiB，返回标准 MCP ImageContent，并保留原 structuredContent |
| agent.claude.attachment_image | 指定 attachment；仅支持当前会话的 PNG/JPEG/GIF/WebP 图片，至多 2 MiB，同样返回 ImageContent |
| agent.claude.tool_image_read | 工具大图字节分片，单图至多 16 MiB、每块至多 65536 字节；offset 为字节位置，续读保留 revision |
| agent.claude.attachment_read | 附件原字节分片，包括不适合内联的图片和普通文件；按 offset/next_offset/more 续读，元数据含 attachment.sha256，不接受 revision |

分片返回 JSON 中的媒体类型、Base64 字节和 next_offset，不是可独立显示的图片块。工具图片快照空闲 120 秒失效，总缓存至多 32 MiB、8 项；会话记录或来源身份变化时拒绝续读，从 offset=0 不带 revision 重取。原会话日志继续追加不会把新图片拼进旧快照。内联超限时按错误提示改用分片，不反复请求整张大图。

常见场景：

- 查询 agent.claude.state/history、tool_detail 或 task_output；需要原生会话历史时核对 agent.claude-code.history。
- connect/stop/rename/fork 等沿现有原生会话能力；重命名、分叉等依赖目标实际 SDK 支持，不保证所有版本可用。
- models、runtime_settings、runtime_apply、context_usage、token_usage、project_settings、set_project_settings 等访问实际运行设置与统计；修改项目配置沿原 revision 约束。原生权限模式及消息发送按用户授权。
- extensions 查询实际 MCP/Skills 状态，mcp_reconnect/reload_skills/reload_plugins 按需使用原生接口。受管节点 Claude 会话空闲时会检查原配置 wevia MCP 的连接及工具修订号，原生重连不会重新发送模型指令。恢复失败时先查实际节点/组件与原生扩展状态，不反复重启模型。主动改变 MCP 端口时，原会话续接才能更新静态配置。
- get_claude_session 返回的 updates 显示实际 CLI 更新状态；check_cli_update 手动刷新检查，set_cli_update_settings 提交完整 settings={auto_check:boolean,interval_hours:有限正数}。接口要求实际原生项目 id，但设置属于执行账户的 Claude 组件，不是单个项目。远端检查/设置带当前 connection；检查结果不是已完成升级。

旧 Python 兼容入口仍支持 describe_capability(capability="agent.claude-code.console") 和 call_capability(device=...,capability="agent.claude-code.console",operation=...,arguments=...) 的十项既有操作。原有会话票据、历史任务按实际接口使用。新的普通 MCP 工具仅在实现它们的正式节点可用。
