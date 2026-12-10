# D0：织域存储派单与更新包分发接口设计

基线：master 8073f6c56db9324a268ee688010a2f8af2049aec（0.9.2）。本文件为 D0—D6 施工契约，不表示 D1—D6 已实现。所有节点对等，实际执行账户拥有任务，资源所属账户负责路径占用及云盘账本，网络中转独立。正式入口为 Rust；面板与 MCP 共用业务，不引入中央调度器、全局任务库、凭据共享或自研 SFTP。

## 1. 现有边界及 D0 结论

| 现有代码 | 结论 |
| --- | --- |
| storage/copy.rs: identity、check_running、copy_with_limit | 路径规范化及读写重叠规则可复用；任务表只覆盖执行节点，不能直接宣称跨节点互斥。 |
| storage/locations.rs、project_path.rs、sftp_path.rs、helper.rs | SFTP REALPATH 和原生路径映射、名称编码及权限证明均已有基础；不能把 peer 路径字符串机械改成 local。 |
| storage/lifetime.rs、transfer.rs、controller.rs、helper.rs | 启动门、进程身份、继承文件租约和远端接收回执可复用；普通 SFTP 子进程不在现有接收回执管理范围内。 |
| node/manage/mod.rs、node/peers/ssh.rs | 管理操作验证目标节点、运行账户和当前连接代次；请求接收端不能把 recipient/account 误当成发起成员身份。 |
| node/service/mcp/m1.rs、m2.rs | 当前复制返回发起节点为 owner；远端任务查询、取消、明细已有公共接口。 |
| storage/cloud.rs、rclone.rs | Rclone 账本按本机远端名称结算；config_key 是本机配置变化探测键，不应直接跨节点公布环境摘要。 |
| node/update.rs | release/selected/download/unpack/switch 各阶段已存在；可将获取与安装分离，试运行与回滚不重写。 |
| storage.js、management.js | 存储视图按本地 job.id 跟踪；批量队列在浏览器，实际单节点更新需移入后端。 |

Rclone 固定版本 v1.76.0。上游 backend/sftp/sftp.go 与 ssh_external.go 已核对：默认外部 SSH 用 RequestSubsystem 追加 "-s sftp"；server_command 改为普通 Start，runningSFTP 不置真，不能直接假设连接复用行为不变。cmd/serve/sftp/sftp.go 明确说明 stdio 多实例写入可能损坏数据，要求 transfers=1；不以此替换现有 OpenSSH 后端。优先在复制专用外部 SSH 适配器内保留 Rclone 的 subsystem 调用语义，并将固定的 SFTP 请求转接到目标账户的受管 helper；只对已经证明等价的原生 OpenSSH SFTP 配置启用。相关上游源码：
- https://github.com/rclone/rclone/blob/v1.76.0/backend/sftp/ssh_external.go
- https://github.com/rclone/rclone/blob/v1.76.0/backend/sftp/sftp.go
- https://github.com/rclone/rclone/blob/v1.76.0/cmd/serve/sftp/sftp.go

## 2. 资源及身份契约（D0）

以下名称是新增内部 v1 协议约定，不是本次已公布的能力。沿用现有 JSON 和节点管理接口；严格检查参数、长度、类型，不把请求转换成任意 shell 命令。

- MemberRef: {device, member, incarnation, account}，前三项来自有效名册，account 是实际节点运行/存储访问账户；显示名称不是身份。local 只在接入节点边界使用。连接 generation 是某一节点的本地代次，不进入可跨节点复用的稳定引用。
- StorageRef: {owner: MemberRef, kind: "filesystem"|"cloud", path, path_kind, remote?, revision?, object_id?}。path_kind 明确 native/现有 SFTP 显示路径/云盘路径，不能混用。保留选择来源的 object_id/path_error 等现有校验。云盘必须含 remote 和所属端不透明 revision；源与目标均重新核对。
- TaskRef: 兼容 {kind:"transfer",id,owner_device,owner_account}，新派单另外保留 owner_member、owner_incarnation；查询和写操作都验证所属身份，取消另用当前连接。历史引用不能指向重新入域后的另一账户/实例。
- Submission: {request_id, issued_at, origin: MemberRef, executor: MemberRef, source: StorageRef, destination: StorageRef, directory}。request_id 为 32 位小写十六进制，issued_at 为 UTC Unix 秒；同一次重试保持原字段。执行端按规范化参数比对，防止同 ID 不同请求。管理连接仍核对目标账户，当前成员身份由各相关节点核对；origin 是来源上下文，不作为额外权限授权依据。

