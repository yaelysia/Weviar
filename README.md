# Weviar 织域

Weviar 把 Windows、Linux 和 Android 设备连成一个织域。桌面面板可以查看设备状态、传输文件、打开远程终端和运行项目 Agent。手机可与电脑互传文件、收发内容，并在你授权后接受屏幕查看与操作。

**自 1.2.1-alpha.6 起，桌面版支持 Windows x64 和 Linux x64，不支持 macOS。** 历史发行页保留已发布的安装包。

**1.2.1 将中控 AI 设为首页，可按权限调用设备和工具。会话页统一查看各设备上的 Claude Code 和 Codex 对话。** [下载 ARM64 APK](https://github.com/yaelysia/Weviar/releases/download/v1.2.1/weviar-android-1.2.1-arm64-v8a.apk) · [手机接入与使用](android/README.md) · [版本说明](docs/releases/1.2.1.md)

## 快速开始

1. 从 [GitHub Releases](https://github.com/yaelysia/Weviar/releases/latest) 下载对应平台的 ZIP 并解压。
2. Windows 双击 `Wevia.exe`。Linux 在解压目录运行 `./wevia start`，然后打开 `http://127.0.0.1:18769/`。
3. 在第一台设备的「设备 → 织域成员」创建织域。其他设备生成申请码，由现有成员接纳。
4. 要接入手机，先在桌面「设置 → 织域成员」启用手机接入，再用桌面接纳手机「设备」页生成的申请码。

桌面远程终端使用 OpenSSH。手机使用原生连接，无需 SSH Server、Root 或 USB 调试。无头设备入域、Windows SSH 设置及更新步骤见[节点使用说明](NODE-README.md)。

## 文档

- [节点使用说明](NODE-README.md) · 安装、入域、终端、存储、项目和升级
- [Android 使用与构建](android/README.md) · 手机入域、文件与内容、手机控制；[Android 验证范围](docs/ANDROID_NATIVE_A6.md)
- [Agent 接入](docs/agent.md) · MCP、CLI 和工具发现
- [中控 AI](docs/ai-runtime.md) · 模型配置、授权、推理设备、等待和记忆
- [前端界面规范](docs/ui-guide.md) · 页面归属、变量、部件和用词，附[可点击示例](docs/ui-demo.html)
- [开发与发行](docs/development.md) · 构建、验收和发版步骤
- [版本说明](docs/releases/) · 各版本的变更
