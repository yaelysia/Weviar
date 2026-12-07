# Weviar（织域 Rust 迁移版）

跨平台、设备对等的 Agent 协作与分布式存储工具。Windows、Linux 和 macOS 上的节点可共享设备能力并在既有配对授权下远程管理、连接终端和传输文件。

## 当前迁移

第一批：系统资源和进程管理下沉 Rust，通过进程内 C ABI 接入现有节点。现有 Pigeons/OpenSSH、Rclone、portable-pty/vt100、Web UI 与 Agent 适配保持兼容。Windows/macOS 的连接账户校验、既有作业与文件锁及 Python 主节点暂保留；不会为迁移语言重写成熟传输组件。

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
