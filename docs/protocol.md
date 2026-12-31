# MicWeave UDP 传输协议（v1）

本文档对应开发排程 `2.1`，与 `micweave-transport::protocol` 的常量保持同步。
协议头固定 19 字节，所有多字节字段为**大端序**。
## 1. 数据报布局

```text
 0      1      2        4              12     19     20
┌──────┬──────┬──────┬──────┬──────────┬─────┬──────┬───────────┐
│ magic│ ver  │stream│ seq  │ timestamp│ type│ len  │ payload   │
│ 1B   │ 1B   │ 2B   │ 4B   │ 8B       │ 1B  │ 2B   │ 0..1400B  │
└──────┴──────┴──────┴──────┴──────────┴─────┴──────┴───────────┘
```

| 字段 | 偏移 | 长度 | 取值 | 语义 |
|---|---|---|---|---|
| `magic` | 0 | 1 | `0x4D` (`'M'`) | 协议魔数，用于快速丢弃无关报文 |
| `version` | 1 | 1 | `1` | 协议版本，不匹配直接拒收 |
| `stream_id` | 2 | 2 | `0..=65535` | 流标识；`0` 保留给握手（`StreamId::HELLO`） |
| `seq` | 4 | 4 | 回绕 `u32` | 每帧 +1，用于抖动缓冲排序与丢包统计 |
| `timestamp` | 8 | 8 | `u64` | **48 kHz 采样计数**，非墙钟时间；用于抖动缓冲时基与漂移估计 |
| `frame_type` | 16 | 1 | 见下表 | 帧类型 |
| `payload_len` | 17 | 2 | `0..=1400` | 负载字节数，必须等于数据报长度减 19 |
| `payload` | 19 | 变长 | — | 见帧类型 |

最大负载 `MAX_PAYLOAD_LEN = 1400`，保证在常见 MTU 1500 下不被 IP 分片。

## 2. 帧类型

| 值 | 名称 | 负载 | 用途 |
|---|---|---|---|
| 0 | `Pcm` | 原始 `f32`/`i16` 交织 PCM | 诊断与本地低延迟链路 |
| 1 | `Opus` | Opus 20 ms 帧 | 主音频路径 |
| 2 | `Keepalive` | 空 | 保活，发送端按 `transport.keepalive_ms`（默认 1000 ms）发 |
| 3 | `Hello` | nonce + 可选 HMAC 证明 | 连接请求 |
| 4 | `HelloAck` | 回显 nonce + 可选 HMAC 证明 | 连接接受 |
| 5 | `Bye` | 空 | 优雅断开 |
| 6 | `Control` | UTF-8 文本 | 控制/错误信息 |

未知帧类型在解码期直接报错（`FrameType::from_u8`）。

## 3. 解码规则

解码器按顺序检查，任一失败即丢弃该数据报（不关闭连接）：

1. 长度 ≥ 19；
2. `magic == 0x4D`；
3. `version == 1`；
4. `frame_type` 合法；
5. `payload_len <= 1400`；
6. 数据报长度 == `19 + payload_len`（不允许截断或尾部冗余）。

这六条在 `protocol::tests::rejects_bad_magic_version_and_truncation` 中逐条覆盖。

## 4. 连接与鉴权（可选共享密钥）

```
客户端 A                                   监听方（服务端）
  │ ── Hello(stream=0, nonce=N, proof, name?) ───────────────▶ │  分配 ClientId=1
  │ ◀── HelloAck(stream=1, nonce=N, proof) ─────────────────── │
  │ ── Opus(stream=1, seq=0..) ──────────────────────────────▶ │
  │ ◀──────────── Opus(stream=<下行流编号>, seq=0..) ────────── │
客户端 B（同时）
  │ ── Hello(stream=0, nonce=M, proof, name?) ───────────────▶ │  分配 ClientId=2
  │ ◀── HelloAck(stream=2, nonce=M, proof) ─────────────────── │
  │ ── Bye(stream=2) ────────────────────────────────────────▶ │  只影响 B
```

- `transport.shared_key` 为空时不做鉴权（仅建议在可信局域网使用）。
- 密钥长度下限 8 字符，由 `Config::validate_with` 强制。
- 证明使用 `HMAC-SHA256`；nonce 由发起方随机生成，防止重放。
- 校验失败时监听端丢弃该报文并继续服务其他对端（不退出），
  由 `udp_integration::wrong_shared_key_is_rejected_and_server_survives` 覆盖。
- **`ClientId` 走 `HelloAck` 报文头的 `stream_id`**（负载保持 `nonce | mac` 不变），
  因此旧客户端只校验负载仍能握手，新客户端读报文头拿到自己的编号。
- `Hello` 负载可追加可选的显示名：`nonce | mac | name_len(1) | name(≤31)`；
  旧实现只比较固定长度的前缀，带名称的 `Hello` 对它依然合法。

### 4.1 多客户端与重新配对（re-pair）

监听端在**任何时刻**都接受新的 `Hello`：

- 从未见过的地址：分配新的 `ClientId`（1..=65535，从小到大复用空闲编号）并回 `HelloAck`；
- 已在列表里的地址：复用原编号（客户端重发握手不会把自己变成新客户端），
  只有真正换了地址才复位该接收路径的抖动缓冲（新流 `seq` 从 0 开始）；
- 客户端 `Bye` 或 keepalive 超时（`3 × keepalive_ms`，最少 3 s）后，**只移除该客户端**，
  其余客户端与会话继续运行；没有客户端时 `network.peer_addr = "waiting"`、`connected = false`。

`stream_id` 的两套含义：

| 方向 | `stream_id` 含义 |
|---|---|
| 客户端 → 服务端 | 该客户端的 `ClientId`（服务端据此区分来源） |
| 服务端 → 客户端 | 下行流编号：本机采集路由 `1 + 源索引`，转发的客户端流 `0x1000 + ClientId` |

客户端按 `(对端, stream_id)` 各建一套抖动缓冲与 Opus 解码器，因此同一客户端可以同时
收到多条独立的转发流（不做混音广播，混音只发生在本机的播放侧）。

## 5. 抖动缓冲与丢包恢复

- 接收端按 `timestamp` 把帧放入自适应抖动缓冲，目标深度 `transport.jitter_target_ms`
  （默认 40 ms；自适应上界 80 ms）。
- 乱序帧按 `seq` 重排；迟到超过缓冲窗口的帧被丢弃。
- 丢包时优先用 **Opus in-band FEC** 恢复（`transport.fec = true` 时编码器携带），
  失败则走 **PLC**（丢包隐藏）。两者都计入 `concealed_frames` 统计。
- 长时间运行由 `micweave-core::drift` 在输出侧做比例微调（±5000 ppm），避免欠载/溢出。

## 6. 端口与地址

- 默认本地绑定 `0.0.0.0:47777`（`transport.bind`）。
- 单端口承载所有流，用 `stream_id` 区分；握手固定使用 `stream_id = 0`。
- `transport.peer` 只在**发送端**必须配置；监听端可以留空。
- 发起方应绑定临时端口（`0.0.0.0:0`）：同一台机器双开时，客户端若也去绑 47777 会直接
  “端口被占用”，而对端地址由 `transport.peer` 指定，与本地端口无关。

## 7. 安全边界

- 协议**不做音频加密**：Opus 负载是明文。共享密钥只用于握手身份校验。
  需要机密性时应在受信网络或 VPN / WireGuard 隧道内使用（见 [privacy.md](privacy.md)）。
- 没有 NAT 穿透（无 STUN/TURN/ICE）；跨公网需自行做端口映射或隧道。