路径转换：先保留选择端已核验的真实位置/对象，执行端按自己的 Rclone/SFTP/原生路径解析，重新核对所属账户、成员代次和源类型；必要时复用已有 SFTP 路径及 helper 证明机制。相对路径按原 SSH 账户的真实根解析；不将 home、Windows 驱动器/UNC、编码后的文件名、大小写和符号链接简单拼接。只有等价性成立才改为本机原生读写；不成立则尝试仍能保持原访问语义的执行方式。禁止使用节点账户的原生路径绕过 SSH 限制、已有存储开放范围或路径身份核验。

云盘 revision 由所属端生成及验证，不能返回配置内容、环境变量或原始 config_key；配置不可可靠识别时不派发旧引用。配置发生变化时刷新来源引用，包含凭据正常更新造成的保守失效；任务已受理后的行为保持现有 Rclone 生命周期。额度按所属端现有 remote 账本结算，不跨节点合并。

## 3. 任务选择、受理与重试（D1—D2）

自动选择同机就地、目标拉取、源端推送、发起端兼容执行；第三方只选明确可用且可保留两端语义的节点，不全网测速。云盘必须由其所属账户执行。显式指定执行端失败直接报告。仅明确尚未受理且无副作用的预检失败才允许尝试下一执行端；提交响应丢失/超时保留原 executor 和 request_id，查询原收据，不切换执行端。受理后不自动迁移。
 
建议内部节点操作名 transfer-prepare（只读预检）、transfer-submit、transfer-receipt、resource-reserve/release/cancel/status；正式发布前以实现后的严格参数表为准。准备与受理不是用户审批步骤。发起端在首次提交前持久保存原请求及目标，接收端在启动前持久保存受理记录和 job 关联；同 ID 不同参数拒绝，同 ID 同参数返回原结果。可将新任务 job ID 与 request_id 对应以消除两张记录之间启动歧义，但必须同时绑定提交者及参数，不能从 ID 推断已经启动。

受理回执独立于 12 条详细历史。第一版建议 24 小时可重试窗口，允许 5 分钟时钟偏差；先查询已有收据，再对不存在的 ID 校验请求时间。收据至少保留到接受窗口结束，运行中不清理；无原收据且已过期明确拒绝。禁止客户端更新旧请求 issued_at 复用同一 ID；窗口内保存原请求时间，窗口外只能作为新的用户操作生成新 ID（不保证抵抗故意伪造的受信任账户）。已清理任务明细返回收据及历史已清理，不重新执行。正式 D1 验收覆盖记录写入、Worker 启动门、丢失响应、历史回收各断点；新协议提交不会被旧接口自动重放。

任务引用由发起节点保存，执行端状态唯一权威。offline/unknown/已请求取消不等于 cancelled。面板关闭不终止已受理任务。节点改名不影响引用；重新入域/更换账户不替换旧引用。

## 4. 资源占用和实际数据会话（D1）

原始问题：另一个节点可以在本机读取 A 时远程写 A。只在发起端加锁或远端管理 RPC 创建一个定时锁都不成立。由资源所属节点在自己的状态目录记录资源占用，并与本机复制统一仲裁。按既有 canonical/PathIdentity/overlaps 语义判断，包含真实父目录、符号链接、硬链接和卷大小写；读读共享，任意涉及写的重叠拒绝。写占用覆盖 Rclone 临时 sibling、rename/mkdir 等实际写入范围，避免把目标文件的最终名字当成唯一写入位置；现有 helper 的路径证明临时写入也须纳入。

