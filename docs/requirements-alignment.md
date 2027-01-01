# 需求对齐（需求确认稿 · 第二版）

> 本文档**只记录用户已确认的内容**。标注体系：
> **【主线】必须**、**【附加】保留但不优先**、**【未来】保留可能性但暂不实现**、
> **【待确认】** 仍需用户拍板（见第 9 节）。
>
> 本文档不改代码、不构建、不打 tag。文中的「现状」仅为事实陈述与位置索引，用于第 8 节的不一致清单。

## 1. 目标与典型场景

### 1.1 一句话目标【主线】

让一台**不具备麦克风**的设备**拥有麦克风的能力**：手机采集，电脑处理，电脑把处理后的声音
作为**系统里的一个麦克风**交给其他应用使用。

### 1.2 典型场景【主线】

- 一台**没有麦克风的台式机** + 一台**手机**，人在手机旁边说话；
- 台式机上的会议软件 / 录音软件读到「虚拟声卡对应的录音设备」，就能听到手机那边的人声；
- 手机的上行里必然带着**台式机外放的回声**（手机同时收进了台式机扬声器的声音），必须消掉。

### 1.3 产品定位

- **主 = 写入虚拟声卡，成为系统麦克风**（产品的定义路径）。
- **附加 = 作为扬声器播放**（自己听，锦上添花）。
- **附加 = 多客户端与转发**（保留，仍可用，但不是常规用法）。

## 2. 角色与端到端链路

### 2.1 角色【主线】

| 端 | 角色 | 做什么 |
| --- | --- | --- |
| 手机 | **采集端** | 采集麦克风音频并上传（人声 + 环境噪声 + 电脑外放的回声） |
| 电脑 | **处理端 + 输出端** | 接收上行、做回声消除、把结果写进虚拟声卡（成为系统麦克风） |

### 2.2 端到端链路（按顺序）

1. **手机采集**：手机麦克风 → 上行音频（人声 + 台式机外放的回声 + 环境噪声）。
2. **上传**：经网络送到电脑。
3. **电脑解码**：还原为 PCM，得到「近端」。
4. **电脑取参考**：从**系统回环**（电脑实际放出来的声音）取参考，设备由该客户端下拉框指定
   （见第 3 节）。
5. **回声消除**：以「近端」为主信号、「系统回环」为参考。
6. **输出**：得到「人声 + 环境噪声」（只去回声，不追求降噪）。
7. **落地（三选一）**：转发给另一客户端 / 指定输入设备（写进虚拟声卡，成为系统麦克风）/
   指定输出设备（播放到扬声器）。**不允许任何组合**（见第 4 节）。

## 3. 回声消除的语义【主线】

| 项 | 已确认的定义 |
| --- | --- |
| **参考** | **系统回环**：系统声音设备的回放混音（电脑实际放出来的声音）。 |
| **参考设备的选择** | AEC 勾选**旁边**必须有**下拉框**，**每个客户端各自独立选一个**。 |
| **参考设备的候选** | **全部设备 + 系统默认**。 |
| **是否多设备/多回环** | **不支持**。一个客户端只有一个参考设备。 |
| **近端** | **手机上行**（上传并解码后的音频）。 |
| **输出** | **人声 + 环境噪声**（目标是去掉回声，不是降噪）。 |
| 时间对齐 | 由引擎自动估计，不需要用户手填（现状）。 |

### 3.1 为什么按客户端独立

不同客户端的回声路径**延迟不同**、AEC 的**步调节奏也不同**，所以参考设备按客户端独立配置、
AEC 实例也各自独立。回环的**声音内容可能相同**（多个客户端选同一台设备时），实现上可以**复用
同一路回环采流**，但**每个客户端仍是一套独立的 AEC**（各自估计延迟、各自收敛）。

## 4. 输出方式【主线：写入虚拟声卡】【附加：其余两条】

处理后的声音**只允许一个落地目标，三选一，禁止任何组合**：

