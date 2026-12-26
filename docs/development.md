# 开发、验证与发布

长期目标和必须遵守的边界见 [AGENTS.md](../AGENTS.md)。本页记录已经用过的操作和遇到的失败条件。

从源码运行 Claude Code 控制台时，Codex 派单与发行包共用 Rust 工作进程。已有节点绑定的 `workbench` 可直接使用。需要验证当前源码时运行 `cargo build --locked --release --manifest-path terminal-prototype/Cargo.toml --bin workbench`。Claude Code 的原生历史与交互仍由 Python 适配。

## 本地合并与发版

1. 若用户指定本地合并，先核对工作区已有改动，在本地合入 PR 并确认结果包含应发布的两边修改。版本配置与发布说明在合并后的 `master` 提交。
2. 稳定版更新 `wevia-release.json`，提交同名 `docs/releases/<version>.md`。完整 CI 通过后，发布当次验收的 Linux x86_64 和 Windows x86_64 ZIP 和 `SHA256SUMS`。发布任务单独取得写权限。
3. 小修可发 `X.Y.Z-alpha.N`。在发行配置里用 `alpha_checks` 选与改动匹配的 `updates`、`sftp` 或 `ui`。`package` 作业构建两个实际 ZIP，冒烟和定向回归通过后立即发布 GitHub Pre-release，不等其他作业。完整回归在后台复用本次 ZIP。后台失败时暂停分发，按影响决定已安装节点是否需要回退。转为稳定版时移除 `alpha_checks`。
4. 检查失败且尚未创建标签和 Release 时，修好后保持原 Alpha 版本号推送 `master`。`plan` 会重新走快发验收。正式版验收失败且没有标签时，可在修复提交末尾单独加一行 `Release-Retry: vX.Y.Z`，与当前正式版本精确匹配后重走完整发布流程。若有尚未公开的 Android 草稿，核对源码与摘要后将草稿目标切到修复提交。若已有标签且发布步骤失败，从原提交的 Actions 运行重试失败作业，复用该提交的未发布草稿。

同时发布 Android 时，用产品签名离线构建并按 [Android 验包步骤](../android/README.md) 核对 APK。将 SHA-256 小写摘要填入 `wevia-release.json` 的 `android_sha256`。推送后，在发布作业开始前创建指向该提交完整 SHA 的同名 GitHub Release 草稿，上传 `weviar-android-<version>-arm64-v8a.apk`。发布作业核对 GitHub 返回的 APK 摘要并保留原文件，三个安装包共用 `SHA256SUMS`。若缺少 APK，补齐同一草稿后重试失败作业。只发桌面版时移除该字段。

发布后用一条命令核对实际状态。

```text
python -B tools/prepare-node-release.py status --revision <提交或标签>
```

`--revision` 默认是 `HEAD`。脚本查询该提交在 `master` 的推送工作流，失败时列出失败作业和步骤。脚本核对标签指向、发行类型、资产列表及 `SHA256SUMS`，并将 Android 包摘要与发行提交比对。命令需要 `git` 和已登录的 `gh`，只下载校验文件。

已配置 GitHub 完成事件时等对应运行的通知。当前入口收不到事件时，给工作流留足执行时间，再运行上述命令核对。Alpha 已公开即可交付，后台完整回归的结果单独跟进。

## 选择验证入口

[入口与回归对照](behavior.md)按用户入口列出应保留的功能、失败语义和测试。比较维护前后的源码规模时，可在安装了 Pygments 2.19.2 的开发环境运行 `python -I -X utf8 tools/measure-source.py <提交> --files`。统计 Git 快照中去掉空行、词法注释和文档字符串后的物理行、非空白字符、文件数；排除第三方目录、锁文件、Markdown 和 Git 元文件。运行源码包含源码兼容入口和内联测试，独立用例、工具示例、声明分别列出。分类按文件而非发行包，移动文件不改变总量。字符数用于复核排版变化，不能替代行为和性能对照。

先锁定需要验证的行为和能观察到的结果，再选择入口。测试只覆盖能回答该问题的路径。仅改说明时核对文档差异。同一目标的编译和回归已有 CI 证据时，复用结果。确实需要在本机或 WSL 运行重任务时，避免重负载任务重叠，并确认隔离进程在结束后退出。临时截图、日志、测试包和交接草稿随任务清理。可复现的问题保留最小用例，长期约束更新到对应文档，已结束的阶段不再另存过程记录。