资源申请按稳定的设备/资源顺序逐个取得，不持有本地生命周期/registry/jobs 锁跨网络调用；非阻塞失败释放本次已获得的未启动占用，避免循环等待。两项任务限制仍归实际执行节点；云盘名额与流量仍归云盘所属账户；资源侧不凭空设为全机两项全局上限。

Reserve 返回不可预测的 grant_id，记录 task、executor 的成员与账户、读写范围、状态。资源节点必须在自己的受管数据会话启动前核对 grant 与现役成员，先持久登记实际会话，再通过原生启动门启动 SFTP/helper；不允许先开始数据写入后补登记。多个分片会话可以共用读 grant，普通 Rclone 可按已有行为建立多会话；不按字节范围重复申请资源。受管 SSH 请求沿用已核验主机密钥、账户与 Pigeons/Iroh 中转。授权是织域存储业务约束，不是对拥有同一 OS 账户的任意命令做沙箱。

重要：管理连接与 SFTP 数据连接不是同一进程。D1 实现必须使真正的 SFTP/接收/本机复制进程持有可恢复的租约和进程身份，而不是由旁路控制请求维持一个时间锁。优先复用 storage/lifetime::Launch 及 native helper 的收据。SFTP 的 stdin/stdout 必须保持二进制透明，租约置于 stderr 或其他实际继承的句柄；不允许打印 JSON 到 SFTP stdout。用受管外部 SSH 适配器只替换复制数据会话的固定 subsystem 参数，不转发任意命令，禁用远程 hash shell。原生 SFTP 服务端路径、SSH 根与权限若无法证明等价（包括 internal-sftp/chroot/ForceCommand 或非标准 Windows 账户），不得直接改为本地路径。不要改 sshd 全局配置，也不要因为一次兼容失败打开更宽的访问范围。D0 夹具验证原生启动门及 OpenSSH SFTP 数据流的可行性；真实跨设备 SSH 和 Windows 管理接收仍由 D1 定向验证。

状态：reserved（未启动）→ active → sealing → released；cancel_requested 可与 active/sealing 同时存在。未启动的保留可以在限时后原子撤销，撤销之后拒绝任何迟到的会话；不得让已经 armed 的租约仅凭超时消失。释放前先 seal 禁止新会话（包括 segmented 重连），待所有已登记会话/本机实际 Worker 结束，再记录释放。断线、控制端重启、撤权不作为终止证据；恢复读取进程租约与回执，必要时资源所属节点可对自身受管会话取消，拒绝后续重连。不要求全域在线查询。资源所属节点本机重启后从持久记录恢复，不能依赖进程内 map。删除完成记录不能重新允许旧 grant。若源端失联且已封闭所有本机数据会话，则本地资源可释放；若无法确定是否仍有进程，显示实际占用与恢复原因。

复制/安装互斥扩展到本机受管远程资源会话及现有 helper：更新准入与新资源占用使用同一生命周期保护，禁止相互穿透；不跨网络持有该锁。普通目录浏览仍使用现有缓存，实际复制读和正文捕获的复制读取才进入资源占用；不要把所有只读查询都变成持久任务。

## 5. 云盘路由及缓存（D3/D5）

新增来源由所属节点返回元数据，显示与稳定键区分；在 list/browse/info/read/summary/capacity/policy/transfer 上复用已有 owner 端实现。正文续页的 snapshot revision 与配置 revision 不混淆，保持原对象/账户身份。不同设备上的同名配置独立，不接收远程凭据。不同节点的云盘间复制暂不支持。源/目标缓存失效从执行端转为实际资源所有者以及发起端引用；其他浏览节点按已有 TTL/变更标识刷新，不广播每秒进度，不要求全域一致缓存。UI 任务键为 owner identity + id，查询只关注本地及已提交/正在查看的所有者；离线显示旧采样而非成功。

## 6. 更新包代下载契约（D4）

