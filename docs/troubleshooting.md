# 故障排查

先跑三条命令收集信息：

```bash
micweave devices            # 设备与平台能力
micweave virtual list       # 虚拟设备检测结果
micweave status --json      # 当前/最近一次会话状态（含 device_state、underruns）
```

## 1. 配置与启动错误

| 错误信息 | 原因 | 处理 |
|---|---|---|
| `a route uses 'network' but transport.peer is not set` | 路由把 `network` 用作 sink（发送端）但没配对端 | 在 `[transport]` 里设置 `peer = "ip:port"`；接收端把 `network` 用作 source 时无需 peer |
| `route 'x': network → network routing is not allowed` | 同一个路由两端都是 network | 拆成两条路由，中间经过本机端点 |
| `route 'x': virtual_mic is not supported on Android/...` | 移动端不提供系统虚拟声卡 | 移动端只做采集/播放端点，见 [platform-matrix.md](platform-matrix.md) |
| `route 'x': loopback capture is not supported on ...` | 平台无系统 loopback 能力 | 桌面端确认 WASAPI / PipeWire monitor / BlackHole 可用 |
| `session.sample_rate N is not an Opus-supported rate` | 采样率不在 8000/12000/16000/24000/48000 | 改为允许值 |
| `session.frame_ms N must be one of 10, 20, 40, 60` | 帧长非法 | 改为 20（推荐） |
| `duplicate route name 'x'` | 两条路由同名 | 改 `name` |
| `transport.shared_key must be at least 8 characters` | 密钥太短 | 用 ≥8 字符，两端一致 |
| `unknown route preset 'x'` | 预设名拼错 | `micweave presets` 查看可用名 |
| `unknown field 'typo_field'` | TOML 字段名不合法（配置是严格模式） | 对照 [user-guide.md](user-guide.md) 的 schema |
| `either --config <file> or --preset <names> is required` | 既没给配置也没给预设 | 二选一 |

## 2. 设备与虚拟声卡

| 现象 | 原因 | 处理 |
|---|---|---|
| `no third-party virtual audio device installed` | Windows 未装 VB-CABLE 等 | 安装后重启；`micweave virtual list` 复查 |
| `virtual device '<name>' is not available; run 'micweave virtual create'` | Linux 未创建 `pw-loopback` 节点 | `micweave virtual create`，或改用 `--synthetic` 自检 |
| `pw-loopback not found in PATH` | 缺 pipewire-bin | `sudo apt install pipewire pipewire-bin` |
| `BlackHole is not installed` | macOS 缺 HAL 插件 | `micweave virtual backend install` 后 `sudo killall coreaudiod` |
| `automatic backend install is only implemented for macOS` | 在非 macOS 上调用 `backend install` | Windows/Linux 按安装指南手动安装 |
| `micweave virtual destroy` 报“no virtual microphone recorded” | 记录文件不存在或已被清理 | 用 `pkill pw-loopback` 兜底；或重新 create |
| 虚拟麦克风里没有声音 | 应用选了错误的端点 | 应用应选 **CABLE Output / BlackHole / MicWeave Virtual Mic**；MicWeave 渲染的是 **CABLE Input / Sink** |
| 虚拟麦克风音量偏小 | 系统把该端点音量调低 | 在系统混音器里提高对应端点音量 |

## 3. 音频质量问题

| 症状 | 排查 | 处理 |
|---|---|---|
| 断续 / 爆音 | `status` 中 `underruns` 持续增长 | 增大设备缓冲；关闭其他占用 CPU 的任务；`--synthetic` 对比是否设备问题 |
| 断断续续、一秒只出一小段 | 看 `status` 的 `pipeline` 段（或点「导出诊断报告」）：先看 `pipeline.verdict` 的中文结论，再对照下表 | 见下面 §3.1 |
| `device_state = "degraded"` | 绑定设备被拔出或默认设备切换 | 重新插回设备，MicWeave 会在 2 秒探测周期后自动重建；`hotplug_events` 记录次数 |
| 远端听到自己的回声 | 本机扬声器被麦克风拾取 | 开 `--aec`；或改用 `network-to-virtual-mic` 不走扬声器 |
| AEC 开了没效果 | 参考信号用错 | AEC 现在按客户端运行：在「客户端」面板勾选该客户端的 AEC，并确认本机在采集、该客户端的声音真的外放在某个设备上（参考 = 该客户端上传的音频） |
| 音调偏高/偏低 | 采样率不匹配或漂移补偿异常 | 检查 `[session].sample_rate` 与设备是否一致；`drift_compensation` 阶段是否存在 |
| 延迟明显偏高 | 抖动缓冲过深 | 降低 `jitter_target_ms`（默认 40，自适应上界 80） |

