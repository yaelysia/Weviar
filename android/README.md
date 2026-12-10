# Android 原生节点 · A2

Android 平台层通过 UniFFI Kotlin/JNA 调用同一个 `weviar-core`，手写 JNI 仅初始化 Android Application Context。应用不包含第二个 Iroh AAR 或独立 Agent/MCP 服务。

A2 提供单页入域与运行状态界面：生成、复制、取消申请码，观察接纳结果，刷新成员名册，查看真实设备采样，以及用户主动开启的持续连接。存储、Computer Use 和完整移动业务面板按后续阶段施工。

## 运行与入域

打开应用会在页面存续期间连接节点。点击“生成申请码”，在现有织域设备面板中接纳手机；申请码有效期为 10 分钟，重新生成会使旧码失效。成员身份、申请票据、接纳与名册验证均由共享 Rust 核心管理。界面分别显示未入域、等待接纳、已入域、已退役，不把离线显示成退出。

退役成员不会通过清除身份重新申请。A2 不提供退役后重新入域入口，也不提供手工导入签名名册的用户界面。

默认关闭页面即停止临时连接。用户点击“开启持续连接”后，私有 `CoreService` 作为 `connectedDevice` 前台服务继续运行，通知和页面均有停止入口。服务由用户在可见页面启动；系统恢复 sticky 服务时沿用既有身份。强制停止、系统后台限制或无网络仍可能使节点离线，应用不绕过这些限制，不设置开机启动、推送唤醒或电池优化豁免。

Android 13+ 的通知权限可以单独拒绝；应用如实显示权限状态，拒绝通知不会禁止前台服务启动。Manifest 声明前台服务及 `connectedDevice` 类型权限，并以普通 `CHANGE_NETWORK_STATE` 满足该类型前置要求；没有申请蓝牙、定位或存储权限。

`NetworkMonitor` 只监听默认网络，等待系统的能力和链路回调后去重、合并通知 Rust。`network_change` 的回执表示已提交重新检测，恢复结果以核心的实际连接状态为准；未验证互联网仍可进行局域网成员通信。网络变化不更换成员身份，不自动重放业务请求。

## 真实设备状态

`PlatformStatus` 通过 Android 公共 API 采集型号和系统版本、电池、内存、内部数据分区容量、网络类型及可用性、屏幕与锁定状态。容量明确限定为内部数据分区，屏幕尺寸明确为显示模式的物理像素。CPU/GPU 使用率等未采集指标标记 `supported=false`，不填假 0。

平台快照通过本地 `native_update_platform_status` 更新共享核心的 `device.status`。Rust 保留成员、平台和执行账户等核心字段；界面和已认证远端请求消费同一份采样。每份快照含实际采样时间。

## 构建

复用 JDK 21、Gradle 8.13、Android SDK 36 和 Build Tools 35.0.0。最低 API 30，target API 36。Rust 版本按仓库要求固定；当前先构建模拟器使用的 x86_64。Linux 构建机需要 Android NDK 与 `x86_64-linux-android` Rust target。

```sh
export ANDROID_NDK_HOME=/path/to/android-ndk
# 自定义 Rust 安装同时提供 PATH、CARGO_HOME 和 RUSTUP_HOME。
sh android/build-native.sh
```

输出为 `android/app/build/generated/weviarCore` 下的 `jniLibs` 和 `kotlin`。可用 `WEVIAR_ANDROID_OUT`、`CARGO_TARGET_DIR` 指向工作区内产物及缓存目录，`WEVIAR_ANDROID_PROFILE` 选择 release 或 dev。生成文件不提交 Git。

```powershell
.\android\build-apk.ps1 -SdkPath $SdkPath -JavaHome $JavaHome `
    -GradlePath $GradlePath -NativeArtifacts $NativeArtifacts `
    -GradleUserHome $GradleCache -Offline
```

JNA 默认解析 `net.java.dev.jna:jna:5.15.0@aar`，已有本地 AAR 可传 `-JnaAar`。APK 为 `android/app/build/outputs/apk/debug/app-debug.apk`，包名为 `org.weviar.android`。A1 的 `org.weviar.android.a1` 仅为此前隔离实验包；本阶段无真实用户数据迁移。

## 宿主与模拟器验收

共享核心的 `examples/native_lab.rs` 是有界 JSON 行宿主，使用同一个核心。状态放在项目内独立目录，不导入真实用户名册。Windows 版本可从手动“节点与发行包验证”工作流的 `weviar-native-lab-windows-x86_64` artifact 获取，或在已有 Rust 环境构建：

```sh
cargo build --locked --manifest-path crates/weviar-core/Cargo.toml --features network --example native_lab
```

实际申请码接纳与原生 RPC 才构成 A2 验收；手工 proof 夹具不能替代用户入域闭环。局域网与公共中继结果分别记录，公布地址不能替代成功调用。

Debug APK 含受 `android.permission.DUMP` 保护的 `ProbeReceiver`；Release Manifest 不包含该入口。打开本包 MainActivity，或先在可见页面启用持续连接，再提交测试请求。脚本强制选择 `emulator-*`，不会自动选择真机。

```powershell
.\android\invoke-probe.ps1 -AdbPath $AdbPath -Serial $EmulatorSerial `
    -RequestId example-status -RequestPath .\status.json
```

| op | 其他字段 | 用途 |
|---|---|---|
| start | 可选 options，如 direct_only=true | 打开核心并启动端点；变更连接模式前先 stop |
| status | 无 | 读取核心、Android 运行和权限状态 |
| request_join | 无 | 生成真实申请码 |
| cancel_join_request | 无 | 使当前申请失效 |
| refresh_membership | 无 | 刷新经过验证的成员状态 |
| persistent | enabled 布尔值 | 复用用户持续连接入口；启用时需符合系统前台启动条件 |
| network_changed | 无 | 提交核心网络重检；不代表重连成功 |
| install_roster | proof 对象 | 保留的合成协议夹具入口，不用于用户入域 |
| call | target、request 对象 | 调用经过成员认证的原生 RPC |
| stop | 无 | 停止持续/临时连接并释放核心对象 |

广播 action 为 `org.weviar.android.PROBE`，目标组件为 `org.weviar.android/org.weviar.android.ProbeReceiver`，请求仍为 base64 UTF-8 JSON。结果存于本包 `files/probe-results/<request_id>.json`。每个新动作使用新 ID；结果不明时通过 `-ReadResultOnly` 读取同一 ID。已有回执不重放动作，进程退出遗留的未完成收据返回 unknown。

验收结束保存关键结果，停止本次服务、宿主和模拟器，清理合成私钥、申请码及临时请求文件。具体阶段范围见 [原生节点方案](../docs/ANDROID_NATIVE_PLAN.md)、[A1 协议基础](../docs/ANDROID_A1.md) 和 [A2 运行时与验证结果](../docs/ANDROID_A2.md)。
