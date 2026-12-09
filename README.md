# Weviar（织域 Rust 迁移版）

跨平台、设备对等的 Agent 协作与分布式存储工具。Windows、Linux 和 macOS 设备加入同一织域后，可按需远程管理、打开终端和传输文件。成员加入、退出和退役通过节点面板办理，各台设备保管自己的私钥。

已有设备升级后可沿[旧配对自动迁入](NODE-README.md#旧配对自动迁入)。使用 Windows 共享管理员授权文件的设备可从管理员终端[安装或更新授权助手](NODE-README.md#windows-共享管理员-ssh-授权)。[跨设备项目空间](NODE-README.md#跨设备项目空间)在成员间同步项目定义，同一项目可以登记来自不同设备的目录。

## 当前迁移

发行入口 `wevia`（Windows 为 `Wevia.exe`）直接运行 Rust 节点。节点协议为 1。普通节点可在没有 Python 的环境中管理设备、打开持久终端、浏览和复制存储。Claude Code 控制台及其 SDK 使用可选的 Python 适配。

| 阶段 | 正常业务入口 | 状态与兼容性 |
| --- | --- | --- |
| R1 系统接口 | `terminal-prototype/src/system/`、`node/resources.rs` | 三平台原生采样、挂载卷、回环连接账户校验。进程终止核对启动身份。沿用原内存口径及现有 GPU 遥测工具。 |
| R2 节点核心 | `node/http.rs`、`service.rs`、`events.rs`、`peers.rs`、`node/manage/` | HTTP、织域名册、设备目录、管理操作、MCP 和共享 SSE 采样由 Rust 运行。OpenSSH 控制连接复用成员连接与已核验的主机密钥。本地终端探测和会话操作直接使用 CLI 共用的客户端。 |
| R3 存储 | `storage/runtime.rs`、`browse.rs`、`copy.rs`、`transfer.rs` | 原生目录索引、分页和精确失效，常驻只读 Rclone 连接，SQLite 流量账本，预检、限额、限速与独立复制进程。 |
| R4 Agent 运行时 | `agent/worker.rs`、`agent/journal.rs`、`codex_provider.rs` | Codex App Server 和跨设备中继使用独立 Rust 工作进程。Rust 维护任务状态、审批与问答票据、取消、恢复、归档和精简模型目录。可选 Claude 控制台继续使用原有会话授权。 |
| R5 启动与更新 | `src/bin/wevia.rs`、`node/update.rs` | Rust 选择启动槽并核验状态目录。独立更新进程校验发行包和试运行实例，成功后切换，失败后恢复。持久终端、复制与 Agent 任务分别管理自己的生命周期。 |

迁移提交 `062672a` 接入原生更新器与回环账户校验，`c937213` 接入独立 Codex 任务和共享控制连接，`fbe1a45` 切换发行包默认节点。`a49576a` 接通配对归档传输、任务票据及终端客户端复用。自 `fd5e0af` 起，节点只持有一个监听套接字，Windows 停止命令在原进程释放固定端口后返回。

**验收入口**　`tools/test-node-package.py` 通过解压后的入口验证管理、存储、SSE 及持久终端，并在旧终端和任务仍运行时切换安装槽。无 Python 用例移出包内适配器和运行时，使用不含 Python 的 PATH 启动同一节点。真实模型、设备升级与正式发布均独立于这组测试。

### 迁移兼容性复核

以公开提交 `e384a4a` 的节点行为为基准，复核 `4acee9b` 的默认 Rust 节点。以下用例使用合成账户状态、临时目录和独立子进程。

| 范围 | 可重复验证的行为 | 验证入口 |
| --- | --- | --- |
| 资源与进程 | 保持内存口径、卷筛选和终止时的启动身份校验。覆盖长时间累计 CPU 计数与后备 GPU 名称去重。 | Rust 系统单元测试、`tests.test_native_system` |
| 节点与管理 | 核对 33 项管理操作及其参数；在多个独立 Rust 节点间验证成员入域、离线补齐、退役撤权、控制连接复用、定向管理、存储任务查询与 MCP 能力调用。状态与配置可以独立于存储目录读取。 | `tests.test_native_mesh`、`tests.test_native_http`、`tests.test_native_peer`、`tests.test_wevia_manage` |
| 存储 | 验证只读连接复用、跨页目录、配置异常时的复制预检、冲突保护、空目录与云盘配额计量。Linux/macOS 另用 OpenSSH SFTP 子系统对比跨设备复制的两端字节。 | Rust 存储测试、`tests.test_native_http`、发行包中的真实 Rclone |
| Agent | 验证任务中断后保留已有输出、问题重试、恢复与分叉、跨设备只读派单、CLI 与 WSL 路径及独立工作进程生命周期。 | `tests.test_native_codex`、`tests.test_node_codex_dispatch` |
| 启动与更新 | 实际启动器处理异常残留 PID、旧工作台默认状态目录、含方括号的安装路径，以及活动槽的 CLI 委派。合成发布包验证下载、摘要、切换、保留在用槽，并在候选报告错误身份或留下损坏 PID 后恢复原指针和节点身份。 | `tests.test_wevia_update.NativeSlotTest`、`tools/test-node-package.py` |

真实模型响应、真实异地网络和真实设备升级未纳入此次验收。双节点用例在回环上替代 SSH 传输与 Agent 服务，WSL 路径转换使用合成 CLI，GPU 名称与计数边界由夹具检查。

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

正式安装包由 [Weviar Releases](https://github.com/yaelysia/Weviar/releases) 提供。节点使用说明见 [NODE-README.md](NODE-README.md)，开发约定见 [AGENTS.md](AGENTS.md)。
