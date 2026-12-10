# Android A1 验证应用

这个最小应用验证共享 Rust 核心在 Android 模拟器中的成员身份、原生协议和生命周期。它只有一个状态页面；真实用户申请码入域界面、长期后台连接和移动业务面板属于后续阶段。

业务经 UniFFI 生成的 Kotlin/JNA 桥接调用同一个 weviar-core。手写 JNI 仅保留 Android application Context 初始化。应用不包含官方 Iroh Android AAR，也不持有第二个 Iroh endpoint。

## 构建

复用 JDK 21、Gradle 8.13、Android SDK 36 和 Build Tools 35.0.0。Rust 版本按仓库要求固定；本阶段只构建现有模拟器使用的 x86_64。Linux 原生构建需要已安装的 Android NDK 和 x86_64-linux-android Rust target。

在 Linux 构建机设置环境后运行：

```sh
export ANDROID_NDK_HOME=/path/to/android-ndk
# 若 Rust 安装在自定义位置，同时提供 PATH、CARGO_HOME 和 RUSTUP_HOME。
sh android/build-native.sh
```

输出集中在 android/app/build/generated/weviarCore，包含 jniLibs/x86_64/libweviar_core.so 和 kotlin/。可用 WEVIAR_ANDROID_OUT 与 CARGO_TARGET_DIR 指定当前工作区内的产物和缓存目录；WEVIAR_ANDROID_PROFILE 支持 release 或 dev。生成文件不提交 Git。

把上述产物目录传到 APK 构建机，在 PowerShell 运行：

```powershell
.\android\build-apk.ps1 -SdkPath $SdkPath -JavaHome $JavaHome `
    -GradlePath $GradlePath -NativeArtifacts $NativeArtifacts `
    -GradleUserHome $GradleCache -Offline
```

JNA 默认从 Maven Central 解析 net.java.dev.jna:jna:5.15.0@aar。已有本地 JNA AAR 时可传 -JnaAar，避免重复下载。最终 APK 为 android/app/build/outputs/apk/debug/app-debug.apk。

## 原生宿主对照工具

共享核心的 `examples/native_lab.rs` 接收有界 JSON 行输入，提供合成名册、状态调用、退役与停止操作。它与 APK 使用同一份 Rust 核心；实验状态应放在项目内独立目录。

Windows 版本可从手动运行“节点与发行包验证”工作流产生的 `weviar-native-lab-windows-x86_64` artifact 获取。这个构建 job 只在 `workflow_dispatch` 时执行，不加入正式发行的依赖条件。也可在已有 Rust 环境的宿主直接构建：

```sh
cargo build --locked --manifest-path crates/weviar-core/Cargo.toml --features network --example native_lab
```

成员资料、调用目标及 RPC 请求与 APK 使用相同类型；宿主夹具另外提供 `create_fixture` 和 `retire`，其命令形状见 `native_lab.rs`。详见 [A1 说明](../docs/ANDROID_A1.md)。低延迟对照与公网路径测试分别记录，公网地址公布成功不能替代实际 RPC 回执。

## 生命周期与调试入口

启动页绑定私有 CoreService；Service 在单独线程执行粗粒度 UniFFI 调用，状态目录位于 noBackupFilesDir/native-node。页面失去绑定时 Service 停止节点并释放原生对象。本阶段不把这种生命周期称为全天候后台节点。

Debug APK 另含受 android.permission.DUMP 保护的 Receiver；Release Manifest 不包含该入口。先打开本包 MainActivity，再向 org.weviar.android.A1_PROBE 提交 base64 UTF-8 JSON。运行脚本强制选择 emulator-*，不自动选真机。

```powershell
.\android\invoke-probe.ps1 -AdbPath $AdbPath -Serial $EmulatorSerial `
    -RequestId example-start -RequestPath .\start.json
```

请求形状：

| op | 其他字段 | 用途 |
|---|---|---|
| start | options 对象，例如 direct_only=true | 打开共享核心并启动端点 |
| status | 无 | 读取当前节点状态 |
| install_roster | proof 对象 | 交由共享核心验证并安装合成签名名册 |
| call | target、request 对象 | 交由共享核心核验成员身份并调用原生 RPC |
| stop | 无 | 关闭节点并释放桥接对象 |

target 和 request 的确切字段遵循共享核心协议；调试入口不授予额外成员权限。调用结果保存在本包 files/a1-results/<request_id>.json。每个新动作使用新 ID；结果不明时用 -ReadResultOnly 查询同一 ID。已有结果不会重放动作，进程退出遗留的收据返回 unknown。

验收使用合成成员和资源，不导入真实用户名册。保留本次输出后停止节点和本次启动的模拟器。