| 要查的问题 | 已有入口 |
| --- | --- |
| 原生运行时特定行为 | `cargo test --locked --manifest-path terminal-prototype/Cargo.toml <过滤条件>` |
| 原生系统接入 | `python -B -m unittest -v tests.test_native_system`，复用对应的动态库及隔离子进程 |
| 整组节点回归 | `python -B tools/test-node.py` 并行运行全部节点用例，需要已构建的程序和发行版 Rclone。加上名称可只跑一部分，例如 `tools/test-node.py native_http native_mesh.ProjectRegistryTest` |
| 节点能力、管理、性能 | 按问题选 `tests.test_wevia_capabilities`、`tests.test_wevia_manage` 或 `tests.test_node_performance` 中的用例 |
| 存储浏览、元数据、读写 | 按问题选 `tests.test_storage_browse`、`tests.test_storage_metadata`、`tests.test_wevia_storage` 或 `tests.test_native_http` 中的用例 |
| 名册、项目同步、项目 Agent | `node::mesh::tests`、`tests.test_native_mesh`、`tests.test_project_agents_mcp`，项目 Agent 使用合成 App Server |
| 界面 | 先按[前端界面规范](ui-guide.md)自查。从仓库根运行对应的 `tests/test_*.cjs`。需要完整界面回归时使用 `python -B tools/test-ui.py`。浏览器用例复用 `tests/browser.cjs` 的 `pageTest`，在真实页面上替换网络边界。用 `panelApi` 验证节点路由、POST 与当前令牌，用 `consoleApi` 模拟协作台，用 `panelEvents` 交付状态帧。场景里的 `check` 失败即使被页面捕获也会报错。用 `CHROME_BIN` 指定 Chrome/Chromium，`--group browser` 单跑浏览器组 |
| 手头已有的发行 ZIP | `python -B tools/test-node-package.py <ZIP> --smoke --require-rclone`。修改冒烟脚本的判断时，可用这个入口直接复现 |
| 实际发行包的完整验收 | 用 `python -B tools/build-node-release.py --build-native --with-rclone` 构建。`tools/test-node-package.py` 验证启动、页面资源、资源采样、存储、终端和更新，Linux CI 用 `--browser` 验证实际 HTTP 页面 |

主控台的脚本与样式只允许 [wevia-panel.json](../wevia-panel.json) 中的相对文件名。添加或移除资源时同步修改 `nodes.html` 和这份清单。Rust 在构建时生成精确的 GET 路由，Python 和 PowerShell 源码兼容入口从同一清单建立映射。页面引用、文件内容和 MIME 类型由 `agent_console`、`windows_compat` 和实际发行包分别核对。独立协作台继续使用自己的资源范围。

实际 ZIP 的冒烟验证隔离节点能启动，健康接口返回匹配的版本、协议和状态标识，页面响应与包内文件一致。首次启动尚未入域时织域端点允许为空。完整包验收复用此次构建及 ZIP。Rust 测试和 release 构建分别核对退出码，release 构建可用 `cargo build --release --locked --manifest-path terminal-prototype/Cargo.toml`。依赖可用后运行真实 SSH、发行版 Rclone 和原生库相关用例，缺依赖导致的跳过要如实记录。

桌面包的启动器、终端程序、系统库、网络组件和 Rclone 路径由 [PackageFiles](../tools/node_package.py) 按目标平台声明。构建、解包回归和发布前资产检查共用此清单。平台、文件内容、执行权限、版本和许可证仍由各入口单独核对。计算清单和构建缓存的文件摘要时分块读取，Python 3.10 也可运行验包测试。

CI 固定 Rust 1.100.1。节点回归使用 Python 3.12，Linux 前端使用 Node 24，旧 Git 容器使用发行版 Python。发行包绑定验收提交。同一 PR 的新提交取消旧运行。仅修改根 `README.md`、`AGENTS.md` 或 `docs/` 的普通说明时跳过自动工作流。`NODE-README.md`、Skills、发行配置和代码变动保留 Windows 和 Linux 验证，手动验收运行完整流程。

### CI 作业

| 作业 | 内容 | 谁等它 |
| --- | --- | --- |
| `package` | 构建两个平台的 ZIP，冒烟并跑实验版定向回归 | 实验版、正式版 |
| `node` | 用同一 ZIP 验证安装包，再运行 `tools/test-node.py` | 正式版 |
| `native` | 原生运行时的 Rust 测试。Linux 另在 Ubuntu 22.04 容器里用 Git 2.34.1 验证派单与历史对齐 | 正式版 |
| `core` | 共享核心与中控 AI 的 Rust 测试 | 正式版 |
| `checks` | 前端回归与发布脚本 | 正式版 |
| Android APK 验证 | `android/` 或共享核心改动时编译并验包，单独的工作流 | 无 |