内部 PackageRef: {repository:"yaelysia/Weviar",version,target,asset_name,size,digest,provider: MemberRef}。只从固定仓库正式非 draft/prerelease Release 的指定 tag 取得元数据，按目标平台/架构选资产，仍用现有 version_key/selected/release_asset 的版本、名称、大小和 SHA-256 限制。提供端按 version/target/digest 合并下载，写私有缓存临时文件、验证后发布；缓存有界并保留正在分发的资产。提供端不能以客户端任意 URL 或路径代下载。目标端信任现役成员提供的发行元数据，独立检查字节完整性；这不等于独立发行签名，不增加签名体系。

更新请求绑定 provider/recipient/account/member incarnation/目标版本/唯一请求。目标端创建自己控制的 updates 专用暂存区，仅允许受管二进制流入口按请求 ID 接收（固定 helper/现有 SSH，不能通过管理 JSON 填入目标本机任意路径、命令或 base64 ZIP）。限制长度、短读/超长/摘要失败终止；私有暂存先验证再原子发布，安装器重新核对同一个已接收包的 size/digest，并按本机平台/版本验证 archive。禁止降级；版本已到达时报告完成/已是新版。重复接收/安装只查询原状态，不覆盖已验证或正在安装的包。

D0 将 download 末尾的完整性校验提取为内部 verify_archive，保持在线更新行为；用独立本地 ZIP 夹具检查它与现有 unpack 的衔接。D4 实现无需访问 GitHub 的 staged install 入口，将获取结果汇合到既有 unpack、versions slot、switch、verify、rollback、prune；安装调用在目标端，以原运行账户与状态目录启动，不重写 switch。target 验证未通过时保持旧节点。暂存/传输与 install 分阶段：下载提供端并不阻塞所有复制；目标端受理安装时与资源占用/更新互斥，进行中禁止新的相关占用；接收失败不得卡在 switching。所有新 active phase 与 status/lifecycle/前端状态同步更新。实际接收/取消/恢复以进程及状态锁为准，禁止把普通用户复制当作更新内部的安装任务。

单目标分发流程在后端保存状态：preparing/downloading/transferring/verifying/installing/confirmed 或 error/unknown。目标已受理安装后提供方离线不影响试运行及回滚。浏览器只是发起与查询。批量队列第一版仍可使用现有浏览器编排；已受理的单目标流程不依赖浏览器。远端优先更新，仍承担分发的提供方最后更新；不伪造 100% 进度或成功，确认目标运行版本及原节点身份。自更新保持原路径；目标无代下载能力且不能访问 GitHub 时首次升级沿用现有手工正式 ZIP 迁移。

## 7. 混合版本与阶段出口

建议在 node/service.rs 明确公布 storage.dispatch.v1、storage.resource-lease.v1、storage.remote-cloud.v1、node.update-staged.v1（分别在对应功能实现并验证后公布）。现有 storage.peer-transfer.v1 仅代表现有 helper，不等价于这些能力。接收端须识别对应接口；执行端校验相关存储成员能力。旧成员仍可使用当前旧版复制/更新路径，但不能宣称旧 SFTP 写入受到新占用约束；新版严格受管派单不得通过旧路径偷偷绕开同一资源上的已知活跃占用。混合版本中显示实际能力与限制，不自动改变受理过的任务执行端。新版本普通本地/成员复制、helper 加速和云盘复制也须统一资源准入。D0 不公布任何能力或新增可调用业务入口。

| 阶段 | 出口 |
| --- | --- |
| D0 | 本文契约；验证原生 gate/实际 SFTP 流、租约和本地 ZIP 完整性到 unpack 的衔接。 |
| D1 | 真正数据会话租约、读写冲突、持久回执及更新准入；测试进程死亡、重连、旧 grant、路径别名；Windows 特别核对真实账户 SFTP。 |
| D2 | 普通复制派单及原任务引用，三节点直接拉取、推送、发起端离线与响应丢失。 |
| D3 | 云盘发现、所有者路由、额度结算、配置代次和既有读取能力。 |
| D4 | 正式资产分发、无 GitHub 的目标、损坏包及试运行回滚；可与 D1—D3 并行，但安装准入最终共享 D1 约束。 |
| D5 | 面板、MCP/Skill、缓存、历史与旧节点兼容。 |
| D6 | 现有三平台 CI、针对性多节点与性能验证、完整审计。 |

