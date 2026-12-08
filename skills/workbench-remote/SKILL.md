---
name: workbench-remote
description: 通过织域 Wevia 已配对的设备连接执行 SSH 命令、打开远程终端或接回持久会话。适用于用户明确要在另一台织域设备上查看或操作时。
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
- 通过 Wevia MCP 操作已注册能力时，先调用 `list_capabilities`，在 `mcp_capabilities` 核对可调用的能力，再用 `describe_capability` 和 `call_capability`。操作 Claude Code 历史时，从执行节点的项目及会话列表取得实际项目 ID 和原生会话 ID。本 Skill 的 CLI 入口用于设备 SSH 和终端会话。

织域更新后，新开的 Agent 会话会加载同一节点刷新后的 Skill。
