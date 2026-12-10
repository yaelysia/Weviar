# Weviar 0.9.2 审计修复与验收

这批修复以 Weviar 0.9.1 为基线，经 [PR #23](https://github.com/yaelysia/Weviar/pull/23) 合入，在 [Weviar 0.9.2](../releases/0.9.2.md) 发布。变更和检查结果可按 PR 中的提交查阅。

## 修复范围

| 范围 | 发布后的行为 | 回归入口 |
| --- | --- | --- |
| 文件复制 | 复制预留与实际写入进程的生命周期一致。取消和恢复时确认原写入进程及接收端回执，再发布终态。 | [复制生命周期](../../tests/test_storage_lifetime.py)、[并行复制](../../tests/test_native_copy_concurrency.py) |
| 会话输入 | 受管会话保留待确认的消息和附件，由匹配的原生会话回显确认交付。 | [输入交付](../../tests/test_input_delivery.py) |
| 进程与任务 | 执行节点保存可恢复的原生任务身份，按进程组或系统 Job 清理子进程。任务列表使用轻量摘要，详情保留原结果。 | [Agent 生命周期](../../tests/test_agent_lifecycle.py)、[原生 Codex](../../tests/test_native_codex.py) |
| 控制台与账户 | 通过账户限定的控制台代理访问后台实例。终端、管理与私有 RPC 在发送业务载荷前验证目标账户。 | [控制台代理](../../tests/test_console_proxy.py)、[账户边界](../../tests/test_account_boundaries.py)、[本机 RPC](../../tests/test_local_rpc_owner.py) |
| 项目同步与界面 | 成员确认与项目总表传输独立处理。连接不畅时可查看同步状态，分叉和详情分页按当前视图接收响应。 | [项目同步](../../tests/test_mesh_project_sync.py)、[会话界面](../../tests/test_session_async.cjs)、[云盘详情](../../tests/test_cloud_details.cjs) |
| 目录及流量 | 大目录在预算内使用可复用的磁盘快照，云盘用量查询使用对应统计周期的索引。 | [磁盘目录快照](../../tests/test_storage_disk.py)、[云盘账本](../../tests/test_cloud_ledger_queries.py) |
| 旧版迁移 | 旧 PowerShell 节点可沿用原状态目录切换到原生节点，候选节点校验失败时恢复旧服务。 | [Windows 兼容](../../tests/test_windows_compat.py)、[节点更新](../../tests/test_wevia_update.py) |
| 扫描和渲染 | 减少 Git 引用查询、原生会话路由表和历史分页中的重复工作。Markdown 保留流式行为。 | [Git 历史](../../tests/test_git_history.py)、[Agent 规模回归](../../tests/test_agent_scaling.py)、[Markdown](../../tests/test_markdown.cjs) |

## 发行验收

[发布工作流](../../.github/workflows/node.yml)在 Windows、Linux 和 macOS 上构建原生节点并验证实际 ZIP。兼容任务使用 Ubuntu 22.04 的发行版 Git。正式 Release 使用同次通过验收的三平台安装包，附 SHA-256 校验清单。 [0.9.2 验收记录](https://github.com/yaelysia/Weviar/actions/runs/48482614362)
