# 网络性能优化：N0 / N1 / N2 / N3

## 范围

N0 建立可重复测量的基线；N1 消除现有实现的重复建链、版本检查和轮询。
N2 建立常驻网络端点及目标连接池。保留 Pigeons/Iroh、OpenSSH、成员身份及撤权、账户隔离、原有存储授权与旧节点兼容。业务层直接 RPC、智能路由和传输重构留给后续阶段。

## N0 复测方法

从已接入的节点执行，使用该节点已经生成的、绑定当前成员及主机密钥的 OpenSSH 配置（Host peer）。不使用不受信任的配置，不打印配置内容。

```sh
python tools/bench-network.py --config "$CONFIG" --samples 3 --rtt-samples 8
python tools/bench-network.py --config "$CONFIG" --samples 0 --file "$REMOTE_FIXTURE" --bytes 8388608 --streams 2
python tools/bench-network.py --config "$CONFIG" --cold-only --samples 3
```

Windows 上亦可用 Python 3 执行，配置和远端 SFTP 路径按实际节点选择。生成受控合成文件（至少与 --bytes 等长），仅在登记的项目测试目录中使用，结束后删除。工具本身不写远端，不启动服务，不改变节点配置，不采集文件正文、主机地址或成员 ID。结果为 JSON；实际测量值和部署路径仅保留在本地工作记录，不提交公开仓库。

| 指标 | 含义 |
|---|---|
| cold_ssh_ms / cold_routes | 独立 SSH exec 的端到端耗时、所观察的路由类别；不包含 MCP 隧道 |
| sftp_open_ms | 新 SSH + SFTP v3 初始化的端到端耗时 |
| warm_sftp_realpath_ms | 同一认证 SFTP 会话内的轻量请求往返；包含远端文件系统处理，不是物理网络 RTT |
| file_open_ms / warm_4k_read_ms | 同一会话的小文件打开和读取开销 |
| single_stream / parallel_stream | 持久 SFTP 会话中有界流水读取的有效吞吐量（MiB/s）；并发会话在计时前创建 |
| ssh_launches | 工具尝试启动的顶层 SSH 次数（不含其子进程） |
| cold_diagnostics / sftp_diagnostics | 可观测的路由类别和支持新诊断的客户端的本地分阶段耗时；不输出地址或身份 |

冷/热比较应分开记录路径、节点版本、连接方向与测试文件大小。每次先测一次冷/热，再按实际需要增加样本。不把 SFTP 数据吞吐当作受管复制整体吞吐；后者另计任务预检、租约、Rclone、落盘及验证。从面板/受管工具执行同一个合成文件的复制，记录实际执行节点、任务端到端耗时、终态及数据字节数。比较同一网络条件、同一文件和方向；失败结果不能当作零延迟或零吞吐样本。

工具通过仅本次进程生效的 WEVIAR_NETWORK_TRACE=1 采集客户端 Pigeons 检查/启动、成员准备、挑战和认证耗时。旧版节点不产生这些记录；挑战阶段包含尚未完成的 Iroh 建链、网络往返和服务端处理，不是纯 Iroh 握手。当前不测物理 RTT 和子进程 CPU/RSS；可以用 OS 现有资源采样辅助归因。不要求安装测速服务或扩大 CI 到真实外部节点。

## N1 回归

- Windows 平台已知时直接使用原有只读 GET 探测；首次未知平台仍按原兼容发现流程。管理写入仍使用已有受账户保护的通道。
- 共享控制探测和兼容 GET 回退使用同一个截止时间；不对控制通道排队繁忙、已关闭的情况再启动独立 SSH。
- Pigeons 版本验证缓存以安装版本、实际文件身份及变更时间为键；不可读、变更、无文件身份时重新验证。不会替代安装包 SHA-256 验证。
- 存储资源数据监听采用阻塞 accept，退出时由本地连接唤醒；仍保留环回监听、并发限制和资源会话认证。

运行定向 Rust 测试：

```sh
cargo test --locked --manifest-path terminal-prototype/Cargo.toml discovery_tests
cargo test --locked --manifest-path terminal-prototype/Cargo.toml pigeons_cache_tests
cargo test --locked --manifest-path terminal-prototype/Cargo.toml storage::resource_stream::tests
python -B -m unittest -v tests.test_network_bench
```

N1 不改变线上协议和默认路由。不承诺未测得的提速倍率。

## N2 常驻网络端点

