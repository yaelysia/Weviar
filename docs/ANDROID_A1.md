# A1 原生成员与协议实现

本阶段按 [Android 原生节点施工方案](ANDROID_NATIVE_PLAN.md) 建立协议与共享核心。`android/` 是模拟器验收用的最小前台应用；申请码界面、持续连接服务、存储、Computer Use 和 MCP 业务接线继续由 A2–A5 完成。

## 代码边界

| 位置 | 责任 |
| --- | --- |
| `crates/weviar-core/src/identity.rs`、`ledger.rs` | 从桌面复用成员签名与名册验证；保留 v1 canonical 字节，增加明确的 v2 SSH/native 资料 |
| `tls.rs`、`rpc.rs` | 成员 CA 绑定、标准双向 TLS、固定账户 dispatcher、有界 HTTP/1 请求与结构化错误 |
| `tunnel.rs`、`iroh_transport.rs`、`network.rs` | WVN1、兼容 WVR1、固定 Iroh、唯一 Runtime/Endpoint、连接复用、路径采样与撤权 |
| `terminal-prototype/src/node/service/native.rs` | 桌面本地启用、私有凭据、在节点自身账户执行只读能力 |
| `terminal-prototype/src/node/mesh_gateway/` | 在既有 Pigeons 入口分流 WVM1/WVN1/WVR1；中转不终止端点 TLS |
| `android/`、`ffi.rs`、`android.rs` | Service 管理核心生命周期，UniFFI/Kotlin 绑定，小型 JNI 初始化 Android Context |

桌面仅使用共享 crate 的默认 `rpc` feature，不将第二套 Iroh Endpoint 装入桌面。Android 启用 `ffi`，复用同一核心；`bindings` 仅用于构建时生成 Kotlin。`network` 用于独立协议测试和验收夹具。

## 兼容与启用

v1 资料仍按原字段、字段顺序、默认端口省略规则序列化。独立固定签名夹具验证历史字节和 checkpoint ID；不能通过同时修改序列化与反序列化来掩盖兼容破坏。

v2 原生成员可以没有 SSH 账号、登录公钥或 SSH 主机密钥。已有桌面通过签名的 `NativeAccess` 变更增加 native CA，原成员、入域代次和旧历史保持不变。一个入域代次只绑定一次 CA；运行叶证书续期不改变名册。历史去重解析证书内的真实公钥，不能通过给旧密钥重签另一张证书绕过撤权。

所有参与名册同步的桌面及其 Windows SSH 授权助手应先升级到支持 v2 的版本。然后由本地管理入口调用 `mesh-native-enable`。普通启动不会自动执行这一操作，也不将其加入 MCP 工具目录。存在旧 Windows 授权助手时，启用操作在发布 v2 前返回明确的助手升级要求。

CA 私钥只写入所属节点私有状态。Android 使用 `noBackupFilesDir`，正常进程重启保留身份；卸载或清除应用数据会丢失这个实验身份。凭据缺失时不会给已登记身份悄悄换一把 CA。

## 字节流与 RPC

桌面外层仍采用现有 Pigeons ALPN 和单个双向流。直接原生入口是 `WVN1`，随后为 4 字节大端长度与 JSON：

```json
{
  "version": 1,
  "source": { "endpoint": "<endpoint>", "member": "<member>", "incarnation": "<incarnation>" },
  "target": { "endpoint": "<endpoint>", "member": "<member>", "incarnation": "<incarnation>" }
}
```

这份头部仅用于路由。随后两端完成标准 mTLS，并核对实际通过证书验证的成员与头部完全一致。经成员中转时，外层使用原 WVR1 的路由挑战与签名，内部仍为完整 WVN1 和端点 mTLS。中转不得指定其他目标、执行账户或任意本机 URL。

TLS 内请求采用 `POST /native/v1/rpc`。A1 仅登记三个查询：`device.status`、`capabilities.list`、`capabilities.describe`。

```json
{
  "protocol": 1,
  "request_id": "sample-001",
  "deadline_unix_ms": 1900000000000,
  "operation": { "method": "device.status" }
}
```

