# ADR-0003：用 Opus + 自建 UDP 协议，而非 WebRTC

- 状态：已接受
- 日期：2026-12

## 背景

需要在 50–100 ms 端到端预算内传输语音级音频，容忍丢包与抖动，且不引入浏览器互通需求。

## 决策

- 编码：Opus 20 ms 帧，`application = voip`，默认 32 kbps 单声道，可配 8/12/16/24/48 kHz。
- 传输：自建 19 字节二进制头的 UDP 协议（见 [protocol.md](../protocol.md)），
  自带 `stream_id`、序列号、48 kHz 采样时间戳、帧类型。
- 接收侧：自适应抖动缓冲（40–80 ms）+ Opus in-band FEC + PLC。
- 鉴权：可选的 `HMAC-SHA256` 握手；不做 SRTP/DTLS。

## 理由

- WebRTC 的 ICE/DTLS/SRTP 栈重量大，且本项目不需要浏览器互通与 NAT 穿透。
- 自建协议头足够小（19 B），可完全控制抖动缓冲与漂移补偿策略。
- Opus 是实时语音事实标准，20 ms 是延迟与压缩效率的平衡点。

## 替代方案

| 方案 | 否决原因 |
|---|---|
| WebRTC（`webrtc-rs`） | 依赖树庞大、行为不可控、调试成本高 |
| QUIC（`quinn`） | 头部与握手开销大，语音小包收益低；可作为后续 NAT 穿透方案 |
| RTP/RTCP | 头 12 B 但需要额外会话信令；没有明显收益 |
| 纯 PCM over UDP | 带宽与丢包容忍度不可接受 |

## 后果

- 没有 NAT 穿透；跨公网需要端口映射或 VPN 隧道。
- 音频负载**未加密**（仅握手鉴权），机密性依赖网络层隧道，见 [privacy.md](../privacy.md)。
- 需要自己维护协议版本与兼容策略（`PROTOCOL_VERSION`，不匹配即拒收）。
