# ADR-0007：用自研 PFDAF（分区块频域自适应滤波）作为默认 AEC 引擎，取消 CPU/GPU 后端选择

- 状态：已接受（取代 [ADR-0004](0004-localvqe-aec.md) 的引擎选型部分）
- 日期：2027-01

## 背景

ADR-0004 把「LocalVQE 神经网络 AEC + NLMS 回退」定为方案。真机实测（手机外放 → 电脑
麦克风）暴露出三个无法靠调参绕过的问题：

1. **滤波器尾巴太短**：回退引擎 NLMS 只有 1024 tap = 64 ms（16 kHz），房间混响 + 设备
   缓冲轻易超过，超出的部分完全消不掉。
2. **不处理时间偏移**：参考与麦克风之间的延迟只能靠用户手填 `aec.delay_ms`。这条路径上
   用户根本填不出来——填 0（默认）时实测 ERLE **−1.2 dB**（等于没有），填对 120 ms 才有
   23.9 dB。也就是说默认状态是完全失效的。
3. **非线性残留**：扬声器压缩/削波造成的失真不是线性系统，任何线性自适应滤波器都消不掉，
   而 NLMS 没有残余抑制。

同时 LocalVQE 依赖外部 C++ 桥接库与模型（不随仓库分发），用户侧难以复现。

## 决策

用 Rust 自研 **PFDAF**（partitioned-block frequency-domain adaptive filter）作为默认且唯一的
常规引擎（`crates/micweave-aec/src/pfda.rs`），并**取消界面上的 CPU/GPU 后端选择**：

- 块长 = 会话 hop = 256 样本（16 ms），FFT 512 点重叠保留，**12 个分区块 = 192 ms 尾巴**；
- 频域按 bin 功率归一化 NLMS（等价于每个频点独立步长），泄漏因子 0.9995；
- **自动参考对齐**：每 1 s 在最近 1 s 的参考/近端上跑 GCC-PHAT（**±1000 ms**、多峰候选、
  置信度门限 0.5 + 抖动滞回），估计值直接驱动内部延迟，**不再需要用户手填**；
  1000 ms 的延迟由历史环形缓冲承担（每客户端约 270 KB），**不增加抽头**——尾巴仍是 192 ms；
- **残余回声抑制（RES）**：按 bin 用 `|Y|² / |M|²` 估计回声占比，做 Wiener 型增益
  （上限 18 dB），专门对付削波/压缩这类非线性残留；
- **双讲不冻结自适应**：靠归一化 LMS + 逐 bin RES 保住近端语音（早期版本用「双讲冻结」
  会在启动或延迟切换后锁死在 3.8 dB，已废弃）；
- `aec.delay_ms` 降级为「首次自动估计之前的起点 / 后备覆盖」，界面不再暴露。
- LocalVQE 保留为可选引擎：只有配置了 `aec.model_path` 才加载，那时 `aec.backend`
  （cpu/cuda）才有意义；运行期仍保留「超预算/报错 → NLMS 兜底」的保护。

## 理由

- **效果**：合成回声路径（16 kHz、房间混响 + 扬声器软削波 + 120 ms 延迟）上，新旧引擎的
  同一测试对比（3–8 s 稳态均值）：

  | 引擎 | 结果 |
  |---|---|
  | 旧 NLMS，用户手填精确 120 ms | 23.9 dB |
  | 旧 NLMS，默认 delay=0（真实默认状态） | **−1.2 dB** |
  | 新 PFDAF，自动估计 120.0 ms | **24.1 dB**（第 7 s 约 29 dB） |

  收敛曲线（每秒 ERLE，混响 + 非线性 + 120 ms 延迟）：17.7 → 29.1 dB；
  自动延迟估计在 40 / 120 / 300 ms 三档上误差 ≤10 ms。
- **CPU 开销**：每块 4 次 512 点 FFT + 12×257 复数乘加。Windows release 实测
  （`micweave aec bench --frames 2000`）：p50 **0.047 ms**、p95 **0.057 ms**、
  p99 **2.32 ms**（p99 落在每秒一次的 GCC-PHAT 延迟搜索上）、均值 0.084 ms，
  相对 16 ms 预算的实时倍数 ≈191×。纯 CPU 远低于预算，**不需要** GPU 后端，
  也不需要让用户去选。
- **可复现**：纯 Rust，无外部库/模型，CI 与用户机器上行为一致。

## 替代方案

| 方案 | 否决原因 |
|---|---|
| WebRTC AEC3 | 效果对标，但需引入整套 WebRTC 音频处理栈（含自带重采样、VAD、NS），与现有 Opus/UDP 管线重复，且要把 C++ 编译进所有目标平台（含 Android NDK）；本项目的瓶颈是「长尾巴 + 自动对齐 + 非线性残留」，这三点用自研 PFDAF 已能覆盖 |
| SpeexDSP MDF | 分块频域思路一致（本实现即对齐它），但 C 依赖 + 不含自动延迟估计，仍需自己补对齐与 RES |
| 继续用 NLMS + 手填延迟 | 默认状态实测 −1.2 dB，等价于没有 AEC |
| 只上神经网络（LocalVQE） | 模型/桥接库不随仓库分发，用户侧无法验证 |

## 后果

- 界面删除 CPU/GPU 单选与「远端参考延迟」输入；状态文件 `aec.backend` 现在是
  `pfda-cpu`（兜底时为 `nlms-cpu`），并新增 `aec.engine` 诊断块
  （`estimated_delay_ms` / `delay_confidence` / `erle_curve_db` / `erle_filter_db` /
  `double_talk_ratio` / `far_clip_ratio` / `coherence` / `headroom_db` / `headroom_achieved` /
  `partitions` / `tail_ms`）。
- 诊断报告增补「自动估计延迟与置信度」「ERLE 曲线」「非线性与双讲」三块。
- 单元测试固化效果：`pfda::tests::pfda_beats_nlms_with_the_same_echo_path`、
  `erle_target_on_reverberant_nonlinear_path`、`auto_delay_is_estimated_for_unknown_offsets`、
  `double_talk_keeps_the_near_end_intact`。
- **真机（手机外放 → 电脑麦克风）尚未用新引擎复测**，只有合成信号与单元测试证据。