| 选项 | 含义 | 归类 |
| --- | --- | --- |
| **指定输入设备** | 写进虚拟声卡 → 在系统里成为一个**录音设备（麦克风）** | 【主线】 |
| **指定输出设备** | 写到扬声器/耳机，本机听 | 【附加】 |
| **转发给另一客户端** | 经网络送给另一个已连接客户端 | 【附加】 |

**硬约束**：同一个客户端在任一时刻**只能有一条落地目标**；不允许「同时写虚拟声卡 + 再播放」
或「既转发又落地」。

### 4.1 虚拟声卡的前提

- 程序**不自行实现**虚拟声卡，也**不检测**它是否存在；
- 需要用户自装（如 VB-CABLE / BlackHole 等）；
- 程序只**如实枚举**系统里现有的输入/输出设备，让用户自己选。

## 5. 界面必须存在的元素

> 只列用户已给出的项，不新增功能。「现状」用于第 8 节核对。

| # | 元素 | 已确认的要求 | 现状（事实） |
| --- | --- | --- | --- |
| 1 | AEC 开关 | 每个客户端一个（按客户端独立） | 存在（每客户端 `client_aec_toggle`） |
| 2 | 参考设备下拉框 | 在 **AEC 开关旁边**；每客户端一个；候选 = **全部设备 + 系统默认** | **不存在**（无控件、无文案、配置里也无字段） |
| 3 | 输出目标选择 | **单选**：转发给另一客户端 / 指定输入设备 / 指定输出设备，**禁止组合** | 界面已是单选（三态 + 不转发），但**引擎/配置允许多路组合**（见 8.5） |
| 4 | 连接状态 | 能看出是否已连接 / 是否在采集 | 存在（监听中 / 已连接空闲 / 采集中 / 对端采集中） |
| 5 | 音量与电平 | **只有一个音量滑块**；电平**只显示该客户端处理后的声音**，不显示原始声音；**采集端（手机侧）显示原始电平**；滑块与电平**刷新频率要提高**，并**加过渡（平滑）**使其自然 | **无音量控件**；客户端行显示的是**原始上行电平**（见 8.7）；状态 1 Hz（见 8.8） |
| 6 | 诊断导出 | 能导出诊断报告，且**尽可能多记录信息**（用户会反复提供报告迭代） | 存在（诊断报告 + AEC 自检报告 + 参考/近端原始 PCM） |

## 6. 验收标准

### 6.1 唯一验收口径：**用户实际听感**【主线】

- **不设任何 dB 门槛**。不要求 ERLE ≥ N dB，也不用任何固定指标作为「通过」的判据。
- 判据是用户听到的结果；**不达标就继续迭代，直到用户认可**。

### 6.2 为什么不设固定 dB 门槛（原因必须写清）

1. **会浪费算力**：为了让数字好看，实现会去堆算力（加强残余抑制/延长滤波），而听感并不会变好；
2. **会掩盖真实缺陷**：**颤音、破音、断续、卡顿**这类问题在 ERLE/延迟数字里看不出来，甚至为了
   冲高数字反而被制造出来（例如过度压制把声音压破）。dB 达标 ≠ 听得好。

### 6.3 报告与迭代方式

- 报告**尽可能多记录信息**（现有诊断项只增不减：参考设备、参考/近端/输出电平与曲线、自动延迟与
  置信度、ERLE 曲线、双讲/削波、欠载/空转、样本计数、原始 PCM 等）；
- 用户会**反复提供报告**，按报告逐轮定位与改进。

### 6.4 仍然必须成立的工程底线（不是验收门限，是「不许坏」）

| 项 | 判据 |
| --- | --- |
| 参考确实接上 | 状态里参考设备名 = 该客户端下拉框所选设备；参考样本数在增长 |
| 参考为空不伪装 | 没有参考时明确显示「无参考，未处理」，不显示成正在消 |
| 换参考设备生效 | 切换后状态里的参考设备名更新（时效见 Q1） |
| 处理不拖慢链路 | tick p95 < 16 ms（20 ms 帧必须留余量） |
| 播放不超速 | 播放写出 ≈ 1 倍实时（50 帧/秒 @ 20 ms） |
| 不偷偷回传 | 未选「转发给另一客户端」时，发给该客户端的音频字节为 0 |