调用方必须填写当前请求的实际期限，上面的值仅展示字段。身份来自认证连接，账户来自 serving node，均不允许请求指定。连接失败和提交前过期返回 `not_started`；提交后断线或本地期限到达保留 `unknown`，不自动重放。服务端响应总是给出真实执行账户；尚未收到服务端响应的本地失败不猜测账户。

控制请求最多 64 KiB，响应最多 4 MiB，请求期限最多执行 30 秒。后续文件数据走独立流，不放入这个 JSON 控制消息。A1 没有用只读请求的收据规则冒充文件写入或界面输入的持久幂等实现。

名册在载入或更新时验签，调用热路径读取已验证状态。撤权更新同一个信任对象，关闭现有 TLS/RPC 会话；中转成员退役还会关闭对应外层连接。连接状态记录实际 Iroh 路径、RTT 和采样时间。外部 Pigeons 没有提供当前路径时，桌面返回 `unknown`。

## 构建与定向验证

共享核心：

```sh
cargo test --locked --manifest-path crates/weviar-core/Cargo.toml --features network
```

覆盖冻结 v1 签名、原生成员、CA 绑定、错误身份、撤权、请求期限、取消、中转 TLS 与两个实际 Iroh Endpoint 的直连/持久化。桌面现有成员及 SSH 测试继续使用 `terminal-prototype`，新增 gateway 路由测试验证 WVR1 签名字节与 WVN1 身份绑定。

Android 构建与测试命令见 [android/README.md](../android/README.md)。Linux 使用现成 NDK 编译 `x86_64-linux-android`，生成 UniFFI Kotlin/JNA 绑定；Windows 使用已有 SDK、JDK 和 Gradle 组装 APK。版本由 Cargo.lock 与 Gradle 配置记录，不依赖 A0 官方 Iroh AAR。

`examples/native_lab.rs` 是有界 JSON 行协议的验收夹具，只使用临时合成成员。它可生成测试织域、接纳 APK 公共资料、调用或退役测试成员。交换的只有公共资料和签名名册，Android 私钥留在应用内。Debug Receiver 仅随 debug APK 打包，要求系统 DUMP 权限；部署脚本必须明确指定 `emulator-*`，不会自动选择真机。

当前验收以 x86_64/API 36 模拟器为对象。API 30 真机、arm64 产物、蜂窝切换、深度 Doze 与厂商后台策略仍留待对应阶段；A1 使用界面绑定的 Service，持续连接模式和 Foreground Service 属于 A2。

## 施工记录（2026-12-10）

代码在 `feat/android-native-a1` 分支维护；A1 不改写已有生产成员资料，也不随测试启用现役节点的 v2 Profile。

| 验证 | 已取得的结果 |
| --- | --- |
| 共享身份与签名名册 | 6 项通过，含独立 v1 固定签名夹具、native-only 资料和历史 CA 公钥去重 |
| mTLS、请求及中转 | 8 项通过，含错误身份、固定账户、撤权、期限和端点间 TLS |
| 真实 Iroh Runtime | 1 项通过，含连接、身份持久化、退役关闭以及私钥缺失时拒绝静默换身份 |
| 桌面成员、网关和 SSH 授权助手 | 31 项通过 |
| 桌面设备连接 | 9 项通过 |
| 桌面全部二进制 | `cargo check --locked --bins` 通过 |
| CI | Linux、Windows、macOS、原生成员协议及旧 Git 兼容任务全部通过；未发布正式版本 |
| Android 原生构建 | NDK r28c / API 30 目标成功编译 x86_64 Rust 库，并生成 Kotlin 绑定 |
| Android APK | SDK 36 / Gradle 8.13 实际打包通过，debug APK 为 27,693,978 字节 |
| Android 加载 | API 36 / x86_64 模拟器安装、冷启动及自建 Rust 库的 JNI 初始化通过 |
| Android → Windows 宿主 | 真实 `device.status` 成功，实际选中直连路径 RTT 约 6.74 ms |
| Windows 宿主 → Android | 真实 `device.status` 成功，返回 `owner_account=android-app`、`platform=android`，实际直连路径 RTT 约 3.72 ms |
| Android 进程重启 | 进程实际更换后，endpoint、member、incarnation 和 CA 全部不变，保留有效名册 |
| 重启后的业务调用 | 再次完成真实 `device.status`，实际直连路径 RTT 约 6.35 ms |
| 签名退役 | Android 导入有效退役记录后，成员为 `not_active`、连接池为空，调用返回 `member_revoked / not_started` |

