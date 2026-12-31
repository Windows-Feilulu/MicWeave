# MicWeave 需求矩阵与平台能力边界

本文档对应开发排程 `0.2`：明确五平台能力边界、六种路由组合的适用范围、功能需求与验收口径，
以及移动端“无系统虚拟声卡”的产品边界。

## 1. 产品定义

MicWeave 是一个**全双工、跨设备、可路由的实时音频网络**：任意端点可以采集麦克风或系统
loopback，经 Opus/UDP 送到另一端，再输出到扬声器或虚拟麦克风，并可选接入 AI 回声消除。

核心概念是显式的三段式路由：**Source → Processing Chain → Sink**。六种产品级组合都只是
路由表中的一条边，不存在“为某种组合单独写代码”的实现。

## 2. 平台能力边界

| 能力 | Windows | Linux | macOS | Android | iOS |
|---|---|---|---|---|---|
| 麦克风采集 | ✅ WASAPI (CPAL) | ✅ PipeWire/ALSA (CPAL) | ✅ Core Audio (CPAL) | ⚠️ AAudio（CPAL/oboe 已接线，缺真机验证） | ✅ AVAudioEngine（外壳） |
| 扬声器播放 | ✅ WASAPI | ✅ PipeWire/ALSA | ✅ Core Audio | ⚠️ AAudio（同上） | ✅ AVAudioEngine |
| 系统 loopback 采集 | ✅ WASAPI shared-mode loopback | ✅ PipeWire monitor source | ✅ BlackHole / ScreenCaptureKit | ⚠️ 仅 MediaProjection/REMOTESUBMIX，需授权 | ❌ 不支持 |
| 虚拟麦克风（系统级端点） | ⚠️ **依赖用户安装的第三方虚拟声卡**（VB-CABLE / VoiceMeeter / Virtual Audio Cable） | ✅ 用户态 `pw-loopback` 节点 | ⚠️ 依赖 BlackHole HAL 插件 | ❌ 不允许 | ❌ 不允许 |
| 是否随包分发驱动 | ❌ 不含内核驱动 | ❌ 无需驱动 | ❌ 仅引导安装 BlackHole | — | — |
| 驱动签名 / 公证 | 不适用（无驱动）；应用签名可选 | 不适用 | BlackHole 自带签名与公证 | — | — |
| 后台音频 | 普通进程 | 普通进程 | 普通进程 | 需前台服务 | 需 `UIBackgroundModes=audio` |

`micweave-platform` 中的 `Capabilities::current_platform()` 是上表的机器可读版本，
`micweave devices` / `micweave virtual list` / `micweave check` 输出的就是它。

## 3. 六种路由组合

| 预设名 | Source | Sink | 所需平台能力 | 说明 |
|---|---|---|---|---|
| `mic-to-virtual-mic` | `mic` | `virtual_mic` | 虚拟麦克风 | 本机麦克风共享给本机任意应用录音 |
| `mic-to-speaker` | `mic` | `speaker` | 播放 | 本机监听 / AEC 自测 |
| `speaker-to-virtual-mic` | `loopback` | `virtual_mic` | loopback + 虚拟麦克风 | 把系统声音当作“麦克风”共享出去 |
| `speaker-to-speaker` | `loopback` | `speaker` | loopback + 播放 | 系统声音中继 |
| `local-loopback` | `mic` | `speaker` | 采集 + 播放 | 本机到本机回环，链路自检 |
| `network-to-virtual-mic` | `network` | `virtual_mic` | 网络 + 虚拟麦克风 | 接收远端音频并暴露为虚拟麦克风 |

补充规则（由 `Config::validate_with` 强制）：

- `source = network` 是**监听端**，可以不配置 `transport.peer`，对端地址在握手时学习；
  `sink = network` 是**发送端**，必须配置 `transport.peer`。
- `network → network` 被拒绝。
- `virtual_mic` 在移动端被拒绝（`VirtualMicSupport::Unsupported`）。
- `loopback` 在无系统 loopback 能力的平台被拒绝。

## 4. 功能需求

