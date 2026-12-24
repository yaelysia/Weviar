<!-- Managed by Claude Workbench -->

# 存储和云盘

## 浏览和复制

1. list_storage_sources 返回相对于当前接入节点的来源标识及实际连接信息，同时发现在线织域成员配置的云盘。远端 cloud/... 标识包含所属成员与配置代次，按返回值原样使用，不自行拼接。使用来源返回的 id/path/connection 构造 location，其中 location.source=来源.id，不把另一台设备的本地路径直接当成本机路径。
2. 定位条目时使用 `browse_files(location,query=名称,detail="brief")`，名称检索不递归。需要大小、类型或时间时省略 detail。保留上一页 next 作为 after，保持检索条件和位置不变。来源返回的对象标识和路径歧义信息原样保留。
3. copy_files(source,destination,directory) 使用真实源位置和已有目标目录位置，directory 对应源是否为目录。peer 或 cloud 来源/目标保留实际 connection。返回 job、owner_device 及 task；任务归实际执行节点。返回 `lifecycle="preparing"` 时检查还没做完，复制尚未开始，接入节点会继续：保留这个 task 用 get_task 查，不要重复提交。之后 `lifecycle="not_started"` 表示没有开始，原因在 error，解决后可重新提交。Claude 会话复制大文件时填 notify_session 和 notify_note，用法同 [terminal.md](terminal.md) 的长命令，返回 `notify="registered"` 后不必轮询。设备间复制优先目标拉取，云盘复制归持有 Rclone 配置的节点，凭据及额度不离开所属节点。不同节点的云盘之间暂不支持直接复制。远端派单可使用 request_id + issued_at 保持幂等，回执未知时只查询或重试同一请求。普通物理文件复制可选 executor_device（实际成员 ID，或 local）和远端 executor_connection；不指定时使用自动执行端选择。显式指定远端要求 storage.explicit-dispatch.v1，执行端必须实际能访问源与目标，失败不擅自换节点。本机执行不携带远端派单编号和连接。云盘始终由持有凭据的成员执行。
4. 用 list_tasks(kind="transfer",owner_device=...)、get_task(task) 或 list_transfers(device) 查询；get_task_output(stream="results") / get_transfer_results(owner_device,job,offset) 读取逐文件结果，按实际 next 分页；log 可用 get_transfer_log。cancel_task / cancel_transfer 请求取消，远端取消带当前 connection。完整保留 task 返回的 owner_account、owner_member、owner_incarnation（旧任务可能没有成员字段），它们不是可更新的 connection；重新入域不能替换原任务身份。远端明细已清理时 get_task 可能返回原终态及 history_pruned=true，不能把缺少日志当作未执行或自动重建任务。离线或回执未知不等于取消。复制不会覆盖已有不同内容，取消不撤回已经复制的文件。

`create_directory(location,name)` 在本机或成员设备的已有目录下新建一个子目录。它不支持云盘、不递归创建，也不覆盖已有项。名称只传单个目录名。`browse_files(...,project_directory=true)` 可确认当前目录的原生路径，用于项目登记，见 [projects.md](projects.md)。

### Windows 上的 WSL 项目

从项目上下文取已登记的 WSL 目录的 `storage_location`，保留 `source`、`connection` 和 `native_path`，直接传给 `browse_files`。浏览子目录和读取文件用返回的路径。跨设备复制时，`copy_files` 自动选择 WSL 所属 Windows 节点执行，沿用原有任务回执和已有文件保护。不要将 UNC 路径改写成盘符路径或 Linux 绝对路径。所属端需公布 `storage.wsl-project.v1` 并能访问另一端。不同 Windows 节点各自持有的 WSL 目录之间暂不支持直接复制。

## 正文快照

`get_file_info(location)` 查询单个文件的大小和修改时间。`read_file(location)` 读取最大 1 MiB 的 UTF-8 或带 BOM 的 UTF-16 文本。用条目返回的 `path` 构造文件位置，保留已有的 `object_id`、`path_error` 和远端 `connection`。普通本机路径直接读取，不依赖 Rclone；云盘、远端和特殊路径处理仍使用既有存储通道。

第一页保存 `revision` 和 `sampled_at`；`consistency="snapshot"` 表示正文属于该次捕获。`offset/next_offset` 是 Unicode 字符位置，不是字节位置；续读传 `offset=next_offset` 和同一 revision，next_offset 为空表示读完。续页不会重新完整下载，也不会拼入同大小/同修改时间的新正文。每页仍核验当前来源身份和可观察的对象元数据；元数据变化、账号/成员/连接撤销、缓存过期或淘汰时拒绝续读，需要不带 revision 从头开始。快照空闲 120 秒过期，总缓存至多 16 MiB、32 项，不是长期文件句柄。

远端首次捕获沿用复制通道的并发、云盘额度和速率限制，已消耗的下载流量仍计入额度，包括失败前的部分下载。续页只取同次快照，不重复计下载量。内部读取任务不挤占用户传输历史。其他格式及写入可通过已授权的原生文件工具处理。

## 云盘

使用 list_capabilities(query="云盘容量",detail="schema") 或直接 call_capability(id="storage.cloud.capacity",arguments={device:实际设备,remote:实际名称})。remote 是该节点账户配置的 Rclone 名称，不带 remote/ 或冒号；远端 cloud/... 也可将完整来源 ID 作为 remote，device 指向所属节点并带来源的 connection，绑定当前配置代次。storage.cloud.summary 查询实际容量采样、流量、额度和限速。

storage.cloud.set_policy 先读取 summary 返回的完整 policy，仅修改用户要求的字段后完整提交。额度单位字节，速率字节/秒；null 不限，0 额度禁止新方向传输。保留时区及日重置设置。远端写操作带当前 connection。现有计量按节点和远端名称区分，不是服务商账单或跨节点共用额度。容量可能有警告、缺少采样或提供者不支持；不能据此虚构可用空间。

远端云盘的正文读取和目录浏览在所属端进行，分页保持完整来源 ID。云盘配置变化或所属节点重启后旧来源 ID 失效，重新执行 list_storage_sources(refresh=true) 获取新引用；不要把同名云盘当作同一账号。

直接使用 get_transfer_results、get_transfer_log、cancel_transfer 时也可携带原任务的 owner_account、owner_member、owner_incarnation；旧任务不含这些字段时保留原接口形状。已绑定的新版任务不应降级为未绑定调用。