最新完整 CI 见 [A1 验证流水线](https://github.com/yaelysia/Weviar/actions/runs/48546680541)，对应提交 `8ab7687673f9dfacee64ef25f2a3ee181881a9dc`，所有验证 job 均成功。APK 使用 `a6e0e15` 的 Android 源码，与该 CI 的共享核心一致；后续 `d756997` 只修正探针脚本的 UTF-8 读取，已通过读取原请求回执验证，没有重放请求。

较早一轮 Windows CI 在未修改的终端重连测试退出阶段返回 `0xC000013A`；同一源码的限定重跑及上述最新运行均通过，没有修改相关终端代码或放宽测试断言。

模拟器与 Windows 宿主使用两套独立的成员身份、同一合成签名名册和双向 mTLS，两端均采用 `direct_only`。反向连接复用 Iroh 已学习的路径，没有使用 ADB 端口转发。上述 RTT 是本次所选网络路径的样本，不是整条 RPC 耗时或真实手机公网性能结论。宿主工具来自 [Windows 对照构建](https://github.com/yaelysia/Weviar/actions/runs/48546680541/job/149152583514)，与 APK 的共享核心源码一致。

撤权测试分两步保留原始语义：宿主先知悉 Android 退役、Android 尚未同步时，旧调用因连接关闭返回 `connection_closed / unknown`，没有取得成功响应，也没有自动重放；Android 同步签名退役记录后，在本地提交前明确拒绝调用。第一步不能被记成已经确定的 `not_started`。

### 公网场景的实际边界

本轮 APK 与远端 Linux 夹具的公网调用未通过。首次前向调用在 Iroh 建连后等待原生 TLS 超时，反向调用在 Iroh 握手期间被关闭。随后加入仅用于诊断的宿主入站日志，使用更新地址再次测试，客户端在业务提交前超时，宿主没有收到入站连接事件。两端当时均处于运行及有效成员状态，Android 保持亮屏、同一进程和持续绑定的 Service。

这些结果尚不足以确认公网失败的根因，也没有得到成功业务连接的路径/RTT 样本。它们与 A0 的公网慢路径记录分别保留；正式协议、认证规则和超时值没有为此修改。临时宿主诊断代码已恢复，测试进程正常结束。低延迟直连对照的结果与此公网场景分别记录。

### 构建中确认的复用边界

- UniFFI 0.31 的 ELF 绑定提取依赖常规符号表。Android 构建单独使用 `strip=debuginfo`，并检查 Kotlin 文件实际生成，避免生成器退出成功但没有绑定文件。
- 生成绑定的 Android API 注解直接复用 AndroidX Annotation 编译依赖。PowerShell 构建脚本读取原生进程实际写入的退出码，不用局部同名变量遮蔽结果。
- Android 只加载自建 `weviar-core`。当前 Iroh 1.5 的默认 TLS 配置使用内置 WebPKI 根证书，`ndk_context` 提供 Android DNS 所需上下文，不额外加入官方 Iroh AAR 或未启用的系统证书验证器 AAR。
- 当前 `netwatch` 的 Android 路由监听尚未实现。A2 由 Kotlin 接入系统网络变化事件，并在相应生命周期下验证重连；A1 的端点启动和协议通信不替代这项工作。

A1 的共享协议基础、自建 Android 核心加载及模拟器直连闭环已完成。公网连接场景仍保留为未通过项，尚未验证真实手机或实际多成员中转部署。下一阶段从 A2 的申请码接入、名册同步、Service 生命周期及网络变化处理继续，同时定位上述公网场景。文件传输与 Computer Use 保留在 A3、A4，分别在实现业务时同步接入现有 MCP 目录。

本阶段测试宿主和模拟器均已正常停止，合成私钥、已消费请求、传输压缩包及临时诊断脚本已清理；保留 APK、宿主工具、原始结果和可复用构建缓存。实验与构建目录沿用所属项目的上层登记，不重复登记子目录。完整原始证据保存在各执行端项目目录内，公开仓库保留本施工记录和通用复现入口。
