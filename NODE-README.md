# Wevia（织域）节点

Windows、Linux 和 macOS 设备可独立运行节点。节点面板在本机的 `http://127.0.0.1:18769/` 监听，节点之间使用 Pigeons 连接现有 OpenSSH。Iroh 会选择 IP 路径或公共中继。

从 [GitHub Releases](https://github.com/yaelysia/Weviar/releases/latest) 下载对应架构的安装包。按发布页实际提供的平台选择 `wevia-windows-*`、`wevia-linux-*` 或 `wevia-macos-*`。

各节点更新后，设备探测、共享目录和远程管理复用已有 SSH 控制连接。面板通过实时推送更新设备、资源和传输状态。运行环境页可主动刷新版本，进程搜索使用后台快照，结束进程时实时核对身份。Rclone 在配置不变时复用云盘浏览、容量和复制预检所用的连接，复制前仍核对来源与目标。

## Windows 节点包

解压到本机目录，双击 `Wevia.exe`。节点服务使用包内 Rust 程序。包内 Python 供可选 Claude 控制台使用。首次启用或探测时会核对本机 Pigeons 版本，按需下载并校验 v0.2.4。Windows ARM64 使用系统的 x64 仿真运行上游 Windows x64 传输程序。

双击启动或在桌面运行 `Wevia.exe start --open` 时，织域会检查配置的 SSH 端口能否返回有效的主机公钥。缺少 OpenSSH Server 时，可从提示打开 Windows「可选功能」，安装后重新打开织域。服务已安装但停止时，织域会尝试启动 `sshd`，需要管理员权限时由 Windows 弹出 UAC。服务已启动但端口不可用时，提示会列出织域正在探测的端口。也可以先使用本机面板，之后再配置入域。

命令行可用 `Wevia.exe start --ssh-port 22` 启动节点和 SSH 接入，或用 `Wevia.exe stop` 停止面板。节点列表、公钥、主机信任和连接设置保存在本机 `%LOCALAPPDATA%\ClaudeWorkbench\pigeons`。

### Windows 共享管理员 SSH 授权

使用 Windows OpenSSH 共享管理员授权文件时，织域通过专用助手维护成员公钥。首次双击启动时可通过 UAC 安装助手，也可从「织域成员」点击「设置 Windows 管理员 SSH 授权」。在线升级仅在需要安装或更新助手时提示。升级进程没有可见桌面时，提示安排在同一账户下次登录。使用 OpenSSH 用户私有授权文件的普通账户可直接沿用自己的授权文件。

无头 Windows 节点可用运行织域的同一账户，在目标机已有管理员权限的远程 PowerShell 中，从新版启动器目录执行以下命令。使用自定义状态目录的节点请选带 `--state` 的写法，沿用实际运行目录。

```powershell
.\Wevia.exe ssh-grants-install | Out-Host
.\Wevia.exe ssh-grants-install --state 'D:\Wevia State' | Out-Host
```

执行其中一条即可。终端显示「织域 SSH 公钥授权助手已就绪」后，正在运行的节点会自动发现助手并继续应用成员授权。后续开机和常规在线更新沿用现有助手。首次安装从启动提示或上述命令发起。已安装的助手确需升级时，同一助手版本只提示一次。

如果仍在使用 0.8.23 或更早版本安装的助手，请用上述方式更新一次。更新会保留原有授权记录，等待更新期间可以继续使用尚未迁入的旧配对。

## Linux 和 macOS 节点包

解压后运行 `./wevia`，普通节点直接使用包内 Rust 程序，跨设备连接需要 OpenSSH 客户端。使用可选的 Claude Code 控制台时需要 Python 3.10+。无桌面环境可运行 `./wevia start`，停止时运行 `./wevia stop`。可在「本机连接设置」启用接入，或启动时加 `--ssh-port 22`。

## 跨节点复制与更新包分发

新版成员间普通复制由目标拉取、源端推送或接入节点执行；也可通过文件操作的右键菜单指定满足两端访问条件的执行节点。任务详情与取消归实际执行端，本机槽位不包含远端任务。受管写入完成后资源所属节点刷新受影响目录。云盘按实际所属设备展示，同名云盘不合并凭据、策略或流量。旧成员按已有能力使用原接口，不会被标记为支持新版派单或受管租约；Windows 受管 SFTP 使用系统原生服务与 OpenSSH TCP 转发，绕开持续 SSH exec 输入问题；归档接收器同样参与所属端路径仲裁。

单节点或批量更新可选择成员提供正式发行包：提供端按目标平台下载并校验，目标无需自行访问 GitHub，重新校验后沿用原试运行与回滚。已受理的单目标分发不依赖浏览器继续打开；等待安装结果时保留原任务编号，提供端完成分发后再更新自己。首次升级不支持代下载安装的旧节点仍使用原在线更新或手动正式包迁移。

## 创建与加入织域

首次使用可在「设备 → 织域成员」创建织域。在新设备上点「生成申请码」，把申请码粘贴到任一现有成员面板，核对设备名称和 ID 后点「接纳设备」。各成员分别持有自己的私钥，连接资料和公钥随名册同步。

无头 Linux 可以用节点运行账户在命令行生成申请码，再到现有成员的面板接纳。

```bash
./wevia start --ssh-port 22
./wevia join-request
```

将 `22` 换成 `sshd` 的实际端口。命令只输出可复制的申请码，有效期为 10 分钟。若启动时指定了 `--state` 或 `WEVIA_LOOPBACK_PORT`，生成申请码时沿用相同设置。

节点默认使用当前账户的 `~/.ssh/authorized_keys`。Windows 管理员账户使用[共享管理员 SSH 授权](#windows-共享管理员-ssh-授权)。使用自定义 `AuthorizedKeysFile` 的部署需将相应标准文件列入 sshd 接受的路径。

### 旧配对自动迁入

保留原状态目录，在配对双方使用支持迁入的版本。原有可信配对会在对端可达、双方 SSH 授权可用时自动迁入。等待期间原有配对可以继续使用。仅通过共享目录发现的设备仍需走正常接纳流程。

- **等待自动迁入**显示待处理的旧配对，以及系统最近一次记录的失败原因。若提示更新 Windows SSH 授权助手，请在报错的设备上完成更新。若提示取不到主机公钥，请核对该节点配置的本机 SSH 监听端口。Windows 系统自带的 `ssh-keyscan` 失败时，织域会尝试使用本机已有 Git for Windows 附带的探测器。
- **本机授权**显示本机是否已应用成员公钥。**成员变更等待同步**显示尚未确认收到名册变更的成员。实际 SSH 登录结果见设备连接详情，可用「重新探测」刷新。

如果只有发起端保存旧配对，而且对端的旧公钥由用户手工维护，织域会先用 `ssh-keygen -Y` 验证旧密钥，再由原 OpenSSH 服务验证账户权限。手工公钥继续保留。

## 停止、退出与退役

「停止本机服务」保留成员身份，重新启动即可恢复。「本机退出织域」结束本次入域身份。在任何有效成员的「织域成员」页可退役指定设备，包括长期离线的设备。其他成员在取得变更后清除织域托管的授权和连接，设备以后可用新申请码重新加入。重新加入会同时更换成员签名密钥和 SSH 登录密钥。手工配置的 SSH 授权以及执行设备上已经受理的持久任务保留原有生命周期。

若还原设备副本造成身份冲突，面板会单独列出冲突记录，暂停这些身份的业务访问。在另一台有效成员上核对设备 ID 和入域身份，退役应淘汰的那一项后，其余有效成员可恢复访问。

普通成员变更的签名历史最多 2,048 条。将达到上限时，节点会保留退出和退役所需的空间。停止服务、日常连接和没有变化的名册同步不会按次数消耗普通变更额度。

## 远程终端与能力

从任一节点的面板选择成员设备并点「打开终端」。协作台使用现有 SSH 身份和主机指纹打开原生交互式终端。对端 Shell、用户权限和可访问的项目由对端 SSH 配置决定。

节点检测到 `workbench-terminal` 服务正在运行后，会公布「终端会话」。在设备页打开「管理会话」，可以新建、接回和结束会话。关闭窗口或按 `Ctrl+]` 会离开查看，目标设备上的终端继续运行。再次接回时，新窗口接管终端，先前的查看连接会关闭。会话跟随目标设备和 SSH 用户。设备重启会结束正在运行的终端。

节点启动时会从包内 `terminal-bin/<平台>-<架构>/` 安装并启动会话服务。本地开发可用 `cargo build --release --locked --manifest-path terminal-prototype/Cargo.toml` 构建，再把对应平台生成的文件放到 `output/terminal/<平台>-<架构>/`。Windows 使用 `workbench-terminal.exe`。已有会话继续由原进程管理。Windows 锁定运行中的程序时，节点在下次启动时重试安装新版。更新对端后，在设备面板重新探测即可读取新能力。

在目标平台从干净的 Git 提交运行 `python -B tools/build-node-release.py --build-native --with-rclone`。构建器调用 Cargo，记录当前提交、发行版本和三个二进制的摘要，再核对平台、架构和 Windows 随包运行时。重复打包可复用同一提交生成的 `output/terminal/<平台>-<架构>/` 及其中的 `build.json`。默认打包本机平台，可重复传 `--platform` 指定所有预期目标。缺任一目标会报错。带存储组件的包用 `python -B tools/test-node-package.py <ZIP> --require-rclone` 验证。例如 Apple Silicon 使用 `output/terminal/darwin-arm64/`，Linux ARM64 使用 `output/terminal/linux-aarch64/`。

## 统一工作区界面

中控台的设备、存储、项目、连接设置及终端工作区使用同一顶部导航。设备侧栏区分当前设备、织域成员和等待迁入的旧连接；连接详情在右侧展示，工具栏可收起侧栏或详情。连接设置按名称、SSH 接入、织域成员、Agent、Claude Code 和版本更新分类；切换分类不会重建未保存的输入。

织域成员表展示设备、SSH 账号、本机授权及最近连接状态；Claude Code 分类可直接打开本机已公布的节点控制台。织域更新分类同时显示本机服务退出入口以及更新安装与复制互斥的说明。

终端会话以表格显示执行端返回的会话 ID、PID 和连接状态。选中会话后可用工具栏接回或结束，也保留行内操作。结束仍需明确确认，实际终端保持由原生会话服务管理。读取失败后可刷新重试；已有列表会标明是上次结果。SSH 终端工作区可从工具栏或主体卡片打开系统终端，连接命令仅在节点实际返回后可复制。窄屏的成员与会话表格会将操作换行。

Claude Code 继续使用独立控制台，采用与中控台相同的灰蓝色外观、顶部工具栏和项目侧栏。右侧详情与用量弹窗共用原有实时数据；点击用量仍可查看完整 Token 统计。旧同步协作台保留原有功能和设置。设备名仅用于显示，不改变连接、账户和会话路由。

### 设备资源

「总览」独立比较本机与成员节点的 CPU 占用、逻辑核数、可用内存、GPU 显存及各挂载卷容量，点击设备可打开其详情。设备页仅显示所选设备，横向硬件卡片、磁盘表和能力入口与连接详情并列。存储页导航中的磁盘与云盘行以及当前目录上方显示容量；按设备平台匹配挂载卷路径，离线或过期资源标注上次采样。Rust 节点直接采集 CPU、物理内存、进程及各挂载卷容量。Linux 仍按挂载表筛选本地卷并去重，macOS 使用系统挂载表，Windows 枚举本地固定及可移动磁盘。卷可用空间按当前系统接口返回，Unix 保留块与已用空间分开计算。可用内存采用 Windows 可用物理页、Linux MemAvailable、macOS 空闲与不活跃页估算（均已含可回收部分）；支持时分别展示空闲及预计可回收部分，不重复相加。Windows 通过系统性能计数器读取空闲与清零页，计数不可用时仅展示可用总量。CPU 首次采样没有前一个计数，显示未知，后续按相邻样本计算。进程结束由 Rust 使用 PID 启动身份与平台原生进程句柄、pidfd 或 macOS audit token 执行，不使用缓存 PID 直接终止。源码开发环境未编译或未安装原生库时暂保留 Python 路径。GPU 面板仅展示已识别的独立显卡：Windows 优先 DXCore 硬件与集显属性，Linux 优先系统现有 Vulkan 工具的设备类型，回退时仅识别已知独显型号；Apple Silicon 统一内存不列为独显。NVIDIA GPU 在可用的 nvidia-smi 下提供利用率与显存，其他独显缺少遥测时显示未知。未知或无法分类的型号不冒充独显。逻辑卷可能共享同一物理存储池，不汇总为物理总容量。

采样在后台按 15 秒间隔刷新，远端资源沿既有 SSH 节点探测返回，不经共享目录传播。首次采样、旧节点或不支持的指标显示未上报；对端断开后显示上次采样与时间，超过 60 秒的样本标为上次采样。无需为查看资源安装额外依赖。

## 存储

打开中控台的「存储」即可浏览本机、成员设备和 Rclone 远端。左侧列出本机实际可用的快捷目录和磁盘。双击文件夹进入下一级，点击地址栏的路径段可返回上级，也可以直接输入路径。搜索框在当前目录的全部项目中查找名称；「排序」和「视图」用于调整显示顺序以及切换详细信息和大图标。多个标签页可分别保留目录和浏览历史。

选中一个文件或文件夹，点击「复制」，切换到目标目录后点击「粘贴」。也可以打开「双栏」，在一栏选择项目、另一栏打开目标目录，再从选中项目的一栏点击「复制到另一栏」。复制开始后会自动展开「传输」，可查看进度、来源、目标、失败原因和逐文件明细，也可以按任务取消。每个节点最多同时进行两项复制。两项任务可以读取同一个来源，但任一任务的目标都不能与另一项的来源或目标重叠。同一个云盘远端一次只能参与一项复制，上传和下载共用这个名额。遇到旧任务记录不完整或对端无法确认实际路径时，面板会说明原因。

同一目录在 10 秒内可复用一次扫描，后续翻页会直接定位到上次的游标。本机文件名需要 Rclone 转义时，面板显示转义后的名称。Rclone 无法按显示名称读取的项目会提示在本机重命名。云盘的同名项目会逐项显示。遇到同一目录中完全同名的项目，请先在存储服务中重命名，再从资源管理器打开或复制。对提供对象标识的文件，复制前会核对选中的文件。仅传路径的旧客户端沿用 Rclone 的路径解析行为。节点最多缓存 48 个目录，共享 64 MiB 预算，每个目录保留最近两种搜索或排序结果。要立即查看其他程序写入的文件，点击「刷新目录」。复制结束后节点会清除目录快照，已打开的目标目录和受影响的子目录会重新读取，取消或部分失败时也能看到已写入的文件。超出缓存上限的大目录仍可完整搜索和分页。

浏览器内存保留最近 48 个目录页（最多 4 MiB、5 分钟），按来源、连接、路径、搜索、排序和游标区分。返回或打开已预读目录时先显示上次结果，后台核对；刷新失败时明确标注旧结果，复制和粘贴须等本次读取成功。悬停目录或存储入口可预读，初次打开存储时预读少量在线成员设备根目录；一次最多一项预读。较新的查询可以越过一个尚未结束的旧查询，每栏最多两个在途请求，节点仍最多同时处理四个目录请求。设备名称和连接状态随中控台更新。连接身份或 SSH 账号变化时，旧浏览记录和复制引用失效，后端在启动传输前再次核对连接标识。

本机路径直接访问，成员设备复用已有 OpenSSH SFTP。首次访问设备前先在设备页探测，文件传输复用已确认的主机密钥。已探测的成员设备浏览使用 Rclone 原生 RC/SFTP 连接池复用同一 SSH 子系统，避免进入每个目录都新建连接。最多保留四个按连接身份隔离的读取进程，空闲两分钟回收，成员退役或连接失效时关闭对应进程。RC 仅绑定本机回环随机端口并使用随机认证凭据；旧节点仍可使用，无需额外依赖。自定义 Rclone 全局参数、异常路径或过大的响应沿用原 CLI 读取。首次建连和真正未缓存目录仍取决于网络与目标文件系统。

两端升级后，在同一台成员设备的目录之间复制时，至少 1 MiB 的普通文件，以及最多含 2,048 个普通文件和子目录的目录，可以由该设备就地复制。控制端传送命令、进度和少量 SFTP 校验数据。目标设备使用该成员的 SSH 账户执行。节点通过 SFTP 核对源位置和目标写权限。Linux 和 macOS 还会比较两种写入方式生成的文件权限，复制目录时也比较目录权限。权限不同就使用常规 SFTP 复制。核对期间会在相关父目录创建并清理临时文件，父目录时间可能随之变化。

从本机向成员设备的新目录上传大量小文件时，节点可把文件打成临时 ZIP，一次发送，再由目标设备的 Rust 接收器写入。此路径用于至少 128 个普通文件、最多 16,384 个文件和子目录、单文件不超过 1 MiB 且总内容不超过 64 MiB 的目录。已有目标目录、含特殊文件的目录和仅开放 SFTP 的账户使用常规复制。

当前节点账户已有的 Rclone 远端会出现在位置列表。可以使用系统的 `rclone config`，或包内 `app/tool-bin/<平台>-<架构>/rclone`（Windows 为 `rclone.exe`）配置云盘。凭证由该账户的 Rclone 配置保管。带存储组件的发行包用 `python -B tools/build-node-release.py --build-native --with-rclone` 构建，节点也支持 PATH 上的 Rclone。

同一节点的云盘容量由资源总览、云盘管理和存储页共用。网页刷新时先读取节点已有采样，过期时标为「上次采样」并后台更新。Rclone 配置变化后按新配置重新查询。

复制遇到同名文件时会保留原文件并提示冲突，从而覆盖远端无法核对内容的情况。可以更换目标目录或处理冲突后重试。复制目录时会在目标支持的情况下保留空目录。传输由独立进程执行，面板重启后仍可查看进度、取消复制和查看逐文件结果。最近 12 个任务保存在状态目录的 `storage-transfers/`。部分文件发生冲突或取消时，已经复制的文件会保留。全部复制任务结束后可安装织域更新。文件和 Git 同步沿项目已有规则配置。

原有 Iroh 路径连不到现役成员时，织域会尝试经其他现役成员转发同一个 SSH 会话。中转设备需要支持此能力，目标设备仍按原成员身份、账户和主机密钥校验。设备详情显示「织域成员中转」。

从成员设备复制至少 32 MiB 的单个文件到当前节点的普通路径时，最多三个分片并行下载。短时断线只重取尚未完成的分片。目标端核对来源元数据和分片摘要，通过后一次性发布文件并记录 SHA-256。目录、云盘及其他复制仍使用原有传输流程。

### 云盘管理

「云盘管理」独立工作区（也可从存储工具栏进入）列出当前节点运行账户已配置的 Rclone 远端。列表直接显示容量、今日及本月上传下载用量与剩余额度；选中云盘可查看近七日流量图表和每日明细、当前速率与限速。点击「编辑限制」才进入配置。容量通过 Rclone about 查询。服务商未单列可用量、已提供有效总量和已用量，且未报告独立占用的回收站或其他存储时，按差值显示约可用容量。缺少计算依据时显示未知，无需扫描文件树。查询按需并发两项，结果短时缓存，可手动刷新。

每个云盘独立设置上传、下载日额度与月额度（GiB）、限速（MiB/s）、固定 UTC 偏移时区及每日重置时刻，月额度在每月 1 日的相同时刻重置。留空为不限，额度 0 禁止该方向的新增复制。设置保存后只影响后续任务。复制时取日/月及涉及方向的最小剩余量，单文件已知大小超额时直接提示，目录通过 Rclone --max-transfer 与 HARD 截止执行；每次复制按来源云盘的下载限速和目标云盘的上传限速取最小值，通过 Rclone `--bwlimit` 限制本次传输。只涉及一个云盘时，使用该方向的限速。云盘到云盘的复制同时消耗来源下载和目标上传额度，取适用的最小剩余量。有额度的任务禁用服务端复制，以便 Rclone 的截止统计与客户端传输口径一致；无限额的任务保留原有服务端复制优化。

统计仅包含启用此功能后当前节点通过织域发起的复制任务。根据 Rclone JSON 统计时间戳和累计有效载荷增量按 UTC 分钟归集，按各云盘设置的时区与重置时刻计算日/月周期及近七日用量，跨周期任务按实际采样时刻分别计入对应周期；任务启动时的原生截止值保持不变，跨重置点的执行可能提前达到该保守上限。缺少时间戳时使用任务起始时刻并标注估计，旧版已清理历史的月级回执仅保留月统计、不能推算日流量。扣除已知服务端复制/移动字节；不是服务商的账单计量，重试、协议开销、取消与异常退出可能造成差异，未完整统计的任务会标注。活动任务显示最近采样的传输量与速率，结束后的计量保存在节点状态目录的 cloud-traffic.sqlite，独立于最近 12 项任务列表。策略同样保存在该数据库，按当前节点和 Rclone 远端名称区分；不会自动合并不同设备/别名的同一账户，也不管控其他软件或其他节点的传输。切换账户或重命名云盘时按实际远端名称重新核对策略。Wevia 设置的任务级 Rclone 限速和截止参数优先于同名全局参数。复制进程将统计写入任务日志，账户的全局日志重定向设置继续用于其他 Rclone 命令。

## 节点管理

在设备页选择本机或已探测且公布 `node.management.v1` 的成员设备，点击「节点管理」。请用节点运行账户打开本机面板。远端操作通过登录目标节点运行账户的 SSH 连接执行。设备重新加入后，重新打开管理面板选择目标。

- **节点与更新**　可修改共享名称、刷新资源、查看或安装 Wevia 更新、重启当前版本。复制期间不能安装或重启。重启后若接入身份恢复较慢，面板会报告状态，节点会继续重试接入。
- **批量更新**　在总览中勾选设备，可逐台检查版本并安装已发现的更新。若同时勾选本机，先向所有选中远端提交请求，再安装本机。点击「读取选中状态」可查看各节点的最终结果。
- **云盘与日志**　可查看目标节点的云盘容量，设置上传和下载的日/月额度与限速。节点、更新、接入、连接、管理任务及已有传输任务的日志显示最后 32 KiB。
- **Agent 与运行环境**　可查看 CLI 与工具版本、重新探测能力、安装 Wevia Skill。未安装的 Claude Code 和 Codex 可通过目标账户已有的 npm 安装。已安装的 Claude Code 使用原生 `update`。Codex 的面板更新只适用于当前 npm 管理的实际运行副本，其他安装请沿用原渠道。安装和更新在独立进程中运行，结果和日志可在目标面板读取。
- **进程与电源**　可按 PID 或名称查找进程。结束进程前会核对其启动身份。Linux 使用 pidfd，macOS 由内核核对进程代次，Windows 持有进程句柄。无法核对身份的进程只供查看。结束进程可能造成未保存的工作丢失。关机、重启、挂起使用目标账户现有的系统权限。网络唤醒从选中的在线节点发送，结果取决于网卡及网络。
- **网络与连接**　可查看网络接口、连接路径、含 SSH 握手的探测耗时和活跃传输，并在节点配置中修改 SSH 端口。成员管理集中在面板的「织域成员」页。

## 保留节点身份升级

保留旧版本使用的状态目录。Windows 默认是 `%LOCALAPPDATA%\ClaudeWorkbench\pigeons`，Linux 和 macOS 默认是 `~/.local/share/claude-workbench/pigeons`。曾指定自定义状态目录时，新版本继续使用同一目录，用 `--state` 指定。

在「本机连接设置 → 织域更新」点击「检查更新」，再点「更新织域」。Rust 节点直接从 Weviar 的正式发行检查和下载安装包。

批量节点更新共用一次 Weviar 正式发行查询，并按各节点版本和平台显示可用安装包。安装时核验所选版本及资产摘要。中控台确认远端安装结果后再更新当前设备。

织域先验证 GitHub 提供的 SHA-256，再从状态目录中的独立版本目录启动新节点。健康检查核对启动进程、版本和接入身份。新版通过检查后，原来的启动入口会继续使用新版。启动失败时恢复旧版。切换期间节点页面和通过节点建立的连接会短暂断开，终端会话和 Claude Code 后台进程由原来的服务继续管理。

版本显示以当前运行的节点为准。同一台设备上的 Git 工作区即使已经更新，之前安装的发行版仍由状态目录中的版本指针选择。

旧 Windows PowerShell 节点入口仍可使用。首次安装原生发行包时，兼容更新器会保留原账户、状态目录和设备身份，验证新节点后切换版本指针；候选启动或身份核验失败会恢复旧服务。迁移后，原 `open-nodes.cmd` 与 `workbench-node.ps1` 的启动、停止和 Skill 安装会转交当前原生节点，后续更新使用原生更新器。独立同步协作台、云端 tmux 和持久终端不会随此次迁移停止。源码方式使用旧 PowerShell 服务时需保留同目录的 `wevia-loopback.ps1`；该入口只接受节点运行账户发起的回环连接。

### 首次升级或手动安装

较早的 Windows 节点若检测到新版却提示暂无此平台的包，可从发布页获取 Windows x64 安装包，按下述方式沿用同一状态目录切换。

运行新版时保留原状态目录。手动切换前在旧版停止面板，再从新版目录启动，并从设备详情确认版本。

## 跨设备项目空间

在中控台选择「项目」创建项目。目录选择器可以浏览本机或同一织域的成员设备，也可以在当前位置新建文件夹。确认后才会登记目录。项目定义会在成员间同步，删除登记只会移出项目，磁盘上的文件保留。

项目目录选择器与存储页共用本页的目录列表缓存。重复打开时可先显示已读到的列表，目标设备确认当前路径后才可添加目录或新建文件夹。远端路径核验复用已建立的 Rclone/SFTP 读取连接。

目录选择器只列有效成员，等待迁入的旧配对会在成为成员后出现在这里。远端设备通过当前成员代次的身份和 SSH 探测后即可选择，资源采样时效只影响总览。浏览目录时会使用当前存储连接核验路径，并检查目标账户的访问权限。如果连接探测失败，可在设备页「重新探测」。成员暂时离线时，已有目录登记仍会保留。

在项目页选择执行设备、主工作目录及 Claude Code 或 Codex，可启动新会话或续接该设备上已关联的会话。项目上下文会列出全部目录。同一执行设备上的可用目录交给原生 Agent，其他设备的目录通过 Weviar MCP 访问。会话、历史和运行配置保存在执行账户。

## 接入 Agent

在「本机连接设置 → Agent 接入」可复制 Wevia MCP 地址并安装 `weviar` Skill。Skill 安装到当前账户的用户级目录，Agent 可按 Weviar、Wevia 或「织域」发现指南，并通过已连接的 MCP 调用工具。也可用 `wevia agent-install --agent claude-code` 或 `--agent codex` 安装，Windows 使用 `Wevia.exe`。

节点启动后会用当前分发包刷新同一状态目录下已安装的托管 Skill（入口 SKILL.md 与 references 下七份指南一起安装/更新）。同一状态目录原有的托管 `workbench-remote` 会触发新版 `weviar` 的安装，旧入口及参考文件保留。原先 Agent 会话可能仍在使用启动时加载的 Skill，更新后可开新会话，或在支持的受管 Claude 会话中重新加载 Skills。自定义同名 Skill、用户自己的参考文件和绑定到另一节点状态的 Skill 保留；托管参考文件与自定义文件同名时拒绝覆盖并保留原入口，避免影响节点启动。

CLI 随节点包提供，复用本机已有的 Pigeons 和 OpenSSH 配置。`devices` 列出节点，`ssh <设备> -- <命令>` 直接返回远端输出和退出码，`attach <设备> <会话 ID>` 接回持久终端。Skill 内记录可直接执行的 CLI 路径。需要在 WSL 使用 Agent 时，SSH 链路也必须在该运行环境内可用。

设备名、平台和能力由各节点公布。「织域成员」显示已接纳设备和本机授权状态，连接详情展示最近一次实际探测结果。需要时可以手动探测。设备名称可在「本机连接设置」修改，清空后使用系统主机名。

节点每分钟通过本机 Codex App Server 的初始化及账户接口验证接单状态，检查通过后自动公布「支持接收派单」。探测不会启动模型轮次。在会接单的 SSH 账号下准备好现有 Codex 登录，再通过成员设备选择该节点和项目路径。Windows 使用 Windows 原生 Codex，Linux 和 macOS 使用相应平台的 Codex。接收派单无需安装接入 Agent 的 Skill。新版节点启动后，在发送端重新探测设备即可读取新能力。

节点启动的 Claude 原生会话会自动取得与当前会话绑定的 MCP 地址和凭证。支持 MCP Tasks 的客户端可在该连接使用 `delegate_to_codex`、选择设备与项目并跟进原任务，默认只读。

新版节点的新派单经受管 SSH 向实际执行账户提交，原生 Codex App Server 和 Worker 由执行账户的持久进程服务管理。控制连接断开不停止已受理的任务。工作区、原生线程、问答和日志留在执行设备；发起会话保留任务引用。旧派单的历史与原有执行路径仍可读取，不自动迁移已运行的旧 Worker。

中控台首次打开显示设备页。已有工作区时，浏览器恢复上次选中的标签。恢复只回到该工作区，需要重新连接时点击「打开系统终端」。连接详情显示 SSH 账号、传输路径和最近探测。

以现有项目协作模式启动节点面板时，可在节点状态目录的 `workbench-endpoint` 中写入原协作台实际连接的已绑定 VPS 设备 ID。该设备会另行提供「打开同步协作台」入口，使用原部署管理本机与 VPS 的文件和 Git 同步。

## Claude Code 协作组件

Wevia 节点包内带现有 Claude Code 协作页面和服务。节点会在自己的执行账户下检测已有 CLI 和登录状态，并使用已安装的 Python 启动组件。新会话由织域会话服务管理后台进程。独立部署的旧协作台继续使用它的 tmux 会话。原生历史功能使用执行账户的 Claude Agent SDK。缺少 SDK 时，会话列表会提示依赖缺失，并保留可用的织域会话和最近读到的目录。可通过 `WEVIA_CLAUDE_CLI` 指定 CLI 路径，通过 `WEVIA_CLAUDE_STATE` 指定组件的状态目录。

执行节点公布 Claude Code 协作能力后，从同一织域的任意 Wevia 中控台选择设备并打开「Claude Code」。项目界面经受管 SSH 的本地端口转发访问执行节点的组件。原生会话索引中仍存在的工作目录会自动出现在节点项目列表，原会话继续按该目录读取。没有原生会话记录的项目也可以填写执行节点上的实际目录添加。正在由原协作台运行的同一会话可从原入口继续。

## Agent 调用

Agent 可接入本机的 Wevia MCP，默认地址为 `http://127.0.0.1:18769/mcp`。节点配置 `WEVIA_LOOPBACK_PORT` 后，新启动的 Claude 会话使用相应端口。普通 MCP 入口要求连接属于节点运行账户；受管原生会话入口使用对应会话的实际凭证。成员管理由织域面板提供。Skill 安装不会替客户端配置 MCP 连接。

M0—M5 在正式 Rust 节点提供以下核心直接工具。工具名称和能力 ID 指向同一操作定义；`local` 表示当前接入的 Wevia 节点，而不是 Agent 客户端所在机器。

| MCP 工具 | 能力 ID | 用途 |
| --- | --- | --- |
| `list_devices` | `device.directory.list` | 列出本机、织域成员和等待迁入的旧连接，可按公布能力筛选、附带已有资源采样 |
| `get_device_status` | `device.directory.get` | 查询单个设备的已知状态、连接、能力和资源 |
| `get_system_resources` | `system.resources.get` | 经本地或远端既有管理入口请求资源刷新，返回当前采样 |
| `list_storage_sources` | `storage.source.list` | 发现本机、成员设备和本机 Rclone 云盘的存储来源 |
| `browse_files` | `storage.directory.browse` | 浏览目录；project_directory=true 可确认目录原生路径 |
| `create_directory` | `storage.directory.create` | 在本机或成员设备的已有目录下新建一个子目录 |
| `get_file_info` | `storage.file.info` | 查询单个文件的大小和修改时间 |
| `read_file` | `storage.file.read` | 分页读取同次捕获的文本快照 |
| `list_projects` | `project.workspace.list` | 查询当前织域项目、目录和可登记成员身份 |
| `get_project_workspace` | `project.workspace.get` | 按执行设备读取项目最新目录和访问位置 |
| `create_project` | `project.workspace.create` | 创建项目及首个目录登记 |
| `add_project_directory` | `project.directory.add` | 增加项目目录登记 |
| `list_claude_projects` | `agent.claude.projects` | 查询实际执行节点的 Claude 项目 |
| `list_claude_sessions` | `agent.claude.sessions` | 查询实际项目的 Claude 会话；refresh=true 请求刷新索引 |
| `list_project_agent_sessions` | `project.agent.sessions` | 列出执行账户的项目 Agent 会话及原所有者引用 |
| `open_project_claude_session` | `agent.claude.project_open` | 准备项目 Claude 草稿或恢复原绑定会话 |
| `send_claude_message` | `agent.claude.send` | 向原生会话发送消息 |
| `get_claude_session` | `agent.claude.state` | 查询会话状态及待交互项 |
| `respond_to_claude` | `agent.claude.respond` | 回应真实原生确认或问答 |
| `interrupt_claude` | `agent.claude.interrupt` | 请求中断当前轮次 |
| `get_environment` | `system.environment.get` | 查询所选节点开发环境与工具版本 |
| `list_processes` | `system.process.list` | 查询进程快照及实际启动身份 |
| `list_agent_providers` | `agent.provider.list` | 查询 Agent 运行环境、接单状态及管理任务 |
| `copy_files` | `storage.transfer.start` | 发起本地、成员设备及云盘复制 |
| `list_transfers` | `storage.transfer.list` | 查询所选任务所有者的复制任务及进度 |
| `get_transfer_results` | `storage.transfer.results` | 分页查看当前接入节点持有任务的逐文件结果 |
| `cancel_transfer` | `storage.transfer.cancel` | 取消当前接入节点持有的复制任务 |
| `get_transfer_log` | `storage.transfer.log` | 查询所选任务所有者的复制日志 |
| `run_command` | `terminal.command.run` | 在指定执行账户运行短命令、分别取得输出及退出码 |
| `list_terminals` | `terminal.session.list` | 查询实际账户持久终端 |
| `create_terminal` | `terminal.session.create` | 创建持久终端，指定目录及初始尺寸 |
| `read_terminal` | `terminal.session.read` | 读取可见屏幕、光标及修订号 |
| `write_terminal` | `terminal.session.write` | 向已有终端的有界输入队列写入文本 |
| `close_terminal` | `terminal.session.close` | 关闭持久终端 |
| `start_background_command` | `terminal.background.start` | 由实际执行账户持有后台命令及任务记录 |
| `list_tasks` | `task.record.list` | 按所有者及种类查询任务 |
| `get_task` | `task.record.get` | 查询真实任务记录 |
| `get_task_output` | `task.record.output` | 查询任务输出 |
| `cancel_task` | `task.record.cancel` | 请求取消支持取消的任务 |
| `list_codex_devices` | `agent.codex.devices` | 查询本机和已连接、公布 Codex 接单及所有者能力的设备 |
| `list_codex_models` | `agent.codex.models` | 查询实际执行账户的模型目录 |
| `delegate_to_codex` | `agent.codex.submit` | 向实际执行账户提交独立 Codex 任务 |
| `respond_to_task` | `task.record.respond` | 对真实待交互问题或审批作出响应 |
| `wait_for_github_event` | `event.github.watch` | 在实际节点 Claude 会话登记 GitHub 事件监听 |

通过 `list_capabilities` 按 query、domain、group、tag 检索，`detail: "schema"` 可直接取得参数定义。指定 device 时显示相应的已知可用性，`available_only` 仅筛选缓存显示的候选能力，不保证目标账户、路径、组件或实际执行条件。接入节点范围的操作仍由接入节点组织执行。可用 `describe_capability` 的 id、group 或 ids 获取具体操作或一组定义。

已知操作可直接调用，无需先发现。例如查询当前节点已配置云盘容量：

```json
{"id":"storage.cloud.capacity","arguments":{"device":"local","remote":"my-drive"}}
```

上述参数传给 `call_capability`。目录浏览的 location.source 取自 `list_storage_sources` 返回的来源 ID；远端来源的 connection 原样保留，下一页使用返回的 next 作为 after。源路径及云盘名称以相应账户实际配置为准。

现有 `describe_capability(capability="agent.claude-code.console")` 与 `call_capability(device=...,capability=...,operation=...,arguments=...)` 仍兼容全部十项 Claude 操作。Claude Code 项目、会话、消息和原生确认复用原协作接口；`agent.claude.state` 对应旧 session_state。原生会话专用 Codex 及 MCP Tasks 工具保留既有票据接口；正式节点的新派单采用执行账户所有权。旧 Python 源码兼容入口只公布其原有能力，不假装提供尚未接通的 Rust 操作。正式节点通过 `project.workspace.get` 提供当前织域项目的目录和访问方式。

Claude Code 控制台请从织域面板或现有 `claude-open` 操作打开。本机和远端均返回当前账户专用的浏览器代理地址；旧的 `http://127.0.0.1:18776` 不再提供项目、页面或健康数据。后台使用每次启动独立的 TLS 证书和私有实例凭据，浏览器不持有该凭据。控制端与目标节点应一同更新，旧版裸 SSH 转发不能继续访问普通控制台。MCP session bearer 与 owner 操作保留原有独立授权。

旧 Windows→WSL 独立协作台继续使用 `workbench-service.ps1` 的 Distribution／LinuxUser 配置及 Windows `18765` 地址。WSL 后台改用临时 TLS 端口，Windows 原生组件提供账户专用代理；启动、停止及崩溃重启共同管理二者，云端 tmux 保留。该兼容入口使用同一版本的源码脚本；原生发行 ZIP 不包含旧 PowerShell 启动脚本。可构建对应 Windows 原生组件，或把发行包的 `app/terminal-bin/windows-*/` 完整目录复制到源码目录下的 `terminal-bin/windows-*/`，供源码入口调用；无需额外安装 Python 加密包。控制台定位凭据只经账户私有目录／Unix RPC 和受控 stdio 传递，不放在项目共享目录。新增 TLS 依赖的版权及许可随发行包保存在 `app/licenses/`。

M1 的其他已有操作可按 `device.connection`、`device.lifecycle`、`device.update`、`device.component`、`device.logs`、`system.environment`、`system.process`、`system.power`、`storage.transfer`、`storage.cloud`、`agent.provider` 分组发现。

远端管理写操作须携带 `get_device_status` 返回的当前 `connection`，本机操作省略。成员加入、退出和退役在织域面板办理。MCP 保留已有设备发现和业务工具，`call_capability` 同样不接受成员管理操作。

复制参数 source、destination 使用真实存储位置对象，destination 为已有目标目录，跨成员设备复制须保留来源返回的 connection。返回 job 和 owner_device；列表及日志可按所有者节点查询；M2 新节点还支持远端逐文件结果和取消，远端取消需要当前连接代次。云盘流量、容量和策略通过 storage.cloud.summary/capacity 查询；set_policy 接受完整 policy，额度以字节、速率以字节/秒表示，null 表示不限。管理安装、更新、电源操作返回原有受理/任务结果，通过相应状态查询跟进，不把受理当作完成。

### 项目登记、文件读取与状态

项目能力复用面板的登记与同步业务。list_projects 返回当前名册中的完整设备和成员身份；创建、添加、更新目录携带所属成员的 device_id/member/incarnation，登记写操作还携带接入节点的 local_incarnation。创建和添加的 request_id 为 32 位小写十六进制。登记允许成员离线，不要求物理目录已存在；实际执行时重新核验账户及路径。project.workspace.rename/remove 和 project.directory.update/remove 经通用入口调用；移除只改登记并保留物理文件，旧请求不能恢复被移除的登记。

在线选择目录时，browse_files(project_directory=true) 返回可确认的 native_path 或 null；create_directory 复用本机和 peer 的单层创建，不支持云盘，也不覆盖已有项。项目读取、启动与续接的完整参数流程见 [项目操作指南](skills/weviar/references/projects.md)。

read_file 读取最大 1 MiB 的 UTF-8 或带 BOM 的 UTF-16，offset/next_offset 按 Unicode 字符计数。首段返回 revision、sampled_at 和 consistency=snapshot；续页使用原 revision，读取同次捕获内容。普通本机路径无需 Rclone。远端首次捕获沿用既有传输并发、同云盘互斥、额度与限速；续页不重复完整下载。每页重新核验当前来源、账号/成员/连接及可观察的对象元数据；失效后从头重读。快照空闲 120 秒过期，总缓存最多 16 MiB、32 项；内部读取任务不挤占用户传输历史，失败前的下载流量也会结算。

device.mesh.status 提供当前接入节点的成员身份、冲突、迁入、同步和撤权诊断，只读且不返回凭据。list_devices/get_device_status 的 membership 依据真实名册状态；不能由 domain 非空推断 active。ssh_enabled 独立于 gateway 的 running；旧目标缺字段时为 null。成员创建、接纳、退出和退役仍仅由面板办理。

### M2 命令、终端与任务

短命令使用 `run_command`：device、command、可选绝对 cwd、shell（native/sh/powershell）、timeout_seconds（1—30，默认 15）、output_limit（每流最大 65536 字节）。远端执行另传当前 connection。原生 SSH-only 账户可明确选择 shell="ssh"，command 按远端登录 Shell 原样执行，不另传 cwd；SSH 255 或连接超时只能确认结果未知。普通命令退出码非零会返回真实 exit_code、stdout、stderr，而非 MCP 协议错误。native 结构化执行复用已安装 Workbench helper，不自动降级重放命令。

持久终端保持独立业务对象。create_terminal 返回实际 session.id；read_terminal 返回当前 vt100 可见屏幕、光标和 revision，不是无损历史日志，也不会接管交互查看器。write_terminal 输入实际回车或控制字符，accepted 表示进入有界队列；用户和 Agent 共用同一个终端。调整尺寸可调用 terminal.session.resize。既有 UI/CLI 仍可接回同一终端。旧版终端服务在升级时保持运行；只有实际服务报告 terminal.agent.v1 时才有新读写/尺寸/创建操作。需要这些能力时在没有旧会话及工作进程使用该服务时更新它，不能为了加载新工具杀掉在用会话。

长时间命令使用 start_background_command（同样指定 device、command、cwd、shell；请求 ID 为调用方生成的 32 位小写十六进制字符串）。timeout_seconds 默认 0（不限）。重试提交使用相同 request_id 和同一参数；不重新执行原请求。真实执行账户的持久进程服务启动独立 Worker；stdout/stderr 与状态保留在该账户的终端服务目录，接入节点退出或节点升级不终止已接收任务。任务引用包含 owner_device、owner_account、kind、id（管理任务还含 category），不包含易变的连接代次。

- list_tasks 按 owner_device 及 kind（command/transfer/management/codex）查询。get_task 和 get_task_output 接受原 task 引用，控制节点重启后原账户和连接仍有效时可直接继续读取。
- 命令输出支持 stdout/stderr 字节游标、limit 及 format=text/base64；base64 是无损字节，text 为尽力 UTF-8 解码。不要把 PTY 屏幕当作命令完整日志。
- cancel_task 接受 task；远端取消另传 get_device_status 的当前 connection。本机省略。accepted 仅表示请求受理，后续查询实际结束状态。
- 复制任务使用原有真实所有者、结果和日志；旧节点仍可查询列表和日志，新节点支持结果和取消。现有管理任务仅提供当前类别的实际记录和日志，不宣称能取消或读取已被替换的历史任务。节点更新没有稳定任务 ID，仍通过 device.lifecycle.status 查询。Codex 任务与原生交互在 M3 接入；GitHub 监听作为 kind=github 在 M4 接入。
- 控制连接丢失并不等同执行失败；命令任务记录可能返回 unknown，须查询原 ID，勿盲目重新提交。远端执行账户与节点管理账户边界保持不变。

### M3 Codex 派单与 Claude 专项操作

普通 MCP 使用 list_codex_devices 选择目标，list_codex_models(device) 查询模型。delegate_to_codex 传 device、request_id、workspace（执行设备实际绝对目录）、task；固定目标 review 不传 task。request_id 是调用方保存的 24 位小写十六进制字符串，对应 codex_ 前缀任务 ID。同一提交重试必须使用相同 ID 和参数。默认只读，只有获授权才传 write=true。支持可选 worktree、cwd、model、reasoning_effort、images、output_schema、review、expect_head 等，按实际 Schema 填写。

项目派单增加 weviar_project={project_id,directory_id,working_directory,member,incarnation}，与 get_project_workspace 返回的所选目录严格比对；此模式不再填写 workspace/worktree/cwd。write 默认仍为 false，模型、思考、审查、原生续接、输出 Schema 等参数完整保留。普通 project 字符串仅作标签。新项目接口要求目标公布 project.agent.mcp.v1，旧节点明确提示升级；同一 request_id 的已受理重试取回原收据，不因目录后来消失而重开任务。

list_project_agent_sessions 返回实际执行账户的项目会话及 task/session_ref。Codex 可恢复列表只含已结束且有原生线程的记录，活跃任务仍用 list_tasks；新轮次使用新 request_id。open_project_claude_session 在所选主目录准备草稿或恢复原会话，返回 device、owner_account、实际原生 id/session，不返回浏览器访问凭据。新草稿不启动模型；恢复原会话可能继续既有待发消息，本次打开不添加消息。Claude 模型和思考设置使用 runtime_apply，发消息、状态、回应和中断有四个直接工具。后续调用保留 session_ref 中的账户，配对账户变化时拒绝访问。

返回的 task 含 owner_device、owner_account、kind=codex、id。保存原引用，通过 list_tasks(owner_device,kind="codex") 查找，通过 get_task(task) 接回真实执行状态；get_task_output 可分别读取 result/events/stderr，用 next_offset 翻页。根据 pending 中的原问题 request_id 调用 respond_to_task(task,request_id,answers)，answers 按实际问题 ID 填写，null 跳过；取消调用 cancel_task(task)。远端提交、回答和取消另传当前 connection，不复用旧代次。审批须依据真实请求与用户授权，不自动批准。accepted 仅表示受理；离线或未知时查询原任务，不重新派单。节点退出或控制连接断开不等于执行账户的持久服务退出。

接回运行中的任务只读原 task；续接已完成且有原生线程的任务，使用新 request_id、session={action:"resume" 或 "fork",task_id:"codex_..."}。已知原生线程时也可用 session.thread_id：未绑定项目时提供实际 workspace，带 weviar_project 时省略 workspace/worktree/cwd，由所选主目录确定。项目主目录的实际路径在 Worker 启动模型前再次核对，排队期间符号链接改指向会拒绝本轮执行。新执行路径需要目标账户的新版 Workbench helper、Codex CLI 和持久进程服务；旧节点不自动降级启动另一任务。节点管理 → Agent 页显示所选节点实际账户的 Codex 任务及取消入口。

受管 Claude 会话中的旧专有派单工具保留票据式调用和问题交接；其新任务同样由执行账户持有。普通 MCP 与旧票据参数不同，按工具实际 Schema 调用。协商 Tasks 的客户端需要完整 weviar_project 选择时，通过 call_capability(id="agent.codex.submit",arguments=...) 使用普通任务引用流程。历史任务继续使用原有读取入口，已保存的原生会话可续接。

通过 describe_capability(group="agent.claude") 可查询当前完整的规范操作（含原十项）。这些规范操作在远端写入时必须传入所选设备当前的 `connection`；本机省略。旧式十项调用继续沿用原有接口。新增原生会话管理、工具详情及图片、原生任务操作、附件上传/预览/分页读取/移除及带附件发送、文件建议、项目设置、规则、模型目录、运行设置、权限模式、用量和扩展管理。依赖特定 Claude SDK 或组件版本的操作以目标实际能力为准。GitHub 监听和 MCP 自动恢复见 M4。

agent.claude.tool_image 和 attachment_image 对 PNG/JPEG/GIF/WebP 的完整图片返回标准 MCP ImageContent，并保留 structuredContent，单次内联上限 2 MiB。大工具图使用 tool_image_read，单图至多 16 MiB、每块至多 65536 字节，续页保留 revision；附件继续用 attachment_read。分片保持 JSON 字节数据，不包装成无法显示的图片块。工具图片快照空闲 120 秒失效，最多 32 MiB、8 项，始终核验原项目/会话/工具来源。list_claude_sessions 的 refresh 为布尔值；check_cli_update 和 set_cli_update_settings 进入组件现有检查与设置业务，设置按实际执行账户生效。

### M4 GitHub 监听与 MCP 自愈

监听由目标 Claude 节点的执行账户持有，发起节点可以不同。通过 describe_capability(group="event.github") 发现 receiver_status、receiver_start、watch；目标公布 event.github.watch.v1 表示支持接口，不等于已经配置接收器。

先以 call_capability(id="event.github.receiver_status",arguments={device:"local"}) 查看实际回环接收器、配置位置、已配置仓库及事件。配置仍沿用该 Claude 账户状态目录的 github-webhooks.json，例如：

```json
{
  "owner/repo": {
    "repository_id": 123456,
    "secret": "<在目标账户本地填写实际签名密钥>",
    "events": ["issues", "issue_comment", "pull_request", "push"]
  }
}
```

仓库名使用小写，repository_id 为 GitHub 的实际数字仓库 ID；签名密钥与 GitHub Webhook 配置一致。配置文件仅在目标账户本地保存，勿提交仓库或粘贴给 Agent。配置完成后启动目标 Claude 节点，或调用 event.github.receiver_start（远端须带当前 connection）。已经运行的接收器读取当前配置，不重复绑定端口。接收器仍仅绑定 127.0.0.1:18768（路径 /github/webhooks/owner/repo）；用户已有的公网 HTTPS 转发可指向此节点，例如复用 cloudflare/github-webhook.mjs 的部署方式。不自动创建公网入口、修改 GitHub 仓库设置或读取签名密钥。没有真实 Webhook 到达不会产生匹配事件。

普通 MCP 使用 wait_for_github_event(device,id,session,request_id,repo,event,...)。id 和 session 来自目标节点 list_claude_projects/list_claude_sessions，选择已管理且支持监听的 Claude 会话；远端登记附当前 connection。request_id 为调用方保存的 32 位小写十六进制，同一请求重试复用；返回 task.kind=github 和 github_ 前缀的任务 ID。once 等待下一条匹配事件；continuous 在指定时间窗口内逐条向原会话投递。actions、pr_number、issue_number、timeout_seconds、purpose 按实际 Schema 使用，PR 和普通 Issue 编号二选一。登记成功只是开始等待。

list_tasks(owner_device,kind="github")、get_task(task)、get_task_output(task,stream="events",offset=0,limit=50) 和 cancel_task(task) 访问原记录。事件输出为结构化 events，offset/next_offset 是事件序号而非字节位置，每页 1—100 条，不传 format。远端取消须带当前 connection。监听记录、事件去重、队列及投递状态复用目标账户的 SQLite 数据库；取消不撤回已投递事件。目标会话停机时保留待投递记录，恢复原会话后继续按原规则交付，不擅自启动模型或改投其他会话。原独立协作台数据库不自动迁移；现有记录仍可由原入口访问。

受管 Claude 会话的 MCP Tasks 客户端继续用会话专有 wait_for_github_event(repo,event,...) 和 tasks/get、tasks/cancel，无需自己填写 device/id/session；原会话凭证和票据隔离不变。普通入口则按统一工具实际 Schema 调用。节点 monitor 自动检查运行且空闲的原生会话：仅验证该会话已配置的本机 wevia MCP URL 和凭证；连接失败或工具定义修订号改变时，以原生 mcp_reconnect 恢复；同一会话和进程代次内成功后记住修订号，不重复重连。正在运行、等待交互或已停止的模型轮次不会为恢复而被启动或重启。旧 workbench 转发恢复路径仍保留。若用户主动改变节点端口，已有会话的静态 MCP URL 需在原生会话续接时重新配置。

### M5 Agent 工作流与兼容

通过 `weviar` Skill 按需加载设备/系统、项目、终端/任务、存储、Codex、Claude、GitHub 事件指南。各指南描述真实工作流与状态语义，参数以当前 MCP 的 Schema 为准。MCP 连接由客户端配置。

list_capabilities 支持直接工具名精确查找（例如 copy_files）、中英文关键词、域/组及场景筛选；无查询条件的第一页 summary 还返回 groups 概览（总操作数及直接工具数），不用逐页猜能力分类。detail="schema" 一次返回命中操作的参数定义。已知工具或规范 ID 可直接调用。能力可用性来自已有连接和采样，不会为检索逐台启动组件或探测模型。

普通 MCP 支持现有 initialize 协议与 stateless server/discover；受管会话中只有协商了 MCP Tasks 的客户端才收到同名票据版派单/监听工具。其他正式节点客户端继续使用普通工具及稳定任务引用。旧 Python 兼容入口继续公布原有工具，不虚构新节点能力。

常用工作流：

- 多设备编译或测试：选择真实设备及运行环境 → 短命令确认工作区 → 后台命令 → 按原 task 读取状态和 stdout/stderr；不因控制端断开重派。
- 文件搬运：发现存储来源 → 分页浏览 → copy_files → 查询 transfer 任务及逐文件结果；不绕过已有冲突保护和额度策略。
- 代码审查：发现 Codex 接单设备和模型 → 按目标工作树提交只读任务 → get_task/get_task_output → 按实际 pending 交互或取消。受管 Claude 票据按实际工具定义使用。
- 事件协作：查询已配置 Webhook 接收器和真实会话 → 登记监听 → 跟进 github 任务和事件结果；只按用户原要求处理真实事件。
- 会话恢复：受管 Claude 优先恢复 MCP 与工具清单，保留原会话和独立任务；外部客户端使用实际连接重新发现，不假设本软件可以控制所有外部 Agent 的重连。

设计及后续施工边界见 [Agent 能力体系施工方向](docs/AGENT_CAPABILITIES_PLAN.md)。

Rust 原生能力定义在 `terminal-prototype/src/capabilities/m0.json`、`m1.json`、`m2.json`、`m3.json` 和 `m4.json`，由能力目录分发到现有业务模块；Claude 专项组件原定义仍在 `wevia-capabilities.json`，原有十项规范操作 ID 由其生成；新增 Claude 专项操作使用同一组件授权路由。终端和 Codex 的现有入口也随节点包提供。

## 状态含义

- **节点在线**。已通过 SSH 读取对端节点服务，且设备 ID 匹配。
- **SSH 可达**。SSH 登录成功，尚未核验到对端节点服务。
- **连接失败**。最近一次探测未能建立 SSH，请结合上次连通时间判断。
- **IP 直连 / 公共中继**。来自该次探测的 Iroh 路径事件。IP 路径也可能来自双端共有的局域网或虚拟网卡。耗时包含 SSH 握手及节点状态读取。

各设备独立应用成员资料和 SSH 授权。成员离线时保存上次可达状态；恢复后可在下一次同步时补齐变更。

### 顶层启动器更新

织域更新面板会单独报告原安装目录顶层启动器的更新状态。节点成功切换安装槽后更新实际双击入口；遇到 Windows 文件占用或权限问题时可重试。旧版升级后如果不能确定原入口，手动登记原安装目录的 Wevia.exe / wevia。首次实际替换入口时保留一份与基础 app 匹配的运行程序，后续不重复复制。正常启动和版本查询选择已验证的安装槽，版本指针不可用时仍可启动基础版本。
