# 端到端延迟预算

本文档对应开发排程 `0.3`，并作为 `micweave-core::latency::LatencyBudget::documented()` 的
唯一口径来源。任何改动如果推高单环节上限，都必须先改本表再改代码与测试。

## 1. 预算表

| 环节 | 上限 (ms) | 说明 |
|---|---|---|
| 采集 (capture) | 10.0 | 48 kHz 下 480 样本的驱动缓冲；WASAPI/PipeWire 默认周期 |
| 处理 (processing) | 4.0 | AEC 16 kHz/256 hop 约 0.8–3.2 ms，加增益与重采样 |
| 编码 (encode) | 4.0 | Opus `voip` 20 ms 帧，32 kbps，单声道 |
| 网络 (network) | 10.0 | 局域网单程；不含跨洲物理距离 |
| 抖动缓冲 (jitter buffer) | 40.0 | 自适应 40–80 ms，预算按下限 |
| 解码 (decode) | 2.0 | Opus 解码 + PLC/FEC 恢复 |
| 播放 (playback) | 10.0 | 目标设备缓冲 |
| **合计** | **80.0** | ≤ 100 ms 总目标，留 20 ms 余量 |

对应的结构性延迟（不计入上表，但需要在联调时扣除）：

- 重采样：Hann 窗 sinc，16 taps，群延迟 `half / in_rate = 8 / 48000 ≈ 0.17 ms`。
- AEC 算法延迟：`256 / 16000 = 16 ms`（`AEC_LATENCY_MS`），下游做时间戳补偿。
- 帧化：20 ms（Opus 帧本身）。

因此“可听到的端到端延迟”通常落在 **80–120 ms** 区间，取决于抖动缓冲深度与
AEC 是否开启；关闭 AEC 且网络平稳时约为 80 ms。

## 2. 测量方法

### 2.1 合成时钟探针（CI 与本地）

```
micweave latency --seconds 5 --delay-ms 20 --jitter-ms 5 --loss 0.02 --reorder 0
```

该命令用 `micweave-transport::netem` 构造带延迟/抖动/丢包/乱序的虚拟链路，把带时间戳的
帧依次推入抖动缓冲，测量“注入 → 可取回”的时间差，输出 `LatencyStats`
（`count/min/p50/p95/p99/max/mean`），并给出是否落在预算内的判定。

### 2.2 会话内 tick 延迟

`micweave start` 每次调度都会记录一次 `RouteRunner::tick()` 的耗时，写入状态文件的
`tick_latency` 字段，`micweave status` 直接展示 p50/p95/p99。这反映的是**本机处理**开销，
正常情况下应远小于 20 ms 帧预算。

### 2.3 真实设备回声测量

在采集端注入已知时间戳的脉冲，在播放端检测到达时刻，减去已知处理延迟与重采样群延迟，
得到端到端分布。该流程需要真实声卡回环，只能在人工验收环境执行（见排程 7.4）。

### 2.3.1 回声时间校准（`micweave calibrate`）

AEC 只有在 far-end reference 与麦克风信号时间对齐时才会收敛。真实回环（输出缓冲 + 空间距离 +
输入缓冲）常达几十到几百毫秒。**默认引擎 PFDAF 自己估计这段延迟**
（GCC-PHAT，每 1 s 在最近 1 s 窗口上重估，置信度门限 + 抖动滞回），因此正常情况下不需要手填；
`aec.delay_ms` 退化为后备覆盖值，`AecStage` 内的 `DelayAligner` 只在你显式给了这个值时才生效。

`micweave calibrate` 仍然保留，用途变成**独立测量与交叉验证**：它给出的延迟可以和状态文件里
`aec.engine.estimated_delay_ms` 对照（两者差很多说明回声路径里有额外成分，例如双讲或强反射）。

测量流程（排程 3.13）：

1. 从 `--output-device`（默认设备）播放 200 Hz→7 kHz 线性 chirp（默认 3 s，前后各 50 ms 静音）；
2. 同时从 `--input-device`（默认设备）录音；若对端在场，回采的正是“经对端扬声器播放后”的声音，
   因此测到的是**回环延迟**而不是本机内部的近似值；
3. GCC-PHAT 估计：交叉谱按幅度白化（只保留最强频点 40 dB 以内的相位），在 ±`--max-delay-ms`
   （默认 ±1000 ms）内做白化互相关，取主峰 + 多峰候选；
4. 多轮测量（默认 3 轮）按 5 ms 分桶**投票**：票权 = 各候选的峰值，最重的桶胜出、桶内按峰值
   加权平均，避免某一轮被强反射带偏；
