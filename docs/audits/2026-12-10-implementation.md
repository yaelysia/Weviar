# 完整审计修复实施与验收说明

日期：2026-12-10（北京时间）  
基线：`713e33359827488e946f7e998fa1dfdbcec59324`，v0.9.1  
修复分支：`repair/full-audit-20261210`  
交付：[PR #23](https://github.com/yaelysia/Weviar/pull/23)  
设计依据：[已确认修复方案](2026-12-10-repair-plan.md)，原始发现见[审计报告](2026-12-10-full-audit.md)。

## 实施范围

方案中的 F01～F18、复核新增 F05b、旧入口 K01～K03 均已落地。O02 同次 SFTP 预检批量查询已实现；O01 Windows 管理建链复用仍是需要真实网络测时后决定的条件优化，本次没有更换 Windows EOF 请求协议。

本批没有修改正式版本号、标签或 Release。Actions 生成的 ZIP 是验收产物；正式发布仍沿用已有流程。此前两份文档中的“未修改源码”描述的是审计及方案阶段，实施状态以本文、PR 提交及当前检查为准。

## 逐项实现与回归入口

| 项目 | 修复后的行为 | 主要验证 |
| --- | --- | --- |
| F01 复制生命周期 | 写者先经 gate 等待，身份和 lease 持久化后才收到完整 nonce；预留、取消和结算共同依据真实写者退出。接收 helper 同 nonce 查询/取消/确认，不在未知 START 后重放；恢复批次轮转，避免离线任务饿死后续任务。 | `tests.test_storage_lifetime`：部分 GO、Python/Rust worker 强杀、重复取消、旧中断记录、损坏 helper 回执；`storage::cloud::tests`：恢复尾部流量仅结算一次；发行 Rclone/helper 夹具。 |
| F02 输入确认 | stdin 写成功后保留 inflight 正文、附件和原会话身份；仅完整匹配 session+UUID 的原生 user echo 确认交付。未知输入不自动重发，旧回执标为未确认。 | `tests.test_input_delivery` 16 项：不读取、读取无 echo、提交/确认落盘间中断、并发同 ID、错误会话、半条 echo、附件和旧 worker。 |
| F03 进程组清理 | Unix 在保留 leader 身份期间结束进程组，再唯一回收；macOS Python 使用 kqueue，Windows保留 Job 语义。 | `agent::transport`、`tests.test_agent_lifecycle`；真实同组子孙、自然退出、忽略终止、已回收身份保护。 |
| F04 控制台隔离 | 普通 HTML/API 使用实例 TLS 和私有凭据；浏览器只连接本账户代理。标准证书链/SAN 验证及 leaf pin 先于 HTTP；普通请求与 SSE 分池，撤权关闭代理及上游。Owner/MCP 保留独立授权入口。 | `tests.test_console_backend`、`tests.test_console_proxy`、`tests.test_native_http`、`tests.test_node_codex_dispatch`、实际发行包。假证书零 HTTP、凭据覆盖、图片/304、SSE、不重放未知 POST、实例轮换、旧受管进程迁移。 |
| F05 终端服务身份 | 客户端先验证已连接服务端的 OS 账户，再发送 token、命令和环境。 | `terminal_client::account_tests`、`tests.test_account_boundaries`、既有原生终端回归。可注入拒绝与真实 Linux 跨 UID 用例分别记录。 |
| F05b 管理服务身份 | Unix 持久热通道改经目标账户固定 helper；helper 验证最终 TCP 服务账户。移除 curl POST 和裸转发写入回退，保留只读旧节点发现。 | 跨 UID 假监听者零业务字节；两原生节点管理/存储/MCP；成功热请求复用、403 不降级、真实 SSH 成员撤权。 |
| F06 任务恢复 | 非 ephemeral 原生 thread ID 尽早持久化；runner 锁与进程服务明确确认停止后才终结死 worker 状态。 | `agent::` 普通/项目/ephemeral、占位锁、活动进程、进程服务错误、完成竞态。 |
| F07 项目总表同步 | 认证仍限 30 秒，bulk 使用实际阻塞读写 15 秒 idle 限制；CPU 校验不计 idle。提前预留独立出站槽，后台 bulk 不占成员调度；项目结果、重试和 revision 单独记录并显示。 | `progress_tests` 三个真实 TCP 用例，注入短时钟验证超过认证窗口的持续进展、读/写停滞；`tests.test_mesh_project_sync` 验证单向合并、返回中断、重试收敛及并行撤权。 |
| F08 请求上限 | 统一 4 MiB UTF-8 body，Windows完整帧另预留512 KiB头部预算。 | Rust边界测试；Windows真实管道用约1.5 MiB中文正文、恰好4 MiB及超出1字节验证接收路径，合成错误目标确保不执行业务。 |
| F09 会话异步 | 旧视图的分叉/表单响应不能改变当前项目选择。 | 前端延迟响应和视图切换回归。 |
| F10 详情分页 | 同一详情串行续页并检查 offset/视图代次，错误后可重试。 | 双击、迟到响应、失败恢复回归。 |
| F11 云盘详情 | 本地与远端在各自容器填充限额和历史，保留远端写目标绑定。 | 实际管理渲染函数及合成 DOM/API 回归。 |
| F12 流量查询 | 由当期分钟索引取得相关任务，再关联账本；零字节兼容分支保留。 | Rust bundled SQLite 与 Python 等价用例，含复合键、跨月、无分钟记录、重复分钟、恢复不重复计费。 |
| F13 大目录 | 内存索引超预算后使用有界 SQLite 磁盘快照；同一有效快照多页复用。保留来源/连接代次/刷新/TTL 失效，支持 LRU、活跃读者、崩溃残留回收。原生/FFI和纯Python均实现。 | `storage::disk_listing::tests`、`tests.test_storage_disk`；30万项/100页逐页等价、排序/过滤/重复游标、预算失败、失效、第三目录LRU和锁持有清理。 |
| F14 会话自愈 | 一轮 reconcile 使用既有 read_scope；下一轮刷新，状态写入保持独立。 | `tests.test_agent_scaling`：完整路由表复制从随路由数重复降为一次；新数据和并发状态不丢。 |
| F15 Git 引用 | 已有 refs 批量枚举，未枚举/悬空符号引用仍精确补查。 | packed/annotated refs、linked worktree、悬空 symref、全新 refs 保守回退；Git2.34发行版测试。 |
| F16 历史分页 | 跨块碎片最后一次拼接，保持 EOF 截面和 Unicode/分页语义。 | 18个等价场景、超大单记录与尾部读取回归。 |
| F17 Markdown | 参考定义预扫描改线性识别，保持流式渲染语义。 | 前端等价/极端输入回归；直接调用产品 StreamingMarkdown.update 测量。 |
| F18 任务列表 | 持久轻量摘要按权威 status 文件身份戳校验；list 不读全部结果正文，完整 get 仍保留结果。 | 两个独立短命进程、同 mtime 原子替换、损坏/写失败摘要、活动转完成、完整结果读取。 |
| K01 旧 PS 授权 | 通过接受连接四元组定位客户端、保留进程句柄后复核 SID。 | `tests.test_windows_compat` 实际 PowerShell/连接与错误 SID 分支。 |
| K02 旧更新迁移 | 原生候选使用现有 state，核对 PID/state/version/endpoint 后提升；失败只结束本次候选并恢复旧服务。 | Windows原生合成候选、成功/回滚/身份校验；发行包跨版本切换及独立会话保留。 |
| K03 私有 Unix RPC | 验证父目录、socket、连接对端 UID；认证前不发正文，发出后不回退重试。 | `tests.test_local_rpc_owner`、Linux真实不同UID、旧RPC回归。 |
| O02 SFTP 预检 | 同次身份/连接下的两个 REALPATH 共用连接，以请求ID匹配乱序回复，缺失路径仍验证父目录。 | `storage::sftp_path::tests` 乱序/缺失/错误回复；未宣称真实网络加速倍数。 |

## 实施期间补出的具体问题

除了审计原项，还修复了联调中直接发现的缺口：旧控制台没有 descriptor 时按精确受管身份停止；macOS Python 没有 `os.waitid` 时改用 kqueue，并显式关闭不支持上下文管理协议的 kqueue 对象；Windows descriptor 路径别名交给原生 same_file/ACL 验证；区分原生 Linux-on-WSL 节点与旧独立协作台；拒绝 `OPTIONS *` 避免代理 URI 解析 panic；枚举 descriptor 时容忍另一实例刚删除文件；磁盘缓存创建时明确设0700；Windows缓存标记显式设置当前用户SID为owner，按普通文件对象核验；恢复队列轮转；Windows gate 避免 suspended→AssignJob 间遗留孤儿。

新 rcgen、tokio-rustls 使用锁文件确定版本，许可随包存入 `app/licenses`。Windows Python SSL组件保留。普通控制台URL与owner base已在源码/发行包测试中分开；升级后重新通过 `claude-open` 获取代理URL。

实际安装包与跨平台收尾继续关闭了以下具体问题，均附对应回归：

- 原生 gate 使用带缓冲 stdin 时，可能连同 GO 后的 SSH 协议正文一起预读，随后 exec 丢失正文。现在从原始 stdin 句柄读取恰好一个 nonce；同次写入 GO、JSON 和二进制正文后，子进程必须完整收到余下字节。
- Windows helper 在 START 前拒绝后，追加专用日志句柄缺少截断权限，导致原本合法的回退失败。日志现在显式保留读写权限与拒绝独立写者的共享模式，打开和回退截断后均定位 EOF；真实文件回归验证旧记录、继承句柄继续追加及最后写句柄释放前的互斥。
- 取消标记与写者退出竞争时，任务可能错误归为 error；只有确认写者已结束后才归一为 cancelled，未知写者继续占用预留。任务终态已原子发布而 runner 锁尚未释放时，读取方重新取得最新状态并验证归属，避免继续显示旧 working。
- Windows 管理中继在本地拒绝超限正文时直接返回完整 HTTP 错误，避免 GUI 子进程退出码与提前断管导致回复丢失。旧 PowerShell 更新等待完整 PID，Start/Stop 原生委托保留成功输出流，中文状态路径按 UTF-8 读取。
- Windows 私有控制台记录在创建时显式指定当前账户 SID 和私有 DACL，再原子发布；Python descriptor 与原生 node locator 采用同一实现。管理员令牌默认的 Administrators 文件所有者不能再造成新实例启动后被严格读校验拒绝；错误所有者或过宽授权仍拒绝。

## 核心修复提交索引

下面使用已推送的GitHub提交，便于逐项定位产品修改。平台收尾与夹具修正继续保留独立提交；完整顺序见[PR提交列表](https://github.com/yaelysia/Weviar/pull/23/commits)。

| 项目 | 核心提交 |
| --- | --- |
| F01 | [写者生命周期](https://github.com/yaelysia/Weviar/commit/48f110addb00cf7e229bdf4fd48d235fded8826f)、[恢复状态界面](https://github.com/yaelysia/Weviar/commit/770d72a417afb595f5f8b24e2d93ab27186969b2)、[恢复轮转](https://github.com/yaelysia/Weviar/commit/a178d1b849784b66259bd265fa2532f0fc9ad876)、[Windows gate](https://github.com/yaelysia/Weviar/commit/6772795c370d6bb4b24dfa497fe6265fee35e636) |
| F02 | [保留未确认输入及原生确认](https://github.com/yaelysia/Weviar/commit/3ba391d7b2e87b2d8265811b0a9254027adf08c5) |
| F03 | [进程组退出顺序](https://github.com/yaelysia/Weviar/commit/bb0242e5110ff5e01eb055c539afc20beb0869d3)、[macOS kqueue](https://github.com/yaelysia/Weviar/commit/99dc33eeef8a99cc0bbd494ce7db9a67ce65b210) |
| F04 | [Python控制台接入](https://github.com/yaelysia/Weviar/commit/df23fa60d39173aa48febe35d86ec4bb38ec47bc)、[原生TLS及代理](https://github.com/yaelysia/Weviar/commit/047a25c498c8b1ee1fed635e9e391a20900e8ca0)、[WSL与描述符兼容](https://github.com/yaelysia/Weviar/commit/e78cfb26f0a08740007f61446ae0d54be8241388) |
| F05、F05b、F08、K03 | [终端与RPC身份](https://github.com/yaelysia/Weviar/commit/9f153464affbe97ff378e66113bcd6f5f0f8bf0c)、[管理helper及请求上限](https://github.com/yaelysia/Weviar/commit/047a25c498c8b1ee1fed635e9e391a20900e8ca0) |
| F06、F18 | [任务恢复及列表摘要](https://github.com/yaelysia/Weviar/commit/5912a11f8f30f6279c08691cdc3e00e1c52ef3c5) |
| F07 | [同步调度与实际进展限时](https://github.com/yaelysia/Weviar/commit/13575f63599de34bff614b3effa81dbeed0dbdc5)、[同步状态显示](https://github.com/yaelysia/Weviar/commit/4ef47e3b7aeff02a4d18d864c69d93da19ceef7b) |
| F09、F10、F11、F17 | [异步界面状态及Markdown](https://github.com/yaelysia/Weviar/commit/9de4cd6a426c29383883671e2d5954e87645c08c) |
| F12 | [当期账本查询](https://github.com/yaelysia/Weviar/commit/347d7a33a8858c68686d09a8fa6bebe704d380f4) |
| F13 | [原生磁盘快照](https://github.com/yaelysia/Weviar/commit/659ab5aaf4ff861628124e543169031c4a09cb00)、[Python后端](https://github.com/yaelysia/Weviar/commit/87c1a2a7ce695d6024f61dd0a91238538c7ef2d7)、[Windows回收](https://github.com/yaelysia/Weviar/commit/7fec01a113155f7a76362da9e94594e1517370ef) |
| F14、F15、F16 | [路由快照、Git引用及历史拼接](https://github.com/yaelysia/Weviar/commit/ba5bc11829eb8b6855bc37b636a9a1d0a58d0620) |
| K01、K02 | [旧PowerShell授权与原生迁移](https://github.com/yaelysia/Weviar/commit/388842799d6793a128191751b54a478244d6715f) |
| O02 | [单次SFTP批量解析](https://github.com/yaelysia/Weviar/commit/fc7896cd1021be2d4e1d739e897744892634b33b) |

## 性能结果

以下均为合成负载，调用修复后的实际产品路径。F12/F17的基线和修复版在本轮同一夹具对照；F14/F15/F16沿用此前同参数基线，属于不同运行轮次，因此工作量变化比壁钟倍率更可靠。

| 测量范围 | 基线 | 修复后 | 解释 |
| --- | ---: | ---: | --- |
| Python uncertain 查询：10万历史任务+1条当期，暖SQLite3.53.1 | 63.984 ms | 0.015889 ms | 仅该查询约4,027倍，绝对节省约64ms；不是整个summary或程序。Rust另做等价/索引验证，没有套用Python耗时。 |
| 1600路由 reconcile | 8.351 s；整表复制1602次 | 0.092907 s；整表复制1次 | 主要收益是消除平方级整表重复复制。 |
| 1000个已有Git refs | 7.587 s；1000个Git进程 | 0.013654 s；1个Git进程 | 全新refs仍可触发逐项安全补查；不外推到该场景。 |
| 32 MiB单条历史记录 | 9.153 s | 0.278492 s | 线性碎片拼接；返回结果等价。 |
| Markdown 64 KiB连续左方括号 | 5047.909 ms | 160.651 ms | 约31.4倍，含markdown-it，不含DOM布局。 |
| Markdown普通2900字符 | 3.233 ms | 3.415 ms | 普通样本没有显示提速，变化约0.18ms。 |
| 30万项目录：原生磁盘后端debug | 原审计100页重复扫描49.758 s | 首次构建16.060 s，之后100页1.000 s | 新冷构建+分页约17.06s；不能只拿热页1s宣称冷操作快50倍。 |
| 同一目录：纯Python磁盘后端 | 未记录同条件旧Python对照 | 构建11.052 s，100页0.832 s | 同快照只枚举/解析一次，逐页等价。 |

目录磁盘单快照预算128 MiB、全局活动预算256 MiB。两后端本组采样磁盘峰值均为73,285,632字节，三视图驻留41,684,992字节，关闭后文件释放。原生debug进程RSS峰值102,649,856字节，包含首次内存索引失败的分配；纯Python峰值23,875,584字节。内存索引计费上限不等于进程RSS硬上限。

热控制台夹具中四次普通请求共一次TLS握手，stdio传输两次请求共一次握手。SSE使用独立池；未知POST只执行一次。该观察证明复用行为，不等价于真实SSH/Iroh网络延迟测量。

## 验收方式与证据边界

当前修复的自动检查见 [PR Checks](https://github.com/yaelysia/Weviar/pull/23/checks)；每个检查绑定具体提交，后续变更不能沿用旧提交的通过结论。PR说明记录最终验收提交及运行链接。

- 原有CI保留Linux、Windows、macOS原生构建、业务集成、真实ZIP组装/启动/更新/回滚、固定发行Rclone和前端浏览器回归。新增测试已加入同一工作流，未建立平行审批体系。
- Ubuntu22.04容器实际使用Git2.34.1验证派单、项目上下文及历史对齐。
- 本机已执行实际TCP/TLS、Rust/Python worker强杀、三节点签名项目同步与性能夹具。Linux容器缺sudo，跨UID和真实sshd组由CI执行；宿主旧Rclone缺少 `config redacted`，存储原生路径验收使用CI固定发行版。
- 真正Windows/macOS行为以各自job为准。Windows→旧WSL跨会话只完成源码联动及合成边界回归，本轮没有可用的真实旧WSL整机进行端到端验收；不把Linux模拟称作实机通过。
- 没有调用真实模型、操作用户工程或连接实际成员设备。O01没有真实WAN/SSH/Iroh分段测时；不会据此更换Windows现有EOF写入协议。

这些结果支持具体热点减少数量级的工作，不支持整程序百倍或千倍的承诺。协议、数据保留、撤权、账户边界以及故障后可继续使用，是本轮与性能同等必要的验收目标。
