<!-- Managed by Claude Workbench -->

# 设备选择与节点管理

## 选择执行设备

1. 选目标时优先用 `list_devices(detail="brief")`，核对成员状态和当前连接代次。工具参数中的设备可直接填显示名称（不分大小写）或 ID 开头至少 8 位，connection 可填列表返回的 12 位短值。名称重复、找不到或代次过期时操作被拒绝，不会改投其他设备。长期保存的记录仍用完整 ID。可用 `requires` 筛选公布能力，`cursor`、`limit` 分页。需要完整能力或诊断时省略 detail，需要已有资源采样时加 `include=["resources"]`。
   旧配对等待迁入时可继续使用原连接。中控台「织域成员」显示该设备最近一次迁入失败的原因。项目空间会在名册接纳设备后列出该设备，远端目录选择还需要有效的连接探测。
   Windows 需要安装或更新共享管理员 SSH 授权助手时，可从目标节点面板发起。无头设备使用运行节点的同一账户，在已有管理员权限的终端执行 `Wevia.exe ssh-grants-install`，自定义状态目录同时传入原 `--state`。该命令也能更新 0.8.23 或更早版本安装的助手，保留原有授权记录。
2. 用完整设备 ID 调用 `get_device_status`，核对 ssh_account、platform、connection_state、connection。缓存采样与当前运行条件不同；unknown 不表示离线，ssh_only 不表示已接通节点管理。`ssh_enabled=false` 表示 SSH 已暂停，不能用 gateway 的 running 推断可接受 SSH；旧节点缺此字段时值为 null。
3. `get_system_resources(device)` 请求实际节点更新采样；`get_environment(device)` 和 `list_agent_providers(device)` 选择工具环境及可接单账户。必要时用 `list_processes(device,query)` 核对进程。

例如寻找可接 Codex 的目标：list_codex_devices → get_device_status → list_codex_models；硬件或环境有特殊要求时再查询对应资源。不凭显示名称猜工作区。

## 管理与诊断

使用 list_capabilities 的 query、domain="device"/"system" 或具体 group。device.lifecycle.status 查目标真实运行与版本；device.connection.get/network/probe 查连接配置和路径；device.logs.read 读取固定类型日志。设备管理、进程终止、云盘策略等操作复用现有授权入口。

`device.mesh.status` 是当前接入节点的只读织域诊断：查看成员、身份冲突、旧连接迁入、同步/撤权状态及错误。membership 为 none/left/conflicted/unavailable 时不能按 active 处理；保留 domain 信息不等于仍获授权。冲突成员不会被自动选成有效连接。项目登记使用其中当前本机成员代次，具体流程见 [projects.md](projects.md)。

远端管理写操作携带 get_device_status 的当前 connection，本机省略。Windows 管理需要 SSH 账户和节点运行账户一致。加入、退出和退役只在织域面板办理。

版本更新、电源、组件与启动器由 device.update、device.component、system.power 等组按需发现。进程终止保留 list_processes 返回的 pid 和 identity。受理后查实际状态，不能把 accepted 当成操作成功；连接断开时不要自动重复不确定的写操作。节点更新及重启使用现有试运行和回滚机制。

### Windows 账户被锁定

Windows 默认在 10 分钟内累计 10 次密码错误后锁定账户 10 分钟。锁定期间公钥登录同样被拒绝，整台设备的远程命令、文件和管理都会中断，网络本身没有问题。

- 状态或命令返回「Windows 账户因多次密码错误被锁定」时，等待所示时间后再试。不要反复重连，不要修改密钥、授权或网络设置。旧版节点只显示「SSH 握手或登录失败」。同一账户仍能运行命令时，可用 `net user 账户名` 和 `net accounts` 只读核对。
- 在 Windows 上做网页测试或浏览器自动化时，Chrome 每次用全新配置目录启动，都会用空密码检查一次系统账户，计为一次密码错误。短时间内多次启动时，固定使用同一个专用的 `--user-data-dir`，或只启动一次浏览器并在其中开多个页面。不要使用用户日常的配置目录。同一配置从第三次启动起不再产生密码错误。
- 需要并行多个浏览器时，为每个并行位置各保留一个固定目录，不要每次新建。`runas`、`net use`、计划任务等使用错误密码也会累计。
- 锁定策略属于系统安全设置，未经用户同意不要修改。

### 成员提供更新包

- 使用 `device.update.catalog` 查询明确正式版本；可指定 provider_device 和对应的当前 provider_connection 查询由该成员可访问的发行信息。
- 调用 `device.update.install`，指定 device、version、远端目标的当前 connection；需要代下载时额外指定 provider_device（local 表示接入节点）及远端提供者的当前 provider_connection。目标需公布 node.update-staged.v1，提供者需公布 node.update-provider.v1；不支持时使用原更新方式或首次手动正式包迁移。实际发行包由提供者获取校验，目标重新校验后走原安装与回滚。
- 保存返回的 request_id 与 provider。到原提供节点查询 `device.lifecycle.status`（distribution_request_id 为原编号）。accepted、installing、unknown 都不是完成；unknown 时允许只读核实目标的原安装回执与运行版本，不自动再次下载、传包或安装。
- 批量更新应让提供者完成所有已受理的分发（包括接入节点本身）后才更新自己。不要依据显示名称代替身份，不要用新成员或新请求替换未知回执。
