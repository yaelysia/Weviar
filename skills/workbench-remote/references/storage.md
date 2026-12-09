<!-- Managed by Claude Workbench -->

# 存储和云盘

## 浏览和复制

1. list_storage_sources 返回相对于当前接入节点的来源标识及实际连接信息。使用来源返回的 source/path/connection 构造 location，不把另一台设备的本地路径直接当成本机路径。
2. browse_files(location,query?,sort?,order?,after?) 读取当前目录，名称检索不递归。保留上一页 next 作为 after，保持检索条件和位置不变。来源返回的对象标识和路径歧义信息原样保留。
3. copy_files(source,destination,directory) 使用真实源位置和已有目标目录位置，directory 对应源是否为目录。peer 来源/目标保留实际 connection。返回 job、owner_device 及 task；复制任务所有者是发起复制的接入节点，而不是源设备或目标设备。
4. 用 list_tasks(kind="transfer",owner_device=...)、get_task(task) 或 list_transfers(device) 查询；get_task_output(stream="results") / get_transfer_results(owner_device,job,offset) 读取逐文件结果，按实际 next 分页；log 可用 get_transfer_log。cancel_task / cancel_transfer 请求取消，远端取消带当前 connection。复制不会覆盖已有不同内容，取消不撤回已经复制的文件。

`get_file_info(location)` 查询单个文件的大小和修改时间。`read_file(location)` 读取最大 1 MiB 的 UTF-8 或带 BOM 的 UTF-16 文本。用条目返回的 `path` 构造文件位置，保留已有的 `object_id`、`path_error` 和远端 `connection`。`next_offset` 为空表示读完；续读传 `offset=next_offset` 和同一 `revision`。正文变化后从头读取。云盘读取沿用现有下载额度和速率限制。其他格式及写入可通过已授权的原生文件工具处理。

## 云盘

使用 list_capabilities(query="云盘容量",detail="schema") 或直接 call_capability(id="storage.cloud.capacity",arguments={device:实际设备,remote:实际名称})。remote 是该节点账户配置的 Rclone 名称，不带 remote/ 或冒号。storage.cloud.summary 查询实际容量采样、流量、额度和限速。

storage.cloud.set_policy 先读取 summary 返回的完整 policy，仅修改用户要求的字段后完整提交。额度单位字节，速率字节/秒；null 不限，0 额度禁止新方向传输。保留时区及日重置设置。远端写操作带当前 connection。现有计量按节点和远端名称区分，不是服务商账单或跨节点共用额度。容量可能有警告、缺少采样或提供者不支持；不能据此虚构可用空间。

## 织域项目空间

从项目入口启动或恢复的会话会收到当前项目 ID、执行设备、主目录以及全部目录登记。通过 `call_capability(id="project.workspace.get", arguments={project_id,execution_device,directory_id})` 读取最新定义。主目录登记已移除时省略 directory_id 仍可读取整张项目目录表。

`access=local` 的目录属于执行设备。对于 `weviar_mcp` 目录，将此次返回的 storage_location 原样作为 browse_files 的 location；如位置包含 native_path，首个请求原样保留。随后使用浏览响应中的路径定位文件和子目录，省略 native_path。位置中的 connection 绑定到本次连接，失效后重新查询项目。设备离线时仍保留登记，已退出或被替换的身份标记 unavailable。
