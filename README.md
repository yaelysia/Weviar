# Weviar 织域

Weviar 把 Windows、Linux 和 macOS 设备连成一个织域。从任一成员的面板可以查看设备状态、打开远程终端、传输文件，以及在指定设备上运行项目 Agent。

## 快速开始

1. 从 [GitHub Releases](https://github.com/yaelysia/Weviar/releases/latest) 下载对应平台的 ZIP 并解压。
2. Windows 双击 `Wevia.exe`。Linux 和 macOS 在解压目录运行 `./wevia start`，然后打开 `http://127.0.0.1:18769/`。
3. 在第一台设备的「设备 → 织域成员」创建织域。其他设备生成申请码，由现有成员接纳。

跨设备访问使用 OpenSSH。无头设备入域、Windows SSH 设置及更新步骤见[节点使用说明](NODE-README.md)。

## 文档

- [节点使用说明](NODE-README.md) · 安装、入域、终端、存储、项目和升级
- [Android 使用与构建](android/README.md) · 手机入域、文件与内容、手机控制；[A6 候选验收](docs/ANDROID_NATIVE_A6.md)记录实际支持范围和发行进度
- [Agent 接入](docs/agent.md) · MCP、CLI 和工具发现
- [开发与发行](docs/development.md) · 构建、验收和发版步骤
- [版本说明](docs/releases/) · 各版本的变更
