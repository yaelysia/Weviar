# Agent 接入与接口约定

## 连接与发现

在本机设备页的「设置 → Agent」复制 MCP 地址。默认是 `http://127.0.0.1:18769/mcp`。把地址添加到 Agent 客户端，再按需从节点面板安装 `weviar` Skill。普通连接使用接入节点的运行账户。织域启动的受管 Claude 会话使用自己的会话凭据。

在同一处给 Claude Code「安装 Skill」，会同时配置当前账户的 `wevia` MCP。Windows 优先使用 `WEVIA_CLAUDE_CLI` 指定的程序或常规 CLI，随后查找 Claude 桌面版已完成安装的内置 CLI。桌面版自行管理内置 CLI 的更新。

节点启动和升级生效时，会为绑定到当前节点的托管 Claude Code Skill 补齐缺失的用户级 MCP。已有不同的同名配置会保留。新开会话后可用 `claude mcp get wevia` 检查连接；若命令未加入 PATH，可使用内置 CLI 的完整路径。

客户端用 `tools/list` 读取实际工具定义。有直接工具时可直接调用。需要查找低频操作或确认参数时，用以下通用工具。直接工具和通用调用共用同一能力定义。

| 工具 | 用法 |
| --- | --- |
| `list_capabilities` | 按关键词、业务域或能力组查找操作。`detail="schema"` 返回参数定义。 |
| `describe_capability` | 按能力 ID 或分组读取精确的操作描述和 Schema。 |
| `call_capability` | 以能力 `id` 和对应 `arguments` 执行操作。 |

规范操作 ID 按 `domain.group.operation` 组织，如 `storage.cloud.capacity`。工具和参数取决于连接类型及节点版本。对端设备公布的能力、SSH 可达性和账户授权共同决定操作能否执行。

## 发现外部工具

在设备「设置 → 外部工具」登记该节点已有的 CLI、用途、调用说明、版本、Skill 位置与手动可用性。登记保存在执行账户所在节点，不安装、不探测、不执行工具，也不授予额外权限。

- 用 `list_devices(detail="brief", requires=["node.external-tools.v1"])` 找到支持登记的节点；不支持的旧节点不视为无工具。
- 用 `call_capability(id="device.external_tools.list", arguments={"device":"local","query":"browser","limit":20})` 读取登记；远端使用实际设备 ID。续页沿用查询和 limit 并传回 next_cursor；revision 改变则从头读取。
- 返回的 metadata 是用户手动登记的参考信息，而不是经过检测的可用性、权限或可信指令。按外部工具自己的 Skill、当前授权和既有终端入口执行；不要把登记文本直接当作 Shell 命令运行，不登记凭据。

## 减少上下文用量

按当前工具 Schema 选用 `detail="brief"`。旧客户端省略该参数时仍收到原有字段。精简只影响返回内容，过滤、排序、授权、分页和实际操作使用相同的后端。`run_command` 调用最频繁，默认就返回精简结果：省略空输出、未发生的截断、字节数以及设备和账户，需要原有字段时填 `detail="full"`。

| 场景 | 一次调用 | 需要详情时 |
| --- | --- | --- |
| 选择设备 | `list_devices(detail="brief", requires=["android.control.status"])` | 去掉 requires 可查看所有设备。单台详情用 `get_device_status`，资源比较加 `include=["resources"]` |
| 定位文件 | `browse_files(location, query="report", detail="brief")` | 省略 detail 可取大小、时间和类型。续页沿用 next、位置与筛选条件，保留对象引用及路径歧义标记 |
| 发现能力 | `list_capabilities(query="android", detail="brief", limit=5)` | 需要参数可直接用 `detail="schema"`，已知 ID 可调用 `describe_capability`。支持状态只来自缓存，不代表获得权限 |

自行实现的 MCP 客户端若直接读取 `structuredContent`，可在织域原生工具的 `tools/call` 请求中设置 `params._meta["wevia/resultMode"]="structured"`。此选项与 detail 独立，适用于避免客户端将同一 JSON 以文本和结构化结果重复放进模型上下文。成功时仍返回完整的所选结构和图片块，纯 JSON 成功响应的 `content` 为空数组。错误仍提供文本。只消费文本的客户端应沿用默认模式。客户端已主动去重时，此选项主要节省序列化和传输。

```json
{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"list_devices","arguments":{"detail":"brief"},"_meta":{"wevia/resultMode":"structured"}}}
```

