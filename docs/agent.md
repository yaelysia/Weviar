# Agent 接入与接口约定

## 连接与发现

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

- **Codex**。从已公布接单能力的设备中选择实际执行节点和目录。任务的原生工作进程、模型交互和输出归执行账户。项目派单默认只读，只有目标公布项目绑定能力时才提交相应请求。
- **Claude Code**。使用执行节点已托管的原生会话引用操作已有关联的项目。项目登记 ID、Claude 原生项目和会话 ID 各有用途，按实际响应填写。受管 Claude 会话协商 MCP Tasks 后可使用相应的票据工具，按票据查询或取消。
- **任务跟进**。保存受理时返回的任务引用，用 `list_tasks`、`get_task`、`get_task_output` 和 `cancel_task` 访问原所有者。终端会话、后台命令、原生 Agent 会话及任务各有生命周期。连接失效时重新确认身份和状态，未知写入结果先查询原任务。
- **事件监听**。GitHub 事件使用执行账户已配置的 Webhook 接收器。凭项目和原生会话 ID 即可登记，无需打开控制台。持续通知在原会话有可用的投递通道时送达，否则排队。监听返回任务引用，可查询事件与投递状态或取消后续监听。Webhook 签名密钥由接收节点账户配置。

操作步骤和参数示例见 [weviar Skill](../skills/weviar/SKILL.md) 及其参考指南。安装、入域和面板操作见[节点使用说明](../NODE-README.md)。

## 开发参考

- [原生能力定义](../terminal-prototype/src/capabilities/)保存操作 ID、直接工具和输入 Schema。[节点执行适配](../terminal-prototype/src/node/service/mcp/)复用实际管理、存储和项目入口。
- [共用 MCP 工具定义](../wevia-mcp-tools.json)提供检索、描述和通用调用的 Schema。[Claude 兼容能力定义](../wevia-capabilities.json)保留现有专项入口。
- [项目 Agent 回归](../tests/test_project_agents_mcp.py)、[原生 HTTP 回归](../tests/test_native_http.py)和 [Skill 安装回归](../tests/test_skill_references.py)覆盖接口和兼容性。[工程指引](../AGENTS.md)记录构建与发行方式。
