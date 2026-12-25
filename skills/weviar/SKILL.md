---
name: weviar
description: 使用 Weviar（Wevia、织域）的 MCP 和 CLI 操作成员设备。涉及 Android 手机控制、手机存储与内容、跨设备项目、远端终端和命令、Agent 会话与任务、文件或云盘传输、GitHub 事件监听时使用。
---

<!-- Managed by Claude Workbench -->

# Weviar 织域操作指南

优先使用已经接通的 Wevia MCP；它提供真实结构化能力、目标身份和任务状态。CLI 是 SSH 与交互终端的原生补充。不要为了调用 MCP 而重新实现 Git、Shell 或 Rclone。

## 入口与选择

- MCP 地址从当前节点「Agent 接入」取得（默认 http://127.0.0.1:18769/mcp）。先在客户端已连接的 MCP 服务中找 `wevia` 或对应配置名，也可按 `list_devices`、`get_device_status` 或所需的具体工具名检索。普通入口使用节点运行账户，受管 Claude 会话使用其实际配置的凭证。
- 旧协作台的 `workbench` 连接提供旧派单和监听工具。需要项目或存储工具时，确认当前连接实际提供相应工具，再执行操作。
- 已知工具直接调用。以当前 Schema 为准，支持时用 `detail="brief"` 精简 `list_devices`、`browse_files` 和 `list_capabilities`。按名称检索用 `query`，已知工具名要参数时用 `list_capabilities(query=工具名,detail="schema",limit=1)`。长尾操作用 `call_capability(id=...,arguments=...)`。
- `local` 是 MCP 接入节点。选设备用 `list_devices`，可用 `requires` 筛选。只在比较负载时加 `include=["resources"]`。需要单台设备详情时用 `get_device_status`。远端写操作携带当前 `connection`，不能用旧代次。已取得所需信息时无需再查一遍。
- 外部工具：`list_devices(requires=["node.external-tools.v1"],detail="brief")` 可找支持登记的节点；`call_capability(id="device.external_tools.list",arguments={"device":"local","query":"browser"})` 读取其用户手动登记的工具与 Skill。登记仅供发现，不代表可用性或执行授权。按外部工具自己的 Skill 和既有终端入口操作，不直接执行登记文本。
- 设备参数可直接填名称，connection 用列表里的短值。脚本按原文传给 `run_command`，不用 base64。长命令用 `start_background_command` 并填 `notify_session`，结束时会通知本会话，不要轮询，见 [terminal.md](references/terminal.md)。
- 长任务保存实际返回的 task 引用；通过 `list_tasks`、`get_task`、`get_task_output`、`cancel_task` 访问原所有者。accepted、queued、waiting_event 等不代表完成；状态未知不盲目重放。
- 在 Windows 设备上启动 Chrome 做测试时，重复使用同一个专用 `--user-data-dir`。反复新建配置会让 Windows 锁定账户，使整台设备约 10 分钟无法远程访问，见 [devices.md](references/devices.md)。
- 普通 MCP 与受管 Claude 的 Tasks 票据工具同名时，按本次实际 tools/list 的 Schema 调用。旧版节点可能只有三个通用工具和旧 Claude 组件能力；不假设新版接口可用。

## 按需读取

只读取当前任务相关的参考文件，不把整个能力清单全部加载进上下文：

| 任务 | 参考 |
| --- | --- |
| 设备选择、硬件/环境、连接、维护与更新 | [devices.md](references/devices.md) |
| Android 手机状态、Computer Use、存储与内容收发 | [android.md](references/android.md) |
| 项目登记、主目录选择、首次启动或恢复项目 Agent | [projects.md](references/projects.md) |
| 运行命令、持久终端、后台任务、断线接回 | [terminal.md](references/terminal.md) |
| 目录、正文快照、复制、传输、云盘容量及策略 | [storage.md](references/storage.md) |
| Codex 派单、模型、审批、恢复与分叉 | [codex.md](references/codex.md) |
| Claude 会话、附件、运行设置、MCP 自愈 | [claude.md](references/claude.md) |
| GitHub 监听、事件结果与会话投递 | [events.md](references/events.md) |

参数及可用性以当前 MCP 的 Schema、目标状态和实际执行结果为准，参考文件只是工作流指南。

## CLI 原生入口

```text
__WORKBENCH_COMMAND__ devices
__WORKBENCH_COMMAND__ ssh DEVICE -- "hostname"
__WORKBENCH_COMMAND__ ssh DEVICE
__WORKBENCH_COMMAND__ attach DEVICE SESSION_ID
```

使用当前安装账户的实际命令路径；单次 SSH 按目标 Shell 编写；交互式 attach 需要 TTY。无 MCP 或目标仅支持 SSH 时仍可用 CLI。CLI 不能替代未实现的结构化任务接口。
