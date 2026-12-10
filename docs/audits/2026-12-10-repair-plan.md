# Weviar 审计复核与修复方案

日期：2026-12-10（北京时间）。

基线：[master / v0.9.1，713e33359827488e946f7e998fa1dfdbcec59324](https://github.com/yaelysia/Weviar/commit/713e33359827488e946f7e998fa1dfdbcec59324)。本轮通过 GitHub 重新核对主线，仍为这一提交。本文承接同目录的 `2026-12-10-full-audit.md`，保留原发现编号，方便实施时逐项关闭。

**本轮交付是复核结果和可施工方案。产品源码没有修改，没有提交、合并或发布。** 隔离实验用于检验方案中的关键假设，不能视为产品补丁已经通过验收。

## 1. 复核后的判断

原报告的 18 项修复／优化项继续保留，并在服务端身份复核中补出 F05b：非 Windows 管理转发也缺少最终服务进程认证。施工清单因此为 **19 项当前修复／优化项（6 项 P1、13 项 P2）**，另有 3 项仍被使用的旧入口问题，以及 2 项需要真实网络测量才能决定的连接优化。原编号保留，新增项单列，避免与原报告混淆。

| 需要修正或补充的认识 | 复核结论及实施影响 |
| --- | --- |
| F01 不只是取消失效 | 失控写者还可能导致互斥提前释放和流量提前定账。三者必须使用同一个“真实写者已退出”的依据。 |
| F04 不能只增加一个账户检查 | 普通 API 缺少账户边界属实；裸 SSH 本地转发还会把控制机其他账户的连接带入目标账户。需要同时修后台授权和转发入口。MCP 会话 bearer 不能被普通页面的规则误伤。 |
| F06 不是原生会话永久丢失 | `events.jsonl` 保留原生 thread/start 响应，已有 `session.thread_id` 恢复路径。修复及时保存 ID 和死 worker 对账；普通 failed/cancelled 的 task_id 续接限制符合现有契约，不借此扩张功能。 |
| F07 不是超过 30 秒就完全没有进度 | 服务端先保存收到的客户端表，再返回自己的表；返回方向失败时可能已有单向进展。问题是完整表可能持续传不完，且项目错误被成员同步成功掩盖。 |
| F13 的实验不是正式内存方案 | 临时把索引预算提高到 128 MiB 只证明复用的价值。正式实现必须在原有缓存预算内使用磁盘索引。 |
| F15 的 217 倍不是完整导入收益 | `for-each-ref` 会漏掉悬空符号引用。安全的批量方案必须补查未枚举目标；全部是新引用时仍可能需要 N+1 次 Git 进程。 |
| 旧入口不是已废弃代码 | 文档、启动脚本和回归仍引用 PowerShell 节点与独立协作台。保留入口契约，补账户检查和一次性迁移适配。 |
| O01/O02 尚无网络收益结论 | 可以确认重复建链，但不能由本地 CPU 实验推算端到端百倍加速。先测冷／热链路及分段耗时，再决定连接复用方式。 |

### 发现与施工去向

| ID | 优先级 | 修复目标 | 主要落点 |
| --- | --- | --- | --- |
| F01 | P1 | 写者退出、取消、互斥和流量结算一致 | `storage/transfer.rs`、`runtime.rs`、`cloud.rs`、Python 兼容 worker |
| F02 | P1 | 未确认输入不丢正文、不自动重复执行 | `remote_session.py`、`workbench.py`、输入收据显示 |
| F03 | P1 | Unix leader 退出后仍清理残留进程组 | `agent/transport.rs`、`codex_app_server.py` |
| F04 | P1 | 控制台后台与本地转发入口具备完整账户边界 | `dashboard.py`、组件发现／转发、受控本机代理 |
| F05 | P1 | 终端客户端发凭据前先认证服务端账户 | `terminal_client.rs`、已有回环账户核验 |
| F05b | P1，新补充 | SSH 管理转发认证最终服务端，关闭不安全回退 | `peer_control.rs`、`node/peers/ssh.rs`、`node/manage/mod.rs` |
| F06 | P2 | 及时保存 thread ID，正确结束已停止 worker 的记录 | `agent/worker.rs`、`agent/owned.rs` |
| F07 | P2 | 大项目表同步能完成，失败可观察且不阻塞成员同步 | `mesh_gateway/client.rs`、`service/membership.rs` |
| F08 | P2 | Windows 管理中继接受共同契约内的请求 | `node/http.rs`、`owner_pipe.rs`、`peer_control.rs` |
| F09 | P2 | 项目切换后丢弃旧分叉请求的 UI 回写 | 会话分叉、选择和视图生命周期 |
| F10 | P2 | 同一输出游标只追加一次 | 输出详情加载和重开逻辑 |
| F11 | P2 | 远端云盘详情填入正确数据 | `management.js`、`nodes.js` |
| F12 | P2 | uncertain 统计按当期索引查询 | `storage/cloud.rs`、`wevia_cloud.py` |
| F13 | P2 | 大目录只构建一次可复用的分页快照 | `storage/browse.rs`、`listing.rs`、`rclone.rs` |
| F14 | P2 | 每轮自愈复用一份路由读取快照 | `workbench.reconcile_connections`、现有 `read_scope` |
| F15 | P2 | 批量检查已存在 Git refs，准确补查不确定项 | `git_history.check_import_refs` |
| F16 | P2 | 大单条 JSONL 记录只拼接一次 | `workbench.messages` |
| F17 | P2 | 用线性扫描替换退化的 Markdown 预扫描 | `streaming-markdown.js` |
| F18 | P2 | 列表不再读取所有历史结果正文 | `agent/owned.rs`、状态写入辅助函数 |
| K01 | 兼容必修 | 旧 PowerShell listener 的账户边界 | `workbench-node.ps1` |
| K02 | 兼容必修 | 旧节点可迁移到当前原生包 | `wevia-update.ps1`、启动脚本、包测试 |
| K03 | 兼容必修 | 旧 Unix RPC 客户端验证目录及对端 | `local_rpc.py` |
| O01/O02 | 条件优化 | 根据实测减少 Windows 管理／SFTP 建链成本 | 现有 SSH 控制通道与 SFTP 会话 |

P1 优先处理会造成实际写入失控、输入丢失或账户隔离失效的缺陷。P2 按功能恢复价值与可复现成本排序。下面的验收都是针对这些具体问题，不新增与本次变更无关的强制流程。

## 2. 正确性与账户边界

### F01：让复制预留跟随真正的写者

**选定方案：存储专用启动 gate、真实程序持有的存活 lease，以及按 OS 出生身份恢复。** Windows 再加 worker 持有的 kill-on-close Job。节点本身不持有这个 Job，保留“节点重启，独立复制 worker 继续运行”的行为。

保持现有 running/complete/cancelled/error 顶层 phase，在新任务加入 lifetime_version 和 lifecycle/cancel_requested。生命周期记录只保存内部生成的 nonce、步骤号、prepared/armed/finished、PID、出生身份和任务内 lease 文件名；不额外保存完整环境或云盘凭据。不能确认真正写者已退出时，phase 继续为 running，原路径／云盘名额预留继续有效。

#### 关闭 spawn 与登记身份之间的窗口

新增仅供存储使用的内部 launcher，不引入常驻服务或通用调度器。worker 先启动只能等待的 launcher；launcher 保存 ready，报告自己的 PID、出生身份、nonce。worker 核对后原子保存 armed，再发送带同 nonce 的定长 GO 帧；只有此后才允许执行真正的 Rclone/SSH。

worker 在登记前死亡，管道 EOF 使 launcher 退出，目标尚未被写入；GO 后死亡，恢复者必有已保存身份。部分 GO、记录写入失败或已收到 cancel 都不能启动。Unix 随后 exec 真程序，使用 exec 不变的出生时间；不能把 macOS exec 前后的 pidversion 当成同一个值。GO 用 read_exact，不能用会预读后续 SSH 数据的缓冲器。

#### 让真实写者持有 lease

Unix 将锁放在真实程序会继承的标准流文件句柄上，复用同一个 open-file-description；worker 被 SIGKILL 后，实际写者仍持有 flock。普通复制原本闲置的 stdout 可承载私有 lease；SSH 已有 stderr 日志句柄可承载 lease。不能仅寄希望于外部程序保留任意额外 FD，也不能显式 LOCK_UN 提前解除另一个持有者的锁。

Windows 先把等待 GO 的 launcher 加入 Job，成功后再放行；真实子程序自动属于 Job。这样避免真程序创建后、分配 Job 前 worker 被杀的空窗。Job 分配失败时关闭 gate 并回收 launcher，不回退为无约束执行。存活 lease 采用实际继承文件句柄的共享模式，允许读、拒绝新的写打开；不能拿会随 worker 释放的 LockFileEx 锁当作子进程存活证明。调整日志截断等操作以复用原句柄，避免共享模式与自身另行写打开冲突。

copy、mkdir、路径 probe、archive、controller SSH 和接收端 helper 的 Rclone 一并使用这一小启动原语。真实发行 Rclone/OpenSSH 是否按要求保留标准流必须在三个平台验证；本轮只验证了 Linux 合成子程序的内核锁机制。

#### 恢复、取消和接收端回执

| 观察 | 决策 |
| --- | --- |
| worker 锁仍持有 | 保持运行，持久化 cancel 后由 worker 处理 |
| worker 已死，任一 lease 仍忙且出生身份匹配 | 保持 running/recovering 与全部预留；按已确认身份取消并等待退出 |
| 身份／lease 查询失败 | running/unknown，显示具体原因，不能当成已经停止 |
| 所有本地写者结束，接收端终态也已确认 | 扫描最终日志，再发布 cancelled 或 error/interrupted；无退出码不能推断 complete |

取消先持久化 marker，accepted 只表示请求已记录。正常父进程用 F03 的组退出顺序；恢复者不假装还能 waitpid 已变成孤儿的进程，复用 pidfd、创建时间、macOS audit-token 等现有 primitives，不按裸 PID 强杀。保留现有 TERM 宽限后再升级终止的行为。

本地 SSH 退出不等于接收端已停止。现有 helper 协议增加可选 lifetime_receipt 能力：HELLO 前建立私有 nonce 收据，START 前持久 armed，停止后先保存终态再回应。START 后失联，sender 保留 unknown，通过原账户、当前有效授权查询／取消同一 nonce，绝不重发复制。恢复查询在 jobs mutex 外进行，合并结果前重读当前任务身份。旧 helper 不具备回执能力时，只在 START 前回退现有 SFTP 路径；START 后不能回退。接收端记录待发送方持久确认后才清理，不按 TTL 删除活动／未知任务。

#### 结算和清理使用同一个终结条件

receipt、copying、冲突检查、历史删除、内部正文读取任务清理、云盘最终结算，共用上述终结判断。日志仍增长时只显示已有增量，不能提前把 timed=1 的非零记录冻结；结束后扫描包含最后一段日志，再原子发布终态并使目录／容量缓存失效。正常节点重启不重复启动步骤。

对仍保有日志且能确认已结束的历史中断任务，可按 job 在事务内重算相关 remote/direction 的流量与分钟记录，保留已计字节的下界和 uncertain；不重写全库、不猜测已删除日志。迁移检查只针对旧 running，以及有当前存活证据的 interrupted 项。旧活 worker 沿用原锁自然结束；旧 complete、cancelled、普通失败不重新冻结。仅有一条历史 interrupted 收据、没有正向存活证据时，保持原 error 和 uncertain 计费，不能永久阻断更新。旧 running 但无法确认的任务只保留相关预留并显示未知；系统重启且任务确实早于本次启动时可确认其旧 OS 进程不存在。新任务由 gate/lease 保证，不能追溯承诺无元数据的旧孤儿都能被识别。

**验收：** 在 ready 前、armed 前、GO 后、最后日志与终态之间强杀真实 worker；GO 前无目标写入，GO 后只能是“写者已经停止”或“仍保留预留”。覆盖重复取消、节点重启、helper START 前回退／START 后失联、接收端崩溃、尾部流量结算一次、云盘限额与内部读任务清理。目标是收敛控制范围内的 Rclone/SSH 写者，不声称能控制任意故意关闭标准 FD 并脱离会话的外部程序。

来源：[worker 与子写者](https://github.com/yaelysia/Weviar/blob/713e33359827488e946f7e998fa1dfdbcec59324/terminal-prototype/src/storage/transfer.rs)、[receipt 与资源预留](https://github.com/yaelysia/Weviar/blob/713e33359827488e946f7e998fa1dfdbcec59324/terminal-prototype/src/storage/runtime.rs)、[最终结算](https://github.com/yaelysia/Weviar/blob/713e33359827488e946f7e998fa1dfdbcec59324/terminal-prototype/src/storage/cloud.rs)、[接收端 helper](https://github.com/yaelysia/Weviar/blob/713e33359827488e946f7e998fa1dfdbcec59324/terminal-prototype/src/storage/helper.rs)。

### F02：把“写入管道”与“原生确认”分开

**选定方案：** 延用现有消息 ID、inbox/sent、message.lock 和原生 user echo，增加持久 `inflight` 阶段，不引入外部消息队列。实际 wire 已发送顶层 UUID，CLI 已启用 `--replay-user-messages`；确认条件是同一原生 session、同一 UUID 的完整 user 记录。没有证据证明 CLI 会对重复 UUID 的执行去重。

| 状态 | 落盘内容 | 恢复规则 |
| --- | --- | --- |
| inbox | 原消息及附件引用，尚未开始尝试 | 会话绑定仍匹配时正常领取 |
| inflight / submitted | 原正文、UUID、session、worker generation、尝试前日志位置 | 等待或核对原生记录，不再次写入 |
| inflight / uncertain | 同上，另记确认失败原因 | 保留正文，显示结果未知，不自动重放 |
| sent / confirmed | UUID、session、确认位置、格式版本 | 同 ID 幂等返回已确认，释放 inflight 正文 |
| 旧 sent 只有 ID | 原收据保留 | 标记 legacy_unverified；不能假装已确认，也不能主动重发 |

实施顺序必须是：在锁内保存尝试元数据并把 inbox 原子移到 inflight → 释放锁 → 写 stdin → 观察完整原生 user 回显 → 原子写 confirmed 收据 → 删除 inflight → 推进读取游标。写管道失败可能已写出部分内容，也属于 uncertain。多个副本同时存在时，明确 confirmed 的证据优先；目录名 sent 本身不是确认依据。

重启先从未确认消息最早的日志位置找正向确认，不能直接从当前 EOF 开始，也不能把“日志中没找到”当作未执行证明。日志被截断或不可读时保留未知。未确认输入属于“可能已有原生历史”，不能因此另开原生会话重新执行。普通用户消息、原生旧 inbox 用户消息、GitHub 通知统一经过此流程，原有控制请求仍遵守自己的 generation 规则。

控制侧 awaiting-cli 改为保留原消息和交付状态的 JSON，保存成功再删除 outbox；沿既有 watcher 增加有界批量状态查询，跟进 confirmed/uncertain。内部 follow RPC 协商新版本，旧通道走现有单次源码 RPC；不增加公开 MCP 工具。UI 只增加等待确认／结果未知的状态说明，沿既有原生历史入口核对，重发仍由用户发起新消息。附件在确认前不能被已完成缓存清理。

**升级：** 新 worker 发布交付协议版本。遇到仍运行的旧 worker，新 RPC 在接受新消息前明确返回错误，使控制侧保留 outbox；不能返回一个会被旧 watcher 当作成功的 queued 值。沿现有停止／继续操作在空闲时载入新版，不自动中断正在执行的模型。

**验收：** 用合成 CLI 验证领取前中断、已移入 inflight 但尚未 write、只初始化不读输入、已读但无 echo、echo 已落日志而确认未保存、confirmed 已写但正文未删、同 ID 并发重试、错误 session 的同 UUID、半条 echo、附件及旧数据兼容。证明正文可找回、未知输入没有被自动重发、确认幂等；不声称外部 CLI 已提供 exactly-once 执行保证。

来源：[消息发送与 worker](https://github.com/yaelysia/Weviar/blob/713e33359827488e946f7e998fa1dfdbcec59324/remote_session.py)、[控制侧队列与回显处理](https://github.com/yaelysia/Weviar/blob/713e33359827488e946f7e998fa1dfdbcec59324/workbench.py)。

### F03：先结束进程组，再回收 leader

**选定方案：** Unix 分支用现有 libc 的 `waitid(P_PID, leader, WEXITED | WNOHANG | WNOWAIT)` 观察退出状态，暂不回收 leader。保留原关闭 stdin 后的正常退出窗口；随后结束残留进程组，最后唯一一次 wait 回收 leader。Windows 保持已有 Job 路径。

现有 command-group 的 try_wait 会回收 leader，所以不能在它返回后简单追加 killpg；PID 可能随后复用。需要把共用封装里的 try_wait/wait 收口为“只观察”和“最终回收”两个明确阶段，缓存原退出码，处理 EINTR。若发现 ECHILD，说明已失去对子进程身份的持有权，应报告异常并停止按旧 PID 发送组信号。重复 close/Drop 不重复释放；正常完成、异常退出、取消、超时都清理同一组。

Python 兼容客户端采用相同顺序，不能调用会先 poll/reap 的旧清理函数再补 killpg。Linux/macOS 分别确认等待 API 和退出码行为；现有成熟 command-group 仍负责组启动与发信号，不增加通用 supervisor。

**验收：** leader 先退出但子孙仍运行、子孙忽略 SIGTERM、没有子孙的自然退出、连续观察、取消与自然完成竞态、ECHILD。断言真实子孙停止并保留 leader 退出码。本轮 Linux WNOWAIT 隔离夹具已验证这一顺序，尚不是改后 Rust/macOS 产品验证。worker 自身被 SIGKILL 时不会运行 Drop，不把 F03 冒充此类崩溃的完整解决方案。

来源：[共享进程封装](https://github.com/yaelysia/Weviar/blob/713e33359827488e946f7e998fa1dfdbcec59324/terminal-prototype/src/agent/transport.rs)、[Python 客户端](https://github.com/yaelysia/Weviar/blob/713e33359827488e946f7e998fa1dfdbcec59324/codex_app_server.py)。

### F04：后台凭证与受账户限制的控制台入口

**选定方案：后台普通 HTML/API 迁入进程期 TLS 入口并统一要求 console 凭证；本机、远端浏览器都经过当前账户限定的本机 HTTP 代理。凭证只由节点／代理持有。** MCP session bearer 和 owner 专用操作保留独立入口与原授权。

不采用以下替代：所有请求直接检查目标 TCP 账户，会误伤 Windows 跨会话／WSL 路径；“同账户或 token”仍允许旧客户端裸 SSH -L 把别的本地账户带入；浏览器 fragment/sessionStorage token 会扩大凭证暴露面，并存在同端口被其他进程重新占用后访问同源存储的问题；localhost cookie 又不按端口隔离。

具体施工如下：

1. TLS listener 就绪后，在**经过 owner／权限验证的账户私有运行目录**原子发布 console descriptor，包含实例、端口、证书信任材料和进程期凭证。不能仅因路径叫 state 就认为它私有；Windows 验证 ACL，Unix 验证 owner／权限，不把秘密放在项目共享挂载目录。不复用 GitHub owner token。descriptor 不包含私钥，秘密不进 argv、环境、日志、成员快照、MCP 结果或 claude-open 返回；进程重启轮换。
2. 本机从已验证私有 descriptor 读取；远端每实例做一次固定 owner helper 的 SSH exec/EOF 引导，从目标账户私有记录取 descriptor，并核对账户、目标和连接代次。Windows 可复用已有会验证管道服务端 SID 的 owner-pipe。**不能信任裸 -W HTTP 返回的证书或 pin**，否则假服务可以同时伪造证书和 descriptor。F05b 修复完成后可复用其已认证控制通道；初次信任不依赖未经认证的 HTTP。结果按实例缓存，不是每次 API 新建 SSH。这是内部组件操作，不增加公开 MCP 工具，也不开放 TCP 取 token 的 bootstrap。
3. 代理绑定回环地址，在转发前使用现成 socket_owner 验证浏览器连接属于当前运行账户。校验它自己的 Host/Origin，剥除调用方提供的 `X-Wevia-Console`，再注入正确 console 凭证；`X-Workspace-Token` 仍只做现有 CSRF。改写后台 Host/Origin 前必须已完成前端来源验证；浏览器保持 HTTP Origin，不要求它感知内部 TLS。将 CSP nonce 与 CSRF 值分开，未认证错误／打开指引不能通过响应头的 nonce 泄露 CSRF。
4. 本机上游先核验 TCP 服务账户；远端沿现有 `ssh -T -W 127.0.0.1:<port> peer` 的 stdio/direct-tcpip 形态连接。两者均完成绑定 descriptor 的标准 TLS 服务端认证后，才发送 HTTP 凭证和正文。SSH 登录成功本身不能证明最后一个回环端口的占用者。删除组件路径中未经本机账户限制的 -L 入口，禁止兼容回退到裸转发。复用现有 SSH 参数、主机校验、进程取消及代次设施。
5. 在已有 Hyper 上启用所需 client／流式传输功能，复用成熟 TLS 和 HTTP 连接池，不手写解析器。保持图片、附件、条件 GET、EventSource。原 dashboard 的 HTTP/1.0 同步改为完整 HTTP/1.1 定界：普通／错误响应正确 Content-Length，304 无正文；SSE 明确 Connection: close、close_connection=True，以 EOF 结束且不归还空闲池，由 Hyper 对浏览器正确流式编码。提前拒绝且未消费请求体时关闭连接。连接数量有界，SSE 不占用唯一普通请求通道，不为每次 API 新建 SSH；已发写请求不自动重放。
6. 代理、凭证缓存及上游连接共同绑定目标、账户、pairing/incarnation 和 console 实例。撤权／重入域时停止 accept、关闭 SSE 和正在使用的流、退出 SSH 子进程；不能只删缓存。后台重启后只在确认请求尚未执行时重新取得凭证，不盲目重试未知写入。可在已有的认证组件探测中预取 descriptor，避免正常打开重复 bootstrap；首次完全冷启动仍需记录额外握手成本，不能把连接复用写成零开销。
7. `claude-open` 本机和远端只返回代理 URL。console endpoint 与 owner base 分开表示，不能让同一个 Component.url 同时隐式迁移 owner/MCP。同步修改 Rust Peers::component_bound／components health、Python workbench_node.component、wevia_capabilities.component_json 的 GET／二进制读取、wevia_claude probe、dashboard start/health、项目打开及固定链接。后台旧 HTTP 端口只保留明确控制路由；其它请求拒绝或给无数据／无 CSRF 的打开指引，不反向 fallback 到新 TLS 后台。旧控制台客户端需要升级，不在 403 后恢复匿名模式。

**TLS 落点：** 使用 rcgen 生成每实例独立的私有信任根及服务证书，Python 标准 ssl 提供后台 TLS，代理用 Rustls 的正常链／SAN／握手签名验证，并在发 HTTP 前核对指定叶证书。0-RTT 关闭，不使用 accept-all verifier、全局系统根或自动接受新 pin。私钥不出后台用途的受控启动通道；load_cert_chain 所需临时文件位于验证过的私有目录，载入后删除。Rustls 已在锁文件中，但 rcgen 和 Tokio/Hyper TLS 适配需要明确补充依赖与锁文件、保留许可，不称全部现成。统一原生生成入口覆盖直接 Python 启动、Rust 节点启动及 WSL 启动，避免新增 Python 加密包／外部 OpenSSL 安装要求。TLS 握手在有超时及并发上限的连接处理阶段进行，不能阻塞主 accept 循环。

| 服务入口 | 修复后职责 |
| --- | --- |
| 新回环临时 TLS 端口 | 普通控制台 HTML/API、认证 health |
| 节点模式原 18776 HTTP | 仅 `/mcp/<route>`、`/api/github-owner`、`/api/project-owner`；各自原授权，owner 客户端仍先 connect_owned |
| Windows 原 18765 | 账户限制的独立协作台浏览器代理 |
| 旧 WSL 18767／18866 | 原 MCP／反向转发 bearer 路径 |

**旧 Windows→WSL 入口：** 使用同一个 Windows 原生代理。通过既有 Distribution/LinuxUser 配置运行受控 wsl.exe；从已有私有 Unix RPC 经 stdio 取得 descriptor，后续 stdio helper 先核验 WSL 内服务账户再转发字节，HTTP/TLS 由同一代理处理。Windows 端保留 18765；WSL 后台绑定 `127.0.0.1:0` 并仅在私有 IPC 公布端口。dashboard start/health 和 workbench-service.ps1 的启停同步管理代理及后台。随包携带并定位已编译代理，证书可由该 Windows 原生工具生成后经私有 stdio 交给 WSL；不要求额外运行时，也不依赖 WSL 转发进程的 UID 恰好相同。

**验收：** 同账户本机、其他本机账户、三平台远端、Windows 跨会话、旧 WSL、有效／失效 MCP bearer、owner 路由、后台重启、撤权中断 SSE、图片、304、断线写入不重放。增加后台／节点端口被非属主进程接管、假 descriptor／假证书、TLS 不完成、证书／实例轮换的合成检查，证明认证前不发 token 或正文。测冷／热打开和连续 API 的 SSH／TLS 握手次数，热请求不重新建链。Windows exec 持续 stdin 问题不直接等于 -W 缺陷，但这条实际组合仍需平台夹具验证。

来源：[dashboard 授权与入口](https://github.com/yaelysia/Weviar/blob/713e33359827488e946f7e998fa1dfdbcec59324/dashboard.py)、[现有组件 -L 转发](https://github.com/yaelysia/Weviar/blob/713e33359827488e946f7e998fa1dfdbcec59324/terminal-prototype/src/node/peers/ssh.rs#L324)、[已有 -W 控制通道](https://github.com/yaelysia/Weviar/blob/713e33359827488e946f7e998fa1dfdbcec59324/terminal-prototype/src/peer_control.rs#L239)、[账户核验](https://github.com/yaelysia/Weviar/blob/713e33359827488e946f7e998fa1dfdbcec59324/wevia_loopback.py)。

新增组件依据：[rcgen 官方用途及许可](https://github.com/rustls/rcgen)。证书只用于进程实例认证，不建立用户登录系统或对外证书管理服务。

### F05：终端客户端先认证、后发 token

在 `terminal_client::request_until` 完成 TCP connect 后、首个 write_frame 前，调用已有回环对端账户核验。将 local_http 中的核验小段提取为共享函数，传入当前连接与剩余截止时间；不重新实现平台用户认证，也不更换终端协议。

ping、process-start、attach 等路径统一经过此步骤。私有 server.info 只定位服务，不证明重占端口的新监听者可信。对账户不可核实或不匹配的连接，在发送 token、命令、环境或正文之前失败。等待 accepted socket 出现的短暂重试计入原请求 deadline；不延长成无限等待，不重放已经写出的请求。

**验收：** 旧 locator 指向非属主监听者时接收字节数为 0；同账户现有 v1 服务正常；服务器重启、失效端口、未及时 accept、总 deadline 正常。真实跨账户平台用例与拒绝发送的可注入单元夹具分别记录，不把后者说成前者。

来源：[request_until](https://github.com/yaelysia/Weviar/blob/713e33359827488e946f7e998fa1dfdbcec59324/terminal-prototype/src/terminal_client.rs#L113)、[现有 local_http 认证](https://github.com/yaelysia/Weviar/blob/713e33359827488e946f7e998fa1dfdbcec59324/terminal-prototype/src/capabilities/local_http.rs#L20)。

### F05b：复核补出的非 Windows 管理服务端认证缺口

**静态确认成立。** 当前 Channel 直接 ssh -W 到目标 node 回环端口，请求仅有普通 HTTP／X-Wevia-* 头，read_reply 只检查 HTTP/JSON；返回的 endpoint/account 可以被占位服务伪造。服务端 owned 检查的是连接发起方，不认证客户端正在连接的服务器。与 F05 类似，服务退出而另一账户接管端口时，可能接收到管理正文并伪造结果。本轮未做真实跨账户占位实验。

**选定修复：** 非 Windows 的持久控制 Channel 改为同一 SSH 连接 exec 固定的 owner relay。relay 先 connect，再用 `socket_owner(peer_addr, local_addr)` 验证这条实际连接的服务端账户；通过前不转发任何 HTTP 字节，之后持有同一 socket 做 stdio 双向桥接，不能验证后重新连接。复用现有短暂 accepted-socket 等待、SSH 主机认证、私有安装定位和进程取消。HTTP parser、keep-alive、总 deadline、只读重试与写入不重放规则保持原样，不增加每请求 SSH 建链。

必须一并收口 `node/manage/mod.rs` 在 403／无 control_version 后的裸 curl POST 回退，以及 peers/ssh 的 directory POST 兼容回退。否则主通道修好仍可绕行。公开 info 可作为未验证发现提示，不能据此信任可执行路径、证书或向未认证服务发送业务正文。helper 命令从账户私有固定安装位置确定，不拼接未认证节点报告的程序路径。

transport mode 显式按**远端**平台／能力选择，不能用控制端 cfg(windows) 判断；旧 probe 的裸 -W 连接不得直接升级复用为安全管理通道。Windows 当前 owner-pipe 在写入前已有服务端 SID 核验，保留。旧目标缺少安全 relay 时明确要求升级，不静默退回裸 HTTP，也不重放可能已经发出的写操作。

**验收：** 假服务收到业务字节数为 0；合法同账户服务正常；检查 socket_owner 参数方向；验证持久热请求不重新 SSH；403 和旧版本回退不能绕过；远端平台与控制端平台不同仍选对路径。此项与 F05 共用认证 primitives，但独立验证 SSH／兼容调用链。

来源：[Channel、普通 HTTP 请求与响应解析](https://github.com/yaelysia/Weviar/blob/713e33359827488e946f7e998fa1dfdbcec59324/terminal-prototype/src/peer_control.rs)、[非 pipe 管理及 curl 回退](https://github.com/yaelysia/Weviar/blob/713e33359827488e946f7e998fa1dfdbcec59324/terminal-prototype/src/node/peers/ssh.rs)、[管理兼容回退](https://github.com/yaelysia/Weviar/blob/713e33359827488e946f7e998fa1dfdbcec59324/terminal-prototype/src/node/manage/mod.rs)。

## 3. 状态恢复、同步和界面

### F06：及时记录原生线程，收敛已停止任务

把获得 thread ID 的回调从仅项目任务扩展到所有非 ephemeral owned 任务，先完成 UUID／账户／原工作区／项目代次校验，再及时写 codex_session_id。普通任务不能向项目绑定文件写 null；只有项目绑定存在才更新 project.json。新建／分叉线程同时取得既有线程 runner.lock，避免 ID 提前可见后另一轮并发使用；resume 已持有的锁不重复取得。

死 worker 对账覆盖所有 owned working 记录。取得 runner.lock 后重读记录；只有仍为 working 且进程服务**明确返回布尔 false**，才写 failed。缺字段、错误类型、服务错误、锁忙或 worker_key 不明都不能解释为已经停止。保留原 request_id 收据，不自动重新派单。

不新增 failed/cancelled 按 task_id 自动续接，不用启发式脚本改写全部旧日志。旧线程 ID 可经事件日志与既有 thread_id 入口恢复。验收区分 provider 退出与真正杀死 worker，并覆盖 submit 占位锁、活动线程锁、进程服务异常以及普通／项目／ephemeral 三类任务。

来源：[worker 的线程与状态发布](https://github.com/yaelysia/Weviar/blob/713e33359827488e946f7e998fa1dfdbcec59324/terminal-prototype/src/agent/worker.rs)、[owned 恢复](https://github.com/yaelysia/Weviar/blob/713e33359827488e946f7e998fa1dfdbcec59324/terminal-prototype/src/agent/owned.rs#L42)。

### F07：分开认证时限、项目传输与成员调度

保留 30 秒认证／建链截止。双方身份和项目摘要完成认证后，项目读写改用进度／空闲时限，与服务端当前 15 秒阻塞读写超时一致。使用小型 Read/Write 包装更新阻塞 I/O 的进度；watchdog 只终止实际停滞的传输，不把 CPU 校验或持续有进展的传输误判为超过总时长。始终保留成员有效性 watcher，撤权立即结束传输。

不能只解除 timer：当前 tick_mesh 用一个全局 busy 串行调度，长时间但有进展的项目传输会占住其它成员工作。因此将已验证的名册处理与后台项目传输分开。新增出站项目任务最多两个、同一有效成员身份最多一个；入站沿用现有独立的两任务／每成员一任务上限，不能让双向共用一把排他槽而形成双方都预占出站、都拒绝入站的对称失败。不建立通用任务系统。

出站 permit 要在发送 Request.projects offer 前非阻塞预留，取不到就不 offer，名册照常完成；不能等对端已同意并开始等表后再排队。将 Flight、permit、catalog、撤权 watcher 与身份／修订完整移交后台任务后，才释放成员 busy。完成回调核对同一任务 token、双方 enrollment 和修订，旧回调不能清除新项目变更的 dirty 状态。

内部结果分为成员授权结果与项目交换结果。单独记录项目 pending／in-flight／applied／error、最近错误和重试时间，不把成员 applied=true 解释为项目已同步。对端 `reply.projects=None` 可能是旧版本、暂忙或快照失败；只能标记尚未确认项目交换，保留成员成功，不能显示项目同步成功。项目退避独立于成员／退役投递；编辑仍遵守已有重试排序与身份失效规则。

保留当前表交换、签名摘要、tombstone 合并和完整校验后 incorporate，不引入可恢复分片协议。返回方向失败时保留已发生的单向合并，重试仍幂等。

将可提前准备的本地快照移到握手计时之外。15 秒仍是协议的无字节进展界限：一端长时间做 digest/incorporate 时，另一端可能正在等待首字节。此次修复消除固定 30 秒总时长误杀，不能声称任意长 CPU 停顿也不会超时。若实际基准证实该段超过空闲窗口，再定点优化该处理段；目前不为未实测的边界引入新的心跳／分片协议。

**验收：** 持续有数据但总耗时超过原 30 秒的交换完成；无进展传输退出并显示错误；客户端表已合并、返回中断后最终收敛；旧 peer／满槽不报假成功；大表传输期间另一成员的撤权继续调度且旧流关闭。用注入的短时钟／受控分块夹具验证截止，不给普通 CI 增加分钟级固定等待。

来源：[Flight 与 sync_projects](https://github.com/yaelysia/Weviar/blob/713e33359827488e946f7e998fa1dfdbcec59324/terminal-prototype/src/node/mesh_gateway/client.rs)、[服务端顺序与项目槽](https://github.com/yaelysia/Weviar/blob/713e33359827488e946f7e998fa1dfdbcec59324/terminal-prototype/src/node/mesh_gateway.rs)、[全局 busy 调度](https://github.com/yaelysia/Weviar/blob/713e33359827488e946f7e998fa1dfdbcec59324/terminal-prototype/src/node/service/membership.rs#L464)。

### F08：统一请求体上限与完整帧预算

把管理 JSON body 的 4 MiB 限制集中成共享常量，Windows v2 中继允许 body 加明确的 HTTP headers 预算。保留当前 Hyper 头大小所在范围，采用显式 512 KiB 头缓冲上限，完整中继帧最多为 4 MiB + 512 KiB；实际后端仍独立检查 body 的 Content-Length 和真实字节数，不因扩大整帧预算就放宽 JSON body。

本地请求构造／转发前使用相同限制，按 UTF-8／序列化后的字节计数。修正文档中“管理 body 只有 8 KiB”的过时注释。无需更改 owner-pipe.v2 协议、DACL、目标账户验证，也不把大请求分成可自动重放的多次写入。

**验收：** 约 1.5 MiB 的合法项目派单、接近 body 上限、超限一个字节、Unicode 与 JSON 转义、完整头预算。本机／Linux／Windows v2 对相同载荷一致；超限在进入业务操作前失败。

来源：[HTTP 4 MiB 限制](https://github.com/yaelysia/Weviar/blob/713e33359827488e946f7e998fa1dfdbcec59324/terminal-prototype/src/node/http.rs#L37)、[旧 1 MiB 中继帧限制](https://github.com/yaelysia/Weviar/blob/713e33359827488e946f7e998fa1dfdbcec59324/terminal-prototype/src/node/owner_pipe.rs#L110)。

### F09、F10、F11：界面异步与远端详情

这三项均采用局部修改，保持后端接口不变。

| 项目 | 具体改法 | 必须保留的行为 |
| --- | --- | --- |
| F09 分叉迟到响应 | `openSessionForm` 保存 project、sessionViewVersion、表单对象身份和 busy。提交使用捕获的 project；成功、catch、finally 都核对同一上下文。合法成功先检查，再关弹窗和选择会话。 | A→B→A、同项目关闭后重开仍能拒绝旧响应；旧 finally 不能启用新请求按钮。后台已经创建的 fork 不因丢弃 UI 回写而再创建一次。rename 正常刷新。 |
| F10 重复续页 | `openToolDetails/openTaskOutput` 各自串行 read；同步设置 reading，保存 startOffset，成功后才追加并推进游标。catch/finally 受视图版本保护。 | 首屏与后续失败都能重试原 offset；不能用永久 offset 去重集合，因为 EOF 后新输出仍需从同一 offset 读取。关闭后旧错误不污染新弹窗。 |
| F11 远端云盘空详情 | 将 `nodes.js::updateCloudDetails` 改为显式 `(root, cloud)`。主视图传自己的根；management 创建 cloudDetail 后明确调用填充，再挂入管理页。删除过时的本地编辑器清理代码。 | 两个视图不互改全局 cloudSelected/cloudData；保留按根节点的 WeakMap、折叠和滚动位置；管理保存仍走绑定远端目标的 cloud-policy。 |

候选 VM 已通过分叉 8 组、分页 8 组和云盘渲染／隔离 7 项断言。正式实现将这些断言并入现有界面测试；若只改变以上逻辑，无需重做无关全站 E2E。真实浏览器的 dialog/Escape 顺序在实际修改这些事件处理时针对性验证。

来源：[会话表单与输出分页](https://github.com/yaelysia/Weviar/blob/713e33359827488e946f7e998fa1dfdbcec59324/session-ui.js)、[明细填充函数](https://github.com/yaelysia/Weviar/blob/713e33359827488e946f7e998fa1dfdbcec59324/nodes.js)、[远端管理调用点](https://github.com/yaelysia/Weviar/blob/713e33359827488e946f7e998fa1dfdbcec59324/management.js)。

## 4. 性能修复

### F12：把 uncertain 查询改为当期索引驱动

保留原 timed=0 月份统计，以及 day/month/history 全部口径。只将 timed=1 的全历史相关 EXISTS 拆成两条：窗口内 job 由现有分钟索引选出并去重，再按完整主键关联；零字节、当月且完全没有分钟记录的兼容支由现有月份索引驱动。

```sql
-- 参数：remote, direction, min(day_start, month_start), last_minute
SELECT COALESCE(SUM(t.uncertain), 0)
FROM (
    SELECT DISTINCT job FROM traffic_minutes
    WHERE remote=?1 AND direction=?2 AND minute BETWEEN ?3 AND ?4
) AS b
CROSS JOIN traffic AS t
WHERE t.job=b.job AND t.remote=?1 AND t.direction=?2 AND t.timed=1;

-- 参数：remote, direction, logical_month
SELECT COALESCE(SUM(t.uncertain), 0)
FROM traffic AS t
WHERE t.month=?3 AND t.remote=?1 AND t.direction=?2
  AND t.timed=1 AND t.bytes=0
  AND NOT EXISTS (
      SELECT 1 FROM traffic_minutes AS b
      WHERE b.job=t.job AND b.remote=t.remote AND b.direction=t.direction
  );
```

两支 timed=1 数据互斥，不重复计数；“完全没有分钟”不能改成“当前窗口没有分钟”。相同 job 在不同 remote/direction 下保持独立。CROSS JOIN 防止计划重新以全历史 traffic 为外表。Rust/Python 使用相同语义，Rust 复用 prepare_cached；无需改表或添加索引。

本轮用项目依赖自带 SQLite 3.50.2 源码及对应构建宏，验证 640 行／84 组结果相等；新查询计划使用分钟索引／月份索引，消除了旧外层 SCAN t。实施时仍需由实际 rusqlite helper 执行同一 fixture，并比较完整 summary。窗口本身大时仍有必要的扫描和 DISTINCT 成本，不设“万倍”硬门槛。

来源：[Rust usage](https://github.com/yaelysia/Weviar/blob/713e33359827488e946f7e998fa1dfdbcec59324/terminal-prototype/src/storage/cloud.rs#L537)、[Python 统计](https://github.com/yaelysia/Weviar/blob/713e33359827488e946f7e998fa1dfdbcec59324/wevia_cloud.py#L345)。

### F13：有界、可失效的大目录磁盘索引

**选定方案：小目录保留内存 Index；超过预算后复用项目已有 SQLite，构建一次不可变条目库和有界排序视图。** 这比仅缓存原始 JSON 更有效，后者仍会每页解析整表。也不通过把 64 MiB 改大来掩盖问题。

`Snapshot.loaded` 增加 Memory/Disk 两种后端。内存构建失败时 rewind 本次已有 listing File，流式导入私有 entries DB，不重新枚举后端。条目保存原输入 seq、目录标记、名字、原实现生成的折叠／扩展名／时间 key、大小、object ID 和歧义标记。字符串采用 BINARY，不用 SQLite NOCASE 替换现有 Unicode 规则；查询保持字面 contains，不改为 LIKE。非法时间、缺时间和重复名称仍按原实现处理。

每个 `(query, column, descending)` 视图先在独立候选 DB 中逐条插入带完整排序主键的 WITHOUT ROWID B-tree，目录优先且 seq 为最终稳定次序；再按主键顺序生成 `positions(pos, seq)`，删除临时排序键并回收页。这样不依赖无法计入预算的外部排序临时文件。候选完成后才发布，已发布 entries／旧视图不参与该事务。

分页复用现有 cursor 边界比较、consumed 和 render。通过位置表二分定位，查询最多 PAGE+1 行，再按 seq 主键读取对应条目；总数和 matched 在构建时保存。兼容旧两元素 cursor、缺 ID cursor、重复 name/ID 和尺寸边界，不新增分页协议。热页工作量为 O(log N + PAGE)，而非每页 O(N)。

**预算：** 保持原 64 MiB 共享保留缓存预算，磁盘后端页缓存／元数据纳入其中。初始设计为每 DiskIndex 预留 8 MiB 内存 envelope、每快照 128 MiB／全局 256 MiB 的磁盘额度、最多两份已完成视图；这是实施基准前的初始配置，不把未测的数据库峰值当成已经满足。统计必须包括 entries、旧视图、正在构建的候选及仍被 reader 持有的文件，不能每个文件各自拿满一个快照额度。

可删除的候选缓存使用 max_page_count 限制获准页数、mmap 关闭、小页缓存，journal/synchronous 可关闭；这项设置绝不能用于业务账本。候选失败直接删除，不依赖无 journal 的回滚来保护已发布数据。超预算／无权限／磁盘满时，沿用本次原始 File 或已建 entries 的流式分页能力，不能返回半个目录或缩短结果；记录同 key 的短期失败，避免下一页又重复建一个必然失败的 DB。

保留当前 10 秒 TTL、refresh、源／路径／配置／账户／连接代次的 cache key，以及复制、撤权、关闭节点触发的失效。并发冷读继续由单目录锁合并，构建期间不持全局缓存锁；发布前重新核对身份和配置。连接／视图关闭后才删除文件，覆盖 Windows 文件句柄语义；仍被读取的快照继续计费。缓存不跨节点重启复用。

Python 包装复用现有 opaque Index/View 和 view/page/drop 接口，内部采用后端 enum。当前 Reserve callback 只能追加额度，最小扩展是在 memory-open 失败并完成退款后，调用可选 disk-open 返回同一 handle；不能带着失败内存预留再计一遍。旧动态库缺符号时保持原流式路径，不让整个模块导入失败。无原生库的纯 Python 环境另用标准 sqlite3 实现同一磁盘后端，复用原 Entry／排序键构造；作为此项的第二个有界提交验收，不能把仅原生路径获益描述成全部环境已优化。

**验收：** 原 30 万项 fixture 在同一未过期快照内连续 100 页逐项等价，完整后端枚举仅一次（RC 超限回退最多一次 RC+一次 CLI），全量解析不随页数增加；四种排序、双向、过滤、Unicode、重复项和旧 cursor 一致。测构建峰值文件量、实际 RSS、热页 p50/p95、枚举／解析次数；有界预算不等于进程 RSS 硬上限。强制满盘、并发失效、撤权、读者仍占文件时不能泄漏额度或展示错误来源。原 61 倍是扩容内存实验，不是这份磁盘方案已达到的倍率。

来源：[缓存与分页](https://github.com/yaelysia/Weviar/blob/713e33359827488e946f7e998fa1dfdbcec59324/terminal-prototype/src/storage/browse.rs)、[现有比较与游标](https://github.com/yaelysia/Weviar/blob/713e33359827488e946f7e998fa1dfdbcec59324/terminal-prototype/src/storage/listing.rs)、[RC 与 CLI 列举](https://github.com/yaelysia/Weviar/blob/713e33359827488e946f7e998fa1dfdbcec59324/terminal-prototype/src/storage/rclone.rs)。

### F14：复用现成 read_scope

仅在 reconcile_connections 一轮路由／状态遍历外建立 read_scope，离开作用域后再启动恢复线程和连接。读快照不进入全局，也不传入下一轮；写者继续取独立副本，update_state 仍在锁内读取最新 state。下一轮能发现路由新增／删除。

验收整表 deepcopy 次数从随 N 次变为常数次、下一轮新数据可见、同轮状态写入不互相覆盖即可。原 1,600 路由实验约 77 倍针对这一轮循环，不套用到整体程序。

来源：[reconcile_connections](https://github.com/yaelysia/Weviar/blob/713e33359827488e946f7e998fa1dfdbcec59324/workbench.py#L897)、[已有路由读取作用域](https://github.com/yaelysia/Weviar/blob/713e33359827488e946f7e998fa1dfdbcec59324/sessions.py#L11)。

### F15：Git 批量枚举加精确回退

先保留全部现有目标前缀检查。空集合直接返回，单目标保持原 symbolic-ref；多目标用一次 for-each-ref，输出 refname 与 symref，枚举已有允许前缀而非把大量 refs 塞入 Windows 命令行。

对已枚举目标，symref 非空则拒绝；没有枚举到的目标继续用原 symbolic-ref --quiet 补查，防止漏掉悬空符号引用。重复目标只检查一次。批量命令异常不能当作空表放行。不解析 .git 内部文件，不依赖新 Git 才有的批量 symref 命令，保留原 Git 事务和同步前复核。

若 M 个目标未枚举，最多 1+M 次进程；全新 N 个目标可能 N+1 次，且批量扫描成本还取决于仓库 refs 总量。因此 217 倍仍只是扫描成本对照。以既有引用较多的同步场景衡量收益，第一次导入不作倍率承诺。

本轮当前 Git 的八类语义夹具通过，明确复现了悬空 symref 被批量枚举省略。实施时加入现有 Git 2.34 job，并验证 packed refs、annotated tags、linked worktree、混合前缀和 underlying branch 未被移动。

来源：[check_import_refs](https://github.com/yaelysia/Weviar/blob/713e33359827488e946f7e998fa1dfdbcec59324/git_history.py#L173)。

### F16：跨块碎片只拼接一次

保留从初始 EOF 反向读取 64 KiB 块的方式。每块只 split 一次，把未完成行的碎片放入列表；遇到该行起点后逆序 join 一次，再做 JSON 解析。收集足够有效记录后返回，不整文件读入、不新增截断。

保持空行／坏行处理、有效末行无换行、UTF-8 跨块和只读开始时 EOF 之前内容的行为。时间按实际扫描字节增长；仍需要容纳单条大 JSON，不能称为常数内存。沿已有 18 组等价数据，加跨 64 KiB、尾部半 JSON、并发追加的针对性用例。

来源：[messages](https://github.com/yaelysia/Weviar/blob/713e33359827488e946f7e998fa1dfdbcec59324/workbench.py#L260)。

### F17：线性识别参考定义，保留渲染语义

只替换引用定义是否可能存在的预扫描谓词，完整渲染继续由 vendored markdown-it 处理。记住上个 LF 或右方括号之后最早的左方括号；遇到合法 `]:` 即返回 true，每个 UTF-16 code unit 最多访问一次。

```js
function hasReferenceDefinition(text) {
  let open = -1;
  for (let i = 0; i < text.length; i++) {
    const c = text[i];
    if (c === '\n') open = -1;
    else if (c === '[') {
      if (open < 0) open = i;
    } else if (c === ']') {
      if (open >= 0 && i - open > 1 && text[i + 1] === ':') return true;
      open = -1;
    }
  }
  return false;
}
```

不能把孤立 CR、U+2028/U+2029 当成 LF，也不能先按 code point 规范化。保留非前缀编辑 reset、已有 env.references 时完整重解析、尾块新增引用使早期块更新的全部逻辑。仅增加 includes(']:') 不能消除跨行反例。

本轮 299,606 个新旧谓词样本、837 个实际解析帧等价，包含 Unicode、孤立 surrogate、CR/CRLF、未完成引用、重复定义和非前缀编辑。正式回归保留少量代表样本和增长率检查，不使用依赖机器速度的严格毫秒门槛。本项只消除已发现的二次预扫描，不把整个 Markdown 渲染改写，也不声称全部流式渲染已经线性。

来源：[实际预扫描与重解析](https://github.com/yaelysia/Weviar/blob/713e33359827488e946f7e998fa1dfdbcec59324/streaming-markdown.js)。

### F18：持久轻量列表摘要

**选定方案：每任务增加派生 list-summary.json，status.json 始终是权威。** 远端列表每次启动短命 terminal-rpc，仅加进程内缓存无法覆盖这条实际路径。

摘要保存格式版本、状态文件身份戳，以及原 list 允许返回的字段，排除 result/worker_key。复用现有 StatusStamp/FileStamp 的文件身份、变更时间与长度；Windows 文件身份使用稳定字符串格式。不能把任务目录的 mtime/ctime/size 放进摘要有效性戳，否则写摘要自己就会让缓存失效。目录的账户、类型、权限仍按原规则核验，不能缓存授权结论。

写入先原子发布 status，再尽力生成摘要。生成摘要须读取真实 status，并在前后验证同一文件戳，不能将旧内存 Value 配上新文件的 stamp。摘要原子替换失败不改变任务完成结果。无需双文件事务：status 更新但摘要未更新，或旧摘要晚到，下次戳比较会触发重建。

list 仍枚举目录以发现新增／删除，核对状态戳后复用终态摘要。working 项读取真实状态、继续死 worker 对账；cancel 标记实时检查。摘要缺失、损坏、旧格式或失配时回读原 status 并懒重建；不可写时原查询仍能完成。保持排序、total、游标、字段和分页集合。

**验收：** 两个独立调用进程中，第二次 limit=1 不再读取所有未变化终态的 result；摘要发布本身不导致失效；新建／删除／原子换文件／同长同 mtime 不同文件身份可察觉；活动转完成、损坏摘要、磁盘写满和发布中断不丢任务。减少的是正文 I/O 和 JSON 构造，元数据扫描与排序仍是 O(N)。本轮不报告未测倍率。

来源：[普通 list 与已有文件戳](https://github.com/yaelysia/Weviar/blob/713e33359827488e946f7e998fa1dfdbcec59324/terminal-prototype/src/agent/owned.rs#L399)、[远端短命 RPC](https://github.com/yaelysia/Weviar/blob/713e33359827488e946f7e998fa1dfdbcec59324/terminal-prototype/src/node/peers/ssh.rs#L57)。

## 5. 旧入口与迁移

### K01：先补旧 PowerShell 服务的账户检查

保留旧启动入口。在 workbench-node.ps1 的 HTTP 分派前，按 RemoteEndPoint/LocalEndPoint 的真实 TCP 四元组查发起端 PID，持有进程句柄后复核四元组，再比较 TokenUser SID 与当前账户。复用现有 Windows 实现的算法与 API，可用随包原生接口或一次加载的窄 P/Invoke helper；不能每个请求另起进程查询，也不能因缺可选 DLL 就跳过验证。

HttpListener 服务端 socket 可能属于 HTTP.sys；这里查的是**客户端发起端**，不能把 PID 4 当成访问者。身份查询失败拒绝访问，原 Host、Origin、CSRF、body 限制继续保留。bare MCP 同样受账户限制；有独立 bearer 的路径保持对应契约。

Windows 目标平台验证同 SID 浏览器／CLI、不同 SID、四元组复核、查询失败与现有业务动作。此项不等待 K02 才能使用安全入口，也不删除仍有调用者的 PS 模式。

来源：[旧 listener](https://github.com/yaelysia/Weviar/blob/713e33359827488e946f7e998fa1dfdbcec59324/workbench-node.ps1#L610)、[已有 Windows 账户实现](https://github.com/yaelysia/Weviar/blob/713e33359827488e946f7e998fa1dfdbcec59324/terminal-prototype/src/system/windows.rs#L313)。

### K02：一次迁入原生更新流程

做一次 PS→Rust 的运行时适配，不长期维护第二套原生更新器。旧包要求根 PS 文件，新包是根 launcher 加 app/；只放宽解压检查仍不能正确启动。旧 nodes.pid／PS 命令行识别与新 node.pid／state_id／停止标记也不同，不能把旧 PID 交给 Rust updater 冒充同一协议。

实施为以下一个闭合事务：

1. 延用原下载、版本、摘要、操作锁和包路径检查，识别旧 PS 包与当前 Rust 分发；明确 distribution root、app root、launcher 和运行时。
2. 由旧更新器验证并停止自己持有的旧 PS 进程。候选用完整分发中的 `Wevia.exe serve --state <原状态目录>` 启动，保留 Workbench/Agent 等实际选项，不能只拿裸 target 二进制或默认改用候选槽内的 state。
3. 核验候选的真实子进程、version、原 endpoint 和 canonical state_id。成功后原子提交既有 updates/current.json；失败只结束本次候选，保留旧指针并恢复旧 PS 服务。
4. PS Start/Stop/InstallAgent 此后委托当前原生 launcher，Start 为既有调用者保留 `{url: ...}` JSON（原生 start 的 URL 文本要由 wrapper 转换）。映射 SshPort、Agent、Workbench 和显式 state。以后版本由现有 Rust updater 更新，PS 只负责定位和兼容入口。

不停止独立 WSL dashboard、tmux、持久终端，也不新建另一份版本台账。包测试验证真实候选成功／失败回滚、状态和 endpoint 保留、含空格及中文路径、错误 PID/health/state_id、旧调用 JSON 和下一次进入原生 updater。仅在停旧服务前提示“不支持”可以是过渡错误处理，不能算 K02 已修复；本方案计划完成迁移适配。

来源：[旧解包与启动规则](https://github.com/yaelysia/Weviar/blob/713e33359827488e946f7e998fa1dfdbcec59324/wevia-update.ps1)、[当前发行包](https://github.com/yaelysia/Weviar/blob/713e33359827488e946f7e998fa1dfdbcec59324/tools/build-node-release.py)、[原生更新器](https://github.com/yaelysia/Weviar/blob/713e33359827488e946f7e998fa1dfdbcec59324/terminal-prototype/src/node/update.rs)。

### K03：旧 Unix RPC 在发载荷前验证路径与服务端

把现有 start 的私有父目录／socket 检查抽成 request 也会调用的辅助函数：lstat 验证真实目录、账户、0700，以及 socket 类型／账户，拒绝符号链接。连接后使用 Linux SO_PEERCRED 或 macOS getpeereid 等现有 OS 接口确认对端 UID，之后才 sendall；不重新连接。缺失／未启动仍可走既有 pre-send fallback，权限／身份不符明确失败，已发送结果不明不回退重放。

正常已有 0700 父目录本就防止其他普通账户预置；重点修“父目录尚未建立、旧独立 worker/CLI 先发请求”的缺口。原生节点默认 dispatch 不因这项增加 Unix RPC 依赖。F04 需要的 descriptor 私有操作与项目 RPC eligible 列表分开，不能为了取 descriptor 放宽任意项目 RPC 权限。

验收未创建父目录、错误 owner、symlink、假 socket、正确同账户服务以及发出后的未知结果；账户不匹配前业务字节数为零。跨 UID 端到端与可注入的身份失败分支分别记录。

来源：[local_rpc 客户端和服务端](https://github.com/yaelysia/Weviar/blob/713e33359827488e946f7e998fa1dfdbcec59324/local_rpc.py)。

## 6. 需要测量后决定的连接优化

### O01：Windows 管理连接复用

现路径每请求 SSH exec，owner-pipe 已省掉大部分 PowerShell 冷启动，但 SSH/Pigeons/Iroh 建链可能继续主导。先在现有调用处记录总耗时、进程启动、路由／SSH 就绪、远端中继、节点执行与回传；同账户同目标比较第一次冷请求、已有连接热请求、并发监控和断线恢复。记录 p50/p95 与每请求建链次数，不把远端时钟直接相减当网络延迟。

Windows exec 的持续 stdin 已有实际限制，所以不把它改成长开的 EOF-less 管道。若建链确实占主导，再比较成熟复用形态；F04 的受认证 TLS/stdio 与连接池可提供复用组件，但不能因此自动绕过当前 owner-pipe 的 SID、目标账户和成员代次检查。非 Windows 已有池由 F05b 保留并加固，不重复造池。

此项没有真实设备数据，不承诺倍率、不作为其它修复的发布前置，也不在这一轮方案工作中接入实际设备。

来源：[当前 Windows 分支](https://github.com/yaelysia/Weviar/blob/713e33359827488e946f7e998fa1dfdbcec59324/terminal-prototype/src/node/peers/ssh.rs#L113)、[Issue #6 的 stdin/EOF 约束](https://github.com/yaelysia/Weviar/issues/6)。

### O02：一次预检内批量 REALPATH

选定最小候选：新增 resolve_many，把**本次**同 endpoint、同 connection、同账户／SSH 参数和 trust stamp 的 source/target 放在一次 SFTP 会话里。两个初始 REALPATH 使用不同 request ID，先发后收，避免把原本并行的两条预检改成两轮串行 RTT。不存在目标时仍只解析已有父目录并拼接原名称；每路径独立返回 Verified/Unverified。

不同 peer 保持原有两条并行连接；不建常驻 SFTP 池、不缓存 canonical path。整个 batch 仍共享原 5 秒预检截止。异常 ID、超长帧、错误版本、超时关闭同一 ChildGroup；预检后仍由 host.authorize_copy 复核当前连接代次。下次复制必须重新查询，不能把旧路径证明用作授权。

可先验证的结构收益是同 peer 建链数 2→1，真实延迟需要实测，因为旧两次查询本来就是并行。用合成 SFTP 乱序回复、单路径失败、父目录查询和两次复制之间更换 symlink 验证语义，再据真实网络耗时决定是否进入优化提交。

来源：[预检身份计算](https://github.com/yaelysia/Weviar/blob/713e33359827488e946f7e998fa1dfdbcec59324/terminal-prototype/src/storage/copy.rs#L624)、[SFTP 查询](https://github.com/yaelysia/Weviar/blob/713e33359827488e946f7e998fa1dfdbcec59324/terminal-prototype/src/storage/sftp_path.rs#L85)。

## 7. 实施顺序、验证与交付

### 分批实施

按下面顺序分批提交，组内仍保持可独立审阅的小补丁；不将 TLS、存储协议和列表缓存揉成一次大重构。F03 与 F01 共享进程原语的改动由一个提交定义，避免并行改出两套清理语义。

| 批次 | 内容 | 关闭条件 |
| --- | --- | --- |
| A：执行生命周期 | F03 基础清理，F01 写者预留／结算，F02 输入确认，F06 状态恢复 | 故障窗口下无提前释放、无丢弃未确认正文、无未知写入重放，真实后代／账本状态一致 |
| B：账户与服务身份 | F05、F05b、K03，再 F04 完整代理／TLS／兼容入口；K01 可独立并行 | 凭证／正文在认证前不发出，裸转发和 curl 回退不能绕行，合法 MCP／owner／WSL 保持可用 |
| C：功能与同步 | F08、F09～F11；F07 独立提交 | 跨平台限制一致，晚回响应／双击不污染状态，慢项目同步不阻塞成员处理 |
| D：较小的等价优化 | F12、F14、F16、F17；F15 单独提交 | 结果相同，关键工作量下降，Git 符号引用保护与旧 Git 保持 |
| E：数据规模优化 | F13 原生／Python 包装与纯 Python 后端分提交；F18 持久摘要 | 同快照不重复列举，预算和失效正确；跨进程 list 不扫历史正文 |
| F：旧更新迁移与收尾 | K02，必要包清单、文档、许可和既有 CI | 真包启动／升级／回滚正确，原 state 与身份保留 |

O01/O02 不以未量化的网络收益拖住 A～F。它们形成独立测量结果和条件优化提交。实现过程中若某项不再适用，应附现有代码／测试反证关闭，不能把“暂不做”写成“已修复”。

### 验证方式

每笔运行覆盖修改范围的现有定向测试与新增故障／等价断言；合并候选运行仓库已有 CI 与三平台构建／包测试。涉及实际 Windows/macOS/WSL 的行为在对应环境验证，不能把 Linux 模拟或缺依赖跳过当作通过。真实模型和用户数据不用于回归。

性能检查以工作量为主：后端枚举数、完整解析数、全表扫描计划、deepcopy 次数、Git 子进程数、历史正文读取量，以及 CPU／内存／磁盘峰值。固定机器上的耗时作为基准报告，不给普通 CI 加脆弱的“必须多少毫秒／多少倍”门槛。相同条件已有充分结果的测试不重复扩张。

完成时逐项附修复提交、触发用例和验证结果；还未完成的 OS 验证／真实网络测量明确列出。发布沿用仓库既有规则，本轮方案不创建版本号、标签或 Release。

### 性能目标的证据基础

以下数值沿用已保存的同环境对照。除明确标注外都不是新产品补丁的验收结果，不能相乘。

| 路径与样本 | 原实现 | 实验对照 | 这次实施真正要达成的目标 |
| --- | ---: | ---: | --- |
| F12，10 万历史＋少量当期的单 SQL | 61.635 ms | 0.006162 ms | 按当期索引访问；真实 Rust summary 验证。约万倍仅属稀疏历史查询样本 |
| F13，30 万项／100 页 | 49.758 s | 0.816 s | 一次构建、多页复用；0.816 s 是扩容内存对照，磁盘方案另测 |
| F14，1,600 路由一轮 reconcile | 8.351 s | 0.108 s | 整表读取／深拷贝从随路由数重复降为常数次 |
| F15，1,000 个 refs 的扫描成本 | 7.587 s | 0.035 s | 已枚举 refs 批量判断；未知 refs 安全补查，不承诺首次导入 217 倍 |
| F16，一条 32 MiB JSONL 记录 | 9.153 s | 0.284 s | 跨块内容只拼接一次，保留返回结果 |
| F17，64 KiB 连续左方括号 | 6.256 s | 0.237 s | 消除预扫描二次退化，保留流式 Markdown 结果；不含 DOM 布局 |

F18 尚无耗时倍率，O01/O02 尚无真实网络倍率。当前证据支持若干热点出现数量级改善，不能支持“整程序百倍或千倍”的承诺。收尾报告同时给绝对节省时间、正常规模表现和热点实际触发频率，使优化收益可判断。

## 8. 本轮新增验证与证据边界

本轮没有重跑原审计的全量测试或全部规模基准，新增验证集中在候选方案最容易出错的地方：

| 验证 | 实际执行与结果 | 不能据此声称的内容 |
| --- | --- | --- |
| Git 批量语义 | 当前 Git 的 8 类小夹具一致；悬空 symref 被回退捕获；全新 refs 为 N+1 | 未在本轮运行 Git 2.34，不是完整导入倍率 |
| Unix 组退出顺序 | Linux 上两次 WNOWAIT 观察不回收；killpg 后 wait 保留退出码且子孙停止 | 不是已修 Rust 二进制，也不是 macOS 测试 |
| 写者 lease | Linux 合成子进程在父 worker SIGKILL 后仍持锁，子进程结束才释放 | 不是实际三平台 Rclone/SSH gate 完整验收 |
| SQLite | 依赖自带 3.50.2 amalgamation＋对应构建宏，640 行／84 组等价；查询计划走当期索引 | 不是完整 Rust Runtime 基准，没有重测万倍 |
| 磁盘排序机制 | 同一 SQLite 检查有序 B-tree 遍历无临时排序、位置表保持顺序 | 不证明 30 万项 DB 峰值已低于 128 MiB |
| UI 上下文 | 8 组分叉、8 组分页、7 项云盘渲染／隔离断言通过 | VM/DOM 替身不能代替真实浏览器及网络组合 |
| Markdown | 299,606 个新旧谓词样本、837 个真实 markdown-it 解析帧等价 | 不是全输入数学证明，也不表示 DOM／整应用同比加速 |
| F05b | 两轮独立源码复核，检查到未认证 -W 与 curl POST 回退，未发现可反证的服务端认证 | 没有真实跨账户占端口实验 |

新增复现脚本、结果及范围说明收于审计阶段附件 `weviar-repair-plan-2026-12-10-evidence.zip`。原实验见附件 `weviar-full-audit-2026-12-10-evidence.zip`。两份压缩附件不属于仓库源码；实施后的产品回归与验收记录见 `2026-12-10-implementation.md`。临时测试程序仅作用于隔离合成数据；临时 Git 仓库与子进程已清理，SQLite 编译临时动态库已删除。

**最终边界：** 方案中列出的产品修改均待实施。19 项当前修复／优化、3 项旧入口以及 2 项条件优化各有落点，没有把测试通过、方案明确或旧 CI 成功写成修复已经落地。
