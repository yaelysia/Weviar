# Weviar 工程指引

Weviar 是设备对等、多平台的节点协作软件，逐步将基础运行时迁入 Rust。普通节点在保留业务协议与旧设备迁移能力的同时，为每个织域维护成员身份和 SSH 授权；Agent 专用 SDK 继续由 Python 适配。使用简体中文沟通和提交。

工作流程、工程边界或验收要求有长期变更时，同步维护本文件。将临时排查和单次部署结果留在本地工作记录中。

## 开发与发行

- 公开仓库 `yaelysia/Weviar` 的 `master` 是开发和发版主线。开发以该分支为基准，通过验证的改动合入该分支。
- 正式版本从 `master` 上通过验收的提交构建。在 `yaelysia/Weviar` 创建版本标签和 GitHub Release，并核对正式资产的平台、版本和 SHA-256。
- 正式发版在 `master` 增加 `wevia-release.json` 的稳定版本，并提交对应 `docs/releases/<version>.md`。现有 CI 全部成功后发布本次验收的 Linux x86_64、Windows x86_64、macOS arm64 ZIP 与 `SHA256SUMS`；普通代码提交不发版。发布任务单独取得写权限，标签固定为验收提交，资产上传完整后才公开 Release；同版本正式资产不覆盖，同提交的未发布草稿可重试。
- 用户要求发版并更新设备时，逐台验证运行中的节点已切换到目标版本且原织域身份仍正常连通。远端节点先更新，控制节点最后更新。目标机无法下载 GitHub 资产时，可通过已有授权连接传送已核验的正式安装包，升级时沿用原运行账户和状态目录。

- 节点安装目录保留当前运行版本和上一个可回退版本。手动升级也遵循此规则。更早版本仍有进程执行或被启动项引用时，先解除引用再清理。

## 工程边界

- Android 原生节点方案见 `docs/ANDROID_NATIVE_PLAN.md`。共享成员/名册与原生认证在 `crates/weviar-core`；Android 平台层在 `android/`。原生成员不伪造 SSH 账号，桌面保留原 SSH 路径。v1 历史签名序列化保持原样；启用 v2 原生资料前，参与同步的节点及 Windows SSH 授权助手都须支持 v2，不在普通启动时自动升级名册。
- 原生入口使用成员绑定的标准 mTLS 和受限 NativeTunnel。执行账户由所属节点固定，远端不能指定账户或代理任意 localhost 管理接口。MCP 继续通过现有能力目录接入，不新增成员写操作或独立 Android MCP 服务。
- 原生对象存储与内容契约见 `docs/ANDROID_A3.md`。Android URI/document ID 留在平台层，跨节点使用绑定成员、授权版本和对象版本的 ObjectRef；FD 只转交一个所有者。手机复制接入现有桌面工作进程与资源记录，原 TaskRef、进度、取消和文件级恢复归实际执行账户；未知结果不自动重放。普通路径、SSH 与云盘仍用既有存储路由。
- Android 测试默认使用合成成员和明确选定的模拟器；真机是否可用以当前用户指令为准。已登记上层项目目录覆盖其子目录，不重复登记实验/缓存目录。中间构建产物集中在忽略目录，阶段结束归档关键结果并清理本次临时文件和进程。