## 7. 不做 / 暂不做 / 未来方向

### 7.1 明确不做

- **不做多参考设备 / 多回环**；
- **不做处理结果的组合输出**（第 4 节的三选一之外一律不允许）；
- **不自行实现虚拟声卡、不检测虚拟声卡是否存在**（只如实枚举设备）；
- **不做固定 dB 门槛的验收**（见 6.2）；
- **Android 端不做 AEC**：Android 无法采集系统回环，拿不到参考。

### 7.2 降噪：**排在 AEC 之后**

- 先让 AEC 达标（用户听感认可），**再做环境降噪**；
- 降噪的用途是清掉**残余回声**（以及环境噪声），不是用来掩盖 AEC 没做好。

### 7.3 未来方向【未来：保留可能性，暂不实现】

- **反向场景**：电脑录制**自己的输入/输出设备**并推给手机 / 其他客户端，实现「**电脑没扬声器、
  手机当扬声器**」。该路径**先不做 AEC**，要等现有 AEC 与降噪完成后再启动。
- **AEC 下沉到客户端**：未来 AEC 不局限于服务端，客户端也可以指定**本机设备**做 AEC。

## 8. 当前代码与需求不一致的地方（只列事实与位置，本轮不改）

### 8.1 参考的来源不是系统回环，而是「写进某个输出设备的混音样本」

