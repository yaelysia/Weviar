# Weviar（织域 Rust 迁移版）

跨平台、设备对等的 Agent 协作与分布式存储工具。Windows、Linux 和 macOS 上的节点可共享设备能力并在既有配对授权下远程管理、连接终端和传输文件。

## 当前迁移

发行入口 `wevia`（Windows 为 `Wevia.exe`）直接运行 Rust 节点。节点协议为 1，发行配置为 0.8.14。普通节点可在没有 Python 的环境中管理设备、打开持久终端、浏览和复制存储。Claude Code 控制台及其 SDK 使用可选的 Python 适配。

| 阶段 | 正常业务入口 | 状态与兼容性 |
| --- | --- | --- |
| R1 系统接口 | `terminal-prototype/src/system/`、`node/resources.rs` | 三平台原生采样、挂载卷、回环连接账户校验。进程终止核对启动身份。沿用原内存口径及现有 GPU 遥测工具。 |
| R2 节点核心 | `node/http.rs`、`service.rs`、`events.rs`、`peers.rs`、`node/manage/` | HTTP、配对、设备目录、管理操作、MCP 和共享 SSE 采样由 Rust 运行。OpenSSH 控制连接复用已有配对与主机密钥。本地终端探测和会话操作直接使用 CLI 共用的客户端。 |
| R3 存储 | `storage/runtime.rs`、`browse.rs`、`copy.rs`、`transfer.rs` | 原生目录索引、分页和精确失效，常驻只读 Rclone 连接，SQLite 流量账本，预检、限额、限速与独立复制进程。 |
| R4 Agent 运行时 | `agent/worker.rs`、`agent/journal.rs`、`codex_provider.rs` | Codex App Server 和配对中继使用独立 Rust 工作进程。Rust 维护任务状态、审批与问答票据、取消、恢复、归档和精简模型目录。可选 Claude 控制台继续使用原有会话授权。 |
| R5 启动与更新 | `src/bin/wevia.rs`、`node/update.rs` | Rust 选择启动槽并核验状态目录。独立更新进程校验发行包和试运行实例，成功后切换，失败后恢复。持久终端、复制与 Agent 任务分别管理自己的生命周期。 |

迁移提交 `062672a` 接入原生更新器与回环账户校验，`c937213` 接入独立 Codex 任务和共享控制连接，`fbe1a45` 切换发行包默认节点。`a49576a` 接通配对归档传输、任务票据及终端客户端复用。Windows 的旧更新器从原进程进入同一 Rust 服务，沿用其启动 PID 验证和回滚。自 `fd5e0af` 起，节点只持有一个监听套接字，Windows 停止命令在原进程释放固定端口后返回。

**验收入口**　`tools/test-node-package.py` 通过解压后的入口验证管理、存储、SSE 及持久终端，并在旧终端和任务仍运行时切换安装槽。无 Python 用例移出包内适配器和运行时，使用不含 Python 的 PATH 启动同一节点。真实模型、设备升级与正式发布均独立于这组测试。

在同一 Linux 隔离环境，在切换发行入口的开发包中用同一套组件、空配对目录分别启动 Python 服务与 Rust 服务。只统计节点主进程，PSS 分别为 25.23 MiB、7.22 MiB。每次新建本机连接并验证账户，40 次 `GET /api/nodes` 的中位数分别为 3.17 ms、2.12 ms。该测量不含网络对端、独立终端、Rclone 或可选 Agent 的内存。

在同一 Linux 工作区，20,000 条合成 Rclone 目录记录从冷加载、按名称排序到取首 201 行，5 次中位数为 Python 150.4 ms、Rust 21.1 ms。测量范围为解析与索引，排除 Rclone、磁盘和网络传输。

本仓库采用独立、脱敏的源码快照，不继承其他仓库的 Git 历史。设备配置、凭据、用户项目、日志、缓存和部署数据不进入仓库。

## 构建与验证

需要 Rust/Cargo 和当前平台的 Python 3.12 开发环境。

```sh
cargo test --locked --manifest-path terminal-prototype/Cargo.toml
cargo build --release --locked --manifest-path terminal-prototype/Cargo.toml
python -B -m unittest -v tests.test_native_system tests.test_native_http tests.test_native_peer tests.test_native_codex
python -B tools/build-node-release.py --build-native --with-rclone
```

节点包与使用说明见 [NODE-README.md](NODE-README.md)，开发约定见 [AGENTS.md](AGENTS.md)。首次公开阶段仅做独立 CI 验证，尚未正式发布。
