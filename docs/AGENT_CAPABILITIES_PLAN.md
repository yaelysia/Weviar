# Agent 能力体系与项目协作施工方向

基线：Weviar v0.8.16，master@bd14c8d。本文确定本轮设计，具体工具名称和粒度可根据实际贯通调整。

## 设计原则

- 单一 Wevia MCP，Skills 提供业务知识及工作流，CLI 保留原生命令执行。没有 Skill 的客户端也能发现、描述及调用完整已注册能力。
- 正式操作标识为 domain.group.operation；七个业务域 device/system/terminal/storage/project/agent/event，加 task 访问域。按域、组、用途和关键词检索；直接工具形成主要业务的完整操作流程，不预设数量限制。
- 高频、核心、难以发现或参数复杂的操作用强类型直接工具；长尾操作使用能力检索、描述及通用调用。检索或描述不是调用的前置条件。直接工具与通用调用共用同一操作定义及执行入口。
- 轻量注册分发，不引入通用业务运行时、通用调度器、额外网络协议、向量数据库或第二套权限系统。UI 继续复用既有接口。
- 静态定义随版本发布，动态状态沿用原有设备探测及采样。共享目录不是授权；能力存在、已公布、连接可达和实际可执行条件不同。未知、过期数据不可伪装为实时状态。查询目录不逐台探测。
- 各操作自己定义目标语义；local 指当前接入节点，而不是客户端所在机器。存储位置沿用来源标识、路径、配对代次和分页游标。管理沿用节点运行账户核验，SSH/SFTP 沿用实际配对账户。MCP 入口须核验调用身份，原生会话凭证须实际验证。
- Codex 任务和工作进程归执行节点，复用原生 App Server 和持久进程服务；控制连接断开不终止已接收任务。区分接回运行任务、恢复原生会话和确认不确定提交。通用任务访问只统一引用、状态、输出、交互和取消，不改变其他业务的任务所有权。原生会话及持久终端仍为独立对象。
- GitHub 监听复用既有事件接收、SQLite、匹配及会话投递。MCP 自动恢复与工具刷新复用受管会话原生控制。Skills 随能力推进补充。

## 实施顺序

| 阶段 | 目标 |
| --- | --- |
| M0 | 能力访问最小纵向贯通、身份核验及兼容：设备列表/状态、系统资源、存储目录浏览及来源、云盘容量、Claude 会话查询。 |
| M1 | 现有设备、系统、节点管理、存储和专项业务能力开放。 |
| M2 | 结构化命令、持久终端、后台进程和通用任务访问。 |
| M3 | Codex 执行节点所有权、断线接回，Claude 专有能力扩展。 |
| M4 | GitHub 监听接入、MCP 自动恢复与刷新。 |
| M5 | Skills 完善、旧工具兼容、代表性 Agent 场景验收。 |

项目空间独立施工：P0 项目身份与工作目录映射，P1 接入中控台/终端/存储/Agent，P2 承接旧上下文及规则和固定数据，P3 多设备同步与 Git 协作（协调方式待定）。旧协作台在独有功能承接与无损迁移后退役。设备生命周期、启动器、GPU 和内存改进可穿插；共享云盘、共用额度及智能调度最后实施。

## M0 范围

仅注册真实已接通的操作；保留 agent.claude-code.console 的全部旧操作、现有三个通用工具及会话专有 Codex 工具。扩展正式 Rust 节点的目录、参数校验、直接工具和通用分发。源代码 Python 兼容节点不公布未实现的 Rust 新入口。沿用现有管理与存储执行路径，不改动原业务语义、不扩展 M1-M5。文档和 Skill 指南注明实际可用操作；不把未来能力公布为可调用。

验证重点：同一操作直接和通用调用结果一致（采样时间等动态字段除外）、设备目录区分共享和配对、检索与分页、嵌套参数和校验、跨节点管理及存储路由、旧 Claude 调用、无效会话凭证不得进入通用能力分支。依托现有 Rust 单测、双节点及发行包验收，不主动调用真实模型。

## M1 范围与接口约定

在 M0 目录和分发机制上开放现有节点业务，不修改底层执行架构。新增 42 项原生操作，总计 58 项规范操作（含既有十项 Claude 操作）；新增八项直接工具，总计 15 项直接工具加三个通用工具。普通 MCP 不新增 Codex 派单能力（M3）。