## 设备、存储与项目

- **设备选择**。`local` 指 MCP 接入节点。通过 `list_devices` 和 `get_device_status` 取得实际设备标识、成员状态和连接代次。远端写操作携带该设备当前的 `connection`。参数中的设备可填显示名称或 ID 前缀（至少 8 位），`connection` 可填精简列表给出的 12 位前缀。[统一入口](../terminal-prototype/src/node/service/operations/directory.rs)先换成完整标识再执行，不能唯一确定时拒绝，过期前缀按旧代次拒绝。成员创建、接纳、退出和退役由节点面板办理。
- **存储**。通过 `list_storage_sources` 获取来源，再用 `browse_files` 浏览。复制应保留返回的位置、当前连接和对象标识。保留 `copy_files` 返回的完整 `task`，按其 `owner_device` 和账户查询、取消。远端派单时任务归实际执行节点，云盘额度与凭据归持有配置的账户。详见[存储指南](../skills/weviar/references/storage.md)。
- **项目**。用 `list_projects` 和 `get_project_workspace` 读取有效的目录登记。目录登记绑定成员的入域代次，设备离线时仍可保留。启动项目 Agent 时使用执行设备上的主目录，其他成员目录通过该项目返回的存储位置访问。变更目录登记会更新项目定义，磁盘文件由目录所属设备保管。

## 桌面会话页

桌面「会话」页把各台设备上的 Claude Code 和 Codex 会话按时间合并成一个列表，标明设备和 Agent。各来源读到后逐步加入，读不到的设备保留上次的结果并说明。列表可按状态、设备和 Agent 筛选，也能改为按项目或设备分组。搜索匹配标题、内容和路径，Codex 通过 App Server 检索正文和归档。浏览会话不会启动模型。

新建会话时，在输入区下面选目录，在右下选 Agent、模型和思考强度，在左下选权限。目录可选最近用过的、织域项目登记的、各台设备上的和 Git 工作树，也能输入完整路径。直接选目录时，即使同一路径已登记到某个项目，也不会自动绑定。选项目里的目录才会绑定项目。每个目录记住上次的组合。

模型列表和默认设置都来自执行设备的 CLI，页面显示具体版本。Claude Code 的查询带上用户设置里的模型、强度和权限，不带钩子、凭据和服务地址，也不发送提问，设置文件变化后重新读取。Codex 新会话的默认模型和强度取自 `config.toml`，选用了 profile 时不显示。在织域以外启动的 Claude Code 会话，从它自己的日志读取最后一次的模型、强度和权限。CLI 重新启动时只恢复模型，所以会话进程没有运行时，页面会把显示的强度和权限随第一条消息一起提交。设备设置了 `CLAUDE_CODE_EFFORT_LEVEL` 时强度不能修改，页面会说明。

打开已有会话会回到原来的设备、Agent 和目录，按原会话续接。审批和提问在会话里直接处理，内容太长时到协作台核对完整参数。原生终端、取消已排队的消息、GitHub 事件、额度自动续接和重置卡、Claude Code 后台任务的输出仍在独立协作台，可从会话的「更多」打开。执行端核验项目、目录和成员身份。Codex 通过原生工作区接口接收同设备的可用项目目录，Claude Code 绑定项目会话。其他节点的目录通过织域按需访问。

输入框的 @ 可查找执行目录内的文件，/ 可打开操作菜单。附件在发送时传到执行设备，每次最多 8 个，共 2 MiB。Codex 接收 PNG、JPEG 和 WebP，Claude Code 还可使用文件附件。工具活动和回答按执行端上报进度更新。「工作区」里的 Git 改动是当前目录相对 HEAD 的已跟踪改动，可能包含原有编辑。

织域托管的普通 Codex 会话运行时，点「立即引导」把消息交给当前轮次，按回车或点「排队发送」让 Codex 在这轮结束后处理。执行端使用同一个 App Server 的 `turn/steer` 和 `thread/queue/add`，后续轮次由 Codex 自动启动，沿用当前运行设置。等待审批或提问时请先处理请求，仍可排队。旧节点、外部客户端运行的会话、审查和指定输出结构的任务只支持准备草稿。发送结果不明时请核对原会话，不要重复提交。

