<!-- Managed by Claude Workbench -->

# 存储和云盘

## 浏览和复制

1. list_storage_sources 返回相对于当前接入节点的来源标识及实际连接信息。使用来源返回的 source/path/connection 构造 location，不把另一台设备的本地路径直接当成本机路径。
2. browse_files(location,query?,sort?,order?,after?) 读取当前目录，名称检索不递归。保留上一页 next 作为 after，保持检索条件和位置不变。来源返回的对象标识和路径歧义信息原样保留。
3. copy_files(source,destination,directory) 使用真实源位置和已有目标目录位置，directory 对应源是否为目录。peer 来源/目标保留实际 connection。返回 job、owner_device 及 task；复制任务所有者是发起复制的接入节点，而不是源设备或目标设备。
4. 用 list_tasks(kind="transfer",owner_device=...)、get_task(task) 或 list_transfers(device) 查询；get_task_output(stream="results") / get_transfer_results(owner_device,job,offset) 读取逐文件结果，按实际 next 分页；log 可用 get_transfer_log。cancel_task / cancel_transfer 请求取消，远端取消带当前 connection。复制不会覆盖已有不同内容，取消不撤回已经复制的文件。

仅查询目录或文件状态时不需要创建终端；用户需要读写文件内容且未提供相应结构化能力时，可通过已授权 SSH/命令使用原生文件工具。目录路径以目标实际账户为准。

## 云盘

使用 list_capabilities(query="云盘容量",detail="schema") 或直接 call_capability(id="storage.cloud.capacity",arguments={device:实际设备,remote:实际名称})。remote 是该节点账户配置的 Rclone 名称，不带 remote/ 或冒号。storage.cloud.summary 查询实际容量采样、流量、额度和限速。

storage.cloud.set_policy 先读取 summary 返回的完整 policy，仅修改用户要求的字段后完整提交。额度单位字节，速率字节/秒；null 不限，0 额度禁止新方向传输。保留时区及日重置设置。远端写操作带当前 connection。现有计量按节点和远端名称区分，不是服务商账单或跨节点共用额度。容量可能有警告、缺少采样或提供者不支持；不能据此虚构可用空间。