| 能力组 | M1 操作 |
| --- | --- |
| device.connection | get、network、probe、refresh、pair、unpair、set_port、enable、disable、authorize_key |
| device.lifecycle | status、rename、retire、replace、invite、exit |
| device.update | catalog、check、install、restart、launcher_register、launcher_refresh |
| device.component | install_skill、agent_cli |
| device.logs | read |
| agent.provider | list、refresh |
| system.environment | get（含刷新） |
| system.process | list（含刷新）、terminate |
| system.power | get、shutdown、reboot、suspend、wake |
| storage.transfer | start、list、results、cancel、log |
| storage.cloud | summary、set_policy（容量在 M0） |

直接工具补齐设备选择与已有复制工作流；低频维护操作可通过目录检索和精确调用完成。所有远端管理写操作携带已选配对代次；配对更新与退役保留既有代次核验，远端存储复制位置保留各自配对代次。复制任务 owner_device 是当前启动复制工作进程的接入节点，不是源或目的节点。远端已有任务列表/日志保持原管理语义；跨节点通用结果、取消及任务所有权统一留给 M2。云盘策略仍按节点账户与名称完整替换，不实现共享账本。UI 内部浏览器打开、目录复制协议、退役传播及回滚等实现细节不公开为通用工具。权限、执行进程、持久状态、配额和冲突保护使用现有模块；成功的 MCP 写调用唤醒既有 SSE 采样。

M1 验证复用已有三平台原生 HTTP 和发行包验收：目录与 Schema 一致性、实际本机及双节点管理读写、配对代次拒绝、跨设备真实 SFTP 复制、逐文件结果与取消入口、云盘额度拒绝与流量入账、原有 UI/Claude/Codex 兼容。电源、真实账户公钥授权、安装真实软件等破坏或外部依赖操作不在 CI 中实际执行，复用现有执行器与其隔离测试。

## M2 范围与接口约定

M1 检查点 4e67deb 已通过四项 Actions；统一 MCP PR #4，不再分阶段创建 PR。M2 新增 12 项规范操作（总计 70），11 项直接工具（普通 MCP 总计 29）。现有传输结果和取消扩展到真实任务所有者，增加 node.task-access.v1。

| 能力组 | 操作 |
| --- | --- |
| terminal.command | run（短命令，独立 stdout/stderr、退出码、输出截断与超时） |
| terminal.session | list、create、read、write、resize、close |
| terminal.background | start |
| task.record | list、get、output、cancel |

结构化远端命令复用既有配对 SSH 执行通道及目标账户安装的 Workbench helper；stdin/stdout 使用 ASCII 编码的 JSON，不在传输命令中拼接用户代码。对于旧节点或仅 SSH 账户明确提供原生 SSH 短命令模式，不自动重放不确定请求。后台命令复用 workbench-terminal 的独立 process-start，Worker 使用现有进程组控制、状态原子写入及按字节读取日志。任务 ID 是调用方提交 request_id，创建记录后不自动重复执行。任务引用不绑定临时配对代次；远端读取核对原账户、取消使用当前配对代次。

PTY 新操作复用 portable-pty 和现有 vt100 屏幕，不替换已有查看连接；输入通过有界队列入队，read 返回可见屏幕修订号。既有 v1 协议保持兼容。旧服务缺少新操作时不主动杀死既有持久终端/后台进程，按真实服务探测公布 terminal.agent.v1。后台命令依赖旧服务已有的 process-start，不依赖新 PTY 操作。

统一任务访问仅做轻量投影：command 为实际执行账户的 Worker 记录；transfer 为原复制任务；management 为原组件/电源任务的当前记录（只支持状态和日志，已被替换的 ID 不再访问）。更新过程没有稳定任务 ID，沿用节点状态；Codex、GitHub 及 respond 在 M3/M4 接入。不是统一调度器，不新增节点间同步协议。

验收覆盖短命令非零退出/分离输出/截断/超时、实际远端 helper、配对代次拒绝、持久终端读写及尺寸修改、与 UI attach 共存、后台去重及取消、控制节点重启后同一引用读取、发行包升级期间后台任务保留、跨节点复制结果与取消、管理任务真实记录与日志。


## M3 范围与接口约定

