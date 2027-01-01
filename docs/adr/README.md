# 架构决策记录（ADR）

本目录对应开发排程 `0.6`。每条 ADR 记录一个不可逆或高成本的技术选型，包含
背景、决策、理由、替代方案与后果。修改已有决策时**新增**一条 ADR 并在旧条目标注
“已被 ADR-xxxx 取代”，不要直接改写历史。

| 编号 | 主题 | 状态 |
|---|---|---|
| [0001](0001-rust-core.md) | 用 Rust 作为统一核心语言 | 已接受 |
| [0002](0002-cpal-audio-io.md) | 用 CPAL 统一跨平台音频 I/O | 已接受 |
| [0003](0003-opus-udp-transport.md) | 用 Opus + 自建 UDP 协议而非 WebRTC | 已接受 |
| [0004](0004-localvqe-aec.md) | 用 LocalVQE 作为 AEC 引擎并保留 NLMS 回退 | 已被 [0007](0007-pfdaf-aec-engine.md) 取代（引擎选型部分） |
| [0005](0005-virtual-audio-strategy.md) | 虚拟声卡按平台复用成熟方案，不自研驱动 | 已接受（2026-12 修订：Windows 改为依赖第三方设备） |
| [0006](0006-session-orchestration.md) | 单进程会话编排 + 状态文件 + C ABI | 已接受 |
| [0007](0007-pfdaf-aec-engine.md) | 用自研 PFDAF 作为默认 AEC 引擎，取消 CPU/GPU 后端选择 | 已接受 |
| [0008](0008-aec-update-law.md) | AEC 更新律实测：保留频域核，拒绝 proper PBFDAF/过驱 NLMS | 已接受（0.2.10） |