发行包提供 `weviar-pigeons`，由现有 Receiver 管理生命周期，只在成员网关模式启用。它沿用 Pigeons 的本机端点身份和中继列表，向旧节点提供 `/pigeons/0`，向新版节点提供 `/weviar/pigeons/1`。新协议在同一 QUIC 连接接收多个独立双向流；每个流仍建立自己的成员握手、名册核验和 SSH 会话。连接缓存不授予任何访问权限。原有撤权和暂停接入关闭具体网关流，不依赖销毁底层 QUIC 连接。

本机代理先访问账户本地 broker：回环监听、随机会话凭证、客户端核验服务端所属账户。描述文件仅位于本地节点状态目录，不同步或公开。broker 按目标缓存连接，同一目标首次连接合并建立，其他目标独立；缓存或流失败时仅在尚未发送业务数据的阶段重建。兼容旧协议的连接不会缓存为可多流连接。首次未知目标允许延迟 300ms 发起兼容握手，最多共享原操作截止时间；短期记住旧协议成功记录。没有 broker 或本地监听已不可用时使用原独立 Pigeons 入口。旧节点可继续连接新版接收器。既有控制串行队列、SSH 业务和存储协议不变。

`resident_open` 是本地 broker 到完成打开 QUIC 流的耗时，`connections` 记录新建或复用；路由标签是打开流时观测的 Iroh 选中路径，不是全程不变的保证。后续 N3/N5 再完善业务级并发和持续路径观测。

验证：发行构建基于 Pigeons v0.2.4 的固定 Git 提交与 Cargo.lock，复用其 Iroh 实现和本机密钥加载器。构建时运行同一锁定依赖的真实回环 UDP/QUIC 测试（多流复用、独立关闭、断线重连、旧协议与无效本地凭证），不连接公网节点。主 crate 的定向回归检查 broker 描述解析及旧入口回退。最终性能仍用 N0 的相同口径在已授权测试节点复测。

## N3 控制通道

后台节点探测及目录交换和主动管理请求使用同一连接池内的独立通道。每个通道仍按目标节点、账户及连接代次复用 SSH 会话；成员撤权、暂停、连接代次失效和节点关闭统一回收两条通道。管理请求保持串行，不自动重放不确定的写入。未修改 Python 兼容入口的原有连接池键格式。

Windows 新增 node.management.windows-forward.v1：首次使用已有严格主机密钥校验的 SSH helper 获取账户私有定位信息，此后使用 SSH direct-tcpip（-W）持久转发。目标仅监听随机回环端口，凭证使用独立的随机 256 位值及现有账户私有文件 ACL，双方通过随机挑战与 HMAC-SHA256 互证而不传输凭证，转发经原 Named Pipe 且再次核验管道所有者。保留现有 HTTP 请求解析、管理路由、账户及目标核验。旧节点沿用原一次性 SSH exec，发现、准备或转发认证阶段明确未送出管理请求时可兼容回退；不确定写入不得重放。首次仍需 SSH 定位及建链，后续请求复用同一 SSH 和 HTTP 连接。控制通道和桥接并发有界，正式节点实测前不宣称收益倍率。

## N4 存储路径测量与首批优化

先从节点账户的本机 MCP 入口测量目录刷新、缓存浏览、文件元数据、正文首读和同一快照续页；将外部 MCP 隧道的耗时单独记录。完整受管复制记录受理、任务终态及 Rclone 日志中的有效传输时间，覆盖小文件、跨分片阈值的文件以及多个小文件；读取与写入路径证明均使用受控合成文件验证。实际测量结果留在节点本地。

吞吐定位使用同一条已验证路由和合成文件，分别测单流、双流及 `--window 32` / `--window 128`。对照普通 SSH 字节流、磁盘读取及实际网卡速率和流量计数。若共同链路已达到物理容量，不增加分片并发来追求不可实现的吞吐。Windows 测量工具使用无窗口子进程。

首批改动只将受管路径证明的只读 witness 查询接入已有 Rclone 读取池：支持 `operations/getfile` 的版本以 33 字节为读取和响应上限，每次重新读取并与本次证明的 32 字节 token 比较；接口不可用时沿用有界 CLI cat。保留写入证明、资源确认、租约、原始路径解析、成员授权和撤权语义。正文仍通过原受管读取，不因复用连接而复用证明内容。完整的路径证明耗时和新版端到端收益须在实际节点部署后复测。