- 两个网络组件（`tools/network_components.py`）按源码、补丁、工具链和构建步骤的摘要复用。组件先通过自身测试才会被记录，任何输入变化都会重新编译和测试。
- `tests/` 下新增的 `test_*.py` 默认进入 Linux 节点回归。Windows 只重复依赖系统差异或直接驱动发行程序的部分，清单在 `tools/test-node.py`。旧协作台的文件同步模块不进入发行包，相应测试列在该脚本的 `retired` 组，CI 不运行。成员出借带宽的用例依赖机器有余力，在其余用例跑完后单独运行。
- Windows 旧安装迁移用 `tests/test_wevia_update.py` 的临时安装槽、合成发行源和 `check_powershell`。原生命令保留退出码及两路 UTF-8 输出，GitHub CLI 在禁用提示的子进程中只取成功输出。两者共用超时回收，升级失败时通过真实启动器核对运行版本与原状态目录。
- 前端快速回归每次并行运行两个独立的 Node 进程，浏览器脚本逐个执行。由 `tests/frontend.cjs` 的 `controls()` 隔离元素和事件，`loadScripts` 加载页面脚本，异步用例交给 `checkAsync` 验证是否真正结束。模拟请求在 10 秒内没有完成会报错。实际布局、滚动和浏览器焦点另用 Chrome 验证。
- 协作台的工具详情与任务输出共用 `session-ui.js` 的 `openExecution`。继续读取时只追加新文本，切换详情后原请求不能再改写内容和按钮。工具读完隐藏按钮，任务读完仍可刷新。回归见 `tests/test_session_async.cjs`。
- 本地 HTTP 夹具由 `tests/ports.py` 管理回环端口、线程和关闭顺序。源码节点用 `source_node_port` 在临时端口响应，普通单次请求用 `loopback_request` 读完正文并归还连接。验证推送、连接复用和中途关闭时，测试自行控制套接字。协作台测试复用 `tests/test_dashboard.py` 的 `console_server`、`CONSOLE_AUTH` 和 `write_headers`，实际校验控制台实例凭据、HTTPS 来源和 CSRF。
- 控制台 TLS 与定位测试使用 `tests/ports.py` 的 `console_identity()` 或 `console_home()` 隔离用户目录。`tools/test-node.py` 会给两个桌面平台传入本次构建的会话服务路径，验证浏览器和 Agent 能续接同一会话。
- 协作台项目测试复用 `tests/test_dashboard.py` 的 `ProjectCase`，只在个别用例中需要项目时调用 `workbench(self)`。同步测试可用 `SyncCase` 或在指定步骤进入 `fixture.local_transfers()`。这些夹具在登记项目之前就注册清理，初始化失败也会还原状态和传输函数。
- `tests/test_native_mesh.py` 的 `MeshNode.group` 与 `CatalogNode.group` 为每组进程分配一个临时路由目录，所有节点结束后再清理。传输用例用 `MeshNode.storage_group` 取得本次构建的 Rclone，先设置夹具再启动。只需成员通道时使用 `CatalogNode`，它不启动 SSH 服务。
- Linux 成员和会话测试通过 `tests/ssh_fixture.py` 启动回环 OpenSSH，限定测试账户、公钥和本机转发。成员测试保持 PAM、交互终端和 SFTP，支持免密 `sudo` 的 CI 使用特权监控进程，其他环境直接验证当前账户。会话测试保留严格文件权限检查和独立的临时公钥文件。完整 Linux 套件另含 `account_boundaries`，需能用 `sudo -n -u nobody` 启动其他 UID 的临时对端。
- 用例会同时运行。夹具需要先定端口时使用 `tests/ports.py` 的 `free_port`，不要依赖进程在极短时间内启动。
- 编译缓存只由 `master` 写入，PR 只读。仓库缓存上限为 10 GB，超过后 GitHub 会先删最久未用的缓存。

## 设备、Skill 与重复操作

- 用户要求更新设备时，先更新远端，再更新当前控制节点。逐台核对运行版本和原织域身份。目标无法下载 GitHub 资产时，用已有授权连接传送已核验的包，沿用原账户和状态目录。保留当前和上一安装槽，清理更早版本前先解除正在运行的进程和启动项引用。
- Skill 更名时同时核对随包文件、引用指南和目标执行账户实际发现的名称。新版本安装后，将旧托管副本移出发现目录并保留用户维护的内容。安装报拒绝访问时，先核对执行账户和失败路径的权限。
- 自动化从实际反复做过的步骤提取。发布状态和校验和核对已归入 `tools/prepare-node-release.py`。计划、构建冒烟、定向回归、资产校验和正式上传继续走现有脚本及 CI。后续遇到同一个机械步骤反复手动执行时，把明确的输入、输出和失败条件收到已有入口。仍需判断的步骤留在相应流程里，单次日志和部署记录留在本地。
