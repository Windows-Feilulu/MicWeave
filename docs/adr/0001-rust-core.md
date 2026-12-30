# ADR-0001：用 Rust 作为统一核心语言

- 状态：已接受
- 日期：2026-12

## 背景

产品需要在 Windows / Linux / macOS / Android / iOS 五平台上复用同一套实时音频管线：
采集、重采样、AEC、Opus 编解码、抖动缓冲、路由与会话编排。如果每个平台各写一遍，
行为差异与缺陷修复成本不可控。

## 决策

核心逻辑（`micweave-core` / `micweave-audio` / `micweave-transport` / `micweave-aec` /
`micweave-platform` / `micweave-engine`）全部用 Rust 实现；平台差异只存在于
`micweave-platform` 与各平台薄壳（Android Kotlin、iOS Swift）。

## 理由

- 实时音频对“无锁、无分配、无 panic”的要求可以用类型系统和工具链（`clippy`、
  `-D warnings`、计数分配器测试）强制执行。
- CPAL、`rtrb`、`tokio`、`audiopus`、`libloading` 已能覆盖全部需求。
- 交叉编译到 Android（`aarch64-linux-android` 等）与 iOS 目标成熟，
  CI 中可直接 `cargo check`。
- C++/GGML 的 LocalVQE 通过 C ABI 调用即可，不需要把业务逻辑写成 C++。

## 替代方案

| 方案 | 否决原因 |
|---|---|
| C++ 全栈 | 实时安全约束全靠人工纪律；跨平台构建与依赖管理成本高 |
| Flutter / React Native 复用 UI | 音频热路径需要贴近原生 API，框架抽象层引入不确定延迟 |
| 各平台原生分别实现 | 五套实现，行为不一致，测试矩阵爆炸 |

## 后果

- 需要维护 `micweave-ffi`（C ABI）供移动壳调用。
- 团队需要 Rust 技能；MSRV 固定在 `rust-toolchain.toml`。
- 移动端仍需要少量平台原生代码（JNI / Swift）。
