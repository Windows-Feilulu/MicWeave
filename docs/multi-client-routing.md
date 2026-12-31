# 多客户端「多源 × 多目的地」路由模型设计（待确认）

> 状态：**设计稿，等用户确认后再改引擎**。对应开发需求 5–11。
> 目标：把现在「一对一、两条固定路由」的模型换成「多个源 × 多个目的地」，
> 同时不破坏已有的单客户端用法、CLI 与既有测试。

## 1. 现状与问题

当前一个会话固定包含两条路由（GUI/Android 都是如此）：

```
采集设备 → [处理链] → network
network  → 扬声器 / 虚拟麦克风
```

由此带来四个问题：

| 编号 | 现象 | 根因 |
|---|---|---|
| 5 | 「路由映射 / 路由预设」这一整套概念没意义 | 预设只是替用户拼这两条固定路由 |
| 6 | 「输出设备」与「虚拟麦克风」两个下拉框列表一模一样 | 两者都来自 `list_output_devices()`，本质是同一个列表 |
| 7 | 客户端/服务端无法各自采集「输入设备」与「系统输出设备」 | 采集源由预设写死，不是显式选择 |
| 8–10 | 不能把客户 1 的音频转发给客户 2，也不能为每个客户单独选播放设备 | 网络层只有**一个对端**，接收侧只允许一条 `network` 源路由 |
| 11 | 回声测试不能指定播放设备与指定客户 | 校准只认「唯一对端 + 当前默认输出」 |

## 2. 目标能力 → 模型映射

| 需求 | 模型里的表达 |
|---|---|
| 7 任一端的采集源可选输入设备或系统输出设备 | `Source{ kind: mic \| loopback, device }` |
| 8 客户 1 → 客户 2 转发，由客户 2 决定写输入还是输出 | 服务端 `Forward{ from: remote:1, to: remote:2 }`；客户 2 本机 `Forward{ from: remote:server, to: speaker \| virtual_mic }` |
| 9 服务端自采集并转发给指定客户 | 服务端 `Forward{ from: mic, to: remote:N }` |
| 10 服务端为每个正在采集的客户单独选播放设备 | 服务端 `Forward{ from: remote:N, to: <本机设备> }`（每个客户一条） |
| 11 回声测试指定客户与播放设备 | `calibrate(client: ClientId, output_device: String)` |

关键点：**设备永远由「本端」决定**。服务端只能决定「这段音频转发给哪个客户端」，
不能远程改客户的设备；客户收到音频后按自己界面上的选择写入输入（虚拟麦克风）或输出（扬声器）。

## 3. 数据模型（会话内运行时）

```text
Source                         Sink
├ id: SourceId                ├ id: SinkId
├ Mic{ device }               ├ Speaker{ device }        # 真实输出设备
├ Loopback{ device }          ├ VirtualMic{ device }     # 虚拟设备（写入端）
└ Remote{ client: ClientId }  └ Remote{ client: ClientId }# 编码后单播给该客户

Forward { from: SourceId, to: SinkId, processing: Vec<ProcessingConfig>, gain_db: f32 }

Client {
  id: ClientId,                 # 服务端在 HelloAck 里分配，1..=65535
  addr: SocketAddr,
  name: Option<String>,         # 客户端自报显示名
  capturing: bool,              # 是否正在发音频（按 last_packet 判定）
  level_db: f32, rx_kbps: f32,  # 界面用
}
```

约束：

- 一个 `Source` 只打开一次硬件（不管有几条 `Forward`），编解码按「目的地种类」复用：
  本机 `Sink` 用 PCM，`Remote` 用 Opus。
- 每个客户端最多一条上行流 → `ClientId` 等价于 `stream_id`。
- `Forward` 是幂等集合，运行时增删；同 `(from, to)` 只保留一条。
- AEC 参考信号 = **本机所有发往 `Speaker` 目的地的音频混音**（`PlaybackMixBus`），
  每个采集源各自持有 AEC 阶段；写到虚拟麦克风的音频**不**进参考（不会被喇叭放出来）。

## 4. 配置 schema（v2，向后兼容 v1）

```toml
[session]
name = "desk"
sample_rate = 48000
channels = 1
frame_ms = 20

[transport]
bind = "0.0.0.0:47777"
role = "listen"          # listen = 服务端；connect = 客户端（配 peer）

[[source]]
id = "mic"
kind = "mic"             # device 省略 = 系统默认输入

[[source]]
id = "desktop"
kind = "loopback"        # 系统输出（Windows: WASAPI loopback）

[[sink]]
id = "headset"
kind = "speaker"
device = "..."           # 省略 = 默认输出

[[sink]]
id = "vcable"
kind = "virtual_mic"     # 只写入，不播放

# 本机采集 → 转发给客户 2
[[forward]]
from = "mic"
to = ["remote:2"]
processing = ["aec"]

# 客户 1 的声音 → 本机耳机
[[forward]]
from = "remote:1"
to = ["headset"]

# 客户 1 的声音 → 再转发给客户 2（客户 2 自己决定写输入还是输出）
[[forward]]
from = "remote:1"
to = ["remote:2"]
```

兼容策略：

- 旧的 `[[routes]]`（`source = { kind = ... }` 形式）继续解析，内部转换为等价的
  `source/sink/forward`（`network` → `remote:*`，单客户端时 `*` 唯一）。
  已有 CLI 用例、`session_e2e` 测试、Android `buildConfig()` 都不需要改。