- Pigeons 修订组件随节点包交付；固定上游来源和小补丁见 `vendor/pigeons/`，由现有原生构建脚本编译并记录在 `app/build.json`。组件按修订文件名单独安装到状态目录，保留旧官方缓存。`WEVIAR_RELAY_PROXY` 显式配置 Iroh 的 HTTP(S) 出口；源码/旧包未设置此变量时保留原连接路径。
- 所有节点拥有同一控制面板。Pigeons/Iroh 负责连通，OpenSSH 负责账户授权与主机密钥校验。共享发现只用于定位设备，成员名册用于配置受管访问。本机可从面板或 CLI 生成入域申请码。创建、接纳、退出和退役由面板办理，不在 MCP 增加或映射成员写操作。管理写请求绑定目标及当前连接代次，断线后不自动重放不确定结果。
- Web 入口沿用 nodes.html/nodes.js/storage.js/management.js。正式节点从 terminal-prototype/src/bin/wevia.rs 进入 node/http.rs，业务编排在 node/service.rs，SSE 共享采样在 node/events.rs。系统接口见 system.rs 和 system/，Python 专项组件按需要使用 ABI 3 动态库。回环账户、进程启动身份与管理连接代次在执行端校验。
- 成员与接入见 `node/mesh.rs`、`node/mesh_gateway.rs`，SSH 控制连接见 `node/peers.rs`、`peer_control.rs`。旧配对迁入失败时保留原连接，并在成员页显示最近一次失败原因。成员名册缓存保存文件标识与已验证的数据，并及时释放读句柄供 Windows 原子替换。Windows 系统主机公钥探测失败时，复用已有 Git for Windows 的探测器，仍探测本机实际 SSH 监听端口。
- Windows 的同账户跨会话管理走本机命名管道，管道 DACL 只允许节点账户 SID，远端仍经已授权的 SSH 连接。管道保留目标节点和账户核验。普通回环 TCP 沿用进程账户核验。
- Windows 桌面启动时先核验配置端口的 SSH 主机公钥。服务缺失时引导用户安装 OpenSSH Server，已停止时仅请求启动系统 `sshd`，需要时由 Windows 请求提权。后台启动和在线更新不触发这一步。
- Windows 共享管理员 SSH 公钥由获批的专用服务维护。首次安装由启动提示或手动命令发起。在线更新仅在已安装的助手需要升级时提示，同一助手版本只提示一次。无可见桌面时可在目标机用同一运行账户的管理员终端执行 `Wevia.exe ssh-grants-install`。更新助手保留原有授权记录，运行中的节点检测到助手就绪后重试迁入。共享授权文件的检查、公钥应用及撤权由助手核验并执行。替换公钥文件前先关闭暂存文件句柄，保留原文件锁和 OpenSSH 所需 ACL。节点、Agent 与终端沿用普通权限。
- 存储见 `storage/`，Codex 通用工作进程见 `agent/`，安装与更新见 `node/update.rs`。独立工作进程通过原有状态文件交接，启动候选版本时保持旧安装槽可恢复。
- 发行包的节点启动、在线更新及跨设备存储接收由 Rust 处理。仓库根的 `workbench_node.py` 用于源码开发和回归验证。新增节点业务接到 Rust 主入口。
- 终端沿用 portable-pty、vt100 与独立的 workbench-terminal；节点重启保留持久终端。Rclone 负责实际存储传输，节点负责缓存、预检、限速和任务状态。保留只读连接池、目录预读、分页与精确缓存失效。节点最多并行两个互不冲突的复制任务。同一云盘共用一个复制名额，参与写入的重叠路径互斥。复制不能覆盖已有不同内容，安装更新和复制互斥。
- 成员 SSH 在原路径尚未进入身份核验且连接中断时，可经一个现役成员转发原始 SSH 会话。中转签名绑定来源、目标和中转的入域代次，目标仍独立核验原连接；退役时关闭关联中转。成员大文件下载可并行接收独立字节范围，连接恢复后重试未完成的范围，全部校验后才发布目标文件。
- 项目登记在有效织域成员间同步，按成员身份区分设备重新入域。项目设备列表取自有效名册，远端目录选择依赖当前成员代次、已核验的探测设备 ID 和当前存储连接。项目目录的实际文件与 Agent 会话分别保存在所属节点和执行账户。Agent 每轮解析最新目录，已确认退出或更换成员身份时清除旧项目上下文。
- 项目 MCP 的登记写入统一经过 `Node::operate` 与既有项目同步，保留离线登记语义。绑定 Agent 时在执行节点比对当前项目、主目录路径和成员代次；普通派单保留只读默认、完整参数与原 request_id 收据。项目新协议使用 `project.agent.mcp.v1`，不能静默降级成未绑定项目的普通任务。Claude 原生 id/session 与织域 project_id 分开，后续接口保留实际 owner_account。
- 正文读取缓存表示有界快照：本机普通路径直接读，远端首读复用既有复制、互斥和流量结算，续页重新核验来源身份与元数据。内部读取记录不占用户复制历史，清理前先结算已下载流量。完整图片通过 MCP ImageContent 返回；字节分片保持结构化数据，读取上限在实际解码前实施。
- 资源采集、进程管理、节点控制、SSE、存储、Agent 通用运行时分阶段迁移，不按 Rust 占比决定范围。系统原生接口优先复用现有 libc / windows-sys；不重复建设成熟组件。
- Agent 共用节点的 MCP 入口，能力目录见 `terminal-prototype/src/capabilities/`，执行适配见 `node/service/mcp/`，`skills/weviar/` 按需提供各能力用法。任务记录归执行设备和 OS 账户，远端写入核验当前连接代次。保留受管 Claude 会话的 Tasks 协商与票据。验证使用合成 Agent 或协议夹具，不主动调用真实模型。Git 与同步保持原授权、状态和冲突语义。