## 8. D0 验证证据边界

- 静态复核已完成：上述 Weviar 固定基线与固定发行版 Rclone v1.76.0 相关源码。
- Linux 隔离进程实验：一个子进程继承实际文件锁后，强制杀死其控制进程，锁仍占用；真实子进程退出才可取得锁。该结果验证 OS 原语，不是 Weviar 多节点运行结果。
- 新增 tests/test_dispatch_d0.py：使用现有 native __storage-exec 启动门与固定 Rclone、OpenSSH sftp-server，验证外部 SSH 请求、二进制双向复制、链接路径、会话活跃时的继承租约及控制适配器被杀后的释放。复用现有 CI 的发行版 Rclone 步骤，仅在 POSIX 上运行；不伪装为真实 sshd 授权、Windows Job 或整套跨节点协议验证。
- 新增 node/update.rs 单测：本地暂存合成 ZIP 经共享 verify_archive 与现有 unpack；验证错误摘要/尺寸/版本/平台，保持现有 native slot/rollback 用例。该测试不表示离线分发入口已实现。
- 本地隔离环境没有 Rust/Rclone/OpenSSH 可执行文件，新增产品组合测试通过已有 GitHub Actions 运行；实际结论以对应提交的运行结果为准。D0 不修改发行版本或真实设备。后续 D1/D4 仍需验证真实 SSH 会话与目标端状态绑定，不把合成验证当实机验收。


## D1 / D2 实现检查点

- 新版节点可用资源所属端路径证明及受管 SFTP 会话；旧版参与节点仍采用原有复制路径，不把它们标记为具备资源租约能力。
- 三方物理文件复制优先尝试目标拉取，再尝试来源推送；仅在提交前可尝试其他路线。请求已写入派单日志后，即使回执丢失也不重新选择执行端。原始任务进度、文件明细、取消命令定位到实际执行端；发起端保留持久回执及最近一次状态。
- POSIX OpenSSH 原生 sftp-server 是本批受管数据服务端的前提；Windows 远端受管 SFTP 服务尚未完成兼容验证。Windows 可以作为执行端使用已受管的 POSIX 成员；双方均缺少该能力时保留旧路线。原生路径证明要求普通文件名及可验证的路径映射，无法证明时拒绝远端派单。受管远程复制暂时采用常规或分片数据路径，不启用旧式远端归档优化；需要后续接入同一租约后恢复优化。
- 新增三节点真实 OpenSSH / 发行版 Rclone 验证用例，检查目标节点持有唯一复制任务及相同编号重试不另建任务。本检查点不表示三平台 CI 已全部通过，尚未进入 D3。

## D3 实现检查点

- 云盘来源：本机 `remote/<name>` 兼容现有接口；成员云盘以 `cloud/<endpoint>/<member>/<incarnation>/<generation>/<remote>` 返回，连接代次独立保留。配置 generation 是所属节点根据当前配置变化生成的不透明随机值，不发布配置、环境摘要或凭据；所属节点重启或配置变化会要求重新发现。配置代次与正文快照 revision 独立。
- 发现和总览使用现有认证管理连接，有限并行、短时缓存，并标记离线的上次采样；节点管理及按设备查询仍然只访问所属节点。浏览、检索、排序、分页、正文、容量、策略在所属端复用既有 Runtime/ledger。UI 和 MCP 使用相同路由，保留原来本机接口。
- D3 复用 D2 提交日志及 D1 数据会话，云盘固定由所属节点执行；不同节点云盘间直复制明确拒绝。旧版本无云盘路由能力不会伪造来源。D1 已知 Windows 受管 SFTP 服务端限制仍然存在（Windows 可作为云盘执行端访问受管 POSIX 成员）。不额外修改 sshd 或扩大权限。
- 三节点合成云盘（同名、不同本地 alias）通过正式 Rclone 和真实 OpenSSH 的新增集成用例覆盖发现、读取分页、所属端账本、容量/策略、双向复制、幂等、跨所有者拒绝和配置替换。D3 提交后由现有 CI 验证；不把 alias 夹具等同于第三方云服务实测。

