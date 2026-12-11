# 网络性能优化：N0 / N1

## 范围

N0 建立可重复测量的基线；N1 消除现有实现的重复建链、版本检查和轮询。
保留 Pigeons/Iroh、OpenSSH、成员身份及撤权、账户隔离、原有存储授权与旧节点兼容。常驻网络端点、QUIC 多流、智能路由和传输重构留给后续阶段。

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
