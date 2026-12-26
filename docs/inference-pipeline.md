# 减少推理中的串行网络等待

[双机研究入口](../tools/inference/stream.py)在两个授权执行账户之间处理单序列贪心生成。它独立于织域发行包和面板，沿用成员的 OpenSSH 配置、账户和固定主机密钥。两台设备都要可信。分片、输入词向量、隐藏状态、Token 及其顺序都可能泄露内容。仅用有权在两端运行和传输的权重。

## 先决定什么必须跨设备

一次自回归生成中，下一步的输入依赖上一步的结果。普通切层每走一步就等远端确认，增加同一路径的带宽并不能消掉这段因果等待。研究原型同时改变三件事。

1. 将需要协调的工作移到最后一次选词，让大部分上下文状态留在一个地方。
2. 在等待确认时沿最有希望的路径继续算。所有计算都可以作废，用户只看到目标模型已确认的前缀。
3. 如果足以判断哪一个词得分最高，就可以停止传输该行。决定不够明确时补原始数据。

| 放置 | A 持有 | B 持有 | 适用条件 |
| --- | --- | --- | --- |
| 按层切分 | 前若干层、映射的输入表、可选预测头 | 剩余层、最终归一化、完整词表 | 所有解码层无法放进一端，允许共用矩阵的副本 |
| 按词表切分 | 全部解码层、最终归一化、一部分词表 | 与 A 互斥的剩余词表 | 解码层可放进 A，完整模型超出单端预算，输入与输出共用大词表 |

两种模式的分片不能混用。A、B 是计算职责，任意一端都能发起请求。

### 互斥词表

[切分器](../tools/inference/vocab_split.py)按行拆开绑定的输入嵌入与输出矩阵。首选行号可以由[离线选择器](../tools/inference/hot_words.py)给出。纯词表规则平衡中英文。概率排序在 64 条独立合成提示上收集模型的输出分布，照顾高概率但未胜出的词，不改模型参数。选择不准只影响代价。

- **输入**。B 按首次出现顺序提供提示词中 A 缺少的 BF16 行。同一次请求内去重。A 在本地算全部提示位置，只向 B 发送最后一行的选词信息。长提示的通信量主要取决于缺失的不同词数。
- **生成**。A 在自己的词表上求最大值，传归一化隐藏向量和本地赢家的 ID、FP32 分数。B 在独占行上求最大值，合并两边分数，平局取全局较小的 ID。只有 B 能确认全局结果。新出现的远端赢家随确认返回它的输入嵌入。A 可以将这行加入本次请求的后续候选，B 始终核验完整的远端分区。
- **存储**。两份分片的参数合计与原始模型相等。A 没有另一段词表的文件映射。按需传来的输入行只在当前请求缓存。按层模式和本模式分别记录预算，不能将相同数字的 CPU 内存和显存当成可自由互换的资源。

以 Qwen2.5-0.5B、32,768 个本地行、119,168 个远端行、1,024 个位置为例。完整原始参数净大小约 942.29 MiB，A 约 738.64 MiB，B 约 203.66 MiB。A 的 CUDA 池约 708.81 MiB，连同 CPU 上的 56 MiB 本地表、索引和输入行缓存上限，固定预算取 768 MiB。B 的表、索引和行范数预算取 206 MiB。A 改用 AVX 时对应预算为 766 MiB。解释器、临时张量、缓冲、驱动和系统文件缓存另计。这里验证给定资源池下的分布式放置，整机资源可能充足。

### 少传一行的条件

[选词编码](../tools/inference/vote_codec.py)作用于最后的投影，KV 和后续输入仍使用原始计算结果。每条待核验的 Qwen 行有 896 个 FP32 数，连同本地赢家共 3,592 字节。协议帧和输入 ID 另计。

| `--vote-codec` | 单个解码位置的内容 | 取舍 |
| --- | --- | --- |
| `full` | 原始行，可逆地单独压缩高字节 | 不产生精度补传，适合投影计算占主导的链路 |
| `half` | FP16 预览、误差上界和精确的本地赢家，共 1,804 字节 | 区间较窄，适合分数接近的情形 |
| `q8` | 每 64 维保留三个绝对值最大的 FP16 值和一个 FP16 比例，其他值用有符号八位表示，共 1,020 字节 | 载荷更小，模糊时需要一次补传 |
| `auto` | 根据确认耗时、远端计算时间、已知词比例及补传记录逐行选择 | 调度估计只影响时间和流量 |

以原始归一化向量 `x`、实际解码的预览 `z` 和冷词行 `w` 为例。A 用双精度计算并向外扩张 `d ≥ ‖x−z‖₂`。B 已持有各行范数上界。两次点积的差首先受柯西不等式约束，还要覆盖两次顺序 FP32 FMA 的舍入误差。[本地内核](../tools/inference/lite_avx.c)逐项累积，各行的运算顺序与批内行数无关。令 `h` 为维数，保守取 `u = h × 2⁻²³`、`γ = u/(1−u)`。预览分数的容差取