### 3.1 断断续续：用管线诊断定位到具体一级

状态文件与界面里的 `pipeline` 段把整条管线拆成「采集 → 编码 → 发送 → 接收 → 解码 →
播放」六级，每级都有速率、耗时分布与丢弃量。点界面上的 **「导出诊断报告」**（移动端在
「导出诊断报告」按钮，桌面端在「管线诊断」面板）会生成一份 `micweave-pipeline-*.md`，
正文是结论 + 各级指标，末尾附完整 JSON。

先看 `pipeline.verdict` 那句话，再按下面的特征定位：

| `pipeline` 里的特征 | 说明 | 处理 |
|---|---|---|
| `capture.realtime_ratio ≈ 0.1`，`capture.frames_per_sec` 远小于 `expected_frames_per_sec` | 采集侧欠供：会话线程取数不足，或设备回调供数不足 | 看 `loop_stats.longest_stall_stage`：`capture-read` = 读设备阻塞；`device-probe` = 设备枚举阻塞；`status-write` = 状态写盘阻塞；空值则看 `longest_stall_ms` |
| `capture.device_dropped_samples` 持续增长 | 设备回调把数据丢了（环形缓冲满 = 没人取） | 同上，属会话线程被卡 |
| `capture.empty_reads / read_calls` 很高（0.7～0.9）但帧率正常 | **正常现象，不是问题**：会话 tick 只有 2 ms，而设备一次回调通常供 10～20 ms 音频，所以大部分 tick 读到的就是空的 | 无需处理；判定欠供请用 `realtime_ratio`（分母是**采集开启时长**）与 `frames_per_sec`，以及路由上的 `underruns`（只在连续两个帧周期凑不满一帧时才增长） |
| `capture.empty_reads / read_calls > 0.9` 且帧率不足 | 设备根本没给数据（驱动/权限/被独占） | 换设备、查系统录音权限、关闭抢占麦克风的应用 |
| `capture.open_failures > 0` | 打不开采集设备 | 失败会按 1 秒退避重试，不会再把会话线程钉死；按错误信息修设备 |
| `receive.gaps_gt_500ms > 0` / `max_gap_ms` 很大 | 传输断流（对端停了或链路丢包） | 查 Wi-Fi 与防火墙；用「通讯数据测试」量丢包 |
| `decode.conceal_ratio > 0.3` | 三成以上帧靠 FEC/PLC 补出来 | 看下面「抖动缓冲明细」定位；必要时增大 `jitter_target_ms` |
| `decode.jitter_late` 增长**且** `jitter_pending_packets` 一直是 0、`normal` 帧数停在某个值 | 播放头跑到了发送端前面（对端发包略慢于 50 帧/秒），旧实现会把之后的包全判成过期 → 整场无声 | 0.1.0 起队列为空时老包会重锚播放头（`jitter_resyncs` 增长）；若仍出现看 `capture.frames_per_sec` 是否长期低于 50 |
| 服务端界面看不到已连接的手机 | `Hello` 是单个 UDP 包，丢了服务端就没有记录 | 0.1.0 起收到任何未知地址的上行包都会补登记客户端 |
| `decode.jitter_overflows` 增长且 `jitter_pending_packets` 长期等于容量 | 队列被撑到容量上限，新包全被丢掉 | 0.1.0 起超过「目标深度 + 2 帧」就裁掉最旧的包（计入 `jitter_trimmed`）；若 `overflows` 仍增长说明连容量上限都装不下 |
| `decode.jitter_trimmed` 增长 | 队列被主动裁到目标深度（丢最旧、保最新） | 正常现象；持续高速增长说明对端发包节奏不匀，看 `receive.inter_arrival_ms` |
| `decode.jitter_resyncs` 频繁增长 | 播放头反复与队列脱节 | 增大 `jitter_target_ms`；查 Wi-Fi 丢包与突发 |
| `playback.frames_per_sec` 明显低于 50 且 `playback.underruns` 增长 | 播放侧欠载 | 提高设备缓冲（默认垫底 45 ms）；关闭抢占声卡的程序 |
| `playback.frames = 0` 且 `playback.underruns = 0`，但路由里播放设备是 `ok` | 设备开着但没有任何源往里写（空闲） | 正常状态；空闲期的回调读空不计欠载 |
| `loop_stats.slow_ticks > 0` 且 `longest_stall_ms > 200` | 会话线程被拖慢（这一级就是根因） | 报告里 `longest_stall_stage` 指出是哪一级；移动端已不再周期性枚举设备、状态写盘也已移出音频线程 |