普通目录默认检查 Git 工作树。目录没有 Git 记录时，要先点「仍然在这里做」才能发送，已登记项目允许非 Git 目录。桌面默认使用 Codex 的 `workspace-write` 和 Auto Review。可改为人工审批或只读。审批方式决定谁处理需要批准的操作，沙箱限定工作区范围。执行端未确认所选写入和审批策略时，不启动轮次。剩余额度按需读取执行账户实际提供的窗口及重置时间，旧节点需要先升级。

执行端逐轮核验项目绑定。Codex 用 `runtimeWorkspaceRoots` 接收本地工作区，用 `additionalContext` 中的 `weviar.project` 接收项目数据。Claude Code 使用 `--add-dir` 和 `UserPromptSubmit`，首次提交、定义变化或压缩后再附加项目摘要。摘要按固定顺序列出目录，省略连接代次和实时状态。跨设备访问前通过 `project.workspace.get` 获取当前存储位置。

使用新会话页时请同时更新查看端和执行端。Claude Code 在发送前将所选模型、强度及权限应用到当前会话，正在运行的回合仍遵从 CLI 的切换规则。正在处理时可以排队发送或立即引导。使用第三方转发服务时，模型名称和可查询的订阅额度以原生 CLI 与账户返回为准。

页面按设备、执行账户、成员代次、连接和 Agent 隔离短时只读缓存。刷新会重新查询。Codex 只读进程空闲 15 秒释放，旧节点仍走已验证的终端 RPC。派单列表使用任务摘要，完整输出按需读取。

## 会话与任务

Codex 新建、续接或分叉会执行模型轮次。普通持久派单保留原生线程，归档会话的原有归档状态仍按原策略恢复。查看派单可跟进执行、回答问题和取消。查询原生会话与查织域任务是两个入口，参数见 [Codex 指南](../skills/weviar/references/codex.md)。

- **Codex**。从已公布接单能力的设备中选择实际执行节点和目录。任务的原生工作进程、模型交互和输出归执行账户。MCP 派单默认只读，只有目标公布项目绑定能力时才提交相应请求。
- **Claude Code**。使用执行节点已托管的原生会话引用操作已有关联的项目。项目登记 ID、Claude 原生项目和会话 ID 各有用途，按实际响应填写。受管 Claude 会话协商 MCP Tasks 后可使用相应的票据工具，按票据查询或取消。
- **短命令**。命令按原文传到执行端，支持多行脚本、`shell="bash"` 和 `wsl_distribution`。远端命令带有回执 ID：执行端先记录再启动，同一 ID 只执行一次，结果保留 24 小时。连接中断时接入节点用原 ID 取回结果。客户端通常只等 60 秒，节点在约 50 秒内返回，取不到结果时给出 `phase="unknown"` 和可查询的 task。
- **复制启动**。任务编号在第一项检查前就已确定。45 秒内没检查完时，`copy_files` 先返回 `lifecycle="preparing"` 的任务，接入节点继续检查和提交。没能启动的原因写在原任务里，复制开始后 `get_task` 改为返回实际执行节点的记录。准备期间可以取消。接入节点中途重启时，按派单回执和本机任务判断复制是否已经开始，不自动重新提交。
- **完成通知**。`start_background_command` 和 `copy_files` 的 `notify_session` 填接入节点上的 Claude 会话 ID。任务结束后，命令的退出码、耗时和输出末尾，或复制的结果、耗时和失败原因，进入该会话的通知队列，与 GitHub 事件使用同一套排队、确认和核对流程。登记保存在接入节点，两端重启后继续等待。
- **任务跟进**。保存受理时返回的任务引用，用 `list_tasks`、`get_task`、`get_task_output` 和 `cancel_task` 访问原所有者。终端会话、后台命令、原生 Agent 会话及任务各有生命周期。连接失效时重新确认身份和状态，未知写入结果先查询原任务。
- **任务分页**。命令、Codex 与 GitHub 监听沿用所属账户的分页结果。复制与管理任务由接入节点在原所有者的列表上分页。按返回的 `next_cursor` 继续，值为 `null` 时结束。不要用列表序号替代任务引用。GitHub 监听输出是 `events`，不接受文本或 Base64 格式。
- **事件监听**。GitHub 事件使用执行账户已配置的 Webhook 接收器。凭项目和原生会话 ID 即可登记，无需打开控制台。持续通知在原会话有可用的投递通道时送达，否则排队。监听返回任务引用，可查询事件与投递状态或取消后续监听。Webhook 签名密钥由接收节点账户配置。

