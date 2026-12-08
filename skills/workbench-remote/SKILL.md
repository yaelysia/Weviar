---
name: workbench-remote
description: 使用织域 Wevia MCP 和 CLI 查询设备、资源、存储、Claude 会话，或在已配对设备上执行命令及接回持久终端。适用于跨设备协作、设备选择、文件浏览与远程执行。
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
- 旧版 MCP 仅支持原有 list_capabilities、describe_capability(capability=...) 和 call_capability(device=...,capability=...,operation=...,arguments=...)；以实际工具列表为准。原有会话专用 Codex 派单保持不变。CLI 用于 SSH、持久终端及其他原生命令，尚未接入 MCP 的终端交互不要虚构工具。

织域更新后，新开的 Agent 会话会加载同一节点刷新后的 Skill。
