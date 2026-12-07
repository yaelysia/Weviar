# Weviar（织域 Rust 迁移版）

跨平台、设备对等的 Agent 协作与分布式存储工具。Windows、Linux 和 macOS 上的节点可共享设备能力并在既有配对授权下远程管理、连接终端和传输文件。

## 当前迁移

节点已通过同一进程内动态库接入 Rust 资源采样、磁盘容量、进程管理、Linux 回环连接账户校验，以及面板 SSE 快照与增量帧。库与节点包一起构建，动态库 ABI 为 3。当前节点协议为 1，发行配置版本为 0.8.14。

| 阶段 | 当前业务入口 | 后续边界 |
| --- | --- | --- |
| R1 系统接口 | `wevia_resources.collect` 在三平台从 Rust 取得挂载卷及容量。进程管理按启动身份执行。 | 三平台由原生库识别回环客户端账户。旧作业及文件锁仍由原持有者管理。GPU 遥测继续使用现有工具。 |
| R2 节点核心 | `/api/nodes-events` 已接入 Rust 快照与增量帧。 | HTTP、授权、面板取样和节点主循环仍在 Python。 |

本批在 Linux 上对比了原 SSE 路径与新版。128 个合成节点、1 个订阅者，仅本机资源字段变化时，每轮比对和组帧从 1.505 ms 降至 0.051 ms。全部设备同时改变检查状态时为 1.631 ms 与 1.533 ms。每组 200 轮，取四组中耗时最短一组的平均值，范围限于进程内发布和编码。

发行入口的启动、停止、状态目录核验和活动安装槽选择已迁入 Rust。安装包从节点面板发起检查、下载、验证、重启及回滚时启动独立 Rust 更新进程。当前服务端业务仍由 Python 运行。

**下个检查点**

现有节点已经调用 Rust 的 OpenSSH 控制连接池、配对目录合并、MCP 路由、目录分页索引、小文件清单验证和流量增量解析。Codex 任务通过独立的 `workbench codex-task` 工作进程运行。可用 `tests.test_native_peer` 与 `tests.test_native_codex` 运行合成配对、断线写操作和任务生命周期回归。后续从 `terminal-prototype/src/node/` 接入独立 HTTP 服务，并验证完整发行包在没有 Python 的情况下运行。

本仓库采用独立、脱敏的源码快照，不继承其他仓库的 Git 历史。设备配置、凭据、用户项目、日志、缓存和部署数据不进入仓库。

## 构建与验证

需要 Rust/Cargo 和当前平台的 Python 3.12 开发环境。

```sh
cargo test --locked --manifest-path terminal-prototype/Cargo.toml
cargo build --release --locked --manifest-path terminal-prototype/Cargo.toml
python -B -m unittest -v tests.test_native_system
python -B tools/build-node-release.py --build-native --with-rclone
```

节点包与使用说明见 [NODE-README.md](NODE-README.md)，开发约定见 [AGENTS.md](AGENTS.md)。首次公开阶段仅做独立 CI 验证，尚未正式发布。
