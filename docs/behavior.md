# 入口与回归对照

维护时从用户入口往下查，不按文件数判断功能是否冗余。表中用例名省略 `tests/test_` 和扩展名；Rust 以模块或包标识。列的是可复用的验证入口，不代表每轮都已验证，也不代替真机、跨平台或发行包验收。

## 桌面和执行端

| 入口 | 需保留的行为，包括失败时 | 观察入口 |
| --- | --- | --- |
| Windows 启动器、Linux `wevia`、源码和旧启动脚本 | start/stop/serve、指定账户、目录、端口、版本、后台、首次启动、Windows 登录自启、普通权限和单独的 SSH 授权助手；恢复时不改变身份 | `node_routing`、`windows_compat`、`native_http`、`tools/test-node-package.py` |
| 织域成员、`join-request` | 创建、申请、接纳、退役、退出、旧配对迁入和失败回退、重入域、名册同步、原生资料显式启用和 Windows 公钥投影；共享发现不授权，MCP 不增删成员 | `native_mesh`、`mesh_project_sync`、`node::mesh`、`weviar-core` |
| 设备、资源、维护、设置 | 设备选择与可达性、独立资源采样、SSE 全量和增量、别名、SSH 端口、网络、日志、环境、进程与启动身份、唤醒与电源、组件与 Skill 安装；过期连接拒绝写入 | `wevia_manage`、`native_system`、`node_performance`、`skill_references`、`console_ui` |
| 外部工具 | 设备设置中按执行账户登记和修改，手工状态、用途与调用说明只供发现。并发编辑检查修订号，翻页中途变更须重读，不执行登记文本。旧成员不支持登记时不能显示为空清单 | `node::manage::external_tools`、`capabilities::catalog`、`console_ui` |
| 成员连接与控制通道 | Pigeons/Iroh 直连、中继、代理、成员中转、路径恢复与撤权；SSH 主机密钥和执行账户、回环归属、命名管道、持久转发与旧 SSH 回退；原生 mTLS 只开放限定隧道 | `account_boundaries`、`native_peer`、`native_http`、`native_mesh`、`network_bench`、`tools/network-*.rs` |
| 线路管理与诊断 | 本机代理、按成员代次绑定的线路策略、普通与交互和批量连接。设置加载失败不能覆盖已有值，最近业务路径不能替代策略。区分强制线路和自动恢复，保留端口变化、账户锁定和超时提示 | `node::route_settings`、`node::transport::broker`、`console_ui`、`tests/nat_lab.sh`、`tools/network-pigeons.rs` |
| 终端、命令与后台 | 本机、SSH、WSL、持久 PTY、接回、尺寸、输入输出、历史、关闭、短命令、超时、截断、后台任务和取消；关闭视图不结束进程 | `native_http`、`node_routing`、`console_ui`、`terminal_agent` |
| 更新、分发、回退 | 稳定版与指定实验版、原账户和状态目录、平台与摘要核验、代下载和收据、试运行、失败恢复、保留上一槽、启动器；复制和安装互斥 | `wevia_update`、`native_mesh`、`storage_lifetime`、`node::update` |
| CLI、MCP 与能力发现 | `workbench` 设备、SSH、接回和派单；协商、直调、检索、描述、规范 ID、旧组件、受管会话凭证与 Tasks、分页和精简、结构化结果及媒体；禁止未授权转发 | `capabilities::catalog`、`wevia_capabilities`、`native_http`、`tools/test-node-package.py` 的 `verify_agent_discovery` |
| MCP 目标与短命令 | 名称或前缀只匹配唯一目标，嵌套引用一起解析，短连接标识不能跨代。精简返回与完整返回保留同一执行语义。远端响应丢失后按原账户查收据，不能取消的短命令不提供取消 | `node::service::operations`、`native_http`、`native_peer`、`terminal_agent` |

## 文件、项目与手机

