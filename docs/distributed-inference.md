# 两台织域设备共同运行一个语言模型

研究主线是让分布在不同设备上的资源共同完成一项有状态的工作。第一版用语言模型检验三个具体假设。

1. 运行时每端只持有自己负责的权重，能否与完整模型生成相同的 Token 序列？
2. 保留的计算状态能否比完整缓存更小，同时支持远端丢失进程后继续执行？
3. 长延迟下能否减少必须串行等待远端的次数，并约束猜错时浪费的流量？

[可运行的研究原型](../tools/inference/infer.py) 独立于节点发行包。使用已有织域成员 SSH 配置，不增加公网服务。当前适配桌面端、单请求、单个 safetensors 文件、共享词嵌入的 Llama 架构。先用小模型验证机制。视觉编码和多用户调度尚未接入。

第二阶段已在真实设备上接入双 GPU、GPU 与 CPU 两种组合。[双机推理与资源预算](two-host-inference.md)说明了 CUDA 端、预填充流水线、相同前缀复用和中断接续。以下命令仍用于原始 CPU 对照。

第三阶段见[减少推理中的串行网络等待](inference-pipeline.md)。它增加了 Qwen2.5、独占词表分区、带误差上界的远程选词、流水核验及保留工作进程的通道接替。两端可以只持有互不重复的参数。原版和分区版使用各自的切分器与入口。

## 快速运行

在仓库根目录操作。实验使用已有 Python 3.13、PyTorch 2.9.1 CPU、Transformers 4.57.3、safetensors 0.7.0 和 NumPy 2.4.4。推理使用 CPU FP32，源权重和两个分片保留 BF16。程序只读本地模型文件，不下载或执行模型仓库的自定义代码。