## D4 实现检查点

- 提供节点从固定仓库按明确版本、目标平台选择正式资产，校验大小和 SHA-256，按资产名称及摘要缓存，缓存锁合并并发下载，共享读锁保护正在分发的包。保留最近四个可用资产，正在读取的文件不会被删除。
- 目标端通过认证管理接口分配私有 updates/incoming/<request_id> 暂存槽；成员身份和包元数据绑定在收据中。实际 ZIP 使用既有 Rclone/OpenSSH SFTP，不使用大 JSON、普通 storage-copy 或 Windows 长 stdin 管理命令。提供节点先读取目标生成的随机路径证明；接收端复核文件大小和 SHA-256，将 scratch 独立封存，再由原生更新器复核后进入相同的 unpack/switch/prune 路径。接收端不提供任意路径安装接口。信任边界仍是现役成员提供的正式发行元数据。
- 更新分发在提供节点后台运行，每提供节点至多三个目标、每目标一个任务。现有生命周期准入保证目标端实际安装与复制互斥，提供端分发期间不能自行更新。管理页面关闭不影响已受理的单目标任务；提供节点进程被终止时保留未确认回执，不自动重放。目标一旦受理 staged install，独立更新器负责试运行和回滚。
- 单节点及批量管理提供来源选择；兼容旧版直接下载。远端提交回执不明时查询原提供节点，不改走自行下载。MCP 现有 device.update.catalog/install 支持 provider_device/provider_connection；device.lifecycle.status 可查询提供节点的 distribution_request_id。
- 新增真实三节点 OpenSSH、发行版 Rclone、模拟正式 Release 的组合测试：目标禁用 GitHub，两个目标同平台只下载一次，坏包拒绝、相同请求不重复、提供节点更新互斥、试运行失败后回滚。Windows/macOS 复用单元及现有更新器验证；跨平台真实分发仍需对应实机验收。未发布版本或部署设备。

## D5 实现检查点

- 面板、MCP 与 Skill 保留实际执行端和任务所有者，稳定任务引用包含账户、成员及入域代次（兼容旧版引用）。面板按所有者与任务编号分组和选择，取消/文件明细定位原任务；执行端持久回执可在详细记录清理后返回终态。已受理的原任务不会因回执丢失重新选执行端。指定执行端通过现有复制入口可选参数及文件操作右键菜单提供，云盘固定归属持有凭据的节点。
- 本机复制槽位与远端任务分别统计，不以本机两个任务为由禁止确定在远端执行的操作。云盘来源按所属设备组织。仅对当前已派发且尚未终结的任务有限并行查询（间隔 2 秒、每组最多四个），不可达的执行端保持最近一次状态并标记不确定，不轮询全织域历史。
- 复制执行端、实际写入资源所属端、发起端分别失效相关缓存。受管写入会话释放后所属端发布有界目录变更标识；前端去重刷新受影响的目录而非每次进度更新刷新。其他浏览节点仍按原缓存 TTL 和再次访问刷新，不增加全域广播。
- 更新分发的未知状态可只读核实原目标回执和版本；提供节点最后更新，接入节点若也是目标，必须先确认它的更新。旧节点保留原接口和已公布能力边界。
- 新增/扩展定向用例覆盖指定第三节点执行、MCP 稳定任务引用及错误成员代次、清理详细历史后的原终态、所属端目录变更、同编号不同所有者的面板操作与事件去重、提供端未知回执的只读恢复。待对应 CI 结果确认，不视为 D6 全量审计或跨设备实机部署。
- D1 的 Windows 受管 SFTP 服务端限制和旧归档加速未接入新租约的限制维持原状。

## D6 审计修复检查点

审计基线：`51f3dc2` 的 Actions 48511523237 三平台全绿；Linux 173 项 Rust 主库测试及真实 SSH/Rclone 三节点复制、云盘、离线更新测试通过。后续修复针对代码发现的实际缺口，不将基线绿灯当作新提交的验证证据。

