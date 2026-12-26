# Android 原生节点

Android 手机作为具有独立身份的织域成员，可查看设备、开放指定目录、收发内容、提交和查询文件任务，并在用户开放后提供屏幕观察与输入。手机不需要 Root、SSH Server、ADB 或端侧 Agent。桌面面板和现有 MCP/Skill 使用同一条成员认证业务链路。

[下载 Android 1.2.1 正式版](https://github.com/yaelysia/Weviar/releases/download/v1.2.1/weviar-android-1.2.1-arm64-v8a.apk)（versionCode `13`，`arm64-v8a`）。最低安装配置为 Android 11 / API 30，目标 API 36。已测设备和限制见 [Android 验证范围](../docs/ANDROID_NATIVE_A6.md)。

## 安装并加入织域

1. 将本次提供的 ARM64 APK 放到手机，在系统安装器中打开；系统要求时，为当前下载或文件管理应用授予安装应用权限。普通用户使用 APK 即可，无须开发工具。
2. 在参与同步的桌面上安装支持原生成员的版本；Windows 已安装共享管理员 SSH 授权助手时，同步更新助手。
3. 在现有桌面的「设置 → 织域成员」点击「启用手机接入」，阅读本机资料升级与其他节点兼容说明后确认。等页面显示「本机已启用」。
4. 打开手机「设备」页，点击「生成申请码」，再点「复制完整申请码」。在上述桌面的「接纳新设备」中粘贴并接纳。申请码有效期为 10 分钟，重新生成会使旧码失效。
5. 手机显示已加入织域后，可在桌面选择这台手机查看实际连接和能力状态。名册已出现手机与业务连接成功是两个状态；尚未同步时，可在手机点击「刷新成员状态」。

其他需要直接访问手机的桌面，也在各自「织域成员」页启用手机接入。该操作保留原有成员身份，为本机开放原生通信。遇到授权助手或版本不兼容提示时，按提示更新后再操作；不会在普通启动时自动启用。

产品包名为 `org.weviar.android`。已有隔离测试包与产品包是不同应用，首次安装产品包需要独立入域与系统授权；不要跨包复制私有身份。已经退役的手机会显示退役状态并拒绝旧身份的业务访问，当前界面不提供该身份重新入域操作。

## 四个页面

| 页面 | 可以做什么 |
| --- | --- |
| 设备 | 查看节点与成员状态、申请码、设备名册、采样状态；开启或停止连接 |
| 存储 | 添加系统授权目录、暂停或恢复织域开放、浏览目录、选择复制来源和目标、查看传输记录及取消或恢复原任务 |
| 消息 | 选择内容和接收设备、查看往来与待发送内容、打开或另存附件 |
| 设置 | 查看系统授权与本地开放状态；进入通知、电池、无障碍和手机控制设置 |

底部导航共用同一个节点 Service。页面切换不创建新的成员身份；持续连接是否保留由连接模式决定。

### 开放目录与复制文件

在「存储」的本机目录列表点「向织域开放手机文件夹」，或进入「开放目录 → 添加系统目录」。建议只选择需要共享的文件夹。确认授权后，在电脑的「文件」页刷新手机目录。没有添加系统目录时，电脑通常只能看到「收件文件」和「待发送文件」。每个目录的系统授权和织域开放分开管理。

- 「暂停开放」保留系统授权，但立即使旧引用和在途传输失效；「恢复开放」重新允许织域访问。
- 「移除系统目录授权」释放该目录的持久授权。需要再次访问时，重新通过系统选择器添加。
- 应用仅访问所选目录和自己的受管目录；显示名不是磁盘路径。

在浏览区选择设备和目录，点击文件或目录的「选为复制源」，再选择目标目录。核对页面显示的来源和目标后点击「开始复制」。手机与桌面间复制由桌面执行，进入「存储 → 传输记录」可看到真实执行端。

「已受理」表示任务已交给执行端。点击「查询原执行端」读取最新进度和终态；取消受理后仍要查询最终结果。已取消、失败或中断的原生文件任务可点「恢复未完成文件」，保留原任务编号与已完成文件。结果未知或原任务未找到时保留原查询入口，不自动重新提交，也不覆盖已有不同内容。

### 发送和接收内容

在「消息」选择相册（图片或视频）、音频、文件、链接、文本或拍摄。导入后点选设备即发送，关闭选择面板可留在「待发送」。也可以从其他应用的系统分享菜单选择织域，再选择接收设备或「保存到待发送」。在这个预览步骤取消不会导入文件或创建草稿。

分享前会按 UTF-8 字节数检查长度。单条文本最多 48 KiB，链接和附件说明最多 8 KiB，每条消息最多 128 个附件。选好设备后，导入和发送由同一个本机服务处理。离开页面后不再依靠界面回调触发发送。若进程被系统结束，请返回消息页核对草稿和回执。

打开消息页时，织域会分次查询近期消息和接收中的附件回执。离开页面后停止定时查询。结果不明时点「查询原回执」，不会重新投递。已读和已保存状态不会随晚到的旧回执回退。

在「设置 → 通知」可分别管理持续连接、新消息与附件、文件与传输结果。通知不含消息正文、文件名或发送人。打开消息详情后会撤下该消息的提醒。手机在本地写入文件或收到执行端的任务终态时通知，远程任务的实际结果以执行端为准。

在「全部设备」选择设备会话，或使用「全部」「收到」「发出」「待发送」查看最近记录。打开收到的消息会标为本机已读。点附件按文件类型调用系统应用，点「其他应用」临时选择打开方式，点「另存为」选择保存位置。仅主动点击时打开 HTTP 或 HTTPS 链接。

消息入箱和文件保存分别确认。发送方需保持在线，直到接收端复制完成。更新后的手机将发送者拥有且带版本的文件逐个接收到受管收件目录。中断时在详情选择「接收剩余附件」。更新后的桌面端在节点数据目录 `native-content/files/<收件编号>/<附件序号>/` 中按原文件名保存，复用原生复制任务。旧端只确认消息时，不能据此判断附件已保存。

界面通过 `ExchangeRepository` 读取收发模型和提交操作。`ExchangeSystem` 与 `ExchangeProvider` 处理系统选择器和临时 URI 授权。`CoreService`、`StorageStore`、`AttachmentReceiver` 负责本机持久状态与认证数据流，界面不解析线协议或直接发起网络请求。

打开消息页时，应用会对正在接收的附件和结果尚未确认的消息查询原回执。间隔逐步增大，离开页面后停止。手动刷新可再次查询，不会重新发送。

### 在手机上更新

进入「设置 → 应用更新 → 检查并下载正式版」。首次自动检查优先从 GitHub 获取稳定版，以后优先尝试上次成功且仍在名册内的来源。自动模式失败时会尝试其他来源，包括已启用手机接入、支持 APK 代下载的电脑。已发现新版本但下载失败时，其他来源的旧版本不会被当作最新版本。也可以直接指定手机或电脑。设备列表基于名册，离线或旧版电脑可能暂时不能提供安装包。

试用实验版时，先选下载方式，再点「指定 Alpha 版本」，输入完整版本号（例如 `1.2.1-alpha.5`）。仅本次查询指定的公开预发布，直连和电脑代下载都要求版本完全一致。自动切换来源不会切换版本。仅桌面发行的版本没有 APK。代下载电脑需升级至 1.2.1-alpha.5 或更高。旧手机端首次需手动覆盖安装带此入口的 APK。实验版可升级到同一基础版本的正式版或更高版本，均要求 versionCode 递增。

检查或下载期间可以点「取消检查或下载」。当前网络调用结束后停止，不再切换其他来源。重新检查时，只有缓存文件与当前发行信息、安装包身份及签名重新核验一致，才会跳过下载。确认安装仍需经过系统安装器。

电脑只下载固定发行仓库的 Android ARM64 包，缓存校验合格的文件。手机通过已认证的成员连接读取，再核对大小、SHA-256、包名、版本和签名。按页面提示允许该安装来源，并在系统安装器中确认。安装前不用卸载原应用。没有「应用更新」入口的旧版本需先手动覆盖安装一次。

### 连接诊断

在「设置 → 连接诊断」核对节点是否运行、是否入域、网络是否被系统暂停，以及最近一次成员同步时间。可长按选取版本和状态摘要。摘要不包含成员标识、网络地址、申请码、正文或文件路径。

- 手机显示未运行时，先开启连接。需要熄屏收件时检查持续连接和系统后台活动权限。
- 更换网络后仍无法连接时，点「重新检查网络」。重检只提交路由检查，不修改身份或权限，也不能证明某个对端已上线。稍后点「刷新本机状态」核对时间，再尝试一次只读目录浏览。
- 刚入域、没有其他成员或尚未同步时可显示「暂无记录」。一次同步失败也不代表所有设备都离线。

### 后台连接与升级恢复

需要熄屏收件时，请开启「持续连接」。只在页面打开时连接的模式会在页面关闭后释放节点。升级完成时会尝试恢复已开启的持续连接，手机系统可能拦截启动广播，此时打开织域任意页面即可恢复。荣耀设备可在系统应用启动管理中检查后台活动和自启动限制。主动停止连接的选择会保留。

手机按系统通知处理网络和屏幕变化。系统明确报告无网络、被阻止或暂停时，暂停自动名册同步和路由重检，恢复可用时重新检查。未通过公网验证的局域网仍可使用。正常名册同步间隔在亮屏时为 120 秒，熄屏时为 180 秒。正在传输的文件、消息和手动请求不等待这个定时器。

桌面后台按上次状态调度手机探测。亮屏或屏幕状态未知时以 40 秒为阈值，熄屏时以 80 秒为阈值，失败后以 60 秒为阈值。调度器每 20 秒检查一次，实际结果还受排队和网络延迟影响。需要立即确认时可手动刷新。

系统无障碍授权、服务是否已连接、织域本地开放是三个独立状态。应用升级后若显示「已授权，等待系统连接」，请先等待系统重新绑定。系统确实关闭了授权时，需要在手机设置中手动开启。升级流程不会自行获取无障碍权限。

### 开放和停止手机控制

1. 在「设置」打开「手机控制」，点击「打开系统无障碍设置」。
2. 在系统中启用「织域手机控制」，返回应用，打开「开放手机控制」。
3. 保持手机已解锁、屏幕可交互。桌面选择手机后可打开控制入口；Agent 使用现有能力目录中的 `android.control.*`、`android.screen.inspect` 和 `android.input.*`。
4. 在手机点击「立即停止并暂停开放」，或使用通知中的「停止手机控制」，即可结束控制并关闭应用内开放。系统无障碍按钮是否显示取决于系统配置。

系统授权、无障碍服务连接、应用内开放和屏幕状态会分别显示。开启手机控制会使用持续连接。锁屏、权限撤回和节点重启会结束会话，重新连通不会恢复旧输入队列。输入一次只允许一个会话。

仅授权、开放控制或保持空闲会话时，织域不订阅窗口和文本变化事件。观察或输入期间临时订阅，最后一个请求结束或控制停止时取消。Android 13 及以上同时停用空闲时的无障碍节点缓存。手机控制仍要求主屏亮起且已解锁，熄屏收件不代表能在熄屏时操作其他应用。

观察可包含结构树及单次截图；系统保护窗口可能只能返回结构树及截图受限原因。页面或方向变化后要重新观察。操作回执记录 Android 是否接受或完成动作，目标应用是否真正达成目标仍要观察确认。结果未知时查原回执，不重新点击。Agent 的完整操作链见 [Android Skill](../skills/weviar/references/android.md)。

## 连接模式和后台

默认只在应用页面打开期间连接。需要后台收件或访问目录时，在设备或设置页点击「开启持续连接」，同一 Service 会以前台服务方式继续运行。页面和通知均可「停止连接」，停止后保留成员身份与本机记录。

Android 13 及以上的通知授权单独显示；拒绝通知不等于前台服务不能启动。应用提供通知和电池优化设置入口，由用户按设备情况选择。系统后台限制或无网络可能使手机间歇离线；被强制停止后需重新打开应用，没有推送或远程唤醒。

荣耀设备若插线可用、拔线熄屏后失联，开启持续连接后可在设备页点「熄屏后连不上？」查看[荣耀后台设置](https://www.honor.com/cn/support/content/zh-cn00406916/)。在系统设置搜索「应用启动管理」，找到织域，关闭自动管理，允许后台活动，按需开启自启动。实测同时开启了自启动和后台活动，尚未单独验证每个选项。后台运行可能增加耗电。织域不会代改系统设置。

如果清理最近任务时系统停止了织域，请重新打开应用。需要避免误清理时，可在最近任务中锁定织域。复验时拔掉充电线并熄屏，用另一台已授权设备重新查询手机状态。仅看到通知不能确认手机可达。

网络切换会通知核心重新检查连接，不更换成员身份或重放业务请求。是否恢复以新的实际业务成功为准。设备页的采样附带时间，内存与容量按实际口径显示；未支持的指标不会伪装成零。

开发版不再定时采集内存和磁盘。节点服务首次读取时保留一份资源快照，需要最新值时，在「设备 → 查看设备详情」点击「刷新资源快照」。桌面读取的是最近一次快照，资源时间见 `resources.sampled_at`。网络、电池、锁屏状态随系统事件更新，不会改变资源时间。

收到文件任务或内容时，存储记录变化会通知可见页面。只有在等待入域，或正在查看可用的手机控制页时，应用才在亮屏前台定时检查相应进度。暂停开放手机控制后，织域停止订阅界面事件，保留系统授权。再次开放时恢复订阅。

持续连接会使用网络。没有其他有效成员时，名册同步等待入域、成员或网络变化。已成功同步的双方若刚确认名册一致，手机可省去紧随其后的反向握手。失败重试、手动刷新和实际网络切换仍可触发同步。流量计费属性变化只更新显示，不单独要求全部成员重连。

## 更新并保留原数据

安装同包名、同签名且 versionCode 更高的 APK，使用系统覆盖安装。不要先卸载或清除数据。升级后打开设备页核对仍在原织域，再检查原授权目录、任务和收发记录。签名不一致时 Android 会拒绝覆盖安装，应核对 APK 来源和对应包名。

成员私钥保存在应用私有、排除系统备份和迁移的目录。正常进程重启及同包升级保留身份；卸载重装会创建新身份。产品签名与隔离测试签名分别保管，不以切换包名绕过更新失败。

## 常见状态

| 页面提示或情况 | 对应处理 |
| --- | --- |
| 桌面本机尚未启用原生接入 | 在该桌面的「织域成员」页启用手机接入 |
| 手机已入域但暂时离线 | 检查手机连接模式、实际网络与系统后台限制；成员身份仍保留 |
| 无障碍已授权，手机控制尚未开放 | 在手机控制页打开应用内开放 |
| 屏幕已关闭或手机已锁定 | 在手机本地恢复屏幕交互并解锁，再建立新的控制会话 |
| 截图受限 | 读取可用结构树和具体原因，遵守目标应用的系统限制 |
| 任务、发送或输入结果未知 | 查询原执行端、原接收端或原输入回执 |

## 平台实现

平台层通过 UniFFI Kotlin/JNA 调用唯一的 `weviar-core`；少量 JNI 仅初始化 Android Application Context。Service 独占 Runtime/Endpoint，网络变化经系统回调通知核心。文件 URI 留在 Android 平台层，网络使用绑定成员、授权版本与对象版本的引用；文件描述符移交给 Rust 后由单一所有者关闭。

## 构建

复用 JDK 21、Gradle 8.13、Android SDK 36、Build Tools 35.0.0 与既有 NDK/Cargo 缓存。最低 API 30，target API 36。正式设备包选择 `arm64-v8a`，`x86_64` 保留为开发模拟器目标。

先在 Linux 构建共享库，使用与 APK 相同的 ABI：

```sh
export ANDROID_NDK_HOME=/path/to/android-ndk
export CARGO_NET_OFFLINE=true
export CARGO_BUILD_JOBS=1
WEVIAR_ANDROID_ABI=arm64-v8a sh android/build-native.sh
```

自定义 Rust 安装同时提供 `PATH`、`CARGO_HOME` 和 `RUSTUP_HOME`；须已有对应的 `aarch64-linux-android` 或 `x86_64-linux-android` target。脚本固定 Cargo.lock，输出 `android/app/build/generated/weviarCore` 下的 `jniLibs` 和 `kotlin`。可用 `WEVIAR_ANDROID_OUT`、`CARGO_TARGET_DIR` 指定工作区内产物和缓存目录，`WEVIAR_ANDROID_PROFILE` 选择 release 或 dev。生成文件不提交 Git。目标原生库构建时将源码、Cargo 依赖和编译缓存路径映射为通用目录，避免 APK 的 Rust 错误位置携带私有构建目录；调用者的 Rust 编译选项保留，宿主绑定生成不使用这些新增映射。

### Release 签名与升级

产品包名固定为 `org.weviar.android`。长期签名私钥和签名配置保留在私有目录；升级沿用同一包名、同一签名和递增的 versionCode，不在每次构建时生成新密钥。

私有 Java properties 文件包含下列四项；`storeFile` 可为绝对路径或相对该配置文件的路径。Windows 路径使用正斜线，密码按 Java properties 规则转义。文件及其密码不提交源码、不写入构建日志。

```properties
storeFile=weviar-android-release.p12
storePassword=<private-keystore-password>
keyAlias=weviar-android
keyPassword=<private-key-password>
```

PowerShell 构建入口：

```powershell
.\android\build-apk.ps1 -SdkPath $SdkPath -JavaHome $JavaHome `
    -GradlePath $GradlePath -NativeArtifacts $NativeArtifacts `
    -GradleUserHome $GradleCache -JnaAar $JnaAar -Offline `
    -Abi arm64-v8a -BuildType Release -SigningProperties $SigningProperties
```

Linux 可使用相同的 Gradle 属性及已有离线仓库配置：

```sh
gradle --project-dir android --offline --no-daemon --max-workers=1 \
  -PweviarNativeDir="$NATIVE_ARTIFACTS/jniLibs" \
  -PweviarBindingsDir="$NATIVE_ARTIFACTS/kotlin" \
  -PweviarAndroidAbi=arm64-v8a \
  -PweviarJnaAar="$JNA_AAR" \
  -PweviarSigningProperties="$SIGNING_PROPERTIES" :app:assembleRelease
```

也可用环境变量 `WEVIAR_ANDROID_SIGNING_PROPERTIES` 提供配置文件位置。Release 缺少有效签名配置时构建失败，不回落到 SDK debug 签名。产物为 `android/app/build/outputs/apk/release/app-release.apk`，不可调试，且不包含 Debug 探针与测试 Activity。

开发包默认仍执行 `-BuildType Debug`，输出 `android/app/build/outputs/apk/debug/app-debug.apk`。隔离验收可传 `-ApplicationId`（Linux 为 `-PweviarApplicationId`），并选择该测试包原有的签名配置，构建用于同包升级的 Release。测试包与产品包是两个独立应用；跨包安装不计为升级保留身份。调试探针只在 Debug 包可用。

### 最终 APK 核验

用已有 SDK 的 `aapt`、`apksigner` 检查最终产物；预期签名摘要来自持久签名证书，而非先读取本次 APK 再将其当作预期值：

```sh
python -B tools/check-android-apk.py \
  --apk android/app/build/outputs/apk/release/app-release.apk \
  --aapt "$ANDROID_HOME/build-tools/35.0.0/aapt" \
  --apksigner "$ANDROID_HOME/build-tools/35.0.0/apksigner" \
  --application-id org.weviar.android --version-code 13 --version-name 1.2.1 \
  --abi arm64-v8a --signer-sha256 "$EXPECTED_SIGNER_SHA256"
```

工具核验包名、版本、min/target SDK、ABI、签名、不可调试和 Debug 组件缺席，并读取 APK 内每个原生库的 ELF LOAD 段及未压缩 ZIP 数据偏移，检查 16KB 对齐。通过结构校验不等于已经完成 16KB 设备运行验收。现有 ARM64 核心与 JNA 满足该对齐条件；当前 JNA 的 x86_64 仍是 4KB 开发目标，验证时显式传 `--page-size 4096`。Debug 包另外传 `--debuggable true`。此工具不安装或启动应用。

## 宿主与 Android 设备验收

从仓库根目录用 PowerShell 7 运行消息入口回归。先安装使用独立包名的 Debug 包，选择解锁的测试设备。脚本会停止该测试包并启动系统分享，检查取消、切到设置后再次分享和底部消息导航。只使用合成文本，不向成员发送消息。脚本不会卸载测试包。

```powershell
./tests/android/MessageEntrySmoke.ps1 -AdbPath $AdbPath -Serial $AndroidSerial -PackageName org.weviar.android.smoke
```

共享核心的 `examples/native_lab.rs` 是有界 JSON 行宿主，使用同一个核心。状态放在项目内独立目录，不导入真实用户名册。在已有 Rust 环境构建：

```sh
cargo build --locked --manifest-path crates/weviar-core/Cargo.toml --features network --example native_lab
```

实际申请码接纳与原生 RPC 才构成入域验收；手工 proof 夹具不能替代用户入域闭环。局域网与公共中继结果分别记录，公布地址不能替代成功调用。

Debug APK 含受 `android.permission.DUMP` 保护的 `ProbeReceiver`；Release Manifest 不包含该入口。打开本包 MainActivity，或先在可见页面启用持续连接，再提交测试请求。脚本必须显式指定 `-Serial`，可选择模拟器或已授权的 ADB 设备，不会自动选择其他设备。

```powershell
.\android\invoke-probe.ps1 -AdbPath $AdbPath -Serial $AndroidSerial `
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
| storage_status | 无 | 本机授权根、收件、待发与复制记录 |
| storage_query | operation；远端另传 target | 与产品浏览入口共用元数据操作 |
| storage_grant | uri、flags | 保存系统实际授予的目录权限；不伪造授权 |
| storage_enabled | root、enabled | 独立开关织域开放，旧引用失效 |
| storage_revoke | root | 释放所选系统目录的持久授权，旧引用失效；再次授权使用系统选择器 |
| content_import | text、可选 uris/mime_type、32 位 request_id | 导入系统分享内容 |
| content_send / content_receipt | request_id；首次发送另传 target | 保存目标后发送 / 查询原接收端 |
| copy_submit | target、request | 持久完整请求并提交桌面复制 |
| copy_query / copy_cancel / copy_resume | 原 request_id | 查询、取消或恢复同一执行端任务 |
| storage_contract | test_id、可选已授权 root_id | Debug 提供方 FD、冲突、回执回归；可选真实 SAF 根，不替代网络复制验收 |

广播 action 为 `org.weviar.android.PROBE`，目标组件为 `org.weviar.android/org.weviar.android.ProbeReceiver`，请求仍为 base64 UTF-8 JSON。结果存于本包 `files/probe-results/<request_id>.json`。每个新动作使用新 ID；结果不明时通过 `-ReadResultOnly` 读取同一 ID。只读查询会通过独立的 `org.weviar.android.PROBE_STATUS` 广播确认原进程是否仍在处理。等待超时但仍在执行时返回 `running`，已有登记且进程退出而无结果时返回 `unknown`。查询不会重放动作或写入终态。

验证结束后停止本次启动的服务、宿主和模拟器，删除临时请求和分发文件。保留仍在使用的合成身份、授权与名册。协议与运行时约束见 [原生节点架构](../docs/ANDROID_NATIVE_PLAN.md)。