准备 [SmolLM2-135M-Instruct 的固定快照](https://huggingface.co/HuggingFaceTB/SmolLM2-135M-Instruct/tree/12fd25f77366fa6b3b4b768ec3050bf629380bac) 到 `artifacts/inference-pair/model/`。需要 `config.json`、`model.safetensors`、`tokenizer.json`、`tokenizer_config.json`、`special_tokens_map.json` 和 `generation_config.json`。模型与运行产物留在本地。

首次准备权重时执行以下命令。输出目录必须为新目录，已有分片可直接运行。可用 `--cut 11` 手动指定 A 的层数。

```sh
python -B tools/inference/infer.py split artifacts/inference-pair/model artifacts/inference-pair/pair
```

在同一台设备上启动两个独立进程，输入一行得到一条流式回答。两端常驻，下一行开始独立上下文。结束输入退出。

```sh
python -B -u tools/inference/infer.py run artifacts/inference-pair/pair/a --local-b artifacts/inference-pair/pair/b --lines --draft auto --tokens 64
```

单条问题可用 `--prompt "What is the capital of France?"` 代替 `--lines`。增加 `--json` 获得输出文本、Token ID、首次确认和整段生成耗时、请求数、协议字节量及恢复信息。计时从就绪后的推理开始，不包含模型加载、SSH 建立和分词。首次确认与终端真正打印出第一个完整单词之间可以有延迟。

## 跨设备执行

- A 持有 `pair/a/` 和推理程序。B 通过已有织域存储复制获得 `pair/b/`，它只包含 `stage.safetensors`。两份来自同一次切分。部署使用普通的文件传输与访问控制。
- B 上的执行账户准备好相同的 Python 运行环境和 `tools/inference/` 源码。使用 A 上由织域为该成员和账户生成、已固定主机密钥的 SSH 配置，目标别名为 `peer`。用下面命令替换实际路径。远端路径按 B 账户解析，目前只支持不含空格和 shell 特殊字符的路径。
- 程序通过 SSH 运行 `worker` 并复用双向标准流。交互采用 `WEVIAR_TRAFFIC=interactive`。两端都使用新版桌面 broker 时可利用 [v3 会话接续](network-performance.md#两台设备之间的会话连续性)。应只使用可信节点和可信分片。中间向量可能包含敏感输入信息。

```sh
python -B -u tools/inference/infer.py run artifacts/inference-pair/pair/a --ssh-config "$CONFIG" --remote-python python3 --remote-script tools/inference/infer.py --remote-b pair/b --lines --draft auto --tokens 64
```

## 放置与交付

[分片器](../tools/inference/shards.py) 遍历连续层的切点，选择两端权重字节差最小的划分。它不假设均分层数会均分内存，也不宣称静态权重均衡就是计算时间最优。共用的词嵌入矩阵只保留一份，输入查表和最终词表投影均由 A 完成。

```text
A   Token → 共享词嵌入 → 层 0–10 ── 隐藏向量 ──→ B   层 11–29 → 最终归一化
A   逐步确认 ← 共享矩阵投影      ←── 所需位置 ──── B
```

普通解码时每个方向传 576 个 FP32 值。提示词预填充最多每 512 个位置一批，B 只回传生成所需的末尾位置。每端的注意力键值缓存（KV）留在本地。只有部署和单机对照需要完整源文件。

[协议](../tools/inference/channel.py) 核对配对标识、维度、上下文、帧顺序和位置，限制每帧大小。随机配对标识用于防止混用切分产物。它不证明模型内容可信。授权与身份仍依赖现有 SSH。上限为模型支持的长度与 8192 的较小值。每条流只允许一个在途请求。收到与该步匹配的结果后才向用户交付确认的 Token。

## 让故障的代价与丢失的状态相称

- 底层连接更换且原 SSH 仍可继续时，保留两端已有 KV 和在途请求。
- B 进程退出或管道丢失时，A 在同一条生成中最多重新建立一次工作进程。参考 [Petals 对阶段输入的保留](https://arxiv.org/pdf/2312.08361)，A 记录已经算过的分界层输出。新 B 从空缓存接收已确认前缀与待确认的当前批次，恢复时只返回当前批次需要的结果。此前已经展示的文字不会再次提交。每次握手或帧交换超时为 90 秒。
- 本模型的分界层记录每位置 2304 B，B 的 FP32 KV 张量每位置约 29184 B。后者按 19 层、K 和 V 各 3 个头、每头 64 个值计算。小记录换来了重建时重新执行后 19 层的开销。
- A 进程退出、配对不一致、B 权重永久不可用时无法接续。程序只重试无外部副作用的模型计算。没有持久化对话或在用户设备之间自动复制权重。

## 让一次通信多推进几步

`--draft 0` 为默认逐步贪心生成。正整数 1–16 使用 [Transformers 的 PromptLookupCandidateGenerator](https://github.com/huggingface/transformers/blob/v4.57.3/src/transformers/generation/candidate_generator.py) 从当前上下文提取候选。两端共同验证整批，接受连续命中的部分及紧随其后的一个目标模型输出。下一个请求直接携带新的已确认位置，双方据此裁掉错误分支的 KV，无需额外的回滚往返。

`--draft auto` 另加一条流量约束。命中的候选本来就要计算，未命中的每个位置会浪费两个向量。每累计八行常规传输量，允许承担一个失败位置。单个词重复时先少量试探，连续两个 Token 均有前例时最多试探八个位置。这使错误候选的额外向量量不超过普通生成的四分之一。这个上限不包括帧头、故障恢复、SSH 和网络重传。它也没有保证更快。自由写作与代码复用应分开对照。

## 验证

```sh
python -B tools/inference/infer.py reference artifacts/inference-pair/model --prompt "What is the capital of France?" --json
python -B -u tools/inference/check.py artifacts/inference-pair/model artifacts/inference-pair/pair
```

[对照程序](../tools/inference/check.py) 用独立加载的完整模型生成参考答案，在两个进程上对照三种策略，逐一检查 Token 和对外提交顺序。长输入用例在 B 完成第四次计算后丢弃回复并结束进程，要求重建超过一帧的历史。输出一致只表示实验样例与相同模型的贪心结果匹配，不能判断回答本身正确。不同硬件和精度下，分批浮点运算也可能改变非常接近的候选排序。

选择切点时应一起测量权重常驻成本、单请求计算时间、必需的网络等待以及恢复时间。单条自回归序列上两个阶段仍有先后依赖，不能把显存容量的增加当作生成速度的增加。
