<!-- Managed by Claude Workbench -->

# Claude 原生会话与扩展

list_claude_projects(device) 和 list_claude_sessions(device,id) 返回执行设备上的 Claude 原生项目和会话。查询关联的织域项目时，使用启动上下文中的 织域项目 ID 调用 project.workspace.get。通过 list_capabilities(group="agent.claude",query=...,detail="schema") 按需寻找具体操作，避免加载全部专项定义。

远端规范操作读取时可携带所选设备的 connection，写入时必须携带。用 get_device_status 取得当前代次，本机省略。

常见场景：
- 查询 agent.claude.state/history、tool_detail 或 task_output；需要原生会话历史时核对 agent.claude-code.history。
- connect/stop/rename/fork 等沿现有原生会话能力；重命名、分叉等依赖目标实际 SDK 支持，不保证所有版本可用。
- 附件上传返回实际附件 ID；attachment_preview、attachment_read 按返回字节游标分页，tool_image 返回媒体类型与 Base64；带附件发送使用真实当前会话的附件。不要将跨会话 ID 混用。
- models、runtime_settings、runtime_apply、context_usage、token_usage、project_settings、set_project_settings 等访问实际运行设置与统计；修改项目配置沿原 revision 约束。原生权限模式及消息发送按用户授权。
- extensions 查询实际 MCP/Skills 状态，mcp_reconnect/reload_skills/reload_plugins 按需使用原生接口。受管节点 Claude 会话空闲时会检查原配置 wevia MCP 的连接及工具修订号，原生重连不会重新发送模型指令。恢复失败时先查实际节点/组件与原生扩展状态，不反复重启模型。主动改变 MCP 端口时，原会话续接才能更新静态配置。

旧 Python 兼容入口仍支持 describe_capability(capability="agent.claude-code.console") 和 call_capability(device=...,capability="agent.claude-code.console",operation=...,arguments=...) 的十项既有操作。原有会话票据、历史任务按实际接口使用。新的普通 MCP 工具仅在实现它们的正式节点可用。
