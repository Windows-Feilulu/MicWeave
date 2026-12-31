# ADR-0004：用 LocalVQE 作为 AEC 引擎，并保留 NLMS 回退

- 状态：已被 [ADR-0007](0007-pfdaf-aec-engine.md) 取代（引擎选型部分：默认引擎改为自研
  PFDAF，LocalVQE 降级为「配置了 `aec.model_path` 才启用」的可选引擎）
- 日期：2026-12

## 背景

需要消除“本机扬声器播放被本机麦克风拾取”的回声，且要在低端 CPU 上不中断音频流。
LocalVQE 是 C++/GGML 推理引擎，通过 C ABI 暴露；模型有多个尺寸。

## 决策

- 首选 **LocalVQE**（默认 `v1.4-AEC`，203K 参数，约 3 MB），通过 `libloading` 动态加载
  C ABI 桥接库，运行时探测 `library_candidates()`。
- 固定 **16 kHz、256 样本 hop（16 ms）** 流式处理，输入 mic + far-end reference，
  输出同长度。
- 桥接库/模型缺失时自动回退到内置 **NLMS** 引擎（`AecBackend::Cpu`），
  用户可用 `micweave aec probe` 查看实际选中的引擎。
- 后端可配置 `cpu` / `cuda`；CUDA 不可用或推理超时时回退 CPU，不中断音频。
- AEC 作为 `ProcessingStage` 插入处理链，支持 `bypass` 与运行时开关。

## 理由

- LocalVQE 的因果流式结构与 16 ms hop 满足实时预算（CPU 上约 0.8–3.2 ms/帧）。
- 纯 Rust 的 NLMS 作为确定性回退，保证在无模型、无 GPU 的环境仍能工作。
- 动态加载避免把 C++ 依赖强绑进构建链，也便于分发模型与推理库。

## 替代方案

| 方案 | 否决原因 |
|---|---|
| WebRTC AEC3 | 需要引入整套 WebRTC 音频处理栈，与 Opus/UDP 自建协议重复 |
| SpeexDSP AEC | 线性自适应滤波，非线性回声抑制能力弱 |
| 只做 NLMS | 双讲与非线性失真场景效果不足 |
| 强依赖 GPU 推理 | 部署门槛高，移动端与低端设备不可用 |

## 后果

- 模型与推理库**不随仓库分发**（体积与许可证原因），由用户/安装器单独获取，
  见 [third-party-licenses.md](../third-party-licenses.md)。
- 客观指标（ERLE / PESQ / STOI）需要在真实回环环境测量，见排程 `3.10`、`7.5`。
- 需要对 mic 与 reference 做时间对齐（允许 ±20 ms 搜索窗），
  实现见 `micweave-aec::align`。
