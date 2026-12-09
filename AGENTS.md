# Weviar 工程指引

Weviar 是设备对等、多平台的节点协作软件，逐步将基础运行时迁入 Rust。普通节点在保留业务协议与旧设备迁移能力的同时，为每个织域维护成员身份和 SSH 授权；Agent 专用 SDK 继续由 Python 适配。使用简体中文沟通和提交。

## 开发与发行

- 公开仓库 `yaelysia/Weviar` 的 `master` 是开发和发版主线。开发以该分支为基准，通过验证的改动合入该分支。
- 正式版本从 `master` 上通过验收的提交构建。在 `yaelysia/Weviar` 创建版本标签和 GitHub Release，并核对正式资产的平台、版本和 SHA-256。
- 旧私有仓库 `Wevia` 已归档，供查阅历史。

## 工程边界

- 所有节点拥有同一控制面板。Pigeons/Iroh 负责连通，OpenSSH 负责账户授权与主机密钥校验。共享发现只用于定位设备，成员名册用于配置受管访问。创建、加入、退出和退役均由面板办理，不在 MCP 增加或映射成员写操作。管理写请求绑定目标及当前连接代次，断线后不自动重放不确定结果。
- Web 入口沿用 nodes.html/nodes.js/storage.js/management.js。正式节点从 terminal-prototype/src/bin/wevia.rs 进入 node/http.rs，业务编排在 node/service.rs，SSE 共享采样在 node/events.rs。系统接口见 system.rs 和 system/，Python 专项组件按需要使用 ABI 3 动态库。回环账户、进程启动身份与管理连接代次在执行端校验。
- 成员与接入见 node/mesh.rs、node/mesh_gateway.rs，SSH 控制连接见 node/peers.rs、peer_control.rs。名册缓存保留文件标识与已验证的数据，读取后释放文件句柄，以便 Windows 原子落盘。旧配对迁入失败时保留原连接，并在成员页显示最近一次失败原因。Windows 系统主机公钥探测失败时，复用已有 Git for Windows 的探测器，仍探测本机的实际 SSH 监听端口。存储见 storage/，Codex 通用工作进程见 agent/，安装与更新见 node/update.rs。独立工作进程通过原有状态文件交接，启动候选版本时保持旧安装槽可恢复。
- Windows 的同账户跨会话管理走本机命名管道，管道 DACL 只允许节点账户 SID，远端仍经已授权的 SSH 连接。管道仅接受节点管理请求，保留目标节点和账户核验。普通回环 TCP 沿用进程账户核验。Windows 共享管理员 SSH 公钥由经 UAC 批准的专用服务维护。首次安装和成功切换到新版本后均会主动发起授权。后台升级在当前 Windows 账户的下一次登录继续提示。 无头 Windows 可由运行节点的同一账户在已具备服务安装权限的终端执行 Wevia.exe ssh-grants-install。服务只有固定的公钥投影操作，核对签名名册，保留 OpenSSH 要求的共享文件 ACL。 已安装助手时，共享授权文件的检查、空名册投影和撤权均交给助手。节点、Agent 与终端沿用普通权限。
- 发行包的节点启动、在线更新及跨设备存储接收由 Rust 处理。仓库根的 `workbench_node.py` 用于源码开发和回归验证。新增节点业务接到 Rust 主入口。
- 终端沿用 portable-pty、vt100 与独立的 workbench-terminal；节点重启保留持久终端。Rclone 负责实际存储传输，节点负责缓存、预检、限速和任务状态。保留只读连接池、目录预读、分页与精确缓存失效。节点最多并行两个互不冲突的复制任务。同一云盘共用一个复制名额，参与写入的重叠路径互斥。复制不能覆盖已有不同内容，安装更新和复制互斥。
- 项目登记在有效织域成员间同步，按成员身份区分设备重新入域。项目目录的实际文件与 Agent 会话保存在执行节点。Agent 每轮解析最新目录，已确认退出或更换成员身份时清除旧项目上下文。
- 资源采集、进程管理、节点控制、SSE、存储、Agent 通用运行时分阶段迁移，不按 Rust 占比决定范围。系统原生接口优先复用现有 libc / windows-sys；不重复建设成熟组件。
- Agent 共用节点的 MCP 入口，能力目录见 `terminal-prototype/src/capabilities/`，执行适配见 `node/service/mcp/`，`skills/workbench-remote/` 按需提供各能力用法。任务记录归执行设备和 OS 账户，远端写入核验当前连接代次。保留受管 Claude 会话的 Tasks 协商与票据。验证使用合成 Agent 或协议夹具，不主动调用真实模型。Git 与同步保持原授权、状态和冲突语义。

## 公开仓库

仅公开审查后的源码、合成测试夹具和通用文档。不得提交账号令牌、密钥、主机地址、实际节点 ID、个人路径、运行状态、用户项目、日志、缓存和部署记录；不从其他仓库导入历史。发行配置必须指向本仓库。保留第三方组件已有许可说明。

## 验证

- Rust：cargo test --locked --manifest-path terminal-prototype/Cargo.toml；cargo build --release --locked --manifest-path terminal-prototype/Cargo.toml。
- 原生系统接入：python -B -m unittest -v tests.test_native_system；使用上一步生成的动态库及隔离子进程。
- 节点：tests.test_wevia_capabilities、tests.test_wevia_manage、tests.test_node_performance。存储：tests.test_storage_browse、tests.test_storage_metadata、tests.test_wevia_storage 和 tests.test_native_http。界面：tests/test_*.cjs 对应回归。
- 发行包使用 `python -B tools/build-node-release.py --build-native --with-rclone` 构建，通过 `tools/test-node-package.py` 检查实际 ZIP 的启动、资源采样、存储、终端和更新。优先在自有设备验证，已有平台构建可提供本机缺失的目标产物。