- 安装收据恢复：受理后进程丢失时，以原更新请求和提交槽为准核实完成，不能仅凭相同版本号推断成功；重算摘要与封存移出生命周期锁。已确认的封存包由目标更新器复核。定期回收过期/终态暂存字节；同一原请求的回执保留。
- 任务恢复：仅用户显式用原编号、原时间和原选择重试时，向原执行端发送相同受理信封，执行端原日志拒绝重复启动。后台不自动重放。过期入站收据按现有重试窗口清理，正在运行的工作保留；实际准入仍检查收据存在。终态收据不在每个状态帧反复读取。
- 资源协调：同一节点的新建目录纳入路径读写互斥；已确认无实际数据会话的遗留占用在 30 分钟空闲后原子封闭并拒绝迟到会话，绝不因计时释放活跃或无法确认退出的进程。回收跳过已知离线成员并逐项保存未释放记录。
- 性能：一次复制复用预检的精确 SFTP 路径（未大小写折叠），避免第二次 REALPATH 会话并保持占用与传输路径一致；更新缓存改为同资产锁，不同平台可并行下载，剪枝保持下载与读取租约；并发来源发现与云盘总览合并查询，配置/策略变更期间的过时采样不重新写入缓存。
- MCP 与 UI：新旧任务引用兼容，直接结果/日志/取消工具也保留新版成员绑定，不隐式丢弃；更新提供端面板显示原分发编号并支持核实未知结果。

仍有限制：Windows 作为原生受管 SFTP 服务端未验证，不公布该能力；需要通过写入权限/路径证明的特殊或只读目录不具备普遍兼容性；旧归档加速在受管路径仍未纳入同一资源租约，继续使用常规和分片数据路径。不同节点云盘直复制仍不在本轮范围。实际性能提升倍数及真实第三方云服务、Windows/macOS 跨机组合需实机验收。D6 修复后的三平台和扩展回归由同一 PR Actions 验证。

## D6 Windows 与归档补完

- Windows 使用系统 Win32-OpenSSH sftp-server.exe，节点启动回环限定的受管流入口，当前有效资源 grant 的随机编号是数据会话凭证。通过原来绑定成员和主机密钥的 SSH direct-tcpip (-W) 转发，不经过远端 exec 的持续 stdin，不修改 sshd 配置。实际 SFTP 仍由已有 native gate/Job/租约管理；只读 grant 使用 -R。Unix 保留原直接子系统包装入口，转发流也用于受管归档。未安装系统 SFTP 或无法创建流入口的 Windows 节点不公布该能力。
- 归档优化仍由旧 Rclone archive/helper/controller 路径完成。将接收器独立 nonce/worker.lock/实际 writer lease 挂接到目标 grant，释放与取消同时检查真实接收进程。临时路径证明按预先生成的精确随机文件名占用，与本机和其他成员任务仲裁；证明结束后回收，实际文件仍受原 grant 保护。没有受管归档能力的旧节点保持已有行为，新节点仅在明确的写入前拒绝时走原 SFTP。Windows 路径证明追加文件所有者及 DACL 比对。
- 新增 Linux 实际 SSH 转发/SFTP 的二进制数据、只读会话、释放后拒绝旧凭证、真实小文件归档 materializer、写入时资源冲突、归档字节与临时文件回收用例。真实 Windows 跨设备和服务器 ACL 行为以新增针对性测试及对应实机结果为准。

Windows 另增加实际发行版 Rclone + 原生 `__storage-ssh` 适配器 + 原生启动门 + 系统 Win32-OpenSSH sftp-server.exe 二进制双向复制用例，CI 缺少系统服务端时安装该测试依赖。该 Windows 夹具只模拟 direct-tcpip 承载；真实 OpenSSH direct-tcpip 与资源所属端生命周期由 Linux 三节点用例验证。Windows 两台真实节点之间的 SSH 转发及账号权限仍需对应实机验证，不将组合夹具称为完整跨 Windows 实机验收。
