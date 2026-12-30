# ADR-0002：用 CPAL 统一跨平台音频 I/O

- 状态：已接受
- 日期：2026-12

## 背景

需要统一的设备枚举、采集与播放抽象，同时保留访问 WASAPI loopback 等平台特有能力。

## 决策

- 桌面三平台的采集/播放统一走 **CPAL 0.15**（WASAPI / Core Audio / ALSA-PipeWire）。
- WASAPI loopback 单独在 `micweave-audio::loopback` 中用 CPAL 的 WASAPI 扩展实现。
- 上层只依赖 `micweave-core` 的 `AudioSource` / `AudioSink` trait，不直接依赖 CPAL。

## 理由

- 原生支持三类桌面后端，且是 Rust 生态最成熟的跨平台音频库。
- 暴露 `SupportedStreamConfig` 与 `StreamInstant`，便于做采样率协商与延迟打点。
- 与核心语言一致，FFI 边界只需暴露 `micweave-ffi`。

## 替代方案

| 方案 | 否决原因 |
|---|---|
| 直接用 WASAPI/CoreAudio/ALSA 三套绑定 | 平台代码量翻倍，抽象成本高 |
| SDL2 / miniaudio 绑定 | 设备枚举与 loopback 能力不足，绑定层维护差 |
| `rodio`（基于 CPAL 的高层封装） | 高层封装隐藏了 buffer size 与设备控制，不满足延迟预算 |

## 后果

- 需要为每个平台单独调优 buffer size 与采样率策略（见 [latency-budget.md](../latency-budget.md)）。
- Android 使用 CPAL 的 oboe/AAudio 宿主，但需要平台壳注入 `JavaVM` 与 `Context`
  （`micweave_android_init_audio` → `ndk-context`，见 [platform-matrix.md](../platform-matrix.md) 5.5）；
  iOS 不使用 CPAL，由 Swift 壳调用 `micweave-ffi` 并自带 AVAudioEngine。
  （2026-12-30 修订：原文写“Android/iOS 不使用 CPAL”，Android 侧已按上述方式接入 CPAL。）
- CPAL 回调内部行为不由本项目控制，实时安全规范只约束自有代码。
