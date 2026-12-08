<!-- Managed by Claude Workbench -->

# 设备选择与节点管理

## 选择执行设备

1. `list_devices`：paired_only=true 排除仅共享发现；include=["resources"] 获取已有采样；requires 筛选公布能力（例如 agent.codex.delegate）。cursor/limit 分页。
2. 用完整设备 ID 调用 `get_device_status`，核对 ssh_account、platform、connection_state、connection。缓存采样与当前运行条件不同；unknown 不表示离线，ssh_only 不表示已接通节点管理。
3. `get_system_resources(device)` 请求实际节点更新采样；`get_environment(device)` 和 `list_agent_providers(device)` 选择工具环境及可接单账户。必要时用 `list_processes(device,query)` 核对进程。

例如寻找可接 Codex 的目标：list_codex_devices → get_device_status → list_codex_models；硬件或环境有特殊要求时再查询对应资源。不凭显示名称猜工作区。

## 管理与诊断

使用 list_capabilities 的 query、domain="device"/"system" 或具体 group。device.lifecycle.status 查目标真实运行与版本；device.connection.get/network/probe 查实际配对和路径；device.logs.read 读取固定类型日志。设备管理、进程终止、云盘策略等操作复用现有授权入口。

远端管理写操作携带 get_device_status 的当前 connection；本机省略。Windows 管理需要配对 SSH 账户和节点运行账户一致，跨桌面/SSH 会话仍核对账户。配对修改的 device/connection 是管理节点，peer/peer_connection 是被修改的连接。新配对 peer_connection 为 null；设备目录发现不授予 SSH 权限。授权公钥前核对实际邀请、公钥及用户授权，不隐式启用共享管理员授权。

设备退役、接替、版本更新、电源、组件与启动器由 device.lifecycle、device.update、device.component、system.power 等组按需发现。进程终止保留 list_processes 返回的 pid 和 identity。受理后查实际状态，不能把 accepted 当成操作成功；连接断开时不要自动重复不确定的写操作。节点更新及重启使用现有试运行和回滚机制。