M2 检查点 09e38cd 的四项 Actions 全部通过。M3 新增 35 项规范操作（总计 105），四项直接工具（普通 MCP 总计 33）。统一 PR #4。

| 能力组 | 操作 |
| --- | --- |
| agent.codex | devices、models、submit |
| task.record | respond；既有 list/get/output/cancel 支持 codex |
| agent.claude | 在既有十项操作之外开放 31 项专项操作：会话重命名、分叉、接回、停止、工具详情与图片、原生任务、附件、文件建议、项目设置与规则、模型、运行设置、权限模式、上下文和 Token 用量、扩展管理及取消额度续接 |

新 Codex 派单由实际执行账户持有原生任务记录、线程、问答、事件和结果。沿用现有 Workbench Worker、Codex App Server、持久进程服务及原生问答文件。普通 MCP 经既有配对 SSH helper 或本机入口提交；调用返回稳定 task 引用，request_id 为调用方生成的 24 位小写十六进制字符串，对应 codex_ 前缀任务 ID。同一 ID 和同一参数的重试不再启动第二个 Worker，提交不确定时查询原任务。控制连接断开或控制节点重启不停止已接收任务；执行服务状态无法确认时标记 unknown。读取绑定原设备与账户，远端提交、回答和取消使用当前 connection。执行节点 Agent 管理页读取本账户的任务记录，展示运行、待交互和最终状态并可取消。

普通 MCP 使用 list_codex_devices、list_codex_models、delegate_to_codex、list_tasks(kind=codex)、get_task、get_task_output、respond_to_task 和 cancel_task。新任务 workspace 为执行账户的实际绝对路径，默认只读；明确授权后才设 write=true。接回运行任务使用原 task 引用，不启动新轮次；原生续接使用新 request_id 及 session.action=resume/fork、session.task_id（已结束且有原生线程的所有者任务）或 session.thread_id（原生线程 ID，需指定 workspace）。保留 worktree、cwd、模型、reasoning_effort、图片、输出格式、审查及 Git HEAD 检查。日志按字节游标分页，可读取 result/events/stderr。原生问答和审批使用 get_task 返回的 pending 记录和 request_id；answers 按实际问题 ID 填写，null 表示跳过，审批不自动批准。执行节点需要支持新所有者入口的 helper 和可用持久进程服务。

受管 Claude 会话继续兼容旧专有工具名、任务票据、问题交接和 MCP Tasks。正式节点上的新派单只在发起会话保存引用与票据，不持有 Worker 或复制执行输出。旧历史及运行中的旧任务继续沿原路径读取，不强制迁移正在运行的 Worker；历史原生线程可以用新所有者入口续接。保留旧 Claude 专项十项操作定义；新增专项操作经现有授权组件路由调用，原生历史、重命名和分叉等依赖按实际支持情况公布。附件分页读取与模型目录读取沿已有组件状态。MCP 自动恢复与 GitHub 监听仍属 M4，完整 Skill 和实际 Agent 场景验收仍属 M5。

验证重点：真实持久服务启动合成 Codex App Server，重复提交、原生问题、审批、输出、续接/分叉、审查和取消；跨节点调用、发起节点重启后接回相同任务、拒绝错误配对代次和账户；旧 Claude 会话票据隔离与兼容、专项组件真实路由、嵌套参数校验及二进制结果。CI 不调用真实模型。

## M4 范围与接口约定

M3 检查点 36e1f8e 四项 Actions 全部通过。新增 3 项规范操作（总计 108），1 项直接工具（普通 MCP 总计 34）；统一 PR #4。

| 能力组 | 操作 |
| --- | --- |
| event.github | receiver_status、receiver_start、watch |
| task.record | 既有 list/get/output/cancel 接入 github |

Webhook 接收、监听记录与目标 Claude 会话由同一节点执行账户持有。其他配对节点可登记、读取及取消；不新增独立事件转发或调度服务。复用 github_events.py 的签名验证、仓库身份校验、SQLite 事务、匹配、去重和投递。节点已配置仓库时可自动启动回环接收器，原配置文件可继续使用；状态与能力发现不泄露签名密钥。用户自行配置 GitHub Webhook 和公网 HTTPS 转发，旧独立协作台的数据库及记录不自动迁移。