报告里的「采集帧率」正常应等于 `1000 / frame_ms`（20 ms 帧 = 50 帧/秒）；「播放帧率」「解码
帧率」同样应接近 50 帧/秒；`send.packets_per_sec` / `receive.packets_per_sec` 在 20 ms 帧下
约为 50 包/秒。

### 3.2 实测案例：94% 的帧走 PLC（2026-12-31）

一份 173 s 的电脑端报告（手机 → 电脑，20 ms 帧）：

| 指标 | 实测 | 含义 |
|---|---|---|
| `receive.packets_per_sec` | 49.9 | 手机每秒都在发 50 个包，**采集与发送没问题** |
| `receive.max_gap_ms` / `gaps_gt_500ms` | 268 / 0 | 没有 >500 ms 的断流 |
| `receive.inter_arrival_ms` p50 / p99 | 18.6 / **197** | 包成簇到达，抖动远超 80 ms 的缓冲上限 |
| `decode.conceal_ratio` | **94%**（正常 452 / FEC 203 / PLC 7077） | 几乎全部靠补偿播出来 → 「一秒只出一小段声音」 |
| `decode.jitter_overflows` | **8168**（≈ 每次入队都溢出） | 队列被过期包占满，新包全丢 |
| `decode.jitter_missing` | 7280 | 每次取帧都判定「缺包」 |
| `playback.underruns` | 1379（8 次/秒） | 播放缓冲被饿空 |
| `loop_stats.ticks_per_sec` | 437（应 500） | 86 次慢 tick |
| `loop_stats.device_probe_ms` p50 | **201 ms**（86 次 ≈ 17.6 s） | WASAPI 枚举在音频线程上跑 |

结论：**丢在电脑端的接收/播放，不是手机采集**。过期的队首包一直占着队列（旧实现只推进播放头、
从不丢弃它们），于是每一次出队都走 PLC、每一次入队都判定溢出，整场会话再也恢复不了；
同时每 2 秒一次的设备枚举把会话线程卡住 200 ms，把播放缓冲饿空。

对应修复：抖动缓冲丢弃过期队首 + 连续 10 帧补偿后强制重对齐 + 宽限期按目标延迟放大；
设备枚举移到 `micweave-devices` 工作线程（音频线程只做名字比对）。
下一份报告应看：`decode.jitter_stale` 是否在增长（能自动清掉）、`decode.jitter_resyncs`
是否收敛、`playback.underruns` 是否归零、`send.packets_per_sec`（对端）与
`clients[].seq_jumps`（对端序号是否连续）。

### 3.3 实测案例：每 200 ms 一次约 50 ms 停顿（2026-12-31）

上一轮的修复解决了「永久 PLC」，音质已经能听清，但听感变成明显的周期性停顿。同一批两份报告：

| 指标 | 电脑端（69.1 s） | 手机端（42.2 s） |
|---|---|---|
| `decode.jitter_overflows` | **1337**（收到 2795 包，48%） | — |
| `decode.jitter_missing` | 1324 | — |
| `decode.jitter_pending_packets` | 13（容量 16 = 320 ms） | — |
| `decode.conceal_ratio` | 47.8%（正常 1445 / FEC 398 / PLC 926） | 0% |
| `playback.frames_per_sec` | **40.0**（设备需要 50） | 0 |
| `playback.underruns` | 1363（≈ 20 次/秒） | 2344（但 `frames = 0`） |
| `capture.processing_ms` p50/p95/max | — | 2.42 / 12.65 / **18.66** ms |

两条独立线索拼出同一个 200 ms 周期：

1. **溢出丢的是最新包**：容量满时 `pop_back()` 扔掉刚到的包，等于在播放头正前方挖洞，
   下一个帧周期必然 PLC。1337 次溢出 ≈ 1324 次缺包，一比一。Wi-Fi 省电把包攒成
   2–3 个一组（`inter_arrival_ms` min ≈ 0、p95 39 ms）后，每个突发就变成 20–60 ms 静音。
2. **缓冲一空播放时钟就停**：栈一空 `pop` 返回 `None`，一帧都不产出 → 播放侧只有
   40 帧/秒，声卡回调读空后把 45 ms 垫底静音插进播放流——这正是「一次约 50 ms」的停顿。