```text
‖w‖₂ × ((1+γ) × d + 2γ × ‖z‖₂) + 10⁻²⁵
```

使用有限输入、规定的幅值上限、相同的 BF16 展开和 FP32 内核。额外常数覆盖本实验范围内极小值刷零的影响。这个判定只对当前贪心算子及其算术约定适用。换内核或使用随机采样时须重新推导。只有一个候选的下界严格超过所有其他候选上界才确认。否则请求完整 FP32 行，按原算法重算。补传时，后续已到的行只能暂存，不能越序发布。[IEEE 754 与 FMA](https://docs.nvidia.com/cuda/floating-point/index.html)说明了舍入顺序对点积的影响。

### 流水核验与恢复

[流水协议](../tools/inference/flow.py)给每帧分配顺序号、分支代次、位置和长度。接收端只合并已经到达的完整连续行。预测错一个词时，整条未确认后代都失效，即便某个后代恰好有相同的 Token ID。只从最后确认的位置重新推进。发送方用反馈周期、相邻回执间隔和历次错误限制在途数量。完整预填充可估计吞吐时，也会计算多发一行会占用多少传输时间。

- 一次传输中断时，保留已交付的 Token。按层切分时，若远端 B 丢失，A 可重放已计算的分界行。远端 A 丢失时，可按提示词和已确认结果重建缺少的 KV。互斥词表模式的 B 不保存注意力状态。
- `--standby` 为 Linux 远端预开第二个同账户 SSH 会话，通过一次性凭据和同 UID 的抽象 Unix socket 连接同一个工作进程。它不加载第二份权重，不开公网端口。首个结果后遇到长时间静默时，备用通道要先完成双向探测，主通道仍无进展才切换。接替时旧通道被隔离，备用通道最多使用一次。必要时再尝试一次冷重建。
- 两个 SSH 会话可能共享物理链路。共同断网、唯一分片长期离线、发起进程退出都可能中断生成。协议只适用于允许重算的推理。消费回调拒收、格式或身份错误均不授权重放。会话只供同一执行账户使用，换人时退出。

## 复现

下例采用 [Qwen2.5-0.5B-Instruct 固定快照](https://huggingface.co/Qwen/Qwen2.5-0.5B-Instruct/tree/7ae557604adf67be50417f59c2c2f167def9a775)。在本地准备 `config.json`、`generation_config.json`、`tokenizer.json`、`tokenizer_config.json` 和 `model.safetensors`。切分、离线排序与独立参考使用[原始实验的 Python 环境](distributed-inference.md#快速运行)。运行互斥词表只需要小端 64 位、Python 3.10+、NumPy、双方的 AVX2/FMA 内核和发起端的 tokenizers。CUDA 解码还需合适的 NVIDIA 驱动。示例采用 POSIX shell，在仓库根目录操作。

```sh
SRC=tools/inference
MODEL=artifacts/qwen-model
LAB=artifacts/inference-vote
mkdir -p "$LAB"
python -B "$SRC/hot_words.py" soft "$MODEL" "$LAB/ids.json" --size 32768
python -B "$SRC/vocab_split.py" "$MODEL" "$LAB/pair" --ids "$LAB/ids.json" --hot 32768
python -B "$SRC/study.py" prepare "$MODEL" "$LAB/reference.jsonl" --challenge
gcc -O3 -shared -fPIC -fopenmp -mavx2 -mfma "$SRC/lite_avx.c" -o "$LAB/lite_avx.so"
python -B "$SRC/check_vocabulary.py" --pair "$LAB/pair" --kernel "$LAB/lite_avx.so"
```

输出目录与文件使用新路径。用 `balanced` 代替 `soft` 可以省去离线模型生成。Windows 在独立构建目录的 MSVC x64 开发命令行执行 `cl /nologo /LD /O2 /arch:AVX2 /openmp /MD 路径\lite_avx.c /Fe:lite_avx.dll`，本机 `--kernel` 选择该 DLL。

将 `pair/a/` 通过已授权存储交付到 Linux 端的实验目录，命名为 `a/`。将本仓库 `tools/inference/` 下的 Python 源码、`pair.cu` 和 `lite_avx.c` 放到该实验目录根，保留原文件名。只部署自己的分片，两端无需完整模型、排序数据或参考答案。远端在该目录按本机架构构建内核。

```sh
gcc -O3 -shared -fPIC -fopenmp -mavx2 -mfma lite_avx.c -o lite_avx.so
nvcc -DQWEN2_05B -arch=compute_86 -ptx -O3 pair.cu -o qwen.ptx
```

当前 PTX 示例需要计算能力 8.6 或更高。两端都用 CPU 时省去 PTX，并将下例的 `--peer-backend cuda` 换为 `avx`。发起端保留 `pair/b/` 和 `pair/tokenizer.json`。将 `CONFIG` 设为已有成员的 SSH 配置文件，将 `REMOTE` 设为远端实验目录的绝对路径，不含空格或 shell 特殊字符。

```sh
set -- --role b --stage "$LAB/pair/b" --backend avx --kernel "$LAB/lite_avx.so" \
  --threads 3 --mib 206 --peer-stage a --peer-backend cuda --peer-mib 768 \
  --ssh-config "$CONFIG" --remote-root "$REMOTE" --depth 20 --vote-codec auto
python -B -u "$SRC/stream.py" run "$@" --tokenizer "$LAB/pair" --reuse-prefix --standby
```

每行独立提问，EOF 退出。也可传 `--prompt "请用一句话解释什么是网络。"`。用 `--json` 查看每批确认时间、换路和补传。只做原始贪心选词，禁用重复惩罚，Qwen 以 151645 结束。提示和输出总长不超过 1,024 个位置。正常入口不能提供未来答案。

### 按层切分的对照

若单端装不下全部解码层，改用[按层放置](../tools/inference/placement.py)。可选的[预测头](../tools/inference/proposal_train.py)由离线教师在合成提示上拟合。额外层、整表映射热页、恢复行和预测头数组都会增加主存开销，不能只比较 CUDA 固定池。

```sh
python -B "$SRC/placement.py" plan --profile qwen --b avx
python -B "$SRC/placement.py" split "$MODEL" "$LAB/layers" --b avx
python -B "$SRC/proposal_train.py" "$MODEL" "$LAB/head.bin" --cut 20 --extra 3
```

默认 Qwen CUDA 600 MiB、AVX 384 MiB 对应 20 层和 4 层。把 `layers/a` 和 `head.bin` 部署到远端。更换两端分片目录和资源预算，传 `--peer-lens head.bin --peer-lens-avx`，移除 `--vote-codec`，沿用 `stream.py` 和分词器。也可以不用辅助头。该模式还支持 [SmolLM2 快照](distributed-inference.md#快速运行)，对应 CUDA 编译省去 `-DQWEN2_05B` 并输出 `pair.ptx`。

## 比较可达到的速度

```sh
python -B "$SRC/study.py" run "$LAB/reference.jsonl" "$@" \
  --cases zh1 zh3 text code en1 json --modes auto serial oracle --rounds 2
python -B "$SRC/study.py" run "$LAB/reference.jsonl" "$@" \
  --cases long follow --modes auto --reuse-prefix --rtt-ms 250 --kib-s 80
python -B "$SRC/study.py" run "$LAB/reference.jsonl" "$@" \
  --cases code --modes auto --standby --fault kill --at 4
```

- `serial` 在每个位置等确认。`auto` 使用实际候选。`oracle` 仅供测量，将独立参考答案提供给 A 作提议，仍执行目标计算并等待 B 逐位置核验。互斥词表对照提前提供需要的冷词行并计入传输。该对照估计给定协议与窗口下可省去的等待，不是物理极限。
- 每条确认与独立完整 FP32 模型比对。比较就绪到首次确认、最后一次确认、相邻确认最长间隔、收尾开销和字节数。默认每轮逆转策略顺序。指定 `--reuse-prefix` 时，每种策略单独启动会话，按相同的题目和轮次顺序回放。每组开头单列初始化时间，每条样本的 `stats.reused` 记录实际复用量。先分别记录初始化时间、路径类别和硬件组合。不同硬件、链路和时段的倍率不能直接归因于单项优化。
- `--rtt-ms` 和 `--kib-s` 在已建立的进程管道中额外施加往返传播延迟与每方向带宽约束，不能模拟所有链路现象。`--fault kill` 只终止实验创建的主 SSH 子进程。`--fault both` 暂停主通道双向交付，`--fault shared` 同时暂停主备，时间由 `--pause-ms` 控制。
- 设计借鉴 [Petals 的阶段恢复](https://arxiv.org/abs/2312.08361)、[PipeInfer 的异步推测](https://arxiv.org/abs/2407.11798)、[Tuned Lens 的层间预测](https://arxiv.org/abs/2303.08112)、[Megatron-LM 的词表分区](https://github.com/NVIDIA/Megatron-LM/blob/main/megatron/core/tensor_parallel/layers.py)和 [FR-Spec 的高频候选](https://arxiv.org/abs/2502.14856)。本原型把互斥投影、输入行按需返回和可补传的分数判定放在同一个双机协议中。
