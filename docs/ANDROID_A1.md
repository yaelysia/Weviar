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

当前验收以 x86_64/API 36 模拟器为对象。API 30 真机、arm64 产物、蜂窝切换、深度 Doze 与厂商后台策略仍留待对应阶段；A1 的前台 Service 不代表已经完成持续连接模式。
