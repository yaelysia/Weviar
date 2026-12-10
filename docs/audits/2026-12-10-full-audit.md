# Weviar 全项目审计报告

审计日期：2026-12-10（北京时间）  
审计基线：[master / v0.9.1，713e33359827488e946f7e998fa1dfdbcec59324](https://github.com/yaelysia/Weviar/commit/713e33359827488e946f7e998fa1dfdbcec59324)  
本轮成果：源码审读、调用链复核、隔离故障复现、性能对照和修复建议。产品代码未修改，未提交或执行新的发布。本文及配套证据包为审计交付物。

## 结论

本轮收敛为 **18 项当前实现的修复或优化项：5 项 P1、13 项 P2**，另有 **3 项旧入口问题**及 **2 项尚未进行网络实测的连接复用机会**。当前项目需要优先补齐任务生命周期、消息交付与账户边界；性能的大幅改善主要来自消除重复工作、全历史扫描和平方级处理。

已运行的局部实验出现约 26～77 倍的改善，Git 引用扫描成本对照约 217 倍，特定历史稀疏负载下的 SQLite 单条查询约 10,000 倍。这些是各自样本和边界内的控制实验，尚未合入产品。它们不能相乘，也不能代表整程序、网络带宽或模型速度的同比提升。

P1 表示优先处理可能导致未受控执行、消息丢失或账户隔离失效的问题；P2 表示明确的恢复、功能或性能问题。优先级依据实际影响，不按发现数量排序。

### 当前实现的发现清单

| ID | 级别 | 发现 | 证据类型 |
| --- | --- | --- | --- |
| F01 | P1 | 复制 worker 崩溃后写者仍运行，任务状态却释放复制/更新互斥 | 实际 Rust release、Python worker + 合成写者 |
| F02 | P1 | Claude 输入只写入 stdin 就永久出队，CLI 未接收时消息丢失 | 实际 Python worker + 合成 CLI |
| F03 | P1 | Unix Codex 取消后 provider 退出，同组子孙进程仍存活 | 实际 Rust release worker |
| F04 | P1 | Claude 独立控制台普通 API 缺少 OS 账户校验 | 实际 Handler 的进程内分发夹具 + 调用链 |
| F05 | P1 | 终端 IPC 连接旧端口后，未认证服务端便发送 token 和环境等载荷 | 源码与生产调用链确认 |
| F06 | P2 | 普通 Codex 任务异常后的状态关联与死 worker 对账不足 | 状态 ID 缺失动态复现；死 worker 路径静态确认 |
| F07 | P2 | 项目总表同步沿用 30 秒绝对截止，失败只进日志，慢传输可能长期不收敛 | 源码与双向交换顺序复核 |
| F08 | P2 | Windows v2 管理中继限 1 MiB，与共同接口的 4 MiB 上限不一致 | Schema、全转发链与执行端交叉核对 |
| F09 | P2 | 会话分叉迟到响应把项目 A 的会话选入项目 B 的界面状态 | 实际 JS + 延迟响应夹具 |
| F10 | P2 | 同一输出详情并发续页会重复追加相同片段 | 实际 JS，A + B + B |
| F11 | P2 | 远端云盘管理详情创建空容器却没有填入数据 | 实际管理与渲染函数 + 合成 DOM/API |
| F12 | P2 | 云盘 uncertain 统计扫描全部历史任务 | 原 SQL 查询计划与等价对照 |
| F13 | P2 | 大目录超过内存索引预算后每页重新枚举、全量解析 | 正式动态库 FFI 规模实验 |
| F14 | P2 | 会话连接自愈循环平方级深拷贝路由表 | 实际函数与复制次数测量 |
| F15 | P2 | Git 导入检查按每个 ref 串行启动 Git | 实际 Git 进程与批量扫描成本对照 |
| F16 | P2 | 反向历史分页遇到超大单记录时平方级拼接 | 实际函数与线性反向分块对照 |
| F17 | P2 | Markdown 参考定义预扫描二次退化 | 实际 StreamingMarkdown.update 与等价扫描实验 |
| F18 | P2 | 普通 Codex list 分页前读取全部历史结果正文 | 静态确认，未报告实测倍率 |

## 一、应优先修复的正确性与账户问题

### F01：复制进程生命周期与互斥失配

真正复制的子进程通过普通 spawn 启动，worker 自己持有 worker.lock。worker 被强制结束后，子写者可能继续运行，锁却已经释放。恢复读取将收据标记为 error/interrupted；copying() 只按收据判断，返回 false；取消接口返回 accepted，但对这个终态不再写 cancel 标记。后续更新或冲突复制因此可能与仍在运行的旧写者重叠。

实验分别运行真实 Python worker 和正式 release 的 wevia __storage-transfer，以只写临时文件的合成程序代替 Rclone。强制结束 worker 后，Rust 场景下写入计数在 0.2 秒内从 2 增至 20；Python 场景从 1 增至 19。两者均出现上述收据状态与取消结果。

**修复方向：** 写者存活期间必须保持预留；绑定 worker 与写者生命周期，并在恢复时核实真正写者已经退出。Windows 可复用 Job Object；Unix 需合适的进程监督或父进程消失处理。只增加 Drop 不能覆盖 SIGKILL。继续保留“节点重启不打断独立复制 worker”的既有语义。

**回归重点：** 强制结束 worker 后，写者停止或预留仍有效；冲突复制和升级不能越过仍存活的写者；取消、最终收据和流量结算一致。

源码：[transfer.rs](https://github.com/yaelysia/Weviar/blob/713e33359827488e946f7e998fa1dfdbcec59324/terminal-prototype/src/storage/transfer.rs#L32)、[runtime.rs](https://github.com/yaelysia/Weviar/blob/713e33359827488e946f7e998fa1dfdbcec59324/terminal-prototype/src/storage/runtime.rs#L74)、[Python 兼容实现](https://github.com/yaelysia/Weviar/blob/713e33359827488e946f7e998fa1dfdbcec59324/wevia_storage.py#L1084)。

证据：worker-native-result.json、worker-python-result.json。Rust 子写者存活由正式二进制测得；其收据/取消步骤使用真实 Python 兼容 API 读取相同收据，Rust 对应方法逐行复核，未冒称运行独立 Rust Runtime.status 探针。

### F02：Claude 消息在真正接收前永久出队

remote_session 在 stdin write/flush 成功后，把 inbox 文件移到 sent，并把正文清为仅有 id 的收据。后续同 id 重试只因为 sent 存在就返回 queued:true。管道接收字节不等于 CLI 已消费消息，当前原生 user echo 没有参与出队确认。

合成 CLI 成功初始化后不读取用户输入便退出。实际 worker 跑完后，inbox 不存在、sent 只剩 id、user echo 为 0；同 id 重试返回 queued:true，再启动 worker 仍未投递。这条通道也被会话通知复用。

**修复方向：** 在原生 echo 确认前保留正文和会话身份，区分排队、已写入未确认、已确认。恢复利用原生 uuid/历史判断是否已接收；结果不确定时保留待核对状态，不盲目重放可能已执行的输入。

**回归重点：** 初始化后未读就退出、已读但 echo 前退出、echo 后 worker 中断、同 id 重试和重启恢复。

源码：[remote_session.py](https://github.com/yaelysia/Weviar/blob/713e33359827488e946f7e998fa1dfdbcec59324/remote_session.py#L529)、[workbench.py](https://github.com/yaelysia/Weviar/blob/713e33359827488e946f7e998fa1dfdbcec59324/workbench.py#L1212)。证据：python-results.json 的 claude_delivery。

### F03：Unix Codex 取消只收回 leader，留下子孙

close 关闭 stdin 后等待 provider；provider 正常退出时 wait_for 设置 reaped=true，Drop 随即跳过整组清理。leader 退出不表示进程组已经清空。

实际 release worker 的合成 provider 在 turn/start 启动同组子进程；取消后 worker exit=0，状态 cancelled，provider 已退出，descendant 仍 alive。测试结束已清理子进程。

**修复方向：** 关闭/取消必须监督整组退出；不能简单删除 reaped 判断后对可能复用的 PID/PGID 发信号。应在回收 leader 前完成整组终止，或由稳定 supervisor 持有生命周期。Windows 原有 Job Object 语义单独保留。

**回归重点：** leader 先退出、子孙仍运行；leader 忽略终止；取消与自然完成竞态；重复关闭。

源码：[agent/transport.rs](https://github.com/yaelysia/Weviar/blob/713e33359827488e946f7e998fa1dfdbcec59324/terminal-prototype/src/agent/transport.rs#L42)；Python 兼容结构见 [codex_app_server.py](https://github.com/yaelysia/Weviar/blob/713e33359827488e946f7e998fa1dfdbcec59324/codex_app_server.py#L213)。证据：native-results.json 的 cancel。

### F04：Claude 控制台普通 API 绕过账户边界

当前原生节点会启动独立的 Claude 控制台端口。该端口不经过 Rust node HTTP 的账户检查。普通 GET 只检查 Host，项目列表返回 CSRF；普通 POST 只检查 Host、Origin 和 CSRF。owned_by_node_account 只在两个 owner 专用路由调用。

因此，本机其他 OS 账户的非浏览器进程如果能连接该回环端口，可以读取普通数据并取得 CSRF，再自行提供 Origin 调用普通写接口。影响覆盖会话、项目、附件、输出和相应操作。这里的前提是本机另一账户，不是互联网直接可达。

进程内真实 Handler 夹具将账户检查器固定为拒绝：普通 GET/POST 仍为 200，且检查次数为 0；owner 路由为 403，检查次数为 1。

**修复方向：** 为会话数据与普通写接口建立一致的账户边界，复用已有身份验证与受认证转发。必须同时验证同账户直连、合法 SSH 转发、Windows 跨会话通道和 MCP bearer 的原有语义。

源码：[dashboard.py](https://github.com/yaelysia/Weviar/blob/713e33359827488e946f7e998fa1dfdbcec59324/dashboard.py#L419)、[控制台启动](https://github.com/yaelysia/Weviar/blob/713e33359827488e946f7e998fa1dfdbcec59324/terminal-prototype/src/node/components/discovery.rs)。证据：dashboard-results.json；夹具是进程内分发，不是真实跨 UID/TCP 实证。

### F05：终端 IPC 没有认证服务端

terminal_client 读取私有 server.info 后连接其中的回环端口，直接发送 token；process-start 还会发送工作目录、命令及环境等载荷。该路径没有核验服务端账户。终端服务崩溃会遗留 server.info；其他账户占用已释放端口时，私有 locator 的权限不能证明新监听者仍是原服务。ensure 的 ping 也可以被伪服务应答。

**修复方向：** 在发送 token 或载荷前认证对端账户，复用 local_http 已有的回环对端账户核验；或者使用有明确双向认证的现有本机 IPC。清理 locator 有帮助，但不能替代服务端认证。

**回归重点：** 合成旧 locator 指向另一账户监听者时，请求在发送任何敏感载荷前拒绝；原服务、重启及旧协议兼容保持有效。

源码：[terminal_client.rs](https://github.com/yaelysia/Weviar/blob/713e33359827488e946f7e998fa1dfdbcec59324/terminal-prototype/src/terminal_client.rs#L113)、[终端 ensure/serve](https://github.com/yaelysia/Weviar/blob/713e33359827488e946f7e998fa1dfdbcec59324/terminal-prototype/src/main.rs#L85)、[载荷](https://github.com/yaelysia/Weviar/blob/713e33359827488e946f7e998fa1dfdbcec59324/terminal-prototype/src/terminal_agent.rs#L194)、[已有账户核验](https://github.com/yaelysia/Weviar/blob/713e33359827488e946f7e998fa1dfdbcec59324/terminal-prototype/src/capabilities/local_http.rs#L20)。这是静态确认的协议缺口，本轮未进行真实跨账户占端口实验。

## 二、恢复、协议与界面问题

### F06：普通 Codex 异常恢复信息与状态对账不完整

普通任务在 turn 完成前不把 native thread id 写入状态。动态夹具已确认 thread/start 成功而 provider 中途退出后，状态 failed，缺少 codex_session_id。另一个静态确认的问题是：死 worker 的持久记录修复主要限定项目绑定任务；普通任务可能继续保存 working，而 snapshot 只在返回中显示 unknown，取消标记也无法唤醒已死 worker。

**重要反证：** 原生响应已先写入 events.jsonl，thread.id 可以从事件日志找回，并用 session.thread_id 在同账户恢复。这里不是会话永久丢失。普通 failed/cancelled 不允许按 task_id 恢复，也符合当前 Skill 文档，扩展该能力属于改进。

**建议：** 所有非 ephemeral 任务获得原生 ID 后立即记录；复用 runner lock 与进程服务状态进行死 worker 对账，确认停止后才终结记录。若扩展失败任务续接，单独更新契约，不自动重放原派单。

源码：[worker.rs](https://github.com/yaelysia/Weviar/blob/713e33359827488e946f7e998fa1dfdbcec59324/terminal-prototype/src/agent/worker.rs#L139)、[owned.rs](https://github.com/yaelysia/Weviar/blob/713e33359827488e946f7e998fa1dfdbcec59324/terminal-prototype/src/agent/owned.rs#L42)、[原始事件落盘](https://github.com/yaelysia/Weviar/blob/713e33359827488e946f7e998fa1dfdbcec59324/terminal-prototype/src/agent/transport.rs#L202)。证据：native-results.json 的 crash 仅验证 provider 失败和 ID 状态缺失，不充当 worker 被杀的实验。

### F07：项目总表慢同步可能反复失败，界面不显示对应错误

Flight 建链即开始 30 秒绝对计时；SSH 桥接会解除计时，项目总表交换没有解除或按进度延续。完整表接收成功并校验摘要后才 incorporate；中途部分数据不持久化。sync_projects 错误只写 stderr，外层仍返回成员授权 applied；调度据此按成功处理，一般 180 秒后再同步。界面没有单独项目同步失败状态。

**精确触发条件：** 某个必须传输的完整表无法在剩余 30 秒窗口内完成时，可能每轮都丢弃部分接收、从头开始，长期不收敛。不能说“总交换超过 30 秒就毫无进展”：服务端会先保存完整收到的客户端表，返回方向失败时可能已有单向进展。成员授权本身可以已经成功。

**建议：** 将认证握手时限与 bulk 数据的进度/空闲时限分开，保留成员撤权监视；分别记录成员授权和项目同步结果，使后者可重试、可观察。不要用无限超时替代修复。

源码：[client.rs](https://github.com/yaelysia/Weviar/blob/713e33359827488e946f7e998fa1dfdbcec59324/terminal-prototype/src/node/mesh_gateway/client.rs#L21)、[同步错误处理](https://github.com/yaelysia/Weviar/blob/713e33359827488e946f7e998fa1dfdbcec59324/terminal-prototype/src/node/mesh_gateway/client.rs#L163)、[总表发送/接收](https://github.com/yaelysia/Weviar/blob/713e33359827488e946f7e998fa1dfdbcec59324/terminal-prototype/src/node/projects.rs#L173)、[调度](https://github.com/yaelysia/Weviar/blob/713e33359827488e946f7e998fa1dfdbcec59324/terminal-prototype/src/node/service/membership.rs#L500)。本项为代码确认，未实测慢网络。

### F08：Windows v2 管理中继拒绝共同契约允许的大请求

MCP 和管理 HTTP body 上限为 4 MiB，Windows owner-pipe v2 却把含 headers 的完整请求限制为 1 MiB。带 weviar_project 的 Codex 派单走管理通道；task 没有更小长度限制。约 1.5 MiB ASCII task 加正常项目元数据可通过共同校验，远端 Windows v2 在开管道前即报“管理请求过大”。同等条件下本机和远端 Linux 路径没有这个 1 MiB 限制。

普通 terminal RPC 的限制不能排除此例：项目派单直接写 request.json，交给 process-start 的只是短 worker 命令，并非 task 全文。

**建议：** 统一 body 限制并明确 headers 预算；在转发前以同一契约校验。分别验证略低于上限、超限和长 task/output_schema，核对本机、Linux 与 Windows v2 一致。不是所有 Windows 本机派单都受影响。

源码：[http.rs](https://github.com/yaelysia/Weviar/blob/713e33359827488e946f7e998fa1dfdbcec59324/terminal-prototype/src/node/http.rs#L37)、[owner_pipe.rs](https://github.com/yaelysia/Weviar/blob/713e33359827488e946f7e998fa1dfdbcec59324/terminal-prototype/src/node/owner_pipe.rs#L110)、[项目派单路由](https://github.com/yaelysia/Weviar/blob/713e33359827488e946f7e998fa1dfdbcec59324/terminal-prototype/src/node/service/mcp/m3.rs#L22)、[Windows 转发](https://github.com/yaelysia/Weviar/blob/713e33359827488e946f7e998fa1dfdbcec59324/terminal-prototype/src/node/peers/ssh.rs#L120)。静态确认，未运行 Windows 实机。

### F09：分叉迟到响应污染当前项目选择

在项目 A 提交分叉，等待期间关闭弹框并切到项目 B；响应回来直接 selectSession，新会话属于 A，选择函数使用的却是当前 B。实际 JS 夹具得到 project-B + fork-from-A 的 URL。

**建议：** 捕获提交时的项目和视图代次，只在仍匹配时更新当前选择；成功创建的 A 分叉留在 A。未发现文件已经写入错误项目的证据，影响确定为选择与路由错配。

源码：[session-ui.js](https://github.com/yaelysia/Weviar/blob/713e33359827488e946f7e998fa1dfdbcec59324/session-ui.js#L238)。证据：ui-results.json / fork。

### F10：同一输出对话框双击续页重复追加

现有 executionVersion 能挡住不同弹框的旧响应，不能挡住同一弹框同时请求同一 offset。两次续页均请求 offset=1，返回后显示 ABB，工具详情有相同结构。

**建议：** 每个详情视图串行续页，发送前记住 offset，加载时禁用按钮，finally 恢复；保留视图代次检查。验证双击、失败重试、关闭重开。

源码：[session-ui.js](https://github.com/yaelysia/Weviar/blob/713e33359827488e946f7e998fa1dfdbcec59324/session-ui.js#L205)。证据：ui-results.json / pagination。

### F11：远端云盘限额和历史详情没有填入

management 仍调用 cloudDetail(c)，但后者已改为只建空容器；实际填充函数硬编码本地 #cloud-details，管理弹框没有对自己的子树调用更新。合成 API 返回一天历史和配额，实际管理函数仍生成空配额、空图表并显示“暂无历史流量记录”。

**建议：** 数据更新函数接收明确的容器根和 cloud 参数，供本地与远端共用；保留远端写目标绑定。上方简要日/月摘要与设置表单仍有值，不是整个云盘接口失效。

源码：[management.js](https://github.com/yaelysia/Weviar/blob/713e33359827488e946f7e998fa1dfdbcec59324/management.js#L285)、[nodes.js](https://github.com/yaelysia/Weviar/blob/713e33359827488e946f7e998fa1dfdbcec59324/nodes.js#L944)。证据：management-cloud-results.json。

## 三、性能测量与实际修复方向

下表是本轮同环境的局部对照。当前耗时来自现有实现；实验对照没有合入产品。不同负载的倍率不可相乘。相较倍率，节省的绝对时间和真实触发频率同样重要。

| ID / 测量路径 | 合成负载 | 当前 | 实验对照 | 比例与证据范围 |
| --- | --- | ---: | ---: | --- |
| F12 uncertain SQL | 10 万历史任务 + 1 条当期任务 | 61.635 ms | 0.006162 ms | 约 10,003×；单查询、暖缓存、SQLite 3.53.1 |
| F13 目录分页 | 30 万项，100 页×200 项 | 49.758 s | 0.816 s（含一次构建/排序） | 约 61×；正式 FFI CPU 路径，不含网络 |
| F14 会话自愈 | 1,600 条停止状态路由 | 8.351 s | 0.108 s | 约 77×；实际 reconcile 循环 |
| F15 Git 引用检查 | 1,000 个 refs | 7.587 s，1,000 个进程 | 0.035 s，一次扫描 | 约 217×扫描成本；候选还需补齐悬空符号引用语义 |
| F16 历史尾页 | 单条 32 MiB JSON | 9.153 s | 0.284 s | 约 32.2×；线性反向分块，保持分页 |
| F17 Markdown update | 64 KiB 连续左方括号 | 6.256 s | 0.237 s | 约 26.4×；含 markdown-it，不含 DOM 布局 |

### F12：账本查询应由当期索引驱动

当前 uncertain 查询对 traffic 全历史做 correlated EXISTS，计划为 SCAN t；样本约 280 万 VM 步。候选先通过现有 traffic_minutes_remote 索引取得窗口内 DISTINCT job，再关联 traffic；当月零字节且无分钟记录另用 traffic_period 索引。无需先新增索引或数据库迁移。

256 条混合数据、72 个窗口/云盘/方向组合均相等，覆盖 legacy/timed、零字节、多个分钟、跨月和 uncertain。不能删掉 uncertain 或遗漏无分钟记录的零字节任务来获取速度。

**边界：** Rust bundled SQLite 是 3.50.2，实验是 Python SQLite 3.53.1。需在实际 Rust 引擎及真实规模再验修复收益。61 ms 变为几微秒不意味着每次 UI 操作减少数秒。

源码：[cloud.rs](https://github.com/yaelysia/Weviar/blob/713e33359827488e946f7e998fa1dfdbcec59324/terminal-prototype/src/storage/cloud.rs#L537)、[wevia_cloud.py](https://github.com/yaelysia/Weviar/blob/713e33359827488e946f7e998fa1dfdbcec59324/wevia_cloud.py#L345)。证据：bench_ledger.py、ledger-result.json。

### F13：大目录需要预算内可复用的分页快照

30 万项原始清单 30,677,780 字节，解码索引计费 82,258,874 字节，超过现有 64 MiB。索引失败后未保留原始清单；后续页重新枚举、全量 stream_page。100 页共解析 3,000 万项；一次索引只需解析 30 万项。100 页返回内容逐页完整比较相同。RC 全量响应超限时还会先失败一次，再回退 CLI 枚举。

**建议：** 超出内存预算后转为有界磁盘快照/紧凑索引，保留来源、配置、成员/连接代次、refresh、TTL 的失效规则；减少重复 RC 超限尝试。

实验把预算临时设为 128 MiB，仅证明复用收益，**不作为满足 64 MiB 约束的正式方案**。前述 49.758 s 未算首次失败索引构建的 1.146 s，也未算网络枚举，避免扩大数字。

源码：[browse.rs](https://github.com/yaelysia/Weviar/blob/713e33359827488e946f7e998fa1dfdbcec59324/terminal-prototype/src/storage/browse.rs#L291)、[listing.rs](https://github.com/yaelysia/Weviar/blob/713e33359827488e946f7e998fa1dfdbcec59324/terminal-prototype/src/storage/listing.rs#L130)、[rclone.rs](https://github.com/yaelysia/Weviar/blob/713e33359827488e946f7e998fa1dfdbcec59324/terminal-prototype/src/storage/rclone.rs#L538)。证据：bench_directory.py、directory-result.json。

### F14：连接自愈反复复制整张路由表

每个 route 的 state → folder → route_info 都可能 deepcopy 整张 session-routes；1,600 routes 实测深拷贝 1,602 次，总计 2,563,200 条。现有 read_scope 在其他读取路径使用，此处遗漏。使用同一现成作用域的对照循环降至 0.108 s。

**建议：** 在一次一致性读取中复用 read_scope，写入仍取独立副本；下一轮必须看见路由增删，不能用永不过期缓存。回归计数和下一轮新数据即可，不给普通操作追加新数据库或缓存体系。

源码：[workbench.py](https://github.com/yaelysia/Weviar/blob/713e33359827488e946f7e998fa1dfdbcec59324/workbench.py#L897)、[sessions.py](https://github.com/yaelysia/Weviar/blob/713e33359827488e946f7e998fa1dfdbcec59324/sessions.py#L11)。证据：python-results.json / route_refresh。

### F15：Git 检查应批量读取引用

每个 ref 都执行 git symbolic-ref --quiet，1,000 refs 对应 1,000 次进程启动。批量 for-each-ref 的成本明显更低。

**建议：** 复用 Git 的批量枚举；对无法确定的目标进行少量补查。for-each-ref 可能省略 dangling symbolic ref，因此不能直接替换全部检查。保留目标引用范围、符号引用拒绝及旧 Git 兼容。217× 是扫描成本对照，未声称完整等价补丁已经完成。

源码：[git_history.py](https://github.com/yaelysia/Weviar/blob/713e33359827488e946f7e998fa1dfdbcec59324/git_history.py#L173)。证据：python-results.json / git_import_refs。

### F16：历史反向读取避免反复拼接整条 pending

跨多个 64 KiB 块的一条 JSON，每次执行 read + pending 再 split，反复复制整个尚未完成的记录。limit=1 也触发。候选将片段存入列表，完整记录到齐后只 join 一次，保持反向分页。

18 组多行、跨块、损坏行、有/无末尾换行的对照均通过。32 MiB 是大单条记录的边界场景；没有把该耗时当作所有普通消息的日常表现。

源码：[workbench.py](https://github.com/yaelysia/Weviar/blob/713e33359827488e946f7e998fa1dfdbcec59324/workbench.py#L260)。证据：python-results.json / history_long_record。

### F17：Markdown 正则回溯导致同步卡顿

参考定义预扫描正则遇到同一行大量未闭合左方括号时重复回溯。实际 update 包含仓库 markdown-it 15.0.3。固定 64 KiB 样本在并行构建结束后复测三次，原版中位 6255.53 ms，实验 237.35 ms。

有限字符集、长度 0～8 的 488,281 个字符串判断相同；性能样本最终 HTML 相同。建议使用线性识别，保留跨块引用更新语义。只在原正则前加 includes(']:') 不充分：带跨行伪分隔符的反例仍需 521 ms。

源码：[streaming-markdown.js](https://github.com/yaelysia/Weviar/blob/713e33359827488e946f7e998fa1dfdbcec59324/streaming-markdown.js#L10)。证据：bench_markdown.cjs、markdown-focused-results.json；初次共享 CPU 负载的数字仅用于观察增长趋势。

### F18：Codex 分页列表应避免读取全部结果正文

普通 list 遍历所有任务目录、读取解析全部 status.json，然后删除 result、排序、分页。limit=1 不能限制磁盘读取量。结果正文已有截断，不能据此说响应无限增长；这里是累积历史的 I/O 和解析成本。

**建议：** 复用同文件项目会话已有的状态戳/索引，或保存轻量摘要；活动任务仍实时核验，能发现文件原子替换、删除和新任务。本轮没有测该项倍率。

源码：[owned.rs](https://github.com/yaelysia/Weviar/blob/713e33359827488e946f7e998fa1dfdbcec59324/terminal-prototype/src/agent/owned.rs#L545)。

## 四、旧入口问题：不与默认原生路径混淆

### K01：旧 PowerShell listener 缺少 OS 账户核验

workbench-node.ps1 只检查 Host；GET 返回 CSRF；普通写仅依赖 Origin/token，MCP 无 Origin 时不要求该 token。源码 open-nodes.cmd 仍能启动它。当前原生 ZIP 不以它作为主入口。

建议明确支持范围：继续支持则补齐与原生一致的账户边界；停止支持则让旧入口给出迁移指引或委托原生程序。未执行真实 Windows 跨账户实验。

源码：[workbench-node.ps1](https://github.com/yaelysia/Weviar/blob/713e33359827488e946f7e998fa1dfdbcec59324/workbench-node.ps1#L610)。

### K02：旧 PowerShell 更新器不接受当前正式包结构

旧更新器要求 ZIP 根包含 workbench-node.ps1、nodes.html、wevia-update.ps1、terminal-bin。当前正式包使用启动器 + README + app/ 结构，旧界面的在线更新会被组件检查拒绝。原生 node/update.rs 不受此旧结构要求影响。

建议提供明确迁移路径或委托原生更新器，不继续维持两套互相不兼容的正式包假设。

源码：[wevia-update.ps1](https://github.com/yaelysia/Weviar/blob/713e33359827488e946f7e998fa1dfdbcec59324/wevia-update.ps1#L129)、[当前打包](https://github.com/yaelysia/Weviar/blob/713e33359827488e946f7e998fa1dfdbcec59324/tools/build-node-release.py)。

### K03：旧独立协作台 local_rpc 客户端不核验目录/对端

客户端直接连接可预测的临时 Unix socket 路径；父目录与 socket 所有者检查仅在 start 服务端执行。独立 sync worker 和 validate CLI 可能在 start 前直接调用 request，因此“所有客户端一定先经服务端校验”不成立。

**前提与范围：** 目标用户的 broker 临时父目录尚不存在或已被预置，并在合法 start 之前运行旧 CLI/worker。已存在目标用户所有的正常 0700 目录时，其他普通账户不能据此抢占。当前原生节点 Claude 模式直接 remote_session.dispatch，不走该 broker。

建议在客户端发载荷前复用目录/所有者检查，并核验 Unix peer credentials。当前仅代码可达性确认，无跨 UID 端到端实证。

源码：[local_rpc.py](https://github.com/yaelysia/Weviar/blob/713e33359827488e946f7e998fa1dfdbcec59324/local_rpc.py#L34)、[模式分支](https://github.com/yaelysia/Weviar/blob/713e33359827488e946f7e998fa1dfdbcec59324/workbench.py#L446)、[独立同步 worker](https://github.com/yaelysia/Weviar/blob/713e33359827488e946f7e998fa1dfdbcec59324/sync_tasks.py#L69)。

## 五、尚需真实远端测量的两项机会

### O01：Windows 管理请求仍反复 SSH exec

Windows owner-pipe 管理分支每次启动独立 SSH；非 Windows 管理已使用持久 Channel。小请求的延迟可能由建链主导。现代码还明确记载 Windows SSH stdin 持续写入的限制，不能机械改成常开 stdin。

建议先分段计时：进程启动、Pigeons/Iroh 建链、SSH 认证、远端中继、节点处理、回传；比较冷/热连接和连续请求。再评估已有持久转发或成熟会话复用。必须继续绑定账户、主机密钥、成员及连接代次，写操作结果未知时不自动重放。

源码：[peers/ssh.rs](https://github.com/yaelysia/Weviar/blob/713e33359827488e946f7e998fa1dfdbcec59324/terminal-prototype/src/node/peers/ssh.rs#L113)。本轮没有设备网络数据，不宣称百倍收益。

### O02：存储路径预检重复 SFTP 建链

source/destination identity 分别调用 SFTP REALPATH，resolve 每次创建新 SSH/SFTP 子进程。同一远端内复制也可能建立两次会话，Rclone 只读池不覆盖这条通道。

建议复用账户与代次绑定的 SFTP 会话，或在一次会话批量完成两端 REALPATH。必须继续实时查询真实路径，不能缓存旧 canonical path 作为授权依据。未做实际网络计时。

源码：[copy.rs](https://github.com/yaelysia/Weviar/blob/713e33359827488e946f7e998fa1dfdbcec59324/terminal-prototype/src/storage/copy.rs#L624)、[sftp_path.rs](https://github.com/yaelysia/Weviar/blob/713e33359827488e946f7e998fa1dfdbcec59324/terminal-prototype/src/storage/sftp_path.rs#L85)。

## 六、推荐实施顺序

1. **任务与身份正确性：F01～F05。** 分别解决 worker/子进程、消息确认与本机 IPC 边界；每项只增加对应故障窗口的回归。
2. **小范围、证据充分的性能修复：F12、F14、F16、F17；同时处理 F09～F11。** SQL 复用已有索引，路由复用已有 read_scope，其余消除二次处理及错误 UI 更新。
3. **需要保持边界的优化与恢复：F06～F08、F13、F15、F18。** 大目录先证明内存上限内可复用；Git 保留符号引用语义；项目同步独立保留成员撤权和项目结果。
4. **真实网络测量后处理 O01/O02。** 只有分段计时才能判断复用能改善多少整体延迟。K01～K03 随旧入口的支持范围处理，避免继续扩展已准备迁移的实现。

完成局部修复后复用相关测试，再由现有三平台 CI/发行包测试验收合并。无需为每个纯显示修复单独增加全量跨系统流程。

## 七、审计覆盖、验证与边界

### 覆盖范围

本次基线共有 324 个受版本控制的条目，含产品、文档、第三方资源和测试。生产路径按调用链拆分审读；测试按已有保障与本次具体缺口核对，没有将每个历史测试都在本机重跑。

| 范围 | 已核对重点 |
| --- | --- |
| Rust 节点与组网 | HTTP/MCP、成员签名与迁入/退出/退役、SSH 主机认证、连接代次、共享授权、项目登记与同步、管理/采样/SSE、Windows 命名管道 |
| Rust 运行时 | Agent worker、任务/审批/日志、终端 IPC、PTY、后台进程、系统信息与进程身份、各 FFI 生命周期 |
| 存储 | 复制调度与冲突、路径解析、只读池、正文快照/分页、计费额度、云盘、归档、目录索引与失效 |
| Python 71 个根模块 | Claude/Codex、旧工作台、Git/同步、会话路由、缓存、输入附件、活动/用量、Webhook、native 适配、系统/平台与旧节点 |
| 前端 | 17 个根业务 JS、两份 HTML、13 个根 CSS 的接口与结构；实际 JS 夹具；浏览器回归复用当前 CI |
| 发行与兼容 | Rust/Python/PowerShell 更新器、components/discovery、PS/CMD、工作流和打包闭包、0.9.1 Windows OpenSSH 桌面预检 |
| 能力与指南 | 当前 M0～M4 注册定义和直接/通用调用分发、旧工具兼容、项目/账户参数、Skill 及全部参考指南 |
| Webhook 与依赖边界 | Cloudflare 入口、接收端签名/去重；锁定版本与打包引用。未运行专用依赖漏洞库扫描或外部渗透扫描 |

已重点复核而没有新增确认缺陷的内容包括：撤权关闭既有连接、主机密钥固定、项目成员代次、复制禁止覆盖不同内容、更新试运行/回滚、媒体读取预算与快照失效、原生与票据工具协商、Git 写回过滤。该表表示审计覆盖，不是对所有运行状态的无缺陷证明。

### 已执行的关键验证

- 当前提交 Rust 1.100.1 的 release --locked 构建成功；实际 release 二进制用于 Codex 和存储故障夹具，动态库用于目录规模实验。
- 当前源码 9 个无需 Chrome 的 Node 回归文件全部退出 0：markdown、nodes_panel、performance、reset_cards、runtime_inputs、session_ui、slash_commands、sync_editor、usage_cache_ui。
- 故障与对照实验只用合成 CLI、数据、项目和写者，没有调用真实模型、设备或用户数据。子写者和临时大目录文件已清理。
- SQL 72 组查询相等；目录 100 页结果相等；历史 18 组相等；Markdown 488,281 个有限样本判断相等及性能样本 HTML 相等。不同对照的保证范围已分别说明。
- [同提交 CI #151](https://github.com/yaelysia/Weviar/actions/runs/48444468012) completed/success，三平台节点、Ubuntu Git 2.34 派单和正式发布共 5 个 jobs 全部成功。Linux 完整前端/浏览器与实际 ZIP 验收成功。

### 发行状态与未进行的验证

读取到的 [v0.9.1 Release](https://github.com/yaelysia/Weviar/releases/tag/v0.9.1) 已于北京时间 2026-12-10 09:05:35 正式公开，标签为本次审计提交，三平台 ZIP 和 SHA256SUMS 均 uploaded。本轮只读核对状态，未重新发布，也没有将 GitHub 元数据说成本机再次下载验算。

本轮本机环境为 Linux。Windows/macOS 实机行为与 UAC 使用代码和当前平台 CI 证据；真实跨 UID/TCP、实际慢网络、真实模型以及逐像素 UI 状态未在本机完成。环境不允许本次 socket 夹具，报告中的 Handler/DOM 验证明确标为进程内或合成环境；没有用模拟结果代替真实设备结果。

## 八、证据与后续接续

配套文件：weviar-full-audit-2026-12-10-evidence.zip。包含合成复现脚本与本轮原始 JSON 结果、精简验证摘要；不含真实用户数据、令牌或运行账户信息。README 说明路径设置、运行前提及哪些实验不是已完成的产品修复。

继续施工时以本报告 F/K/O 编号记录修复和回归。应先核对是否有更新的主线提交，再在分支中实施；本次没有产生代码提交或额外发布。

