# Agent 接入与接口约定

## 连接与发现

选择「本机设置 → Agent 接入 → Claude Code」会同时安装托管 Skill 和当前账户的 `wevia` MCP。Windows 优先使用 `WEVIA_CLAUDE_CLI` 指定的程序或常规 CLI，随后查找 Claude 桌面版已完成安装的内置 CLI。桌面版自行管理内置 CLI 的更新。

节点启动和升级生效时，会为绑定到当前节点的托管 Claude Code Skill 补齐缺失的用户级 MCP。已有不同的同名配置会保留。新开会话后可用 `claude mcp get wevia` 检查连接；若命令未加入 PATH，可使用内置 CLI 的完整路径。

在节点面板的「本机连接设置 → Agent 接入」复制 MCP 地址。默认是 `http://127.0.0.1:18769/mcp`。把地址添加到 Agent 客户端，再按需从节点面板安装 `weviar` Skill。普通连接使用接入节点的运行账户。织域启动的受管 Claude 会话使用自己的会话凭据。

客户端用 `tools/list` 读取实际工具定义。有直接工具时可直接调用。需要查找低频操作或确认参数时，用以下通用工具。直接工具和通用调用共用同一能力定义。

| 工具 | 用法 |
| --- | --- |
| `list_capabilities` | 按关键词、业务域或能力组查找操作。`detail="schema"` 返回参数定义。 |
| `describe_capability` | 按能力 ID 或分组读取精确的操作描述和 Schema。 |
| `call_capability` | 以能力 `id` 和对应 `arguments` 执行操作。 |

规范操作 ID 按 `domain.group.operation` 组织，如 `storage.cloud.capacity`。工具和参数取决于连接类型及节点版本。对端设备公布的能力、SSH 可达性和账户授权共同决定操作能否执行。

## 减少上下文用量

按当前工具 Schema 选用 `detail="brief"`。旧客户端省略该参数时仍收到原有字段。精简只影响返回内容，过滤、排序、授权、分页和实际操作使用相同的后端。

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

- **设备选择**。`local` 指 MCP 接入节点。通过 `list_devices` 和 `get_device_status` 取得实际设备标识、成员状态和连接代次。远端写操作携带该设备当前的 `connection`。成员创建、接纳、退出和退役由节点面板办理。
- **存储**。通过 `list_storage_sources` 获取来源，再用 `browse_files` 浏览。复制应保留返回的位置、当前连接和对象标识。`copy_files` 返回的 `owner_device` 是发起复制的接入节点，后续查询和取消发送给同一节点。云盘额度和限速按该节点及云盘名称结算。
- **项目**。用 `list_projects` 和 `get_project_workspace` 读取有效的目录登记。目录登记绑定成员的入域代次，设备离线时仍可保留。启动项目 Agent 时使用执行设备上的主目录，其他成员目录通过该项目返回的存储位置访问。变更目录登记会更新项目定义，磁盘文件由目录所属设备保管。

## 会话与任务

Claude Code 检测会同时检查控制台 Python 能否读取原生历史。缺少官方 SDK 时，在「本机设置 → Claude Code」进入「管理 SDK」，或在目标节点的「节点管理 → Agent 状态」点击「下载并安装」。确认后，执行端从 PyPI 获取 SDK 和依赖，在临时目录验证后安装到执行账户的 `~/.local/share/claude-workbench/sdk`，自动重新检测。已有的不兼容目录会保留。仅检测、取消确认均不下载，不更换 CLI 或全局 Python。

后台 Codex 不继承其他交互终端临时设置的变量。需要本机 HTTP 代理时，可在执行账户的织域数据目录中创建 `codex-proxy-port`，文件中只写十进制端口号。Windows 数据目录为 `%LOCALAPPDATA%\ClaudeWorkbench`，Linux 为 `~/.local/share/claude-workbench`。配置只影响织域启动的 Codex 子进程，回环地址保持直连。删除文件即可恢复继承原环境。修改后可在节点管理中重新检测能力。

桌面「Agent」页按执行设备展示 Codex 原生会话，Claude Code 沿用独立协作台。查询、搜索、历史翻页和提交与 MCP 共用执行账户及能力校验。会话目录从原生 App Server 按需读取，不扫描全盘，也不把会话正文同步到其他节点。部分旧版 CLI 缺少原生检索或分页接口，界面会显示对应错误。一次查询只反映该服务看到的状态，不能据此判定另一客户端已经释放会话。

新建、续接或分叉会执行模型轮次，默认只读。项目页允许使用已登记的非 Git 目录，写入需要单独勾选。普通持久派单保留原生线程，归档会话的原有归档状态仍按原策略恢复。查看派单可跟进执行、回答问题和取消。查询原生会话与查织域任务是两个入口，参数见 [Codex 指南](../skills/weviar/references/codex.md)。

- **Codex**。从已公布接单能力的设备中选择实际执行节点和目录。任务的原生工作进程、模型交互和输出归执行账户。项目派单默认只读，只有目标公布项目绑定能力时才提交相应请求。
- **Claude Code**。使用执行节点已托管的原生会话引用操作已有关联的项目。项目登记 ID、Claude 原生项目和会话 ID 各有用途，按实际响应填写。受管 Claude 会话协商 MCP Tasks 后可使用相应的票据工具，按票据查询或取消。
- **任务跟进**。保存受理时返回的任务引用，用 `list_tasks`、`get_task`、`get_task_output` 和 `cancel_task` 访问原所有者。终端会话、后台命令、原生 Agent 会话及任务各有生命周期。连接失效时重新确认身份和状态，未知写入结果先查询原任务。
- **事件监听**。GitHub 事件使用执行账户已配置的 Webhook 接收器。凭项目和原生会话 ID 即可登记，无需打开控制台。持续通知在原会话有可用的投递通道时送达，否则排队。监听返回任务引用，可查询事件与投递状态或取消后续监听。Webhook 签名密钥由接收节点账户配置。

操作步骤和参数示例见 [weviar Skill](../skills/weviar/SKILL.md) 及其参考指南。安装、入域和面板操作见[节点使用说明](../NODE-README.md)。

## 开发参考

- [原生能力定义](../terminal-prototype/src/capabilities/)保存操作 ID、直接工具和输入 Schema。[节点执行适配](../terminal-prototype/src/node/service/mcp/)复用实际管理、存储和项目入口。
- [共用 MCP 工具定义](../wevia-mcp-tools.json)提供检索、描述和通用调用的 Schema。[Claude 兼容能力定义](../wevia-capabilities.json)保留现有专项入口。
- [项目 Agent 回归](../tests/test_project_agents_mcp.py)、[原生 HTTP 回归](../tests/test_native_http.py)和 [Skill 安装回归](../tests/test_skill_references.py)覆盖接口和兼容性。[工程指引](../AGENTS.md)记录构建与发行方式。