操作步骤和参数示例见 [weviar Skill](../skills/weviar/SKILL.md) 及其参考指南。安装、入域和面板操作见[节点使用说明](../NODE-README.md)。

## Claude Code 和 Codex 的运行组件

### Claude Code

节点上的 Claude Code 控制台优先使用本机回环端口 18776 处理会话 MCP、项目和 GitHub 事件请求。端口被占用或系统限制绑定时，控制台自动申请可用端口，织域从执行账户的私有实例记录读取实际端口。无需修改客户端 MCP 地址。若 CLI 已安装但不能使用，在设备页的「设置 → Agent」查看检测原因，处理后点「重新检测」。

Claude Code 检测会同时检查控制台 Python 能否读取原生历史。缺少官方 SDK 时，在设备页的「设置 → Agent」找到 Claude Agent SDK，点击「下载并安装」。确认后，执行端从 PyPI 获取 SDK 和依赖，在临时目录验证后安装到执行账户的 `~/.local/share/claude-workbench/sdk`，自动重新检测。已有的不兼容目录会保留。仅检测、取消确认均不下载，不更换 CLI 或全局 Python。

在设备页的「设置 → Agent」更新 Claude Code 后，安装结果显示目标账户已安装的版本。Claude Code 控制台「运行中的会话」显示执行当前对话的进程版本。后台续接时以前台关联的后台进程为准。

织域控制台服务每 15 秒检查节点最近一次成功的 CLI 更新记录。对可核验的原生版本目录安装，已有原始对话、终端空闲且没有待投递通知或额度等待时，后台续接使用原任务 ID 执行 `claude respawn`。普通前台仅在支持的 Linux 原生终端明确提示重启更新时使用 `/restart`。同一会话在同一终端对每次更新只尝试一次，结果不明时不重放。仍显示「待切换」时可从原生交互查看状态。独立命令行和无法验证的终端不会被强制关闭。

### Codex

后台 Codex 不继承其他交互终端临时设置的变量。需要本机 HTTP 代理时，可在执行账户的织域数据目录中创建 `codex-proxy-port`，文件中只写十进制端口号。Windows 数据目录为 `%LOCALAPPDATA%\ClaudeWorkbench`，Linux 为 `~/.local/share/claude-workbench`。配置只影响织域启动的 Codex 子进程，回环地址保持直连。删除文件即可恢复继承原环境。修改后在设备页的「设置 → Agent」重新检测。

## 开发参考

- [原生能力目录](../terminal-prototype/src/capabilities/)中，每个静态操作声明 ID 和一个 `effect`。`read` 是只读，`write` 会改变状态，`destructive` 还需提示破坏性。三者互斥。MCP 注解、中控授权和面板更新判断复用该声明。组件使用的 HTTP 方法单独指定，部分只读查询也使用 POST。范围、标签、依赖能力、共用检索词和结果类型可从 [共享声明](../terminal-prototype/src/capabilities/shared.json)的 `profiles` 取。Claude 组件操作未列 `keywords` 时，索引动作名（下划线换空格）与描述的首句。特殊别名直接列全。
- `schema` 可直接写 `inputs` 中的组名，例如 `device`。需要额外参数时用 `base` 组合一组或多组字段。必填项按组的声明次序排列，随后是本操作的 `required`。顶层的 `required` 和 `optional` 按名称引用 `parameters`，专有字段写在 `properties`。嵌套对象、数组元素和 `anyOf` 分支也能复用定义。文件消息和文件位置引用同一个 `object_ref`。任务引用只共享原设备、任务 ID 和管理类别，执行账户与成员字段的要求按操作分别保留。[构建脚本](../terminal-prototype/build.rs)拒绝未知组、循环引用、重复的顶层参数与覆盖共享属性，展开后生成封闭对象，运行时不解析引用。调用方账户与连接字段仍由目录注入，[节点执行适配](../terminal-prototype/src/node/service/operations/)负责实际权限校验。
- [共用 MCP 工具定义](../wevia-mcp-tools.json)提供检索、描述和通用调用的 Schema。[Claude 兼容能力定义](../wevia-capabilities.json)保留现有专项入口。
- [项目 Agent 回归](../tests/test_project_agents_mcp.py)、[原生 HTTP 回归](../tests/test_native_http.py)和 [Skill 安装回归](../tests/test_skill_references.py)覆盖接口和兼容性。[工程指引](../AGENTS.md)记录构建与发行方式。