| 入口 | 需保留的行为，包括失败时 | 观察入口 |
| --- | --- | --- |
| 文件浏览与资料 | 单双栏、选择、拖放、目录创建、分页、搜索与预读、索引预算耗尽时无漏项地转入磁盘和流式读取、过期回收、磁盘与云盘、路径歧义、本机/SSH/WSL/手机来源、失效与刷新；正文有界快照、续页重验、完整图与字节分片 | `storage_ui`、`storage_browse`、`storage_metadata`、`storage_disk`、`storage::native`、`storage::browse`、`storage::file_read` |
| 复制与后台活动 | 保护同名内容、预检、资源冲突排队、乱序回执、选执行端、旧节点、资源路径证明、并发租约、SFTP/归档、分段恢复与摘要、进度、结果、日志、取消和重启；未知结果只查原收据 | `storage_ui`、`dispatch_d0`、`wevia_storage`、`native_copy_concurrency`、`storage_lifetime`、`native_mesh` |
| 复制启动与交接 | 慢准备可先取得任务，准备与执行共享原任务归属。进程启动失败、取消和重试不能覆盖原收据或提前放开租约。只有确认未受理的自动派单可以换执行端 | `node::service::copies`、`storage::starts`、`dispatch_d0`、`native_mesh` |
| 手机复制恢复与放弃 | 本机任务的每次启动单独计入进度，迟到的工作进程不能覆盖新进度。复用暂存前核对来源和暂存版本，放弃恢复后不复活旧任务。部分写入核对文件意图、请求、偏移和原收据 | `storage::native_transfer`、`storage::receipt`、`native_copy_concurrency`、`storage_ui` |
| 云盘 | 所属端 Rclone 连接池、路由、容量、上传下载额度和限速、分进程累计、跨日账本与异常结算，不转移凭据 | `cloud_details`、`cloud_ledger_queries`、`native_system`、`node_performance` |
| 项目 | 创建、改名、移除、登记和调整目录、离线登记及跨成员同步；移除登记不删文件，重入域后旧目录不可授权；每轮核对实际主目录和账户 | `mesh_project_sync`、`project_agents_mcp`、`mesh_sync_ui`、`native_mesh` |
| 消息、系统分享与文件对象 | 文本、链接、附件、独立草稿、读取、通知、按成员统计未读，按时间与编号翻页，保存回执与结果核对。SAF 授权、ObjectRef 版本与 FD 唯一所有者、手机文件级恢复 | `android_a5`、`console_ui`、`weviar-core/tests/native_storage.rs`、`tests/android`、[A3](ANDROID_A3.md) |
| Android 设备、存储、任务和设置 | 前后台、网络和电量、连接恢复、本地目录开放与撤销、屏幕授权与锁屏、观察、输入回执、停止；APK 官方或成员代下载、摘要与本机确认安装 | `android_control`、`android_apk`、`android_native_build`、`publish_android`、[原生验证范围](ANDROID_NATIVE_A6.md) |

## 中控、会话与协作台

