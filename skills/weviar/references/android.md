<!-- Managed by Claude Workbench -->

# Android 节点与手机控制

本指南覆盖 Weviar Android 原生成员的存储、内容和 Computer Use。手机不运行 Agent；规划与决策由桌面 Agent 完成，手机提供系统授权范围内的确定性观察、输入、文件与内容能力。

手机加入织域并获电脑授权后，可以直接在应用底部「中控」页使用电脑中控；模型、会话、授权和执行都在所选电脑上，手机只发送指令和查看结果。公共 MCP 不提供手机中控的写接口。

## 1. 发现设备和能力

1. 用 `list_devices(detail="brief",requires=["android.control.status"])` 选择已公布手机控制能力的现役成员，保存完整设备 ID。旧版没有 detail 时省略该参数。
2. 调用 `get_device_status`，核对成员状态、当前 `connection`、连接状态和能力可用性。每次远端写操作使用当前连接代次，不复用历史 connection。
3. 调用 `list_capabilities(query="android", detail="schema")`，再用 `describe_capability` 检查所需操作的精确 Schema。不能只依据设备公布能力推断系统授权已完成。
4. 使用 `call_capability` 调用下列操作，传实际的 `device` 和 `connection`。从 `android.control.status` 返回的 `platform` 读取 `supported`、`granted`、`enabled`、`available` 及 `reason`。顶层的 `active`、`owned` 和 `busy` 表示会话状态。

## 2. 手机 Computer Use

当前动作入口使用能力目录，不增加独立 Android MCP 服务：

- `android.control.status`：读取无障碍授权、本地开放、锁屏、屏幕交互、服务连接及会话归属。
- `android.control.open`：获取唯一控制会话。必须使用调用方新生成并持久保存的 `request_id`。
- `android.screen.inspect`：读取有界结构树，可按需取得截图。保存完整 `observation_id`、方向、显示器尺寸、节点引用和图像坐标变换。
- `android.input.execute`：使用当前会话和最新观察执行短动作序列。
- `android.input.receipt`：将原 `request_id` 作为 `original_request_id` 传入，不重新执行动作。外层 `completed` 表示回执已保存，继续检查 `result.state` 或 `error.execution`。
- `android.control.close`：传入当前调用方持有的 `session_id` 和此次关闭操作的 `request_id`。

推荐工作顺序：

1. 读取 `android.control.status`。若 `available=false`，先把具体 `reason` 告知用户；不要尝试绕过系统授权或锁屏。
2. 通过 `android.control.open` 获取会话，保存返回的 `session_id`。
3. 调用 `android.screen.inspect`，优先读取结构树；确实需要视觉信息时请求截图。
4. 根据节点的 `node_ref`、`observation_id` 和场景条件执行动作。页面、窗口、方向或目标元素发生变化时重新观察，不能沿用旧节点引用。
5. 每次副作用动作使用新的稳定 `request_id`，在调用前保存请求编号和参数。响应未知时只查询原回执；不能换编号重试点击、输入或导航。
6. 检查执行后观察。`submitted` / `system_completed` 只说明系统动作状态，不证明应用业务目标已完成；应从新界面或确定性业务结果核实。
7. 工作结束后调用 `android.control.close`。本地用户停止、屏幕锁定、权限撤回或成员撤权会使会话失效。

### 动作边界

支持元素点击、长按、滚动、`ACTION_SET_TEXT`，坐标点按/长按/滑动，以及返回、主页、最近任务。坐标必须来自本次截图的 `image_to_screen` 变换或当前显示器尺寸；旋转后重新观察。每次输入最多 16 个动作，保持短序列。

密码及敏感节点文本会脱敏。`FLAG_SECURE`、不可访问节点和 Android 系统保护可能阻止截图或操作；应保留平台返回的部分结果和错误原因，不用坐标操作规避系统保护。

## 3. 文件浏览与复制

1. 使用 `list_storage_sources` 发现手机的本机授权根和远端成员来源。
2. 手机来源含 `object_storage: true` 时，使用该来源的 `id`、`connection` 和空路径浏览授权根。进入子目录直接复用条目的完整 `location`（包含 `object`）。若客户端的 `browse_files` 只接受路径，使用 `call_capability(id="storage.directory.browse", arguments={location: entry.location})`。不要把容量采样中的 `/data` 当成目录，也不要从显示名拼接 URI 或对象引用。目录被撤回或重新开放后，重新读取授权根。
3. 通过 `copy_files` 创建复制任务。远端任务使用实际返回的 TaskRef、owner 和 executor；UI/Agent 不假定任务由发起节点执行。
4. 使用 `get_task`、`get_transfer_results` 和 `get_transfer_log` 查询实际执行端状态。取消使用 `cancel_task`，accepted 仅表示请求受理。
5. 结果未知时查询原任务，不生成新 request_id，不自动改派其他节点。明确恢复已取消或失败的原生任务时，检查 `storage.transfer.start` 的 Schema，使用原复制参数、原 `request_id` 和 `resume=true`。

手机存储开放分为 Android 系统 SAF 授权与织域本地开放开关。系统授权撤回或本地关闭会使旧引用失效。SAF provider 的能力可能不同，不应假定每个第三方 provider 都支持 rename、atomic replace 或随机写入。

## 4. 内容收发

- `content.inbox.list` 查询收件。标记已读使用 `content.item.mark_read`，传入接收端返回的 `item_id` 和本次操作的 `request_id`。
- `content.item.send` 使用 `item` 和稳定的 `request_id` 发送内容。使用 `content.item.receipt` 向原接收端传入 `original_request_id` 查询持久回执。已接收与已读分别核对。
- Android 系统分享可将文本、链接和文件导入本机待发送记录。临时 URI 应在授权有效期内导入；离线内容保留在发起端。
- 回执未知时查询原内容 ID / request ID；不重复导入或发送副作用。

## 5. 桌面控制入口

在设备页选择 Android 成员后打开「手机控制」。桌面入口与 Agent 共用相同的能力目录和会话，不另建远端控制协议。它提供会话状态、截图、结构元素选择、元素操作、截图坐标点按、系统导航及原输入回执查询。关闭面板时先释放会话；成员或连接代次变化后旧观察和会话不恢复。

桌面入口和 Skill 均应明确报告平台不可用原因、部分观察、系统执行状态及业务结果验证状态。不要把一次工具响应成功等同于目标 App 的业务成功。