普通 MCP watch 指定真实 device/id/session，32 位十六进制 request_id 对应 github_ 任务 ID；同一 ID 及相同规范化请求重复调用只取得原记录，冲突拒绝。任务引用绑定原设备与账户，远端提交及取消使用当前配对代次。通过统一任务访问分页读取事件序号与投递状态，原会话专用 MCP Tasks 保留原路由、会话及票据校验。持续监听不自动拉起停止的 Claude 进程，不改投其他会话。旧 workbench MCP 路由与 GitHub 监听继续兼容。

节点 monitor 在原生会话运行且空闲时，经已配置并验证的本机 wevia MCP URL 和会话凭证取得工具定义修订号，调用既有原生 mcp_status/mcp_reconnect；失败连接或工具修订号改变才恢复。修订号综合公开工具定义和会话专项工具定义，同版本重新构建也可发现变更。确认恢复后按会话及进程代次保存，不重启 CLI、不发模型请求、不引入通用授权或重连服务。旧 workbench 转发恢复仍沿原路径；主动改变节点端口的已有会话需续接以更新静态 MCP URL。

验证重点：签名、仓库与事件过滤、并发去重、监听超时/取消、事件记录分页、SQLite 接回、跨节点原账户及配对代次绑定、旧票据隔离；自动恢复仅限真实配置的原会话，失败、修订变化、健康且不变、忙碌、凭证失败及代次切换覆盖。实际公网 GitHub 投递和真实模型客户端使用仍属实机验证，不在 CI 自动配置第三方服务。

## M5 范围与接口约定

M4 检查点 536e184 四项 Actions 全部通过。M5 同步主线 3ddc42d 的原生发行及旧兼容代码清理（6708695），不合入独立性能优化 PR。仍使用 PR #4；不增加业务能力数量，规范操作保持 108 项，普通 MCP 工具保持 34 个。

- workbench-remote 保留原名称、安装路径、CLI 占位和托管识别，入口精简为连接、选择、发现、任务和参考指南索引；六份 references 按设备/系统、终端/任务、存储、Codex、Claude、GitHub 事件拆分。实际发行包、正式节点安装更新和旧源码兼容安装同步参考文件。预检自定义同名文件冲突，不删除用户文件或覆盖其他状态目录的自动托管 Skill。
- 能力检索支持直接工具名、常见分隔符和按现有筛选条件生成 groups 概览；直接与通用执行仍使用同一 Schema。检索不增加远端探测或第二套能力注册。
- 正式节点的受管会话按 MCP Tasks 协商结果选择同名工具的票据或普通 Schema。原票据仍按原会话路由；没有 Tasks 扩展的普通客户端不被强制进入票据协议。旧 Python 兼容入口保持既有业务路由。

### 代表性场景验收

| 场景 | 验收方式与依据 |
| --- | --- |
| 新接入与发现 | 实际发行包 initialize、server/discover、tools/list；分页能力目录和直接工具映射，精确名/中文检索及 schema 对照；实际本机选择和 legacy Claude 调用 |
| Skill 分发 | ZIP 包含所有引用；旧托管入口和旧参考刷新；同名个人 Skill、自定义参考保留；安装槽切换后参考文件仍完整；Rust 安装冲突预检 |
| 设备选择与跨设备执行 | 复用 M0–M2 原生双节点测试，实际配对代次、账号及设备身份检查、结构化短命令、持久终端与后台任务；原交互终端仍可接管 |
| 存储协作 | 实际发行包从 MCP 来源/浏览到复制，使用真实 task 引用跟进；额度、冲突、分页、流量入账及持久状态沿既有测试 |
| Codex 派单与原生会话 | M3 真实持久服务及合成 App Server 问答、审查、续接/分叉、断线接回、旧票据；M5 检查受管会话的 Tasks/非 Tasks 同名工具协商与实际调用 |
| 事件与恢复 | M4 签名验证、持久监听、跨节点分页与取消、原生会话 MCP 恢复；M5 发行包切换后真实 toolsetRevision 变化，旧票据与普通工具兼容 |

CI 验证不调用真实模型、不配置第三方公网入口。实际 Agent 在用户提示下的自主选工具能力、真实账号模型问答和公网传输体验需实机验收；不将合成协议测试描述成真人 Agent 体验通过。M5 结束后保留 PR 供统一整体审查，未提前进行项目空间、分布式存储扩展或旧独立协作台退役。