| ID | 需求 | 实现位置 | 验收口径 |
|---|---|---|---|
| FR-01 | Source/Sink/ProcessingStage 抽象 | `micweave-core::traits` | 路由层可任意组合，单测覆盖 |
| FR-02 | 设备枚举与默认设备 | `micweave-audio::devices` | 五平台返回同一语义结构 |
| FR-03 | SPSC 无锁环形缓冲 | `micweave-core::ringbuf` | 并发 200 万样本零丢失 |
| FR-04 | 配置 schema 与校验 | `micweave-core::config` | 非法配置给出明确错误 |
| FR-05 | 任意采样率重采样 | `micweave-core::resample` | 48k↔16k，群延迟已知 |
| FR-06 | 时钟漂移补偿 | `micweave-core::drift` | ±5000 ppm 内自适应，长跑无欠载 |
| FR-07 | 延迟打点与统计 | `micweave-core::latency`、CLI `latency` | 输出 p50/p95/p99 |
| FR-08 | 热插拔与设备变更 | `micweave-engine::session` | 设备丢失降级、恢复重建，不崩溃 |
| FR-09 | 二进制协议头 | `micweave-transport::protocol` | 19 字节头，编解码往返测试 |
| FR-10 | 连接管理 / 多流 | `micweave-transport::endpoint` | 两路并发互不阻塞 |
| FR-11 | Opus 20 ms 收发 | `micweave-transport::codec` | `voip` 模式，码率可配 |
| FR-12 | 自适应抖动缓冲 | `micweave-transport::jitter` | 目标 40–80 ms |
| FR-13 | FEC / PLC | `micweave-transport::receiver` | 丢包下可听化恢复 |
| FR-14 | 配对与鉴权 | `micweave-transport::auth` | 错误密钥被拒绝且服务端存活 |
| FR-15 | 网络模拟工具 | `micweave-transport::netem`、CLI `netem` | 丢包/抖动/乱序可复现 |
| FR-16 | AEC 引擎（PFDAF 默认 + LocalVQE 可选 + NLMS 兜底） | `micweave-aec` | 16 kHz、256 hop 流式；12 分区块 = 192 ms 尾巴；自动参考对齐；纯 CPU p95 0.057 ms/帧 |
| FR-17 | far-end reference 采集 | `micweave-platform::linux_loopback`、`micweave-audio::loopback` | Windows WASAPI loopback；Linux `pw-record` monitor；macOS BlackHole 输入设备 |
| FR-18 | AEC 作为处理阶段 + bypass | `micweave-aec::stage` | 开关可切换，不影响直通 |
| FR-19 | 会话编排器 | `micweave-engine::session` | 启动/停止/重连/路由切换状态机 |
| FR-20 | CLI 全套命令 | `micweave-cli` | `devices/start/status/routes/presets/aec/latency/netem/virtual/check/diag` |
| FR-21 | C ABI FFI | `micweave-ffi` | 移动壳可创建/启动/轮询/停止会话 |
| FR-22 | 虚拟声卡管理 | `micweave-platform`、CLI `virtual` | 各平台如实报告已装/未装 |
| FR-23 | 日志与诊断导出 | `micweave-cli diag`、状态文件、GUI「导出 AEC 自检报告」 | 默认不落盘音频，IP/家目录脱敏 |
| FR-24 | 配置持久化 | `micweave-core::config` | TOML 读写往返一致 |
| FR-25 | 桌面最小 UI | `micweave-gui`（eframe/egui） | 设备/本机采集目的地/客户端面板/AEC 开关与自检面板/状态与延迟（无 CPU-GPU 选择、无手填延迟） |
| FR-26 | 回声时间校准 | `micweave-engine::calibrate`、CLI `calibrate`、GUI「测试回声」 | 播放 chirp + 回采，GCC-PHAT 白化互相关 + 多峰候选 + 多轮投票；合成回环中 35 ms / 420 ms 已知延迟误差 < 2 ms；混响/非线性/增益差场景下置信度 0.81（旧算法 0.01 且延迟错） |
| FR-27 | 采集/播放设备选择 | CLI `--input-device` / `--output-device`、GUI 下拉、端点 `device` | 选择被写入端点并回显实际解析到的设备名 |

## 5. 非功能需求

| ID | 指标 | 目标 | 依据 |
|---|---|---|---|
| NFR-01 | 端到端延迟 | p95 ≤ 100 ms（预算合计 80 ms） | [latency-budget.md](latency-budget.md) |
| NFR-02 | 实时安全 | 音频热路径零堆分配、无锁、无 panic、无阻塞 I/O | [realtime-audio.md](realtime-audio.md) |
| NFR-03 | 稳定性 | 10 分钟无欠载（CI 冒烟）；24 小时人工长跑 | 排程 7.3 / 7.8 |
| NFR-04 | 丢包鲁棒 | 5% 丢包 + 抖动下音频连续可懂 | 集成测试 `udp_integration` |
| NFR-05 | 鉴权 | 未配对连接被拒绝，错误密钥不中断服务 | `transport::auth` 测试 |
| NFR-06 | 隐私 | 默认不录制、不落盘音频；状态文件只含运行指标 | [privacy.md](privacy.md) |

## 6. 移动端边界（明确不承诺的能力）

- 不提供系统级虚拟声卡，不尝试规避平台限制。
- 不提供系统 loopback（iOS 完全不可；Android 需 MediaProjection 授权，属于后续可选项）。
- 移动端角色：**高质量采集端点** 与 **播放端点**，通过同一套协议接入桌面端。
- 因此在 Android/iOS 上 `virtual_mic` 端点会被配置校验直接拒绝，并提示参考
  [platform-matrix.md](platform-matrix.md)。