参考在 `SinkNode::flush_at` 里、写设备前从 `self.frame_buf` 取一份
（[session.rs](file:///d:/Repositories/MicWeave/crates/micweave-engine/src/session.rs#L1827-L1863)），
且只挂在「该客户端声音落地的**第一个**本机目的地」上
（[attach_reference_feeds](file:///d:/Repositories/MicWeave/crates/micweave-engine/src/session.rs#L1590)）。
近端处理在客户端上行一侧（同文件 ≈ [L1432](file:///d:/Repositories/MicWeave/crates/micweave-engine/src/session.rs#L1432)）。
→ 需求：参考来自**该客户端选定的系统回环设备**，与该客户端声音落到哪里**无关**。

### 8.2 没有「每客户端参考设备」这个可配置项

- `AecConfig` 只有 `enabled / backend / model_path / bypass / delay_ms`
  （[config.rs](file:///d:/Repositories/MicWeave/crates/micweave-core/src/config.rs#L99-L113)）；
- 按客户端的 `ClientAecSettings` 只有 `enabled / delay_ms`
  （[session.rs](file:///d:/Repositories/MicWeave/crates/micweave-engine/src/session.rs#L253)）；
- 状态里的 `reference_device`（≈ [L305](file:///d:/Repositories/MicWeave/crates/micweave-engine/src/session.rs#L305)）
  是**运行期只读观测值**（取自 sink 名/设备名），不可配置。
→ 需求：每客户端一个参考设备（含「系统默认」这一项）。

### 8.3 GUI 没有参考设备下拉框

`crates/micweave-gui/src/i18n.rs` 无「参考设备」相关文案；客户端面板只有
`client_aec_toggle`（≈ [L158](file:///d:/Repositories/MicWeave/crates/micweave-gui/src/i18n.rs#L158)）
与「去向」单选（≈ [L85](file:///d:/Repositories/MicWeave/crates/micweave-gui/src/i18n.rs#L85)）。

### 8.4 系统回环源在 Windows 上无法指定设备，且与 AEC 没有任何接线

- 回环只作为**采集路由的源**存在（`EndpointConfig::Loopback`，
  [config.rs](file:///d:/Repositories/MicWeave/crates/micweave-core/src/config.rs#L131)）；
- Windows 打开时**忽略设备参数**（`let _ = device; … open_default()`，
  [session.rs](file:///d:/Repositories/MicWeave/crates/micweave-engine/src/session.rs#L2102-L2119)）。
→ 需求：参考设备要能**按名字选**，Windows 也要能选；也没有「系统默认」这一档。

### 8.5 需要从「多选」收敛为「三选一」的地方（引擎/配置层）

- 目的地在引擎里是**多路**结构：`Dests { sinks: Vec<usize>, clients: BTreeSet<ClientId> }`
  （[session.rs](file:///d:/Repositories/MicWeave/crates/micweave-engine/src/session.rs#L1105-L1108)），
  一个客户端可以**同时**落多个本机设备 + 多个客户端；`build_routing`（≈
  [L2528](file:///d:/Repositories/MicWeave/crates/micweave-engine/src/session.rs#L2528)）
  与 `Routing`（≈ [L1110](file:///d:/Repositories/MicWeave/crates/micweave-engine/src/session.rs#L1110)）
  都按「任意多条边」建模。
- 界面**已经是单选**：`apply_destination` 先关掉该客户端全部既有边，再打开新的一条
  （[main.rs](file:///d:/Repositories/MicWeave/crates/micweave-gui/src/main.rs#L620-L631)）。
- → 需求是「禁止任何组合」，因此收敛必须做在**引擎/配置层**（校验或改数据结构），
  不能只靠界面的单选行为兜底。

### 8.6 GUI 的「去向」枚举与需求的三种选项不是一一对应

`DestChoice`（[main.rs](file:///d:/Repositories/MicWeave/crates/micweave-gui/src/main.rs#L124)）当前是
`None / Playback（当前本机输出）/ Speaker(具体设备) / Client(id)` 四态：
「Playback」与「Speaker」都属于需求的「指定输出设备」，「指定输入设备」没有独立语义，
且多出一个 `None`。→ 需要按需求的三种落地方式重新对齐（`None` 是否保留见 Q4）。

### 8.7 电平显示的是原始上行，且没有音量控制

- 客户端行显示 `client.level_db`（解码后的**原始**上行电平，
  [main.rs](file:///d:/Repositories/MicWeave/crates/micweave-gui/src/main.rs#L1005)），
  需求要求显示**处理后**的电平、不显示原始；
- 状态里没有「该客户端处理后的声音电平」这个独立字段（现有只有客户端原始上行电平、
  采集路由电平、输出设备电平）；
- 整个 GUI **没有音量控件**（无 `volume`/`gain`/「音量」相关代码与文案）。

### 8.8 电平/滑块的刷新率不够

状态文件**每秒写一次**（[session.rs](file:///d:/Repositories/MicWeave/crates/micweave-engine/src/session.rs#L2986)），
因此界面上的电平最多 1 Hz 跳动，也没有平滑过渡。→ 需求：提高刷新频率并加过渡。

### 8.9 虚拟声卡「检测」与需求相反

- GUI 会判断设备名是否像虚拟声卡（`is_virtual_device`，
  [main.rs](file:///d:/Repositories/MicWeave/crates/micweave-gui/src/main.rs#L151)），
  并标注「虚拟声卡」（`virtual_tag`）、在未检测到时给出安装提示
  （`virtual_mic_unavailable`，[main.rs](file:///d:/Repositories/MicWeave/crates/micweave-gui/src/main.rs#L818)）；
- 需求：**不检测、不提示存在性**，只如实枚举设备。

### 8.10 文档与报告文案仍是上一版语义

`docs/user-guide.md` 第 5 节、诊断报告里的「信号定义」行都写着「参考 = 本机混音之后、写进输出
设备的设备级样本」，与「参考 = 系统回环」不一致（等需求定稿后统一改）。

## 9. 还需确认的点

已答的问题（不再列）：参考设备按客户端独立、候选 = 全部设备 + 系统默认、只保留一个音量滑块、
输出三选一禁止组合、虚拟声卡不自实现不检测、不设 dB 验收门槛。

仍需要你确认：

1. **Q1 参考设备能否热切换**：运行中改下拉框是否要立即生效（不重连）？切换后 AEC 需重新收敛，
   界面上要不要一个「正在重新对齐」的提示？
2. **Q2 音量滑块的作用点**：滑块调的是「该客户端处理后的声音」这一路的增益（即落地/转发出去
   那个信号），对吧？还是调别的（例如写虚拟声卡的输出音量）？
3. **Q3「指定输入设备」的措辞**：我把它理解为「写进虚拟声卡，让它在系统里表现为一个**录音设备
   （麦克风）**」。如果你的意思不是这个，请纠正。
4. **Q4 是否保留「不输出」这一态**：三选一之外，现在还有「不转发」；要不要保留这个「什么都不做」
   的状态（用于先连上、暂不落地）？
5. **Q5「系统默认」的语义**：参考设备选「系统默认」时，是跟随当前默认播放设备（系统默认一变就
   自动跟），还是只在选中那一刻取当时的默认设备？

## 10. 实施进度（按第 8 节清单推进）

> 用户已确认第 9 节全部问题的答案：① 参考设备热切换立即生效 + 提示「正在重新对齐」；
> ② 滑块作用于该客户端处理后那一路的增益；③「指定输入设备」= 写进虚拟声卡、让系统视为麦克风；
> ④ 保留「暂不输出」；⑤「系统默认」实时跟随默认播放设备。

### P1（已完成，0.4.0）

- 8.1 参考改为**系统回环**：删掉「写进输出设备时灌一份设备级样本」的接线
  （`ReferenceFeed` / `SinkNode::ref_feeds` / `attach_reference_feeds`），改为每客户端一路
  `ReferenceSource`（`Session::tick` 第 1.5 步采集、第 2 步喂 AEC）。
- 8.2 配置与运行期都有参考设备：`AecConfig.reference_device`（新客户端默认值）、
  `ClientAecSettings.reference_device`、`SessionControl::set_client_aec_reference`；
  状态新增 `ClientAecStatus.reference_selected` / `realigning`，`reference_device` 现在是
  **实际打开的回环设备名**。
- 8.3 GUI 在 AEC 勾选框**旁边**加了「参考设备」下拉框（候选 = 系统默认 + 全部输出设备），
  换设备不再顺带改「去向」。
- 8.4 Windows 回环可以按设备名打开（`WasapiLoopbackSource::open_by_name`，WASAPI 端点按
  `PKEY_Device_FriendlyName` 匹配），并能报告实际设备名；「系统默认」在设备探活里跟随默认
  播放设备的切换。
- 行为固定：`session::reference_source_feeds_loopback_samples_frame_by_frame`（参考按帧喂、
  不足补 0）、`session::switching_the_reference_device_rebuilds_aec_and_marks_realigning`
  （热切换重建 + 重新对齐提示）、e2e `aec_runs_per_client_with_system_loopback_reference`
  （参考与「去向」无关、换设备立即生效）、e2e `idle_session_sends_no_audio_at_all`
  （AEC 在跑但出站仍为 0）。

### P2（已完成，0.4.0）

- 8.5 「组合输出」在**引擎层**变成构造不出来：`Routing.remote` 从
  `HashMap<ClientId, Dests>`（sinks 多选 + clients 多选）换成
  `HashMap<ClientId, Landing>`，`Landing = Off | Sink(usize) | Client(id)`，三选一 +
  暂不输出。`Dests`（多路）只剩**本机采集**在用（一份采集推给多个客户端仍然允许）。
- 8.5 收敛点两处：`SessionControl::set_forward` 打开客户端声音的新目标时**自动关掉**该客户端
  其余边；`build_routing` 遇到多条（旧配置 / 绕过界面的调用）只认一条，其余按 `enabled =
  false` 上报，界面与报告看到的就是引擎真实行为。「转发给自己」同样按关闭处理。
- 8.5 配置层：`Config::validate_with` 拒绝**多于一条** `network` 源路由（每多一条等于多一个
  落地目标），错误文案写明「processed audio may have exactly one landing target」。
- 8.6 GUI 的「去向」改为与需求一一对应：**暂不输出 / 指定输入设备（`sink:virtual_mic|<设备>`，
  写进虚拟声卡 → 系统麦克风）/ 指定输出设备（`sink:speaker|<设备>`，或「本机输出」即
  `playback` 路由）/ 转发给另一个客户端（`remote:N`）**。下拉框按落地方式分组；程序不检测
  哪台是虚拟声卡，只如实列出全部输出端点。
- 行为固定：`session::remote_landing_is_exclusive_in_the_routing_table`（同客户端两条边只生效
  一条、转发给自己不算目标、本机采集仍可多路）、
  `session::enabling_a_destination_closes_the_others_for_the_same_client`（`set_forward`
  收敛）、`config::two_landing_targets_for_the_network_source_are_rejected` /
  `config::one_network_route_plus_local_capture_is_allowed`、e2e
  `aec_output_follows_the_client_destination_and_never_goes_back`（打开「转发给 B」后
  playback 边被自动关掉，出站流只发给 B）。

### P3（已完成，0.4.0）

- 8.7 每客户端**只有一个音量滑块**：`SessionControl::set_client_volume` /
  `SessionHandle::set_client_volume`（线性增益，0..=4，默认 1.0），作用点是 tick 第 2 步
  **AEC 之后、落地/转发之前**那一路信号（`Graph.volumes` 随开关同步，拖动即时生效）。
- 8.7 电平分两份：`ClientStatus.level_db` = **原始上行**（解码后、进 AEC 之前，采集端与诊断
  用），新增 `ClientStatus.processed_level_db` = **处理后**（AEC + 音量）那一路；界面客户端行
  只显示后者，采集路由那一侧显示的仍是原始电平。
- 8.8 刷新率：状态**内存副本** 1 Hz → **10 Hz**（`STATUS_PUBLISH_INTERVAL`，界面/FFI 直接读
  这份），状态**文件**仍 1 s（`STATUS_FILE_INTERVAL`，外部工具用；高频写 JSON 才是真正贵的
  部分，实测 10 Hz 落盘会让并发会话互相拖慢）；速率统计改按 ≥200 ms 窗口（`RateSampler`），
  避免高频刷新把 kbit/s 抖成噪声；界面重绘 500 ms → 50 ms，并对电平做约 120 ms 的指数平滑。
- 行为固定：`session::volume_defaults_to_unity_and_is_clamped`（默认 1.0、上下限）、e2e
  `volume_scales_only_the_processed_path`（音量 0 时 `processed_level_db` 归零而 `level_db`
  仍正常；还原 1.0 后两者一致）。
- 未验证：界面上的手感（20 Hz 重绘 + 平滑）需要真机看一眼；Android 端未加音量控件（手机侧
  只显示本机采集路由的原始电平，符合「采集端显示原始电平」）。

### P4（已完成，0.4.0）

- 8.9 删掉虚拟声卡**检测与提示**：GUI 里删 `is_virtual_device`、设备名上的「虚拟声卡」标记
  （`virtual_tag`）、「未检测到虚拟声卡」提示（`virtual_mic_unavailable`）与
  「带标记的就是麦克风」提示（`virtual_device_hint`），以及只为这条提示存在的
  `refresh_platform` / `virtual_mic_available` 字段。现在只如实枚举设备，由用户按名字选
  （`docs/user-guide.md` 同步改）。
- 8.10 报告去掉**固定 dB 门槛判读**：删 `erle_band`（「≥20 dB 很强 / 12–20 良好 / …」），
  把 `aec_acceptance` 改成「按听感判定（不设 dB 门槛）」——只记事实数字（已消 dB、噪声底上限、
  占比、削波/参考静音/相干度/延迟采信）与下一步该查什么，不再出现「已达标 / 未达标 / 观察」；
  `echo_verdict` 里按 ERLE 分档的措辞同样改为「现状 + 下一步」。报告文案里「验收判据」一节删除。
- 6.3 报告**尽可能多记录**：新增「接线与电平（每个客户端）」小节（去向、音量、原始上行电平、
  处理后电平、帧数、收发速率）与「当前生效的转发边」一行；每个客户端 AEC 小节新增
  「换过参考设备 N 次」（`ClientAecStatus.realign_count`，跨重建累计）；状态里
  `network.clients[]` 新增 `volume` 与 `processed_level_db`。
- 行为固定：`session::acceptance_reports_facts_and_next_step_without_thresholds`（无「达标」
  字样、上游干净/不干净给出不同下一步）、`session::report_records_wiring_volume_and_realign_count`
  （接线/音量/原始与处理后电平/换参考次数/生效边都在正文里）、原报告用例新增「旧档位措辞
  必须彻底消失」的反向断言。
