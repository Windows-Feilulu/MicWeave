# 多客户端「多源 × 多目的地」路由模型（已实施）

> 状态：**P0–P5 已实施**（2026-12-31），对应需求 5–11。
> 本文记录最终落地的模型、协议细节与验证方式；实施过程中对原设计稿的调整都写在
> 「与原设计稿的差异」一节。

## 1. 问题回顾

旧模型一个会话固定两条路由（`采集设备 → 处理链 → network`、
`network → 扬声器 / 虚拟麦克风`），由此带来：

| 编号 | 现象 | 根因 |
|---|---|---|
| 5 | 「路由预设」概念没意义 | 预设只是替用户拼这两条固定路由 |
| 6 | 「输出设备」与「虚拟麦克风」两个下拉列表一模一样 | 两者都来自 `list_output_devices()` |
| 7 | 不能分别采集「输入设备」与「系统输出设备」 | 采集源由预设写死 |
| 8–10 | 不能把客户 1 的音频转给客户 2，也不能为每个客户单独选播放设备 | 网络层只有一个对端 |
| 11 | 回声测试不能指定客户与设备 | 校准只认「唯一对端 + 默认输出」 |

## 2. 落地的模型

会话内部是一张图，边（`ForwardEdge`）可在运行时开关：

```text
本机采集（麦克风 / 系统回放） ─┐
客户端 1 的上行音频 ───────────┼─▶ 目的地：本机扬声器 / 虚拟麦克风 / 指定客户端
客户端 2 的上行音频 ───────────┘
```

命名规则（`from` / `to` 都用字符串，界面与 FFI 直接使用）：

| 角色 | 名字 | 例子 |
|---|---|---|
| 源：本机采集 | 路由名 | `capture-to-network` |
| 源：客户端声音 | `remote:<ClientId>` | `remote:2` |
| 目的地：本机输出 | 播放路由名 | `playback` |
| 目的地：客户端 | `remote:<ClientId>` | `remote:3` |

- **设备永远由本端决定**：服务端只能决定「这段音频转给谁」，不能远程改客户端的设备；
  客户端收到音频后按自己的界面选择扬声器或虚拟麦克风，也可以整个关掉。
- 每个源只有一个 Opus 编码器：同一帧编码一次，**按独立流单播**给若干客户端，
  不做混音广播（需求 4）。客户端把所有下行流各自解码后在本机播放侧求和。
- 本机播放侧多源按帧求和（`SinkNode::mix`），写完设备后按 `level_db` 上报电平。
- 一个源只打开一次硬件（不管有几条转发边）。**AEC 按客户端运行**：每个客户端一套实例，
  参考 = 该客户端上传的音频，近端 = 本机麦克风。AEC 是**本地处理**：结果按该客户端那一行
  的「去向」落地（本机输出设备）或转发（`stream_id = 0x2000 + 客户端 × 源序号`），
  **不会编码后回传给该客户端自己**。因此勾上某个客户端的 AEC，不会让该客户端多收一个字节。
- 麦克风只由用户显式的「开始采集」打开；勾 AEC 不会单独打开设备、也不会单独发流
  （没有近端就没有可消的回声，AEC 实例保持空闲）。

## 3. 协议

`stream_id` 的双重含义（报文头字段复用，不需要新版本号）：

- **客户端 → 服务端**：`stream_id = ClientId`（服务端在上行方向上用它区分来源）。
- **服务端 → 客户端**：`stream_id` 标识「哪一路音频」——本机采集路由 `1 + 源索引`，
  被转发的客户端流 `0x1000 + ClientId`，按客户端 AEC 处理后的流 `0x2000 + 客户端 × 源序号`
  （只在去向是「转发给别的客户端」时才建；去向是本机设备时这条流根本不上网）。
  客户端按 `(对端, stream_id)` 各建一套抖动缓冲与解码器。

握手扩展（向后兼容）：

- `Hello` 负载：`nonce(16) | mac(32，可选) | name_len(1) | name(≤31)`；旧实现只比较固定
  长度的前缀，因此带名称的 `Hello` 遇到旧服务端仍可用。
- `HelloAck` 负载不变（`nonce | mac`），**`ClientId` 放在报文头的 `stream_id`** 里下发；
  旧客户端忽略该字段（它只校验负载），因此不在协议版本上做破坏性变更。
- 服务端对每个客户端独立维护：地址、最后收包时间、抖动缓冲、Opus 解码器、下行编码器。
- `Bye` 或 keepalive 超时（`3 × keepalive_ms`，最少 3 s）只剔除**该**客户端，
  其余客户端与会话本身继续运行。

## 4. 配置

**没有引入 schema v2**：旧的 `[[routes]]` 语义原样保留，`network` 端点展开为
「所有已配对客户端」，因此 CLI、`session_e2e` 与 Android `buildConfig()` 都不用改。

- `mic → network`：本机采集默认推给所有客户端（可运行时按客户关闭）。
- `network → speaker/virtual_mic`：所有客户端的声音默认写到该目的地（可运行时按客户改去向
  或关闭）。
- `local → local`：源与目的地同名直连。
- 客户端 → 客户端的转发（需求 8）没有配置项，只能由服务端在运行时增删——这是有意的：
  它属于「服务端指定哪路音频去哪」的运行时决策。