手机端另有独立的放大器：AEC 在没有远端参考时仍在跑自适应滤波，
`processing_ms` 最高 18.66 ms / 帧（一帧只有 20 ms），把采集与发包节奏挤成突发。
（0.2.2 起默认引擎换成纯 CPU 的 PFDAF：Windows release 实测 p50 0.047 / p95 0.057 ms，
且「无参考则原样透传」的逻辑保留。）

对应修复：队列超过「目标深度 + 2 帧」裁掉最旧的包（`jitter_trimmed`）；缓冲空时播放时钟
照常推进并输出补偿帧（对端静默 > 400 ms 才停表）；空闲播放设备不再计入欠载；AEC 没有
远端参考时原样透传。修复后应看：`playback.frames_per_sec ≈ 50`、`playback.underruns`
不增长、`jitter_overflows` 停止增长、`jitter_pending_packets` 稳定在 2–6 包。


## 4. 网络问题

| 现象 | 原因 | 处理 |
|---|---|---|
| 连不上对端 | `peer` 地址错误或防火墙拦截 | 确认 `47777/udp` 双向放行；`micweave routes --preset network-to-virtual-mic` 看解析结果 |
| 对端拒绝连接 | `shared_key` 不一致 | 两端使用同一密钥（≥8 字符） |
| 丢包严重 | 无线/跨网段 | `micweave netem proxy` 复现，观察 `concealed_frames`；必要时降低码率 |
| 长时间后音频卡住 | 时钟漂移累积 | 确认启用了 `drift_compensation`；重启会话 |
| `dropped_outbound` 增长 | 网络写入阻塞 | 检查链路带宽与 MTU，避免 VPN 分片 |

## 5. AEC 与性能

| 现象 | 处理 |
|---|---|
| `aec probe` 显示 `nlms` 而非 `localvqe` | 桥接库/模型未找到：用 `--model <目录>` 指定，或把 `libpylocalvqe` 放到库搜索路径（正常通话用默认引擎 `pfda-cpu`，不需要模型） |
| `aec.clients[].estimated_delay_ms` 一直是 0 / 置信度很低 | 参考里没有清晰的直达声：确认该客户端的音频在**本机某个设备上外放**（不是虚拟声卡/静音）、对端外放音量别太小；报告里 `reference_silent_ratio` 接近 100% 就是「根本没声音」 |
| `aec bench` p95 超过 16 ms | 默认引擎纯 CPU 实测 p95 ≈ 0.06 ms，超预算基本说明机器负载异常；LocalVQE 场景才需要 `--gpu` |
| `--gpu` 但后端仍是 cpu | 无 NVIDIA/CUDA 运行时，自动回退属预期行为（且仅对 LocalVQE 生效） |
| 启动即报设备忙 | 其他程序独占设备；改用共享模式或换设备 |
| `aec.enabled = true` 但 `aec.erle_db` 为 `null` | 远端参考里一直没有声音，AEC 处于透传（不消耗算力）；有参考后自动切回处理 |
| `capture.processing_ms` p95 接近 20 ms | 处理链吃掉了整帧预算：先看是不是 AEC 之外的阶段（重采样/网络），再考虑关闭 AEC |
| 回声还是听得到 | 导出「AEC 自检报告」：ERLE 曲线不随时间抬高 = 没收敛；`far_clip_ratio > 0` = 扬声器/增益削波造成的非线性失真（把对端外放音量调低）；`double_talk_ratio` 过高说明本端一直在说话，双讲期间的自适应本来就是保守的 |
| 报告里「已达占比」接近或超过 100% | 已到这份采集条件的物理上限（消到麦克风噪声底以下没有意义）。按报告末尾「建议重测条件」补齐再测，调算法不会有收益 |
| 报告判「未达标（先修采集条件）」 | `已达` < 70% 但上游不干净（削波 ≥ 0.1%、参考静音占比 ≥ 30%、相干度 < 0.5、延迟从未采信）。先按「建议重测条件」重测，不要急着改算法 |
| 报告判「未达标（需回去改结构）」 | `已达` < 70% 且上游确实干净——这时才说明是算法/结构差距（子带/漂移/非线性建模），按 ADR 0008 的路线处理 |

## 6. 日志与提交问题

- 加 `--verbose` 输出 debug 日志（stderr）。
- 提交问题时附上：`micweave devices`、`micweave virtual list`、`micweave status --json`
  与错误原文。**不要附真实录音**；如必须提供音频，请自行脱敏。
- 日志默认不含音频样本，但包含设备名与 IP，对外分享前请确认。
