# Weviar 工程指引

Weviar 是设备对等、多平台的节点协作软件，逐步将基础运行时迁入 Rust。普通节点保留原节点协议、状态格式、SSH 授权和能力注册；Agent 专用 SDK 继续由 Python 适配。使用简体中文沟通和提交。

## 工程边界

- 所有节点拥有同一控制面板。Pigeons/Iroh 负责连通，OpenSSH 负责账户授权与主机密钥校验。共享设备目录不能赋予访问权限。管理写请求绑定目标及配对生命周期，断线后不自动重放不确定结果。
- Web 入口沿用 nodes.html/nodes.js/storage.js/management.js，节点 HTTP 与生命周期仍由 workbench_node.py 管理。CPU、物理内存、卷容量及进程采样由 terminal-prototype/src/system.rs 及 system/ 平台实现提供。面板 SSE 的快照和增量帧接入 Rust，订阅入口与采样仍在 wevia_panel_events.py。两者共用随包分发的原生库（ABI 2），无库的源码开发环境可使用 Python 回退。Windows/macOS 回环账户校验及现有进程作业、文件锁的句柄所有权继续保留，不削弱原验证。
- 终端沿用 portable-pty、vt100 与独立的 workbench-terminal；节点重启保留持久终端。Rclone 负责实际存储传输，节点负责缓存、预检、限速和任务状态。保留只读连接池、目录预读、分页与精确缓存失效。复制不能覆盖已有不同内容，安装更新和复制互斥。
- 资源采集、进程管理、节点控制、SSE、存储、Agent 通用运行时分阶段迁移，不按 Rust 占比决定范围。系统原生接口优先复用现有 libc / windows-sys；不重复建设成熟组件。
- Agent 适配沿原执行设备和原生会话，不主动调用真实模型。Git 与同步保持原授权、状态和冲突语义。

## 公开仓库

仅公开审查后的源码、合成测试夹具和通用文档。不得提交账号令牌、密钥、主机地址、实际节点 ID、个人路径、运行状态、用户项目、日志、缓存和部署记录；不从其他仓库导入历史。发行配置必须指向本仓库。保留第三方组件已有许可说明。

## 验证

- Rust：cargo test --locked --manifest-path terminal-prototype/Cargo.toml；cargo build --release --locked --manifest-path terminal-prototype/Cargo.toml。
- 原生系统接入：python -B -m unittest -v tests.test_native_system；使用上一步生成的动态库及隔离子进程。
- 节点：tests.test_wevia_capabilities、tests.test_wevia_manage、tests.test_node_performance。存储：tests.test_storage_browse、tests.test_storage_metadata、tests.test_wevia_storage、tests.test_storage_peer、tests.test_storage_batch。界面：tests/test_*.cjs 对应回归。
- 发行包：python -B tools/build-node-release.py --build-native --with-rclone；通过 tools/test-node-package.py 检查实际 ZIP 启动、Rust 资源采样、存储、终端和更新。仓库的 Actions 在 Windows、Linux、macOS 独立构建并测试。通过验收的 CI 包不是正式发布，未获要求不打发行标签、不升级真实设备。