GUI 侧固定生成两条路由：`capture-to-network`（采集源 + 可选 AEC）与 `playback`
（网络 → 本机设备）。Android 同样使用这两个名字。

## 5. 引擎实现

```rust
SessionControl { capture, version, edges: Mutex<BTreeMap<(String,String),bool>>, tap_client }
Graph {
    sources: Vec<SourceNode>,                  // 本机采集 + AEC
    sinks:   Vec<SinkNode>,                    // 本机播放/写入 + 混音
    remotes: BTreeMap<(ClientId,u16), RemoteIn>, // 每个客户端流的抖动缓冲与解码器
    outs:    BTreeMap<String, RemoteOut>,      // 每个源一条下行 Opus 流
    routes:  Vec<RouteView>,                   // 状态文件里的路由视图
}
Routing { local: HashMap<String,Dests>, remote: HashMap<ClientId,Dests>, labels, edges }
```

- 会话线程每 tick 检查 `SessionControl::version`（以及客户端集合），只有变化时才重建
  `Routing`，音频路径上没有锁；界面开关即时生效。
- `Dests { sinks: Vec<usize>, clients: BTreeSet<ClientId> }`：一个源可以去多个本机目的地
  和多个客户端。
- 状态：`StatusFile.forwards` 列出全部边（含关闭的），`network.clients[]` 给出
  `capturing / level_db / rx_frames / rx_kbps / tx_kbps / destination`。

## 6. 界面

GUI（`micweave-gui`）：

- 删除「路由预设」下拉与全部预设说明；`RoutePreset` 不再被 GUI 引用。
- 「输出设备」与「虚拟麦克风」合并成**一份设备列表 + 一个用途勾选框**。
- 「本机采集」面板：采集源（麦克风 / 系统输出）+ 目的地多选（每个客户端一个勾选框）。
- 「客户端」面板：每客户一行（`#id 名字 (地址)`、电平条、↑/↓ kbit/s），
  「去向」**单选下拉**：不转发 / 本机输出（界面所选设备）/ 逐个输出设备
  （`sink:speaker|<设备>`）/ 逐个虚拟麦克风（`sink:virtual_mic|<设备>`）/
  转发给另一个客户端（`remote:N`）——这就是「服务端为每个客户端单独选播放设备」；
  「回声测试客户端」下拉可把回声测量限定到某个客户端。

目的地 `sink:<kind>|<device>` 是**按需打开**的临时设备：第一次被某条边引用时引擎才打开它
（打不开就忽略该边并记一条 warn，不影响会话），并在状态文件里以 `mode = "local"` 的
路由条目报告帧数与电平，方便核对「客户 X 的声音进了哪个设备」。

Android（`mobile/android`）：

- 显示客户端数、每客户电平与网速；
- 每客户两个开关：「本机播放」`remote:N → playback`、「推送本机采集」
  `capture-to-network → remote:N`（新增 FFI `micweave_session_set_forward`）；
- 去掉「对端在采集就禁用本机采集」的互斥限制。

## 7. 验证

| 阶段 | 验收 | 结果 |
|---|---|---|
| P0 | 一个服务端 + 两个客户端同时通话 | `session_e2e::one_server_serves_two_clients_at_the_same_time` ✅ |
| P1 | 客户 1 → 客户 2 转发；服务端采集只推给选中客户 | `session_e2e::server_relays_one_clients_audio_to_another`、`server_capture_goes_only_to_the_selected_clients` ✅ |
| P1 | 既有 187 个用例全绿 | 全量 192 用例通过 ✅ |
| P2 | `forwards` / `clients[]` 状态 | 上述 e2e 用例断言 `rx_frames`、`clients.len()`、`destination` ✅ |
| P3/P4 | GUI / Android 冒烟 | GUI 编译通过并在两个 Windows 进程上跑通；Android APK 构建与签名校验通过 ✅ |
| P5 | 按客户回声测试 | `calibrate_with_peer(Some(client))` 只采信该客户回传的音频；真实听感需真机，未验证 ⚠️ |

## 8. 与原设计稿的差异

1. **没有 `[[source]]/[[sink]]/[[forward]]` v2 配置**：改为「路由即节点 + 运行时边」，
   旧配置零改动，少一层迁移与兼容代码。
2. **`HelloAck` 的 `ClientId` 走报文头**而不是负载尾部：这样 `HelloAck` 负载长度不变，
   旧客户端校验（要求固定长度）也不会失败。
3. **客户端不区分下行流语义**：所有收到的流都混合后送到本端选定的设备，
   不需要协议级的「流描述」帧。
4. **`presets` 子命令保留**：CLI 不是发布物，删除它不影响用户，但会牵动文档引用；
   下个版本再清理（GUI 已完全不依赖）。

## 9. 已知限制

- 没有 NAT 穿透，跨公网需端口映射或隧道（与之前一致）。
- 服务端的「每个客户端一个播放设备」通过**给每个客户单独选目的地**实现；同一客户端
  同时收多路流时会在本机混音，不做分轨播放。
- 真实手机上多客户端 + 回声校准的听感仍需人工验收（本环境无真机、无回放设备）。
