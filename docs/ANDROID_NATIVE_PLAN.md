# Android 原生节点架构

[安装与构建](../android/README.md) · [存储与内容契约](ANDROID_A3.md) · [手机控制用法](../skills/weviar/references/android.md) · [验证范围](ANDROID_NATIVE_A6.md)

## 身份和接入

- 首次接纳沿用 `wevia-join-v1` 申请码和 WVM1 签名握手。发现地址只用于定位，授权以验证后的成员名册为准。
- 共享核心在 `crates/weviar-core/src/`。身份和名册保留 v1 的字段顺序、端口省略规则及签名字节。v2 原生成员可无 SSH 账户。已有桌面通过签名的 `NativeAccess` 变更增加 CA，保留原入域代次和 SSH 路径。
- 启用前须升级所有同步成员及 Windows SSH 授权助手。启用由本地管理入口发起，普通启动不升级名册，MCP 不写入成员信息。
- 每个入域代次只绑定一次 CA。叶证书续期不改名册，历史去重按实际公钥判断。私钥留在所属端，Android 使用 `noBackupFilesDir`。重启沿用原身份，凭据缺失时拒绝静默替换。

## 连接与调用

- 桌面网关复用 Pigeons 入口。WVN1 后跟 4 字节大端长度和 JSON 路由头，两端均含 endpoint、member、incarnation。成员中转在外层使用 WVR1 路由挑战和签名，端到端 mTLS 在内部完成。证书身份必须与路由头一致，中转不能代理任意本机地址。
- TLS 内通过 `POST /native/v1/rpc` 传递协议版本、请求编号、截止时间和操作。调用身份来自认证连接，执行账户由服务端固定。普通控制请求上限 64 KiB，带附件的 `capabilities.call` 在请求头声明后可到 4 MiB，响应上限 4 MiB，执行预算最多 30 秒。文件正文走独立数据流。
- 提交前确定未执行时返回 `not_started`。提交后断线或超时可能为 `unknown`，只查原请求，不自动重放。成员撤权使相关连接和会话失效，退役中转也会关闭相应外层连接。
- 桌面未启用原生接入时，`local_native_disabled` 表示本机能力缺失，手机可达性仍未知。地址公告、公共中继登记、当前路径和最近业务结果分别展示。

## 运行时

Android 的 CoreService 经 UniFFI 独占 Rust 核心和 Iroh Endpoint。页面绑定同一服务。用户开启持续连接后，`connectedDevice` 前台服务在退出页面后继续运行，可从通知停止。强停后需要用户重新打开应用。

网络变化触发现有 Endpoint 重检路径。旧生命周期的连接不能写入新连接池。平台层提供带时间的设备、电量、内存、容量和屏幕状态，不能覆盖核心维护的成员身份和账户。容量采样不授予目录访问权。

## 手机控制

桌面和 MCP 共用[能力目录](../terminal-prototype/src/capabilities/android.json)。[共享核心](../crates/weviar-core/src/android_control.rs)负责调用方、成员代次、单会话、输入互斥和回执。[平台适配](../android/app/src/main/java/org/weviar/android/ComputerUseController.kt)负责窗口、节点、截图和系统回调。

- 打开会话要求无障碍已授权且服务连接、本地开放、屏幕可交互且已解锁。会话绑定调用方和入域代次。并发输入返回冲突，关闭不能排在输入之后。停止、撤权、锁屏或服务重启使旧会话失效。本地停止同时关闭开放开关，已交给系统的手势仍可能完成。
- 节点引用绑定原观察和调用方。执行前重新核对窗口、方向、节点和期限，失效时返回 `stale_observation`。无观察的坐标或导航动作须给出当前包名与方向。截图按需获取，使用返回的图像到显示器坐标变换。截图受限时可保留结构树，敏感节点文字脱敏不保证截图像素脱敏。
- 输入在副作用前登记请求指纹。同一调用方、编号和参数返回原回执，参数不同则拒绝。系统接受动作记为 `submitted`，手势完成回调可记为 `system_completed`。业务结果需另行观察。中断后状态不确定时不补发。
- 查询回执的外层 `completed` 仅表示响应已保存，仍须检查动作结果。持久回执不重复保存截图正文，历史图像标记为 `screenshot_not_retained`。
