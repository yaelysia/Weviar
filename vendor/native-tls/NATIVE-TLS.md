# 控制台 TLS 新增依赖

下列直接依赖用于控制台的进程实例证书及 TLS 传输。版本取自 `terminal-prototype/Cargo.lock`，许可文件从对应版本的上游 crate 包原样保存，并随发行包放在 `app/licenses/`。

| 依赖 | 版本 | 上游 | 许可文件 |
| --- | --- | --- | --- |
| rcgen | 0.14.12 | https://github.com/rustls/rcgen | `rcgen-LICENSE.txt`：MIT 或 Apache-2.0，包含两份许可正文 |
| tokio-rustls | 0.26.6 | https://github.com/rustls/tokio-rustls | `tokio-rustls-LICENSE-MIT.txt`、`tokio-rustls-LICENSE-APACHE.txt`：MIT 或 Apache-2.0 |

这些文件保留各自的版权声明，不改变上游提供的双许可选择。