- `route_preset` 概念**从 GUI 删除**；`micweave-cli` 的 `presets` 子命令先保留并标注
  `obsolete`（CLI 不是发布物），避免一次性删掉文档里所有引用；下一版删除。
- `micweave_core::RoutePreset` / `config_from_presets` 保留一个版本（测试与 CLI 用），
  但 GUI 不再依赖。

## 5. 协议改动（v1 → v2，兼容 v1 客户端）

`stream_id` 就是 `ClientId`（协议里已有这个字段，见 [protocol.md](protocol.md)）：

- `Hello` 载荷扩展：`nonce(16) | mac(32，可选) | name_len(1) | name(≤31)`，
  旧实现只读前 16/48 字节，因此旧端仍可握手。
- `HelloAck` 载荷扩展：`nonce | mac | client_id(2)`；旧客户端忽略尾部。
- 服务端为每个客户端**各自维护**：`peer addr`、`last_rx`、抖动缓冲、Opus 解码器、下行 Opus 编码器。
- 断开语义（本次已实现的部分）：对端 `Bye` 或 keepalive 超时后，服务端**回到等待状态**并
  接受新的 `Hello` 重新配对；一个客户端的进出不影响其他客户端。
- 不做远程设备控制帧：设备选择只在本端界面生效（避免隐私与权限问题）。
  如果后续要「服务端统一下发播放设备」，再引入 `Control` JSON 帧（预留）。

## 6. 引擎改动

新增（不改 `AudioSource`/`AudioSink`/`ProcessingStage` trait）：

```
SessionGraph {
    sources: HashMap<SourceId, SourceNode>,   // 采集/解码 + AEC
    sinks:   HashMap<SinkId, SinkNode>,       // 播放/编码/单播
    forwards: Vec<Forward>,
    playback_mix: PlaybackMixBus,             // 本机 Speaker 混音 + AEC 参考
}
```

`SessionHandle` 新增运行时接口：

```
clients() -> Vec<ClientInfo>
set_forward(from, to, enabled)          // 增删转发
set_source_device(id, device)
set_sink_device(id, device)
calibrate(client: Option<ClientId>, output_device: Option<String>)
```

`StatusFile` 扩展：

```json
"clients": [
  {"id": 1, "addr": "192.168.1.7:51234", "name": "phone", "capturing": true,
   "level_db": -38.2, "rx_kbps": 48.3, "tx_kbps": 0.0, "destination": "headset"}
]
```

旧的 `routes` 数组继续输出（映射为「源→目的地」条目），避免 GUI/Android 旧版本解析失败。

## 7. GUI / Android 改动（需求 5、6、10）

删除：

- 「路由预设」下拉框与说明、`RoutePreset` 依赖；
- 「输出设备」和「虚拟麦克风」两个重复下拉。

新增左侧两个面板：

```
本机采集
  ├ 采集源：[系统输出（loopback）| 麦克风 <设备>]
  ├ 目的地：multi-select [ 本机耳机 / 虚拟麦克风 CABLE / 客户 2 ]
  └ AEC 开关（参考 = 本机播放混音）

客户端（服务端才显示）
  ├ #1 192.168.1.7  phone  采集 -38 dBFS  ↓48 kbps
  │    去向：[ 不转发 | 本机耳机 | 虚拟麦克风 | 客户 2 ]
  ├ #2 ...
  └ 回声测试：客户 [ #1 ] · 播放设备 [ 耳机 ]  → 测量
```

Android 端同样只保留一份「设备」下拉：本机采集源 + 本端目的地，并列出已连接客户的数量。

## 8. 分阶段实施（每阶段结束跑全量测试）

| 阶段 | 内容 | 验收 |
|---|---|---|
| P0 | 网络层多客户端：`stream_id = ClientId`、多 peer 状态、每客户独立抖动缓冲/编解码 | 新 e2e：一个服务端 + 两个客户端同时通话 |
| P1 | 引擎 `SessionGraph`（源/目的地/转发），旧 `[[routes]]` 自动转换 | 既有 187 个测试全绿 + 新增转发测试（客户1→客户2） |
| P2 | `SessionHandle` 运行时 API + `StatusFile.clients` + 实时网速/电平按客户展示 | 状态 JSON 用例 |
| P3 | GUI 改造（删预设、单设备列表、客户端面板） | 手工冒烟 + 截图 |
| P4 | Android UI 对齐（客户列表、目的地选择） | 模拟器冒烟（真机听感待人工） |
| P5 | 回声测试按客户/设备 | `calibrate` 单元测试 + 双进程实测 |

## 9. 待确认的问题

1. **互斥规则**：现在还保留「一方开始采集，另一方自动让位」的约束。多客户端下建议改为
   **完全自由**（任何一端随时可采集），否则客户 2 无法在客户 1 采集时也采集。
2. **转发目的地语义**：按本设计，服务端只能选「转发给哪个客户」，客户自己的设备由客户选。
   是否需要「服务端远程指定客户播放设备」？
3. **预设清理力度**：GUI 全删（本文档默认），CLI 的 `presets` 是否也立刻删除？
   （CLI 不是发布物，删除不影响用户。）
4. **服务端是否需要「混音后统一广播」**：即客户 1 + 服务端麦克风混成一路给所有客户，
   还是保持「每个源独立转发」（本文档按独立转发设计）。独立转发更灵活，但带宽随转发条数线性增长。