## 公开仓库

织域 CC 在执行账户上浏览目录，通过 PTY 运行交互式 Claude Code。网页和终端使用同一个原生会话 ID。会话的模型、权限、指令及项目文件引用由 CLI 处理；中文命令说明、浏览器附件上传、原生日志用量、额度恢复续接及重置卡浏览器由网页辅助。织域能力安装在执行账户的用户级 MCP。已有协作台会话、附件及原任务收据保留其归属。独立协作台的文件同步与验证流程只供原部署使用。

仅公开审查后的源码、合成测试夹具和通用文档。不得提交账号令牌、密钥、主机地址、实际节点 ID、个人路径、运行状态、用户项目、日志、缓存和部署记录；不从其他仓库导入历史。发行配置必须指向本仓库。保留第三方组件已有许可说明。

私有集成及其源码、配置、凭据和隧道运行状态留在本地。公开仓库和节点发行包提供 Weviar 的通用能力。

根 `README.md` 保留项目定位、快速开始和文档入口。随包的 `NODE-README.md` 记录用户操作与兼容说明。Agent 参数以工具 Schema 和 Skill 参考指南为准。审计摘要保留公开的修复和回归入口。临时路径、日志、单机测量和部署清单留在本地工作记录中。

## 验证

小改动优先运行覆盖变更及其相关风险的定向测试。根据影响面扩大验证范围，复用对应提交的 CI 结果和通过验收的产物。已有充分验证时停止重复运行。

- CI 固定 Rust 1.100.1；节点主矩阵使用 Python 3.12，Linux 前端使用 Node 24，旧 Git 容器使用发行版 Python。Rust 测试与 release 构建分别检查退出码；缓存仅加速依赖和已校验的 Rclone 下载，每次仍验证当前提交并生成本次发行包。
- 同一 PR 的新提交取消其过期运行，主线和手动验收保持独立。仅修改根 `README.md`、`AGENTS.md` 或 `docs/` 的普通说明时跳过自动工作流；`NODE-README.md`、Skills、发行配置和代码变更继续保留三平台验证。手动运行始终完整验证。
- 界面回归通过 `python -B tools/test-ui.py` 从仓库根按文件独立执行 `tests/test_*.cjs`；浏览器用例需要 Chrome/Chromium。原生库、真实 SSH 和发行版 Rclone 的用例在各自依赖就绪后执行，不能将缺少本组依赖造成的跳过视为验证通过。
- 公共工具保留独立名称与行为契约，目录分组和分页核对集合及唯一性，不在多处复制能力总数。Skill 必需指南保持存在，允许增加其他指南，并验证链接、打包和安装内容一致。
- Rust：cargo test --locked --manifest-path terminal-prototype/Cargo.toml；cargo build --release --locked --manifest-path terminal-prototype/Cargo.toml。
- 原生系统接入：python -B -m unittest -v tests.test_native_system；使用上一步生成的动态库及隔离子进程。
- 节点：tests.test_wevia_capabilities、tests.test_wevia_manage、tests.test_node_performance。存储：tests.test_storage_browse、tests.test_storage_metadata、tests.test_wevia_storage 和 tests.test_native_http。界面：tests/test_*.cjs 对应回归。
- 名册与项目见 `node::mesh::tests` 和 `tests.test_native_mesh`，覆盖缓存读取后的名册替换、旧配对迁入和成员项目可用性；项目 MCP 首启、续接与收据见 `tests.test_project_agents_mcp`，使用合成 App Server。需打开监听的回归使用隔离状态目录和回环端口，结束后退出测试进程并清理临时目录。
- 发行包使用 `python -B tools/build-node-release.py --build-native --with-rclone` 构建，通过 `tools/test-node-package.py` 检查实际 ZIP 的启动、页面资源、资源采样、存储、终端和更新；页面资源的 HTTP 响应须与解压包中的静态文件一致。Linux CI 另传 `--browser`，用实际 HTTP 页面验证本机信息和临时目录浏览；复用本次节点及 ZIP，不使用真实账号、模型或外部设备。优先在自有设备验证，已有平台构建可提供本机缺失的目标产物。
