# 两台物理设备上的分片推理

本页是[分布式推理研究](distributed-inference.md)的第二阶段。先测出两台设备如何共同完成一个请求，再判断是否值得让某块硬件参与。研究工具独立于节点安装，运行时使用织域给目标账户生成的固定主机密钥 SSH 配置。仅向可信成员交付权重和提示词，中间向量、Token ID 和已确认输出同样可能泄露输入内容。

## 先确定放置，再决定传什么

本页的 `pair_run.py` 使用 [SmolLM2-135M-Instruct 的固定快照](https://huggingface.co/HuggingFaceTB/SmolLM2-135M-Instruct/tree/12fd25f77366fa6b3b4b768ec3050bf629380bac)。输入嵌入和词表投影共享 A 上的权重，B 持有后续层和最终归一化。A 给 B 发送隐藏向量，B 只回传需要投影的位置。输入前缀和生成结果的确认顺序由同一个请求维护。

[第三阶段](inference-pipeline.md)沿用这里的 CUDA 基础，另建 `stream.py` 入口。它能把选词放在 B 上，也能将词表拆成互斥两部分，适合比较不同放置方案在长延迟链路上的表现。

| 角色 | GPU 与 CPU 组合 | 双 GPU 组合 |
| --- | --- | --- |
| A | Linux CUDA，词表与前 14 层 | Linux CUDA，词表与前 11 层 |
| B | 本地 CPU，后 16 层 | 远端 CUDA，后 19 层 |
| 发起端 | 本地 B 经织域 SSH 启动 A | A 经织域 SSH 启动 B |
| 适用问题 | 近距离链路的交互等待、长提示词流水线 | 显存受限、低主存设备、跨网延迟 |

两组的层数是本次实验的选择。完整 BF16 参数净大小约 256.57 MiB。GPU 默认申请一个 176 MiB 的设备内存池，权重按 1 MiB 分块搬入，包含常驻 BF16 参数、FP32 KV 缓存和显式计算缓冲。CPU 模式可用 `--cpu-mib 244` 为 FP32 权重和整个 1024 Token 的 KV 保留一个固定池，超出即拒绝加载。框架、驱动、上下文、临时张量、文件映射和进程其他内存单独消耗资源。实验只验证**给定预算下的容量聚合**。物理机器可以有远多于预算的空闲资源。

[CUDA 实现](../tools/inference/pair.cu) 使用原始 BF16 参数、FP32 累加、按组查询注意力、旋转位置编码、SwiGLU 和贪心投影。[加载器](../tools/inference/pair_gpu.py) 检查张量形状、分片标识和布局，经 [CUDA Driver API](https://docs.nvidia.com/cuda/cuda-driver-api/group__CUDA__EXEC.html) 加载本地编译的 PTX。仅运行自己从已审查源码构建的内核。当前要求小端 64 位系统、计算能力至少 8.6、兼容的驱动。输入和输出合计最多 1024 Token。推理按单序列进行。

## 复现 GPU 与 CPU 组合

按[模型准备说明](distributed-inference.md#快速运行)准备完整检查点和 PyTorch CPU 环境。以下示例从仓库根目录运行，输出目录须为新目录。

```sh
python -B tools/inference/infer.py split artifacts/inference-pair/model artifacts/pair14 --cut 14
```

1. 在 Linux GPU 设备的专用目录中放置 `pair14/a/`、`tools/inference/` 中的 `pair_run.py`、`pair_gpu.py`、`channel.py`、`model_profile.py`、`pair.cu`，使用 `nvcc -arch=compute_86 -ptx -O3 pair.cu -o pair.ptx` 编译。GPU 端使用 Python 3.10 或更新版本。由 CPU 发起的交互模式只需要 GPU 端的 Python 标准库和 CUDA 驱动。
2. 在本地保留 `pair14/b/`，从 A 分片目录另取 JSON 配置和分词器即可编码问题。下面命令将 A 目录作为分词器来源，不会打开 A 的权重文件。B 的运行环境和第一阶段一致。
3. `$CONFIG` 指向当前成员的 SSH 配置，目标别名为 `peer`。`$REMOTE` 指向 Linux 实验目录的绝对路径，仅支持无空格、无 shell 特殊字符的路径。远端分片目录若改名，用 `--remote-shard` 指定目录名。

```sh
python -B -u tools/inference/paired.py --ssh-config "$CONFIG" --remote-root "$REMOTE" --b artifacts/pair14/b --tokenizer artifacts/pair14/a --cpu-mib 244 --reuse-prefix
```

每行一个独立问题。可用 `--prompt` 只执行一条，`--json` 返回确认后的 ID、客户端总时间和最后一次计算的统计。`--tokens` 默认 64。`--draft` 默认 0，可在重复段落上试 1 到 16。它减少了部分串行依赖，但多传的候选可能导致慢链路更慢。

[实机对照](../tools/inference/check_pair.py)使用预设合成输入。加上 `--interrupt` 时仅终止这次启动的 SSH 子进程，检查同一答案是否能从已确认位置继续。无需更改网卡或杀死设备节点。

```sh
python -B -u tools/inference/check_pair.py --ssh-config "$CONFIG" --remote-root "$REMOTE" --b artifacts/pair14/b --tokenizer artifacts/pair14/a --cpu-mib 244 --interrupt
```

## 复现双 GPU 组合

使用原始分片器的默认切点，准备两端各自的目录。A 端执行 `pair_run.py run`，另需 `tokenizers` 和 A 分片目录中的分词器。Windows B 端的实验根目录放置 B 的 `stage.safetensors`、与 A 端相同版本的 `pair_run.py`、`pair_gpu.py`、`channel.py`、`model_profile.py` 和 PTX，以及 `py/python.exe`。本次使用 [Python 官方嵌入式发行版](https://docs.python.org/3/using/windows.html#the-embeddable-package)，不需要在 B 上安装 PyTorch。B 的标准输出专用于二进制数据。下面路径是示例。

```sh
python3 -B -u pair_run.py run a --ssh-config "$CONFIG" --remote-root F:/experiment --prompt "What is the capital of France?" --tokens 32
```

## 已实现的等待消除与恢复机制

- **预填充**。输入 Token 已知时，A 不需要等 B 算完前一批。每批最多 64 个位置，默认允许三批在途。返回按请求编号、起点和返回行数核对。串行对照时，`paired.py` 使用 `--window 1`，双 GPU 的 `pair_run.py run` 使用 `--cases` 指向 JSONL 文件，在每条用例中设置 `"window": 1`。普通解码的下一步仍取决于上一步结果。
- **精确前缀复用**。`--reuse-prefix` 仅用于同一已授权进程对内的相邻输入。两端保留各自的 KV，A 比较 Token，遇到首个差异即停止。最多复用前一个输入，不复用答案，至少重算一个位置。前缀不持久化。客户端换人时退出该进程。
- **交付与恢复**。SSH 可以在底层换路时继续传输。双 GPU 模式下，B 消失后 A 可以借助分界向量恢复。CPU 发起模式下，远端 A 退出时，本地 B 只保留已确认输出和输入作为恢复依据，最多另起一次 SSH 和 GPU 进程，重新预填充后仅交付余下部分。已读内容不会再次输出。两种恢复路径均只用于无外部副作用的贪心计算，恢复需要原分片仍可用。
- **边界**。当前不会自动把任务从一个账户转到另一个设备。唯一持有必要参数的成员永久退出时，两台设备没有足够冗余继续执行。尚未接入 VLM、跨进程缓存共享或繁忙设备的自动调度。候选设备应以到达首个可用输出的时间、每次交付间隔、持续吞吐与可恢复性来比较，不能只按 GPU 规格排序。