| 入口 | 需保留的行为，包括失败时 | 观察入口 |
| --- | --- | --- |
| 中控首页、全局唤起与设置 | 配置与密钥隔离、模型探测、授权版本、分项确认、流式推理、视觉、预算、工具配对、追加/纠正/暂停/取消、未知写入恢复、等待、记忆与跨成员委托失联回退 | `weviar-agent`、`ai_runtime`、`ai_autonomy`、`console_ui` |
| 手机中控入口 | 在电脑「设置 → 中控 AI → 手机」逐台允许；每个请求核对名册、代次、原生接入和无 SSH 账户，未授权、撤销、换代次和桌面成员冒充均拒绝且不产生会话。手机可看会话、发送、确认或拒绝、取消等待、停止、继续和按已有结果回答；超过 48 KB 的参数不能在手机允许。同编号重发只有一条消息和一次推理，断线保留页面并禁用依赖电脑的操作 | `node::service::ai::remote`、`weviar-core`、`weviar-agent`、`tests/android` |
| 手机直接操作设备 | 在电脑「设置 → 中控 AI → 手机」单独允许，与使用中控互不影响；每次调用核对名册、代次、原生接入和这项权限，关闭后下一次即拒绝。能力目录与面板同一套说明和校验，面板本机操作不可调用。普通请求不超过 64 KiB，只有能力调用可带附件到 4 MiB。断线后只读请求再读一次，其他请求只在确定没有送达时重发，结果未知由用户核对。会话、项目、终端、维护、日志、后台活动和云盘均可用；旧节点或缺少的能力隐藏并说明 | `capabilities::catalog`、`node::service::native`、`node::service::ai::remote`、`weviar-core`、`tests/android` |
| 模型共享与委托 | 只使用、保管密钥、管理配置分别授权，保留旧配置迁移、地址变更、密钥轮换、离线保管、冲突与撤权处理。发起端的会话、记忆和工具授权不随配置迁移 | `node::service::ai`、`ai_autonomy`、`console_ui` |
| 中控工具与后台等待 | 直接工具和目录入口遵守同一授权、参数校验、连接代次、审批与原收据。最多 16 条后台等待。按单条票据取消、立即继续或恢复，自动跟进与用户提问共存，未知结果不重发 | `weviar-agent`、`node::service::ai`、`ai_autonomy`、`console_ui` |
| 手机中控通知 | 等确认按轮次来源立即或延迟 60 秒提醒；完成、出错暂停和主动告知按手机或条件唤醒轮次产生；每轮主动告知最多 3 次且拒绝敏感内容。同事件只有一条，重启后保留，处理或读取后撤下；失败等新连接记录重试，24 小时过期；仅发给获准且支持通知的手机，页面可见对应会话时不弹 | `weviar-agent`、`node::service::ai::notify`、`node::service::ai::remote`、`tests/android` |
| 用户记忆和自动记忆 | 可按设备保存与查询，跨模型复用。自动记忆按读取、操作和图片授权约束快照、检索与覆盖。升级保留旧表，删除留下标记，撤权隔离未发送的旧上下文 | `weviar-agent`、`ai_autonomy`、`console_ui` |
| 预算、上下文与运行轨迹 | 识别重复失败、预留回答预算，可追加预算或只收尾。修复轮次不提交工具，新输入恢复正常调用。授权收紧隔离旧结果、摘要与原权限下的自动记忆，公开轨迹遮蔽敏感字段。本机仍能查原始记录 | `weviar-agent`、`ai_autonomy`、`console_ui` |
| 图片输入与模型视觉 | 选择或粘贴图片、仅图片输入、追加与纠正。检查格式、大小、张数、模型能力及授权。有效回复后清除已消费内容，暂停恢复保留尚未确认的输入。工具图像与文字降级保持配对 | `weviar-agent`、`capabilities::media`、`ai_autonomy`、`console_ui` |
| 任务与会话跟踪 | 按目标成员、项目、执行账户与具体任务或会话核对，等待、超时、重启、同一条件只唤醒一次。停止跟踪不终止下游任务。组件刷新后以实际会话复查 | `node::service::ai::sessions`、`ai_autonomy`、`console_ui` |
| 会话、项目 Agent | 跨设备列表、搜索和归档、分组、历史、续接与分叉、项目绑定和普通目录、工作树、模型/强度/权限、审批、队列、附件、文件引用、斜杠、分账户及多标签页草稿与工具详情。重连可显示同一身份的旧列表，旧游标和迟到的任务不能覆盖新结果。另一窗口重写同文草稿后，旧收据不能将其清除 | `agent_feed`、`nodes_panel`、`project_agents_mcp`、`session_drafts`、`model_catalog`、`runtime_inputs`、`console_ui` |
| Codex 派单与任务 | 设备公布、只读查询、App Server、受管和继承模式、工作区与评审、问题和终止、后台输出和回执；重启后按原执行节点、账户和任务号继续 | `native_codex`、`node_codex_dispatch`、`codex_delegation`、`codex_worktrees`、`agent_lifecycle` |
| Claude Code 协作台 | 原生历史及旧记录迁移、项目与会话隔离、SDK/CLI 检测、WebSocket/请求降级、证书与账户、终端接回、按键与读屏、消息确认和未确认草稿、通知、权限、附件与扩展；未确认输入不自动重发 | `cc_terminal`、`cc_history_migration`、`console_proxy`、`input_delivery`、`agent_recovery`、`runtime_switch` |
| 额度、组件更新和事件 | 账本、用量、额度恢复、重置卡浏览器、CLI/SDK 更新及空闲续接，GitHub 接收器、Webhook 验签、持续监听、去重、补发和取消 | `usage_ledger`、`reset_cards`、`cli_updates`、`agent_component_update`、`github_events` |
| 会话输入和完成通知 | 等候投递时可编辑下一条，失败可取回原文。切回页面、恢复连接和终态时补读，保持滚动位置与展开详情。按任务归属合并通知，取消与投递并发时保留可核验状态 | `input_delivery`、`session_drafts`、`github_events`、`console_ui` |
| 源码节点和独立旧协作台 | 无原生库时的 Python 路径、ABI 3、旧协议、同步、大文件和二进制预览禁止误写、Git 历史与冲突、缓存和固定数据、验证和产物；不因未随发行包提供而删除 | `native_system`、`dashboard`、`git_history`、`project_sync`、`sync_*`、`performance`、`tools/test-node.py` 的 `retired` 组 |
| 开发、实验和交付 | 合成夹具、网络测量、分布式与分片推理实验、Android 构建与验包、桌面双平台打包、缓存命中与失效、冒烟和发布保护 | `tools/bench-network.py`、`tools/inference/check*.py`、`node_package_assets`、`node_release`、`node_publish`、[开发说明](development.md) |

完整的可调用操作应从目标节点的 `tools/list` 和分页 `list_capabilities(detail="schema")` 读取；不能用静态目录行数代替。兼容组件别名、账户和连接字段也由运行时组装。变更目录时比较两版的完整响应、工具集修订号及实际调用，另测无权限、旧连接和错误输入。