5. 输出 `delay_ms`、`delay_samples`、`confidence`（主峰/次峰清晰度）、`peak`、`vote_share`、
   `legacy_confidence`（旧算法置信度，用于对比）与建议的 `aec.delay_ms`。

旧实现是「1 kHz 能量包络粗估 + ±4 ms 归一化互相关细化」。它在**手机外放（音量小）→ 电脑麦克风**
这条路径上给出的置信度只有 0.001 / 0.02，等于没测出来；归一化互相关还会被两端增益差直接稀释。
合成混响/软削波/增益差/噪声场景下的对比（`cargo test -p micweave-aec phat_ -- --nocapture`）：
旧算法置信度 0.0124–0.0137 且延迟全错（46.2 / −1.3 / 59.3 ms），GCC-PHAT 0.8055–0.8392 且
延迟全部正确（120 ms）。真机未复测。

```bash
micweave calibrate --input-device "Microphone" --output-device "Headphones" --json
micweave start --preset mic-to-virtual --aec --aec-delay-ms 42.0   # 42.0 只是后备覆盖
```

验证边界：本机没有可用声卡/扬声器回环时只能验证算法本身——`--synthetic --simulated-delay-ms`
用合成回环（同一份 chirp 延迟 D 采样后叠加噪底）验证“已知延迟 → 估计值”闭环，单测覆盖
35 ms（短）与 420 ms（超出 64 ms 旧 NLMS 滤波器尾巴）两档，误差 < 1–2 ms；真实设备测量需在有声卡的
机器上执行。运行期状态文件会带出 `aec`（含自动估计延迟、ERLE 分布、参考/麦克风电平、参考静音
占比）与 `aec.engine`（ERLE 曲线、双讲占比、削波占比、相干度），也就是回声诊断报告的数据来源。


### 2.4 当前实测参考（合成链路，本机）

`micweave latency --seconds 60`（默认 `delay 20 ms / jitter 5 ms / loss 2%`，seed 42）：

| 指标 | 数值 |
|---|---|
| frames sent / played | 3000 / 3000 |
| packets dropped / FEC 恢复 | 52 / 51 |
| p50 | 64.0 ms |
| p95 | 64.0 ms |
| p99 | 79.0 ms |
| 预算判定 (`p95` ≤ 100 ms) | 通过 |

抖动加大到 10 ms（`--jitter-ms 10`，其余同上）：

| 指标 | 数值 |
|---|---|
| p50 / p95 | 68.0 ms / 68.0 ms |
| p99 / max | 83.0 ms / 83.0 ms |
| 预算判定 | 通过 |

抖动 20 ms + 2% 丢包（`--jitter-ms 20`）：p50 = 76 ms、p99 = 91 ms，仍在预算内；
再加上 10% 丢包（`--loss 0.1`）时 p99 仍为 83 ms（多出来的时延体现为 FEC/PLC，而不是缓冲深度）。

> 早期版本 p99 = 103–104 ms 的根因在**测量工具**，不在接收端：工具把
> `40 ms + 2 × netem 最大抖动` 直接当作抖动缓冲的初始深度，而 `netem.jitter_ms` 是
> 均匀分布的上界（标准差仅 ≈0.29×），且接收端还会按观测到的抖动自适应调整深度，
> 两者叠加等于把抖动裕量计算了两次。现在工具与真实接收路径保持一致：
> 以 `transport.jitter_target_ms`（40 ms，见 §1 预算表）作为初始深度，由抖动缓冲
> 在 40–80 ms 窗口内自行上浮。修复后同一场景 p99 从 103–104 ms 降到 83 ms。
> 真实网络与真实声卡的测量结果仍需在验收环境补齐。

## 3. 预算守则

- 新增处理阶段必须先声明它消耗多少毫秒预算，并在本表登记。
- 抖动缓冲深度不得无限制增长：`jitter_target_ms` 默认 40 ms，自适应上界 80 ms，
  受 `ReceiverPipeline` 的 `min/max` 约束。
- 任何“先缓存一大块再处理”的写法都不允许出现在热路径（会同时破坏延迟与内存上界）。
- CI 中 `latency` 命令以合成链路运行，用于捕捉回归，不代表真实网络指标。

## 4. 不达标时的处理顺序

1. 降低抖动缓冲目标（网络质量允许时）。
2. 减小设备缓冲（`CPAL` buffer size），代价是更高的欠载风险。
3. 关闭 AEC 或切换轻量模型（`v1.4-AEC 2.7K`）。
4. 降码率 / 换 10 ms 帧（需重新评估抗丢包能力）。
