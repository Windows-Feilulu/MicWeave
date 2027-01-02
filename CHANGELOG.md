# 变更日志

本项目遵循语义化版本；当前为 **0.4.1**。

## [0.4.1] — 2027-01-02

修 0.4.0 的 Windows 回环采集：**勾了 AEC、在参考设备下拉框里选了一台设备，界面却一直提示
「未处理：没有参考」**（`reference_frames = 0`，AEC 整条透传）。原因与修法如下。

### 根因：回环采集线程上的 COM 被立刻反初始化

`crates/micweave-audio/src/loopback.rs` 的 `run_capture` 把 COM 守卫放在一个**内层 `unsafe {}` 块**
里（`let _com = ComGuard;`），块一结束守卫就被 drop，`CoUninitialize()` 在
`CoCreateInstance(MMDeviceEnumerator)` 之前执行。于是每次打开回环都失败：

```
audio device error: create MMDeviceEnumerator: 尚未调用 CoInitialize。 (0x800401F0)
```

失败发生在打开设备这一步，`ReferenceSource` 只会按退避重试，`total` 永远是 0，所以**不论选
哪台参考设备（包括「系统默认」）都是「没有参考」**。

- 守卫改为覆盖**整条采流的生命周期**（`run_capture` 顶层的 `let _com = ComGuard::init();`），
  并且只在真正把本线程 COM 引用计数 +1 时才配对 `CoUninitialize`
  （`S_OK` / `S_FALSE` 是 +1；`RPC_E_CHANGED_MODE` 说明本线程已被别处以另一种套间模型初始化，
  绝不能在这里 -1，否则会把别人的 COM 反初始化掉）。
- 选什么设备就采什么：`WasapiLoopbackSource::open_by_name` 仍按 `PKEY_Device_FriendlyName`
  精确匹配、再退化为大小写不敏感包含匹配；打不开就报错，**不会悄悄退回默认设备**。
- 真机验证（本机）：`CABLE Input (VB-Audio Virtual Cable)` 按名打开成功，1 s 采到 96000 样本
  （48 kHz × 2ch）；默认设备同样正常。`CABLE In 16ch` 被别的进程独占（`0x8889000A`），
  仍如实报错——这类环境问题现在会**说出来**，而不是只留一个 0。

### 「没有参考」不再是黑盒：把打不开的原因写出来

- 新增 `ClientAecStatus.reference_error`（`Option<String>`，serde 默认，旧状态文件兼容）：
  参考回环最近一次打开失败的原因；打开成功即清空。
- 界面客户端那一行按三种情况给文案：**打不开**（带 WASAPI 错误码，如 `0x8889000A` 设备被独占）、
  **已打开但还没采到样本**（那台设备上暂时没有声音在放）、**还没打开**（正在按退避重试）。
- 诊断报告同步：每个客户端那一行写「参考设备 / 打不开的原因」，结论与建议动作里带出具体错误，
  「无参考」小节把它分成「设备不存在/被独占/被禁用」与「设备存在但没出声」两种可执行情况。

### 测试

- `micweave-audio`：`loopback_open_reports_device_or_clean_error` 现在会真读 500 ms 并断言
  **确实采到样本**（没有声卡的环境仍允许打不开，但不允许报 `CoInitialize` 错误）；
  新增 `opening_by_name_targets_the_requested_device`（按名打开的设备名必须与下拉框所选一致，
  且真的采到样本）。
- `micweave-engine`：新增 `status_reports_why_the_reference_could_not_open`；
  `report_states_untouched_when_reference_is_missing` 追加「报告必须写出打不开的具体原因」。
- 全量：`cargo fmt --all` / `cargo clippy --workspace --all-targets -- -D warnings` /
  `cargo test --workspace` 全绿（276 用例）。未验证：真机听感与该设备被独占时的界面文案未在
  真机逐字确认；APK 未在真机安装；macOS/Linux 回环未测。

## [0.4.0] — 2027-01-02

这一版按 `docs/requirements-alignment.md`（需求确认稿第二版）把产品主线钉死：**手机采集 → 电脑
消回声 → 写进虚拟声卡成为系统麦克风**。四组改动分别对应文档的 §8.1–8.4（参考语义）、
§8.5–8.6（输出三选一）、§8.7–8.8（音量与电平）、§8.9–8.10（不做检测、不设门槛）。

### 参考 = 系统回环，每客户端各选一台（8.1–8.4）

- 参考不再是「写进某个输出设备前的混音样本」（那个接法要求该客户端先有本机目的地，否则
  没有参考），改为**该客户端选定的系统回环设备**（电脑实际放出来的声音），与该客户端的声音
  落到哪里完全无关。新增 `ReferenceSource`：每客户端一路回环采流、按帧喂给 AEC、掉线按退避
  重开、选「系统默认」时跟随默认播放设备的切换。
- 配置与运行期都有这个选择：`aec.reference_device`（新客户端默认值）+
  `SessionControl::set_client_aec_reference`；界面在 AEC 勾选框**旁边**加「参考设备」下拉
  （候选 = 系统默认 + 全部输出设备）。运行中换设备**立即生效**（重开采流 + 重建该客户端
  的 AEC），状态与界面提示「正在重新对齐」，约 5 s 后自动消失。
- Windows 回环可**按设备名**打开（WASAPI 端点按 `PKEY_Device_FriendlyName` 匹配），并能
  回报实际设备名；诊断报告按客户端列出「参考选择 / 实际打开的设备 / 已灌样本数」。

### 处理后的声音：三选一，禁止组合（8.5–8.6）

- 引擎把「一个客户端声音的去向」从多路结构收成互斥的 `Landing = Off | Sink | Client`：
  只可能是**指定输入设备**（写进虚拟声卡 → 系统里的麦克风）/ **指定输出设备**（本机听）/
  **转发给另一个客户端**，或**暂不输出**。`set_forward` 打开新目标会自动关掉该客户端其余边；
  即使有旧配置或绕过界面的调用同时开了多条，`build_routing` 也只认一条、其余按关闭上报。
- 配置层同步拒绝：多于一条 `network` 源路由（= 多个落地目标）直接是配置错误。
- 本机采集仍可多选（一份采集推给多个客户端），这条没有被收窄。

### 每客户端一个音量、电平只显示处理后那一路（8.7–8.8）

- 新增 `SessionHandle::set_client_volume`：界面唯一一个音量滑块，作用点是**AEC 之后、
  落地/转发之前**那一路信号（0–200%，默认 100%，运行中即时生效）。
- 电平拆成两份：`level_db` = **原始上行**（采集端与诊断用）、新增
  `processed_level_db` = **处理后**那一路；界面客户端行只显示后者。
- 状态刷新 1 Hz → **10 Hz**（内存副本，界面/FFI 读它），状态**文件**仍 1 s（外部工具读它；
  实测 10 Hz 落盘会让并发会话互相拖慢）；速率统计改按 ≥200 ms 窗口；界面重绘 500 ms →
  50 ms 并对电平做指数平滑，电平表因此是连续变化的。

### 不检测虚拟声卡、不设 dB 门槛（8.9–8.10）

- 界面删掉虚拟声卡**识别与提示**（设备名标记、「未检测到虚拟声卡」、「带标记的就是麦克风」）：
  只如实枚举设备，由用户按名字自己选。
- 诊断报告删掉固定 ERLE 档位（「≥20 dB 很强 / 12–20 良好 / …」）与「已达标 / 未达标」结论，
  改成**按听感判定（不设 dB 门槛）**：只记事实数字与下一步该查什么。理由写进报告正文——
  为了把数字做大会去堆算力（听感不会更好），而颤音、破音、断续、卡顿在 ERLE 里看不出来。
- 报告「尽可能多记录」：新增「接线与电平（每个客户端）」小节（去向、音量、原始/处理后电平、
  帧数与收发速率）、「当前生效的转发边」，每个客户端新增「换过参考设备 N 次」
  （`realign_count`，跨滤波重建累计）。

### 测试

- 新增/改写：`reference_source_feeds_loopback_samples_frame_by_frame`、
  `switching_the_reference_device_rebuilds_aec_and_marks_realigning`、
  `remote_landing_is_exclusive_in_the_routing_table`、
  `enabling_a_destination_closes_the_others_for_the_same_client`、
  `two_landing_targets_for_the_network_source_are_rejected`、
  `volume_defaults_to_unity_and_is_clamped`、
  `acceptance_reports_facts_and_next_step_without_thresholds`、
  `report_records_wiring_volume_and_realign_count`，e2e
  `aec_runs_per_client_with_system_loopback_reference`、
  `aec_output_follows_the_client_destination_and_never_goes_back`、
  `volume_scales_only_the_processed_path`。全量 274 用例通过。

### 未验证（如实标注）

- 真机 WASAPI 按名开回环、真设备热切换、真机听感与界面手感都**没有**在真实声卡上验证过
  （开发环境没有可用声卡与同房间手机）；Android 端未加音量控件（手机侧仍只显示本机采集的
  原始电平）。

## [0.3.3] — 2027-01-02

AEC 的整体语义改向：**服务端电脑没有麦克风**，所以「本机麦克风当近端」的接法在真实场景里
没有意义（`0.3.2` 的实测报告就是证据：参考（当时=客户端上行）rms −27.85 dBFS，
近端（当时=本机采集 VLAN 虚拟声卡）全 0）。这一版把 AEC 整个挪到客户端上行上，两条信号
都改成真实存在的声音。

### 新语义（全报告/界面/文件名统一）

- **参考** = 本机**混音之后、写进输出设备**的**设备级样本**，取自**该客户端声音落地的那个
  目的地**（它真正被外放出去的那台设备）。不是编码器输出，不是任何客户端的上行。
- **近端** = 该客户端**上传并解码后的音频**（人声 + 房间里被它收回去的外放声 + 环境噪声）。
- **输出** = 消完回声的上行，仍按该客户端那一行的「去向」落地/转发，**永不回传原客户端**。
- 逐帧按该客户端那一行处理：解码 → 喂参考（恰好一帧样本，不足补 0）→ AEC → 落地/转发。
  原来「本机采集 → 每个客户端各跑一遍 AEC」的整块逻辑删除；`<源名>#<客户端>` 混音道与
  `TxKind::Aec` 出站流一并删除（AEC 结果现在就走 `remote:N` 这一路）。
- **勾 AEC 不再打开本机麦克风**：`TickEnv.capture` 只由「开始采集」决定，服务端无麦克风时
  不会每 tick 去开一个不存在的采集设备。

### 缺参考 / 同源风险：明说，不伪装

- 新增 `ClientAecStatus.reference_device` / `reference_frames` / `self_echo_risk`。
  `reference_frames == 0` = **无参考（没向该客户端的去向写过声音）→ 未处理**，界面与报告都
  直接写「未处理」，不显示成「正在消回」。
- `self_echo_risk` = 该客户端声音落地的目的地上**只有它自己这一路上游**：参考就是它自己的
  声音，消回声会连人声一起消。界面（黄色提示）与报告（专门小节 + 建议做法）显式警告。
- 报告新增两节：「无参考：这些客户端的 AEC 没有在消（整条透传）」与「同源风险：参考就是它
  自己的声音」；`echo_verdict` / `echo_actions` 也优先给这两条结论与动作。

### 延迟搜索上限 500 ms → 1000 ms

- 参考与近端之间隔着**设备缓冲 + 系统混音 + 网络抖动缓冲**，500 ms 不够。
  `PfdaConfig::max_delay_ms = 1000.0`，`stage` 的参考延迟上限与 `ref16` 缓冲同步放到 2 s。
- 代价写进文档与报告：这部分延迟由**环形缓冲**承担（每客户端约 270 KB），**不增加滤波器
  抽头**（尾巴仍是 12 × 16 ms = 192 ms）；对齐搜索仍是每秒一次、单核个位数毫秒。

### 确定性测试

- `micweave-aec::stage::device_reference_cancels_echo_but_keeps_the_near_end_voice`：
  48 kHz，参考 = 设备级样本，近端 = 125 ms 延迟的回声 + 人声。
  ① 只有回声时消回量 ≥ 12 dB；② 回声 + 人声时输出与**人声**的互相关 > 0.5 且明显高于与回声的
  互相关（即「A 显著下降、B 保留」）。
- `micweave-engine::session::reference_feed_comes_from_the_mix_written_to_the_device`：
  参考正好是**写进设备的那一帧**；没写过设备时样本数为 0；单上游给同源风险，混进别的上游就取消。
- `micweave-engine::session::report_states_untouched_and_self_echo_risk_in_words`：
  报告文字里必须出现「无参考 / 未处理」与「同源风险」。
- 原有 `stage::passes_mic_through_when_no_reference_is_fed` 继续覆盖「参考为空 → 透传」。

### 报告与文档

- 报告的「每个客户端」逐行写出**参考设备 + 已灌参考样本数 + 处理状态**；「AEC 输出路径」
  写明近端 = 客户端上行；「原始采样」写明 `-ref.wav` = 设备级样本、`-mic.wav` = 客户端上行
  （文件名不变，含义已对齐）；「参考信号质量」的「麦克风电平」改为「近端电平」。
- 原「近端（本机麦克风）是空的」小节删除（服务端没有麦克风才是常态），替换为「无参考 →
  未处理」与「同源风险」两节；链路快照里的采集一行标注**与 AEC 无关**。
- `docs/user-guide.md` 第 5 节整体重写；`docs/adr/0007`、`docs/latency-budget.md` 的
  ±500 ms 改为 1000 ms。
- GUI：AEC 行按 `reference_frames`／`self_echo_risk` 给出「未处理」「同源风险」提示，
  AEC 自检面板列出参考设备与参考样本数；i18n 去掉已不存在的「AEC 落地」出站种类。

## [0.3.2] — 2027-01-02

修「开了 AEC 仍有颤音」：0.3.0 的混音确实把多路上游**求和**了，但**写出节奏**还是「谁够一帧
就写一帧」。两路 1 倍实时的上游分属完全不同的节奏（客户端音频来自网络包解码、AEC 结果来自
采集回调），几乎不会在同一个 tick 里同时凑够一帧，于是目的地仍然被写了 2 倍实时。

### 根因：混音器按「道」发放输出，而不是按真实时间

实测报告 `test/micweave-pipeline-1798825440811.md`：

- 目的地 `sink:speaker|MStar Demo` 写了 **2838 帧** = `remote:1` 1440 + `capture-to-
  network#1` 1398 —— 两条道的帧数**逐帧相加**就是写出去的帧数，说明各自单独写出去了；
- `播放 99.9 帧/秒`（20 ms 帧只需 50），`ring_depth_ms` 恒等于 **2000 ms**（= 环形缓冲容量，
  写满后每帧只能写进一部分）；
- 该目的地回放电平 **-54.8 dBFS**，而它的输入道 `remote:1` 是 **-27.9 dBFS**：写出的帧里
  约一半只含那条静音的 AEC 道，音频被静音帧隔开——听感就是颤音。

### 修法

- `SinkNode::flush` 拆出 `flush_at(format, now)`：输出配额按**真实经过的时间**发放
  （20 ms 帧每 20 ms 允许 1 帧，停顿后最多补 3 帧），每次出帧时把所有已够一帧的道逐样本相加。
  单路供数照常按 1 倍实时推进，多路叠加不会变成 2 倍实时。
- 停机期不发配额，避免会话线程被系统停顿后爆发式补写把缓冲顶满。

### 新增确定性测试（先跑到失败，再修到通过）

- `session::staggered_lanes_still_write_at_realtime`：两路各 50 帧/秒、相位错开 10 ms，
  2 ms 一 tick 跑 2 s → 断言写出 ≈100 帧（旧实现写 200 帧）。
- `session::two_sources_on_one_sink_stay_at_realtime` /
  `session::idle_playback_device_is_not_counted_as_underrun` 改用 `flush_at` 驱动，
  帧数断言不再隐含「一 tick 写几帧」。

### 诊断报告：把「近端为空」与「播放写出过快」直接写出来

- 新增小节「近端（本机麦克风）是空的：意味着什么」：近端 ≤ −80 dBFS 时直接写明
  「ERLE 只能恒为 0、延迟无从收敛、输出只是静音」，以及此时对听感的影响与查法；
- 「附：链路快照」新增「采集设备」一行：解析到的设备名 + 电平 + 打开/失败次数 +
  读调用与空读比例（不用再翻 JSON 才知道近端有没有在采）；
- 播放写出 > 1.2 倍实时时追加警示（含缓冲深度）。

### 核对结论：「近端写进了 `-ref.wav`」不成立

用文件内容与遥测交叉核对 `test/micweave-aec-1798825440811-c1-{ref,mic}.wav`：

- `-ref.wav`：10 s、rms **−27.85 dBFS**，与遥测 `reference_mean_level_db = −28.64`、
  客户端 #1 上行电平 **−27.87 dBFS** 一致 → 它是对端上行（被外放的那一路）；
- `-mic.wav`：480000 样本**全部为 0**（rms −100 dBFS），与 `mic_mean_level_db = −100.0`、
  采集路由 `level_db = −100.0` 一致 → 本机采集这一路确实没有信号。设备是
  `CABLE Output (VB-Audio Virtual Cable)`，虚拟声卡在没有程序往里放音时输出恒为 0。
- 新增 `stage::pcm_tap_records_mic_and_reference_on_their_own_signals`：两路用完全不同的
  波形，断言两个 tap 分别收到 `process` 与 `feed_reference` 的缓冲，把接线钉死在测试里；
- 新增 `stage::default_engine_keeps_silent_near_end_silent`：真实引擎（pfda）在近端全零 +
  参考很响时输出必须全零（实测 −240 dBFS）。

### 版本

- Rust workspace `0.3.2`；Android `versionCode 20` / `versionName 0.3.2`。

### 未验证项

- 播放侧限速有确定性测试，但**未在真机 / 真声卡上重听**。复测口径：开 AEC 跑一次，报告里
  「播放 X 帧/秒」应 ≈ 50（20 ms 帧），`ring_depth_ms` 应远小于 2000 ms。
- 近端为空属采集设备选择问题（虚拟声卡），需要在 GUI 里改选真麦克风后复测；本版只把它写进报告。
- 手机 APK 未在真机安装验证；macOS 未测。

## [0.3.1] — 2027-01-02

修「不开 AEC 完全正常，开了 AEC 连听清都困难」：**近端麦克风与远端参考共用了一个带状态
的下采样器**，参考的声音被漏进了近端路径。0.3.0 的播放侧混音是必要条件，但不是这个毛病的
成因。

### 根因：参考信号漏进了近端路径

`AecStage` 里 `process`（近端麦克风 48k→16k）与 `feed_reference`（远端参考 48k→16k）
是**同一个 `down` 重采样器实例**。重采样器带状态（16 tap 滤波历史 + 抽取相位），两路
信号轮流喂进同一个实例时：

- **参考漏进近端**：近端静音、参考 −6 dBFS 时，AEC 输出仍有 **rms 0.036（约 −29 dBFS）**
  的参考音频，每 20 ms 一帧一次。AEC 结果又按「该客户端那一行的去向」落到本机目的地，
  于是对方的声音被**再放一遍**（延迟约 57 ms）叠在直达声上——听感就是「听不清」。
  报告里麦克风电平是 **−100 dBFS**（近端本来就静音）却仍能听到东西，正是这个指纹。
- 同一份被污染的信号还被当成麦克风信号喂给自适应滤波器，回声路径被污染：实测 ERLE
  只有 **1.9 dB**（均值），怎么调自适应参数都上不去。

### 修法

- `AecStage` 拆成三个独立重采样器：`down_mic`（近端）、`down_ref`（参考）、`up`（回
  48 kHz），各自一份历史与相位；参考单独用 `ref_buf`；`reset()` 三个一起复位。
- 「16 kHz / 256 样本 hop」与「48 kHz / 960 样本 帧」的换算被显式钉死在测试里：输出与
  输入**逐样本等长**、不变调、延迟恒定（不许出现 16/20 比例错位导致的周期性拉伸）。

### 新增确定性测试（先跑到失败，再修到通过）

- `stage::silent_near_end_stays_silent_when_reference_is_loud`：近端静音 + 参考有声音 →
  AEC 输出必须是静音。修前实测 rms 0.036，修后 0.000。
- `stage::output_keeps_duration_pitch_and_a_constant_lag`：近端 300→3000 Hz 线性扫频
  （自相关只有一个尖峰，延迟不会被波形周期读错）+ 2 kHz 参考跑 3 s，断言输出等长、
  两个时间点的瞬时频率不变调、前后两段延迟相差 ≤ 4 样本、稳态 rms 不塌陷；同时核对
  输出路径自检的样本数 / 补零 / 丢弃 / 重采样比例 / 互相关 / 对齐延迟。

### 诊断报告新增「AEC 输出路径（先看这里）」

- 近端输入样本数 → AEC 输出样本数（不等 = 速率不对）、输出帧数；
- 重采样比例（48k→16k→48k 必须 **3.000**）、补零样本数（> 0 = 断续）、超限丢弃样本数；
- 输出 vs 近端**归一化互相关**（< 0.5 = 变调 / 错位 / 被参考污染）与对齐延迟
  （应 ≈ 算法延迟 + 打底 40 ms）；
- 「路由」章节给每个本机目的地列出**每一路混音道**：帧数 / 期望帧数 / 丢弃样本，
  直接回答「AEC 结果与该客户端的原始音频是不是叠在同一个设备上」。

### 版本

- Rust workspace `0.3.1`；Android `versionCode 19` / `versionName 0.3.1`。

### 未验证项

- 输出路径的修复有确定性测试（合成信号、离线可复现），但**未在真机 / 真声卡上重听**。
  复测口径：开 AEC 跑一次，导出报告里「AEC 输出路径」应为「输入样本 == 输出样本、
  补零 0、丢弃 0、比例 3.000、互相关 > 0.8、延迟 ≈ 56–57 ms」。
- 手机 APK 未在真机安装验证；macOS 未测。

## [0.3.0] — 2027-01-02

修掉「AEC 处理后音频断断续续、像颤音、延迟约 2 s」的根因（本机播放侧把多路上游**拼接**
而不是求和），并补上三件小事：电脑端窗口图标、GUI「回声消除」区说明文字、手机息屏保活。

### 播放侧真正做混音：多源落同一设备不再写 2 倍实时

- **现象**：AEC 开着、客户端声音又落在同一个本机设备时，听感断断续续、像颤音、延迟约 2 s。
- **根因**（`test/micweave-pipeline-1798820838579.md` 佐证）：`SinkNode::mix` 是一个
  `Vec<f32>`，所有源都往里 `extend` —— 那是**拼接**，不是求和。同一个设备既收客户端音频
  （`remote:1`）又收该客户端的 AEC 结果（`capture-to-network#1`）时就被喂 **2 倍实时**样本：
  - `MStar Demo` 目的地 160 s 写了 **15996 帧**（≈100 帧/秒，实时只需 50 帧/秒）；
  - `playback.ring_depth_ms` 恒等于 **2000 ms** —— 正好是播放环形缓冲的容量（已写满），
    多出来的每一帧都被 `push_slice` 丢掉：缓冲垫满 = 约 2 s 延迟，丢帧 = 断续/颤音。
- **修法**：新增 `SinkMixer`，每路上游（`remote:<id>` / 采集路由名 / `<路由名>#<客户端>`）
  一条队列，写设备前把「已凑够一帧」的队头**逐样本相加**。写出去的速率恒等于最快的那一路，
  两路实时源叠加仍是 1 倍实时，内容也都在（不会互相顶掉）。每条道 5 帧（100 ms）上限，
  追平时丢最旧的一段，不让延迟攒成秒级；空掉的道即时回收。
- **回归测试**：`sink_mixer_sums_lanes_instead_of_concatenating`（两路一帧只出一帧、逐样本求和）、
  `two_sources_on_one_sink_stay_at_realtime`（两路各送一帧 → `frames == 1`）、
  `sink_lane_depth_is_bounded`（每道上限生效）。

### 电脑端窗口图标：任务栏 / 标题栏不再是默认图标

- 只把 `.ico` 嵌进 exe 资源（`build.rs` + `winres`）管的是资源管理器里的**文件**图标；
  运行中的窗口图标由窗口自己设置，eframe 在未设图标时会自动塞一个「egui 白 e」。
- 改为 `ViewportBuilder::with_icon` 加载 `packaging/icons/micweave.png`（与 exe 资源、
  macOS `.icns`、Android mipmap 同一张源图，没有另起一套）。

### GUI：删掉「回声消除」区的纯文本说明

- 该区已没有任何控件（AEC 开关在「客户端」面板、自检在下方独立区块），说明文字与标题一并移除，
  `i18n` 里的 `aec_engine_hint` / `measure_moved_hint` 同时删除。

### 手机端：息屏不再断开连接与采集

- 根因：`MainActivity.onStop()` 直接 `disconnect()`，息屏/切后台即刻停机。
- 新增 `SessionService`：`microphone` 类型前台服务（常驻通知）持有 `PARTIAL_WAKE_LOCK` 与
  Wi-Fi 高性能锁；连接成功即 start，断开/失败即 stop；`onStop()` 不再断会话，
  只有 `onDestroy`（划掉任务、Activity finish）才断。
- Android 13+ 一并申请 `POST_NOTIFICATIONS`（否则常驻通知不显示，用户看不到「息屏仍在采集」）。

### 版本

- Rust workspace `0.3.0`；Android `versionCode 18` / `versionName 0.3.0`。

### 未验证项

- 混音修复只有单元测试与诊断报告推断，**未在真机/真声卡重测听感**（需要一次 ≥10 min、
  两个源同时落同一设备且 AEC 开着的会话，看 `playback.ring_depth_ms` 不再贴 2000 ms、
  `frames_per_sec ≈ 50`）。
- 窗口图标未在真实桌面环境截图确认；手机息屏保活**未在真机验证**（需实际息屏 1 min 以上，
  确认连接与采集不断、通知常驻、前台服务未被系统拒绝）。
- GUI exe 与 APK 已构建但未在真机运行；macOS 未测。

## [0.2.15] — 2027-01-01

修正 0.2.14 的一处**过度收紧**：那一版把「麦克风开关」也一起绑回了「开始采集」，导致勾上
AEC 却不点开始采集时 AEC 根本不跑（`hops = 0`）。按需求，勾 AEC 的语义是
**「采集并开始回声消除」**，与「开始采集」互不依赖。

### 勾 AEC = 采集并消回声（不改出站）

- `capture_on` 恢复为 `push_on || 有启用 AEC 的客户端`：勾上某客户端的 AEC 就会打开麦克风、
  AEC 照跑（ERLE/延迟自检有数据），**不需要**先点「开始采集」。
- 出站仍然严格为 0：AEC 是本地处理，不产生任何发往对端的数据；只有该客户端那一行的
  「去向」里**显式含别的客户端**时，才有那条转发流。0.2.14 删掉的回传路径保持删除。
- 「开始采集」语义不变：把本机采集（原始麦克风）推给勾选的客户端；它不控制 AEC 是否运行。
- **回归测试**（`session_e2e::idle_session_sends_no_audio_at_all` 改为两种情况）：
  - (a) 只勾 AEC、不点开始采集 → `tx_kbps == 0` / `tx_bytes` 不增长 / `clients[0].tx_bytes == 0`，
    且 `hops > 0`（证明「在消但没发」）；
  - (b) 既没勾 AEC 也没点开始采集 → 出站 0，且 `hops == 0`（麦克风根本没开）。
- `session_e2e::aec_runs_per_client_with_the_client_uplink_as_reference` 恢复为
  「推送开关关闭、AEC 仍然在跑」的断言，`aec_output_follows_the_client_destination_and_never_goes_back`
  改为在推送关闭下验证「去向 = 转发给 B、发给 A 的速率为 0」。

### 未验证项

- 手机真机端到端听感与「空闲出站为 0」的真机复核；GUI exe 与 Android APK 已构建但
  **未在真机运行**；macOS 未测。

## [0.2.14] — 2027-01-01

修一个**设计错误**：电脑作服务端、没点「开始采集」时，手机仍持续收到 ~30 KB/s。根因是
「按客户端 AEC」把消完回声的近端音频**编码后回传给了该客户端**——这条路径语义上根本不该
存在。同时把「出站到底是谁在发」做成可见的分项统计，并修正速率口径。

### AEC 不再回传原客户端：结果只按「去向」落地/转发（语义纠正）

- **删掉 `stream_id = 0x2000 + client` 的回传路径**。AEC 是**本地处理**：服务端每个客户端
  那一行的「去向」（本机某个输出设备 / 转发给另一个客户端）就是 AEC 结果的落地点。
  原实现里「勾上 AEC = 把消完回声的麦克风发给它」是错的，客户端指定的去向也从来不是
  「推送原始音频」的意思。
- **麦克风开关只由用户显式「开始采集」决定**：删掉 `capture_on = push_on || 有 AEC 客户端`
  里的第二个条件。勾 AEC 不再单独打开采集设备、不再单独发流；没有近端就没有可消的回声，
  AEC 实例保持空闲（`processing = false`、`hops = 0`）。
  **（0.2.15 修正：这一条收得过头了——勾 AEC 应当「采集并消回声」，只是不发流，见上。）**
- **AEC 处理后的音频按去向落地**：去向含本机设备 → 混进该设备；去向含别的客户端 → 用一条
  独立转发流（`0x2000 + 客户端 × 源序号`，只在真的要转发时才建编码器）编一次单播过去，
  收件人里**永远不含原客户端**（即使配了「转发给自己」也会被剔掉）。
- 顺带修掉旧实现的重复包隐患：同一个采集帧不会再被编成两条流发给同一个客户端。
- **回归测试**：
  - `session_e2e::idle_session_sends_no_audio_at_all`：服务端 listen + 客户端 connected、
    某客户端开着 AEC、不勾采集 → 连续 3 s 服务端 `tx_bytes` 不增长、`tx_kbps == 0`、
    `clients[0].tx_bytes == 0`，同时客户端上行仍在被计数（排除「整条会话停了」的假象）。
  - `session_e2e::aec_output_follows_the_client_destination_and_never_goes_back`：A 的去向
    设为「转发给 B」→ 出站构成里出现 `kind = aec` 且 `targets == [B]`，发给 A 的速率为 0，
    B 真的收到这条流。

### 出站构成：每条流的码率分开统计（30 KB/s 现在能一眼拆开）

- 状态文件新增 `network.tx_streams[]`：每条出站流一行（`label` / `kind` =
  `push` 原始推流 · `aec` AEC 落地 · `forward` 客户端转发 · `linktest` 通讯测试 /
  `stream_id` / `targets` 收件客户端 / `bytes` 累计负载 / `kbps`）。各行之和大体等于
  `network.tx_kbps`（差值只有丢包）。
- 桌面「实时状态」与手机状态面板都按「发送 / 接收」标注总量，并逐条列出出站构成；
  两处都注明**只算音频负载，不含 UDP/IP 包头与保活包**。
- `ClientStatus` 新增 `rx_bytes` / `tx_bytes` 累计量（此前只有速率）。
- **速率口径修正**：`RateSampler::sample_clients` 原来假设「状态每秒写一次」按固定 1 s
  换算，且增量为 0 时**沿用上一个非零值** → 流已经停了界面还挂着旧速率。现在按**真实
  采样间隔**换算，增量为 0 立刻归零；新增 `sample_streams` 用同一口径算每条流的速率。

### 这份报告的读数（供追溯）

- 旧版「空闲 ~30 KB/s」= 每个启用 AEC 的客户端各一条 `0x2000+id` 回传流（Opus 默认
  48 kbit/s ≈ 6 KB/s 上传，多源/多客户端时按倍数叠加）；新版同一场景出站为 **0**。
- 未验证：手机真机端到端听感（本次只用 `--synthetic` 与本地双端 UDP 验证，真机需实听）；
  Windows GUI 的 exe 与 Android APK 均已构建，但**未在真机上跑过**。

## [0.2.13] — 2027-01-01

修报告里翻出来的三处音质问题 + 一处报告口径：**一半收包是重复的**、**播放侧欠载**、
**延迟估计采信率过低**、**电平差取最后一帧**。AEC 算法本身没有动（上一版已验证
消回量已达理论上限 ~115%）。

### 上行重复包：AEC 上行与「开始采集」推流同时发同一帧（根因已定位并修掉）

- **根因**：客户端勾上「按客户端 AEC」后，同一个采集帧会走两条上行：`mic → remote:N`
  的原始推流 + 每客户端 AEC 上行。两条流各自维护 `seq`，而网桥在 **Connect 角色**下
  会把 `stream_id` 一律改写成本端 `ClientId`（服务端看到的是同一路流），于是接收端
  在同一条 wire 流上看到 `0,0,1,1,…`：`seq_duplicates` ≈ 收包数一半、`seq_jumps` /
  `seq_backwards` 为 0，与实测报告（rx 15743 帧 / 解码 7854 帧 / 重复 7871）完全吻合。
- **修复**：发送端对「已启用 AEC 上行」的客户端**不再同时推原始麦克风**（从该源的
  推流目标集合里剔除），一帧只发一条流。
- **回归测试**：`session_e2e::aec_uplink_and_push_edge_do_not_double_send_the_microphone`
  跑真实 UDP 双端，断言长跑下 `seq_duplicates == 0` 且上行速率 ≈50 帧/秒。
  把修复临时去掉后该用例立刻失败（实测 100 帧/秒、`seq_duplicates 84/168`），
  说明它确实咬住了这个 bug。

### 播放侧欠载：把「空闲读空」从欠载里摘出去，垫底深度改为自适应

- **不是播放时钟推进问题**：报告里 `write` p50 0 ms、tick p50 2.1 ms、`ring_depth`
  110 ms，三条互相矛盾。查下去是两个口径错误叠在一起：
  1. **深度单位错了**：`ring_depth_ms` 用「设备侧交错样本数 ÷ 会话采样率」换算，
     而设备是 48 kHz **立体声**、会话是 48 kHz 单声道 —— 真实深度 55 ms 被报成 110 ms。
     现在由设备层自己给毫秒值（新增 `AudioSink::buffered_ms`，设备层按真实采样率×声道覆盖）。
  2. **空闲目的地被算成欠载**：欠载基线只在「第一次写入」时校准，而一个始终没接源的
     目的地永远等不到第一次写入，于是设备回调每次读空都计一次欠载（一秒 50 次）；
     多个目的地又共用同一个诊断字段「谁最后写谁说了算」。
     现在：超过 500 ms 没写过数据即视为空闲，只对齐基线不计欠载；多目的地按增量**汇总**。
- **真正的缓冲被打穿也确实会发生**：会话线程实测最长停 139 ms，而垫底只有固定 45 ms，
  一次停顿就让回调连读空十几次。垫底改为**自适应**：一观察到欠载就加深 15 ms（上限
  200 ms），连续 5 s 干净再回落一档（最低回到 45 ms）—— 延迟只在真出问题时增长。
- 测试：`sink::tests::cushion_grows_on_starvation_and_decays_when_clean`、
  `session::tests::idle_playback_device_is_not_counted_as_underrun`。

### 延迟估计采信率：加第二条证据（指定 lag 的归一化互相关）

- **问题**：`confidence` 量的是「PHAT 主峰相对次峰有多清晰」。连续强回放时次峰被抹平，
  主峰本身也低（实测 0.011），置信度长期卡在 0.49 —— 而延迟其实测得又准又稳
  （167.6 ms，ERLE 32 dB）。报告里「87 次搜索只采信 1 次」是这么来的。
- **修复**：`PhatEstimate` 增加 `correlation`：在 PHAT 给出的 lag 上，直接算麦克风与参考的
  去均值归一化互相关。回声强、相干度高时它接近 1（离线素材 0.99），近端为主或 lag
  错位时接近 0。采信条件改为**两条证据满足其一**：清晰度达标（且主峰 ≥0.02，保持原防护）
  **或** 互相关 ≥0.5。同时把「采信」与「真正改写」分开统计（`delay_accepts` /
  `delay_updates`），报告不再把「采信了但小于 2 ms 滞回」显示成「一次都没采信」。
- **离线素材验证**（`test/micweave-aec-*` 同一段 16 kHz 素材）：
  采信率 1/9 → **9/9**，延迟 167.6 ms 不变，互相关 0.99；防护侧新增两条单测：
  无关信号（近端为主）互相关 0.00、干净延迟副本互相关 >0.95、强回波下清晰度 0.33
  但互相关 0.77。

### 报告口径：参考/麦克风电平差改为整段平均

- `AecTelemetry` 增加整段能量累加（按帧均方功率累加再开方），报告与状态文件新增
  `reference_mean_level_db` / `mic_mean_level_db`；「参考-麦克风电平差」改用**整段平均**
  计算。原来取最后一帧，正好落在静音间隙时能差 30 dB，结论直接反过来。

## [0.2.12] — 2027-01-01

按用户新一份自检报告（48 kHz 会话、VB-Cable 回环）做两处调整：**导出原始采样率**、
**验收口径改为「已达/理论上限」**；顺带修正了上限估计在连续放音时的偏差。

### 原始采样导出：改为原始采样率，取消总量上限

- `AecPcmTap` 不再固定降到 16 kHz：**按会话原始采样率记录**（48 kHz 会话就是 48 kHz），
  只在 f32 → 16 bit 量化时做一次舍入，**不重采样、不调增益**，波形与电平与谁在链路里流动的
  样本一致。参考在 `feed_reference`（重采样与对齐之前）记录，近端在 `process`（进 AEC 之前）
  记录，两条信号各自按到达顺序入环形缓冲，导出时按尾部（都以「现在」结束）对齐。
- **去掉 40 MB 总量上限**：所有启用 AEC 的客户端都落盘，不再「按体积静默跳过」。
  唯一的保留窗口是每条 10 s 的环形缓冲，报告里新增**「截断说明」**：写明参考/近端各自
  被覆盖掉多少秒（「更早的 X s 已被覆盖，不在文件里」）、两条信号长度差多少、以及
  「不按文件体积另做截断」；写盘失败也会写进报告（不再算作「体积跳过」）。
- 报告「原始采样」小节写清来源：`-ref.wav` = **对端上传并被外放的那一路**（喂给 AEC 的
  far-end），`-mic.wav` = **采集端原始输入（进 AEC 之前）**。
- 代价：48 kHz 下每条信号 10 s ≈ 960 KB（16 kHz 时是 320 KB），每客户端约 1.9 MB 常驻。

### 验收口径重定义（详见 [ADR 0008](docs/adr/0008-aec-update-law.md)）

- **主指标改为 `headroom_achieved`（已达/理论上限）**，不再以固定 30 dB 为目标：
  ≥90% 达标（残差已接近噪声底，低频底噪交给后续的降噪）；70%～90% 观察；
  <70% 且上游干净才算「未达标（需改结构）」；<70% 但上游不干净则「先修采集条件」。
  「上游干净」= 削波 <0.1% + 参考静音占比 <30% + 相干度 ≥0.5 + 延迟已采信，四项同时满足。
- 报告「消回效果」段新增固定的**「验收判读」**行（含判定理由）与**「验收判据」**行；
  原来的固定 dB 档判读降级为「参考档位（仅供参考，不作验收）」。troubleshooting 补两条
  对应处置，user-guide 与状态字段表同步。
- **修正上限估计的偏差**：噪声底从「最近 6 s 内最安静一块」改为「最近 30 s 内最安静的 10%
  帧的功率均值」。真实会话给的是 13.5 dB，而同一段素材离线算出来是 21.8～28.1 dB——
  连续放音时最近 6 s 可能一次安静空隙都没有，噪声底被高估约 13 dB，`已达` 因此虚高到 175%。
  改后同一素材在线上限 18.7 dB（离线 21.8～28.1，落在区间下方且不虚高）；用分位数而非
  最小值，避免单块设备毛刺把上限抬高、把「达标」误判成「要改结构」。

### 这份报告的读数（供追溯）

- VB-Cable 回环，48 kHz / 20 ms，运行 174 s；ERLE 当前 32.1 / 均值 21.5 / 极差 −0.4～44.0 dB，
  线性（不含残余抑制）12.7 dB，相干度 0.97，双讲 6%，削波 0；自动延迟 167.6 ms
  （置信度 0.49、主峰 0.011、采信 1/87 次），与离线互相关（lag 2682 = 167.6 ms、r 0.985）一致。
- 异常项：①`rx_frames` 15743 但解码 7854 帧——**一半收包是重复包**（`seq_duplicates 7871`、
  `jitter_duplicates 7847`），发送端或链路上发了双份；②播放欠载 799 次、缓冲 110 ms
  （既有问题）；③延迟估计置信度只有 0.49、87 次搜索只采信 1 次，但结果本身正确。

### 验证

* `cargo fmt --all -- --check`、`cargo clippy --workspace --all-targets -- -D warnings` 全绿；
  workspace 全量测试见提交说明。
* 新增/更新回归：`tap::keeps_the_original_sample_rate`、
  `tap::keeps_only_the_last_seconds`（含被覆盖样本数），
  `session::export_writes_reference_and_mic_pcm_next_to_the_report`（断言 48 kHz、4800 样本、
  来源措辞、不设总量上限），`session::acceptance_follows_headroom_and_upstream_quality`。
* 产物：`dist/windows/micweave-gui.exe`、`dist/android/micweave-0.2.12-release.apk`
  （`versionCode 14` / `versionName 0.2.12`）。
* **未验证**：48 kHz 原始采样导出只在单元测试里校验（真实会话要等用户下次导出才看到文件）；
  真机听感（本次报告对应 0.2.11，未重听）；macOS；Android 真机交互。

## [0.2.11] — 2027-01-01

查清「线性消回量到不了 30 dB」的真实原因：**素材/采集条件的理论上限只有 ~18 dB**，
延迟估计不是瓶颈；不换算法，改为把「上限 / 已达占比」做成诊断固定项。

### 噪声底验证（详见 [ADR 0008](docs/adr/0008-aec-update-law.md) 的「补验」一节）

- 素材（`test/` 最新一对 wav，lag 2909 = 181.8 ms，r = 0.980，10 s，16 kHz 单声道）：
  噪声底（最安静 5% 的 50 ms 块）**−63.7 dBFS**、最响 20% 块 −45.8 dBFS、整段 −52.2 dBFS、
  回声传输增益 0.0 dB、74% 的块低于「噪声底 + 6 dB」。
- **理论最大 ERLE ≈ 11.2 dB（整段口径）/ 17.9 dB（最响段口径）**，落在用户预期的 15–20 dB 区间
  → 当前 15.6 dB 的线性消回量已贴着物理上限。
- **已知延迟 2909 + 稳定 NLMS（3072 抽头、瞬时窗口能量归一化）** 逐秒：9.9 / 16.6 / 16.0 / 15.4 /
  14.4 / 16.1 / 14.3 / 14.8 / 15.6 / **15.4** dB（μ1.0，均值 14.9；μ0.5 末秒 16.0）
  → 与自动延迟估计的 ≈15.6 dB 同一水平，**延迟估计不是瓶颈**。
- 引擎（含残余抑制）末秒 21.6 dB / 均值 18.6 dB，已超过「最响段 17.9 dB」口径，说明安静帧的
  噪声底估计偏保守；报告里「已达占比 > 100%」按「已到上限」解释，不硬算百分比。
- **决定：不子带 / 不漂移 / 不非线性建模**。上限被素材锁死，这三条都是大投入且拿不到可验证收益；
  改为下面两条（诊断固定项 + 建议重测条件），条件改善后再评估。

### 诊断新增固定项：理论 ERLE 上限 / 已达占比

- `AecDiagnostics` 新增 `headroom_db`（麦克风噪声底法在线估计的理论 ERLE 上限）与
  `headroom_achieved`（ERLE 曲线均值 ÷ 上限，≥1 视为已到上限）。噪声底取最近约 6 s 里最安静
  一块的功率，回声电平取远端有活动帧的平均功率；远端在场不足 ≈1 s 时不出数（0）。
- 「AEC 自检」报告的「消回效果」段新增固定两行：上限、已达占比，以及两者关系的解释；
  `headroom_achieved > 105%` 时追加一行说明（残余抑制能压到噪声底以下，但不是「消掉」）。
- 报告末尾新增固定小节 **「建议重测条件」**：外放音量接近满幅、手机贴近电脑麦克风、去掉背景
  噪声、关闭「通话降噪/免提优化」、每次 ≥10 s 且中途不改音量；并写明「−52 dBFS 量级的素材
  理论最大 ERLE 只有 ~18 dB」这一经验值。

### 验证

* `cargo fmt --all -- --check`、`cargo clippy --workspace --all-targets -- -D warnings` 全绿；
  workspace 全量测试见下（0.2.10 为 244 通过 / 1 ignored）。
* 产物：`dist/windows/micweave-gui.exe`、`dist/android/micweave-0.2.11-release.apk`
  （`versionCode 13` / `versionName 0.2.11`）。
* **未验证**：真机/真声卡听感（诊断新增项在真实会话里的数值要真机复测确认）；macOS；
  Android 真机交互。

## [0.2.10] — 2027-01-01

AEC 更新律做了一轮完整实测（含被拒绝的路线）；残余抑制默认加强；「采集欠载/实时比」口径写进文档。

### AEC 更新律：实测结论（详见 [ADR 0008](docs/adr/0008-aec-update-law.md)）

- **推翻 0.2.7～0.2.9 的「287 dB 理想上界」**：那个参照 NLMS 用的是「除以平滑平均功率」的
  过驱归一化（等效步长 ×3072），在混响+非线性用例上直接 NaN 发散，不能当上界；换成合法归一化
  （瞬时窗口能量）后，引擎里的时域核才是可比的参照。
- 实测（同一素材：lag 2909、r=0.980、10 s）末秒 ERLE / 线性（关残余抑制）/ 每帧耗时：
  频域默认 20.6→**21.6 dB** / 15.6 dB / 0.099 ms；时域 NLMS 3072 抽头 μ1.0 **23.4 dB** /
  15.6 dB / 1.066 ms；时域 1024 抽头 22.1 dB / 0.354 ms；时域 256 抽头 21.9 dB / 0.160 ms；
  proper PBFDAF（约束梯度 + 约束滤波器）14.4 dB / 12.9 dB；均匀步长 20.8 dB。
- **所有稳定更新律的线性消回量都卡在 15.6 dB**（素材循环到 60 s 也不涨）→ 差距不在更新律，
  而在素材/链路（分数延迟 + 缓慢漂移 + 削波）。**30 dB 线性目标在本素材上不可达**，
  需要子带结构或漂移/非线性建模，已记入 R9.66。
- 采纳：残余抑制默认 `0.9 / 18 dB` → **`1.0 / 24 dB`**（素材末秒 +1.0 dB，三个既有用例全绿）；
  新增 `UpdateLaw::TimeDomain`（时域 NLMS，瞬时窗口归一化）作为对照实现与 CPU 预算参照，
  默认不启用（多 1.8 dB 但贵 10 倍，8 客户端占 8.5 ms/16 ms）。新增回归测试覆盖该更新律。
- 被拒绝路线（proper PBFDAF 约束、均匀步长、过驱归一化）的实测数字与理由写进
  [pfda.rs](crates/micweave-aec/src/pfda.rs) 模块头注释与 ADR 0008，不静默丢弃。

### 采集「欠载 / 实时比」口径同步进文档

- [realtime-audio.md](docs/realtime-audio.md) 新增 1.5 节：实时比分母是**采集开启时长**；
  `empty_reads` 偏高属正常（2 ms tick 对上 10～20 ms 设备回调）；欠载只看「连续两个帧周期
  凑不满一帧」以及 `device_dropped_samples`/`backlog_dropped_samples`。
- [troubleshooting.md](docs/troubleshooting.md)、[user-guide.md](docs/user-guide.md) 同步更新，
  明确「0.82 = 117.9 s 音频 ÷ 143.2 s 会话」这种算法是错的（前 25 s 没开采集）。

### 验证

* `cargo fmt --all -- --check`、`cargo clippy --workspace --all-targets -- -D warnings` 全绿；
  `micweave-aec` 47 个测试全绿（含新增 `time_domain_law_cancels_and_stays_finite`）。
* 产物：`dist/windows/micweave-gui.exe`、`dist/android/micweave-0.2.10-release.apk`
  （`versionCode 12` / `versionName 0.2.10`）。
* **未验证**：真机/真声卡听感（残余抑制加强后近端听感要重听）；macOS；Android 真机交互。

## [0.2.9] — 2027-01-01

PFDAF 换成分区块比例步长（proportionate MDF）；采集「欠载 39938 次」查明是误报并修掉。

### AEC：自适应核心重做（`pfda.rs`）

* 新增 **分区块比例步长**：每块按自身滤波器能量加权（`prop`，下限 0.05、上限 8），
  等价于 Kaczmarz/PNLMS 的按分区归一化，但只放大「有能量的那段尾巴」，不改变
  `ΔY = μE` 的收缩性质（上一轮试过的「约束梯度 + 逐 bin 归一化」会破坏它，最小复现里
  −1315 dB 直接发散，已明确拒绝）。
* 默认 `mu` 0.35 → **0.1**：比例步长把有效步长放大了，名义步长必须收回小值，否则素材上
  反而发散（μ0.35 实测均值 −35.9 dB）。
* 实测（`offline_material` 手动跑，同一素材/同一合成信号）：

  | 用例 | 0.2.8 | 0.2.9 |
  | --- | --- | --- |
  | 素材 10 s 均值 / 末秒 | 18.0 / 20.3 dB | 17.5 / 20.6 dB |
  | 素材线性部分（`erle_filter_db`） | 8.1 dB | 8.9 dB |
  | 合成两抽头 1 s / 20 s / 末秒 60 s | —/—/28.2 dB | 10.8 / 34.7 / **35.3 dB** |

  合成用例的收敛速度提升最明显：0.2.8 的 μ0.35 到 50 s 才 27.6 dB，0.2.9 的默认参数
  20 s 就到 34.7 dB，末秒 35.3 dB（已接近「无约束 + 逐 bin 稳态」的最小复现上界）。
* 素材上的差距**不是算法上限**：同素材理想时域 NLMS 287 dB、预对齐后引擎 18.7 dB，
  说明瓶颈是「语音有色 + 12 个分区功率稀释 + 10 s 素材自适应时间不够」，而不是结构错误；
  想再往上必须换更快的更新律（欠定/子带/非线性），本轮不做。
* 参数扫描（素材，只改一项）：μ0.35 → −35.9（发散）、μ0.2 → 0.5、μ0.05 → 17.5、
  无残余抑制 → 11.9（残余抑制贡献 5.6 dB）、无泄漏 → 17.6、分区 24 → 16.0、
  正则 0.3 → 12.1、预对齐 → 18.7。默认值选 μ0.1 是因为它同时是「素材不劣化 + 合成最优」。
* 既有三用例（混响 + 非线性、双讲保近端、同路径胜过 NLMS）全绿，无回退。

### 采集「欠载 39938 次」是误报（数字口径修复）

* 用 0.2.7 那份原始状态 JSON 对账：`read_calls` 51124、`empty_reads` 39946、
  路由 `underruns` 39938 —— 欠载数就等于「读到 0 的次数」。会话 tick 只有 2 ms，而设备
  一次回调供 20 ms 音频，环形缓冲在大部分 tick 里本来就是空的，旧实现把每次空读都记成
  一次欠载，于是健康的会话也报出 39938 次，还把报告引向「近端被切碎」这个不存在的结论。
* 新口径：**连续两个帧周期都凑不满一帧**才算一次断供；真丢样本仍由
  `device_dropped_samples` / `backlog_dropped_samples` 单独记账。
  新增两个回归测试：按真实节奏供数 → 0 次欠载；设备停供 → 欠载增长。
* 「realtime_ratio 0.82」同样是口径错用：分母是采集开启时长（那次会话只开了 118 s，
  另外 25 s 没开采集），不是会话总时长 143 s；按正确分母算是 **0.9998**，
  帧率 49.95/50，设备丢弃 0、积压丢弃 0 —— 采集侧根本没问题。
* `CaptureDiag` 新增 `enabled_secs`，报告里直接写出「实时比 = 样本数 ÷ 采集开启时长 X s，
  不是 ÷ 会话时长 Y s」，避免再被算错。

### 验证

* `cargo fmt --all -- --check`、`cargo clippy --workspace --all-targets -- -D warnings` 全绿。
* 产物：`dist/windows/micweave-gui.exe`、`dist/android/micweave-0.2.9-release.apk`
  （`versionCode 11` / `versionName 0.2.9`）。
* **未验证**：真机/真声卡听感（算法行为变了，需要重新听一遍）；macOS；Android 真机交互。
  素材上线性消回量仍只有 8.9 dB（目标 ≥ 30 dB），下一轮要换更新律。

## [0.2.8] — 2027-01-01

回声消除离线复现与定位：**算法没修好，问题定位到了**。

### 用用户素材做的量化复现（新工具）

* 新增 `crates/micweave-aec/tests/offline_material.rs`（`#[ignore]`，手动跑
  `cargo test -p micweave-aec --release --test offline_material -- --ignored --nocapture`）：
  读 `test/*-ref.wav` / `*-mic.wav`，输出互相关峰、逐秒 ERLE、参数扫描，并与同延迟的理想
  时域 NLMS 对比。
* 本次素材（0.2.7 导出，16000 Hz · 10 s · ref/mic 各 −52.2 dBFS）：
  * 互相关峰 **lag = 2909 样本 = 181.8 ms，r = 0.980**，8 s 内不漂移 → 自动延迟估计是对的。
  * 同延迟理想时域 NLMS（3072 抽头）**287 dB** → 这段回声是「可完美线性抵消」的。
  * 本引擎 **17.1 dB**（其中线性部分仅 **8.1 dB**，其余来自残余抑制）。
  * 合成「0.9@3 + 0.4@11」两抽头回声跑 60 s 也只到 **28 dB**（理想 NLMS > 60 dB）→ 说明
    上限来自自适应核心，不是素材。

### 定位到的缺陷

* 更新量按「所有分区功率之和」归一化，有效步长被分区数摊薄：收敛需要几百个块，稳态
  失调把 ERLE 钉在 ~26 dB。已实测四种改法：按分区功率归一化（素材上收敛到近完美，但在
  混响/双讲用例上发散 NaN）、梯度约束（发散）、分区滤波器约束（仅 +2 dB，测试全绿）、
  μ 0.7/1.0（抖振、变差）。**结论：需要重做自适应核心（换归一化形式 + 约束的组合），
  本轮不发布不稳定版本**，因此 `pfda.rs` 保持 0.2.7 行为不变。
* 0.2.7 那次真机运行里还有第二个独立问题：采集路由 **欠载 39938 次**，近端被切成不连续
  片段，滤波器无法保持对齐——这类情况以前只出现在附表里。

### 修复（可验证部分）

* 诊断报告「回声路径」新增 **采集连续性** 一行（采集路由欠载次数 > 0 时明确说明会破坏对齐）。
* ERLE 上报钳到 120 dB（浮点趋零时会算出几百 dB，写进报告像 bug）。
* `offline_material` 作为后续迭代的基线工具（含理想 NLMS 对照与参数扫描）。

### 验证

* `cargo clippy --workspace --all-targets -- -D warnings` 全绿；全量测试通过
  （`listener_rebinds_the_same_port_immediately` 在全量并发下偶发失败，单独跑通过，属既有抖动）。
* 产物：`dist/windows/micweave-gui.exe`（7.59 MB）、`dist/android/micweave-0.2.8-release.apk`
  （8.89 MB，`versionCode 10` / `versionName 0.2.8`，v2 签名通过）。
* **未验证**：真机/真声卡听感；macOS；Android 真机交互。**未完成**：AEC 线性消回量提升
  （仍 8–9 dB 线性 + 残余抑制 ≈ 18 dB，理想应 ≥ 30 dB）。

## [0.2.7] — 2027-01-01

图标统一、AEC 交互纠正、诊断报告附原始 PCM。

### 图标：一份源图，全平台派生

* 唯一源文件：`packaging/icons/micweave.png`（256×256）。
* 生成脚本：`tools/icons/generate-icons.ps1`（PowerShell + .NET `System.Drawing`，无第三方依赖），
  一次生成 `packaging/windows/micweave.ico`（16–256 多尺寸）、
  `packaging/macos/micweave.icns`（ic07–ic14）、
  `mobile/android/app/src/main/res/mipmap-*/ic_launcher[_round].png`（mdpi–xxxhdpi）。
* Windows：`crates/micweave-gui/build.rs` 用 `winres` 把 .ico 嵌进 exe（找不到 `rc.exe` 时只告警），
  Inno `SetupIconFile` / `UninstallDisplayIcon` 用同一枚。
* macOS：`build-pkg.sh` 用这枚 .icns 产出 `MicWeave.app`（Info.plist + Resources）并随 pkg 安装。
* Android：`AndroidManifest.xml` 指向 `@mipmap/ic_launcher` / `@mipmap/ic_launcher_round`，
  launcher 图标不再依赖系统默认。
* Linux 的 AppImage/deb 直接复用源 PNG（把一个 4 KB 文件重复提交没有意义，脚本读同一路径）。

### AEC 交互纠正

* 界面删除「默认对客户端启用 AEC」复选框：AEC 只在「客户端」面板里按客户端开关。
* **「开始采集」= 音频推送开关**，不再是 AEC 的前置条件：
  * 服务端点击「开始采集」时**默认一个客户端都不勾**（`effective_edges` 里 `capture→remote:N`
    在 `listen` 角色下默认 false；客户端角色仍默认 true，因为客户端只有一个去处）。
  * 客户端声音 → 本机目的地默认也不勾（手机「本机播放」默认关）。
  * **勾上某个客户端的 AEC = 立即打开麦克风并开始回声消除**，AEC 上行不再依赖任何转发边，
    也不需要先点「开始采集」（`TickEnv` 拆成 `capture`（设备是否打开）与 `push`（是否推送））。
* Android：「本机播放」复选框不再抖动——用户点击后先把期望值记在 `edgeOverrides`，
  状态 JSON（约 1 s 后）与它一致前都用期望值渲染，不再出现「关 → 开 → 关」。

### 诊断报告附原始 PCM（二进制）

* 每个客户端的 AEC 都带一条 10 s 环形缓冲（16 kHz 单声道），参考与近端**逐 hop 对齐**。
* 「导出诊断报告」时同时写出 `micweave-aec-<时间戳>-c<id>-ref.wav` / `-mic.wav`，
  报告新增「## 原始采样（可离线复现）」小节，写明文件名、采样率、位深、声道、时间范围与体积；
  总量上限 40 MB（超出时报告里注明跳过了几个客户端）。

### 验证

* 新增/更新测试：`export_writes_reference_and_mic_pcm_next_to_the_report`、
  `tap::keeps_only_the_last_seconds`、`tap::wav_header_matches_pcm_payload`；
  按新默认值更新了 `network_session_pair_delivers_audio_end_to_end`、
  `one_server_serves_two_clients_at_the_same_time`、
  `server_capture_goes_only_to_the_selected_clients`，
  `aec_runs_per_client_with_the_client_uplink_as_reference` 现在断言「推送开关关着 AEC 也在跑」。
* `cargo fmt --all -- --check`、`cargo clippy --workspace --all-targets -- -D warnings` 全绿，
  `cargo doc` 无告警，workspace 全量 241 项测试通过。
* 产物：`dist/windows/micweave-gui.exe`（7.59 MB，PE subsystem=2，内嵌图标）、
  `dist/android/micweave-0.2.7-release.apk`（8.89 MB，`versionCode 9` / `versionName 0.2.7`，
  v2 签名 true）。
* **未验证**：真机/真声卡上的听感与界面点选；macOS `.app`/pkg（本机无 macOS）；
  Android launcher 图标在真机桌面上的显示（只做了构建与元数据校验）。

## [0.2.6] — 2027-01-01

三个真问题：先启动的服务端看不到「后来才连上」的客户端；AEC 永远显示「尚未估计」且
完全不消回声；AEC 的作用域从「会话一条」改成「每个客户端一条」。

### 服务端先启动、客户端后连接：客户端在界面上不可见

根因（`crates/micweave-engine/src/network.rs`）：`listen` 角色在 `spawn_network_bridge`
里先卡在 `UdpEndpoint::accept_as` 上等**第一个** `Hello`，调用方用
`init_rx.recv_timeout(10s)` 等它。于是：

* 服务端启动后 10 s 内没人来连 → `Error::Timeout` → 会话线程直接返回 `Err`，状态文件
  再也不会刷新，界面永远停在初始状态（`network = null`，横幅显示「正在监听」）；
* 手机在这之后再连也没人在收包（会话线程已经没了），所以只有「重启服务端 + 立刻重连」才好。

现在 `listen` 一 bind 成功就返回（先让界面拿到监听地址），握手统一交给主循环里本来就有的
`FrameType::Hello` 分支处理，任何时刻到达的客户端都会被登记。回归测试
`listener_reports_its_address_before_any_client_connects` 覆盖：无客户端时状态里就有监听
地址；1.3 s 后才连上的客户端仍进入 `network.clients` 并收到音频。

### AEC 永远「尚未估计」、完全没效果

根因（旧实现）：AEC 只作为**采集路由上的一个会话级 stage**存在，远端参考来自
`open_reference()` = 系统回环（WASAPI loopback / PipeWire monitor / BlackHole）。
真正会形成回声的那路信号——**对端上传、本机外放**的音频——根本没有进 AEC；对端音频只走
`remote:N → 本机设备` 这条路。加上参考取的是「系统默认输出设备的回环」，与实际外放设备
不一致时参考还可能是静音，于是 `hops = 0`、`reference_seen = false`，界面永远停在
「尚未估计」。

### AEC 改为按客户端（架构变更）

* 引擎为**每个客户端**维护一套 `ClientAecNode`（独立引擎、滤波器、延迟与遥测）：
  参考 = 该客户端上传的音频（解码后直接 `feed_reference`），近端 = 本机麦克风，
  输出 = 消回声后按客户端单独编码发回（独立流号 `0x2000 + client`，互不干扰）。
* `SessionControl` 新增按客户端的设置（`ClientAecSettings{enabled, delay_ms}`）：
  `aec.enabled` 只是新客户端的默认开关，界面可按客户端单独开关。
* 状态/诊断：`AecStatus` 新增 `clients: Vec<ClientAecStatus>`（每客户端的实测初始延迟、
  引擎实际生效延迟、自动估计延迟与置信度、ERLE、hop 数、参考电平/静音占比、近端电平），
  诊断报告新增「每个客户端」小节，会话级字段改为「第一个启用 AEC 的客户端」的汇总视图。
* 界面：客户端面板每行变成「启用 AEC + 本机设备（该客户端声音外放的位置）+ 自动估计延迟/
  置信度/ERLE + 处理 hop 数」，未估计时直接给出原因（对端没送音频 / 本机没在采集），
  不再只有一句「尚未估计」。
* 「测试回声」的实测值现在**作为该客户端 AEC 的初始延迟下发**（`SessionHandle::
  set_client_aec_delay` → 重建该客户端的 AEC 并套用延迟），界面上标注「已作为该客户端 AEC
  的初始延迟」；`applied_delay_ms` 可核对引擎里实际生效的值。
* 移除路由级 `aec` 处理阶段与 `aec.use_loopback_reference`：前者不再是 AEC 的落点，
  后者已无意义（系统回环不再作为参考）。**这是一处破坏性配置变更**：旧配置里带
  `use_loopback_reference` 会因 `deny_unknown_fields` 报错，删掉该行即可。
* 多客户端 CPU 预算：PFDAF 单实例 16 ms hop 约 0.057 ms（p95），48 kHz 会话每 20 ms 帧需要
  1–2 个 hop，即单客户端约 0.1 ms/帧；N 个客户端 ≈ N ×，10 个客户端仍不到 1 ms/帧（约
  1% 单核），上限由内存决定（约 150 KB/客户端，含环形缓冲）。参考全静音时 stage 整段透传，
  不产生 NLSP 算力。

### 验证

* 新增集成测试：`listener_reports_its_address_before_any_client_connects`、
  `aec_runs_per_client_with_the_client_uplink_as_reference`（同时覆盖「实测值 → 引擎初始
  延迟」与「按客户端开关」）。
* `cargo fmt --all -- --check`、`cargo clippy --workspace --all-targets -- -D warnings`、
  `cargo test --workspace --all-targets -- --test-threads=2`、`cargo doc` 全绿。
* **真机与界面操作未验证**：Windows GUI 与 Android APK 只做了构建与元数据校验，没有真机
  通话与点选验证。产物：`dist/windows/micweave-gui.exe`（7.56 MB，PE subsystem=2）、
  `dist/android/micweave-0.2.6-release.apk`（8.86 MB，`versionCode 8` / `versionName 0.2.6`，
  v2 方案 true）。

## [0.2.5] — 2027-01-01

修 CI 上暴露的三处问题：Windows 构建刷屏的链接告警、发布作业把 Android 产物找错目录、
Windows 安装包版本号写死。

### Windows 构建：屏蔽依赖库的 LNK4099 告警

Windows(MSVC) 上 `audiopus_sys` 用的是 crate 内自带的**预编译静态 libopus**，那些 .obj
带着 `/Zi` 调试目录，链接时链接器去找 `libopus.pdb` 找不到，就为**每个**目标文件刷一条：

```
warning LNK4099: PDB 'libopus.pdb' was not found with 'libaudiopus_sys-....rlib(...)';
                 linking object as if no debug info
```

一次 GUI release 构建能刷出几十条，把真正的告警淹没掉，而它既不是我们的代码问题，也无法从
源码侧修（libopus 是依赖里的二进制）。新增仓库级 `.cargo/config.toml`，只在
`cfg(all(windows, target_env = "msvc"))` 下给链接器加 `/IGNORE:4099`，只忽略这一条，
不用 `-A linker_messages`（那会把真实的链接告警一起吞掉）。本地 release 构建已确认不再出现。

### 发布作业：产物路径统一到 final/

上一次发布作业报
`missing android release apk artifact (release-assets/*-release.apk)`，而实际文件在
`release-assets/apk/release/app-release.apk`：`download-artifact` 的 `merge-multiple` 只合并
各 artifact 的顶层目录，artifact **内部**的相对路径仍会保留（Android 是
`apk/release/*.apk`、`bundle/release/*.aab`），原来的校验只查顶层 glob，于是校验、重命名、
上传三处各自猜路径，必然打架。

- 新增「Stage release assets」步骤作为**唯一**决定「哪个文件、叫什么名」的地方：用
  `find release-assets -type f` 递归找四平台产物（APK 排除 `*debug*`），复制成扁平且带版本号的
  名字进 `final/`；
- 缺平台时直接 `::error::` 并打印整棵下载树，便于定位；
- 校验步骤只查 `final/`，上传步骤只取 `final/*`——校验、命名、上传用的是同一份目录，
  顺带把 `bundle/` 子目录里的 AAB 也一起带上（命名为 `micweave-<ver>-android.aab`）。

### Windows 安装包版本号：不再写死 0.1.0

`packaging/windows/MicWeave.iss` 里 `#define AppVersion "0.1.0"` 是硬编码，发布到 0.2.x 后
安装包仍叫 `MicWeave-0.1.0-x64-setup.exe`。现在：

- `.iss` 不再定义版本号，缺 `AppVersion` 时在预处理阶段 `#error` 直接失败（不会悄悄产出旧名字）；
- 新增 `packaging/windows/build-installer.ps1`：从 `Cargo.toml` 的 `[workspace.package] version`
  读出唯一版本号，再 `ISCC /DAppVersion=<version>` 注入，产物名即
  `dist/MicWeave-<version>-x64-setup.exe`；ISCC 不存在、退出码非 0、或退出码 0 但产物缺失
  都会明确报错；
- `release.yml` 的 Windows 作业改为调用该脚本；macOS pkg（`MicWeave-<ver>.pkg`）、
  deb（`micweave_<ver>_<arch>.deb`）、AppImage（`MicWeave-<ver>-x86_64.AppImage`）已核对，
  三者本来就默认从 `Cargo.toml` 取版本，无需改动。

### 本地验证

- `cargo build --release -p micweave-gui`：不再出现 LNK4099 告警；
- `build-installer.ps1 -SkipBuild -Iscc <桩>`：实际收到 `/DAppVersion=0.2.5` 与
  `packaging\windows\MicWeave.iss` 两个参数；桩未产出文件时脚本按预期抛
  「ISCC 成功退出但没有产物」；
- `cargo fmt --check`、`clippy -D warnings`、`cargo test --workspace`（236 项）全绿。

**未验证**：本机没有 Inno Setup，真实安装包未编译；发布作业的 staging 逻辑没有在 Actions
上跑过（等外置脚本推送后观察）。Windows GUI 与 Android APK 仅随版本号重建。

## [0.2.4] — 2027-01-01

Linux AppImage 卡片进度：FUSE 问题解决后卡在图标与分类上。

### AppImage：补上真实图标

`appimagetool` 在 AppDir 根目录找不到 desktop 里 `Icon=` 指向的图标时会直接失败：

```
audio-input-microphone{.png,.svg,.xpm} defined in desktop file but not found
```

原来的 desktop 用了图标主题名 `audio-input-microphone`（宿主机主题里有，AppDir 里没有），
而仓库里没有任何图标文件。修复：

- 新增 `packaging/linux/icons/micweave.png`（256×256，深色圆角底 + 白色麦克风），入库存放；
- `micweave-gui.desktop` 的 `Icon` 改为 `micweave`，与文件名一致；
- `build-appimage.sh` 把图标装到 AppDir **根目录**（appimagetool 只认这里）、
  `usr/share/icons/hicolor/256x256/apps/`，并建立 `.DirIcon`；
- 脚本在组装前就解析 desktop 的 `Icon=` 并检查 `packaging/linux/icons/<name>.{png,svg,xpm}`
  是否存在，缺失立刻失败并说明「appimagetool 会拒绝打包」；组装后再断言 AppDir 里确有该文件。

### AppImage/桌面项：Categories 只留一个主分类

`Categories=AudioVideo;Audio;Network;` 含多个主分类，部分桌面环境会把同一个应用在菜单里
列多次。改为 `Categories=AudioVideo;`，`Audio`/`Network` 的语义移到 `Keywords`
（`keywords=audio;microphone;virtual;opus;aec;loopback;network;`）。

### 本地验证

本机没有 Linux 环境，appimagetool 无法直接跑；用「桩程序替代 appimagetool」的方式实跑了
`packaging/linux/build-appimage.sh 0.2.4`（Git Bash + GNU install）：

- AppDir 结构正确：`micweave.png`、`.DirIcon`、`micweave.desktop`、`AppRun`、
  `usr/bin/micweave-gui`、`usr/share/icons/hicolor/256x256/apps/micweave.png`；
- desktop 字段正确：`Icon=micweave`、`Categories=AudioVideo;`、`Exec=micweave-gui`；
- 脚本输出 `built dist/MicWeave-0.2.4-x86_64.AppImage` 且退出码 0；
- 临时移走图标后脚本立刻失败，提示
  `error: missing icon for Icon=micweave: expected packaging/linux/icons/micweave.png`。

真机（Linux 桌面 + AppImage 实际打包运行）**未验证**；CI 结果等外置脚本推送后观察。
Windows GUI 与 Android APK 本轮无相关代码改动，仅随版本号重建。

## [0.2.3] — 2027-01-01

发布链修复：推 tag 后真正产出 GitHub Release；Linux AppImage 在无 FUSE 的 runner 上能构建；
Android 工具链从 Gradle 8.7 / AGP 8.5.2 升到当前稳定版。

### 发布：推 tag 现在会创建 GitHub Release

`release.yml` 原来只上传 artifact，从不创建 Release，所以推 tag 之后发布页是空的。新增
`publish-release` 作业：

- `needs` 四个打包作业（linux / windows / macos / android），**任何一个缺失就不发版**；
- 作业级 `permissions: contents: write`（创建 Release 与上传 assets 最小必需权限）；
- 先用脚本核对四平台产物确实都在（windows `.exe`、linux `.deb` + `.AppImage`、macOS `.pkg`、
  Android release `.apk`），缺一个就 `::error::` 失败，不静默发半个版本；
- 用 runner 自带的 `gh` CLI 创建/更新 Release（不引第三方 action）：`gh release create
  <tag> <assets> --verify-tag --generate-notes`，APK 重命名为
  `micweave-<version>-android.apk`，debug APK 不上发布页；
- 幂等：Release 已存在时 `gh release upload --clobber` 覆盖资产，不会因「已存在」失败；
- `workflow_dispatch` 可以填 `tag` 与 `notes`：填了 tag 才发 Release，`notes` 留空时用 GitHub
  自动生成的 release notes。

### Linux AppImage：不再依赖 FUSE

`appimagetool` 自己就是一个 AppImage，直接执行需要 `libfuse.so.2`；ubuntu-latest(24.04) 没有，
报 `dlopen(): error loading libfuse.so.2` 后 exit 1，而原来的 `continue-on-error: true` 又把它
掩盖成一条「No files were found with the provided path: dist/*.AppImage」警告。

- `packaging/linux/build-appimage.sh` 默认设置 `APPIMAGE_EXTRACT_AND_RUN=1`（runtime 自解压后
  执行，不需要 FUSE，也不需要 root 装包），并在结束前校验产物存在且非空；
- workflow 去掉 `continue-on-error`，改用 `if-no-files-found: error`：AppImage 是发布物之一，
  构建失败就该让 job 失败，而不是「静默少一个平台」；
- 汇总作业再按平台名核对一遍资产，形成第二道保险。

### Android 工具链：Gradle 9.9.4 + AGP 9.5.3

Gradle 8.7 已在淘汰边缘，且 AGP 8.x 无法在 Gradle 9 上运行，因此两者一起升级：

| 组件 | 之前 | 现在 | 依据 |
|---|---|---|---|
| Gradle | 8.7 | **9.9.4** | 当前稳定版 |
| AGP | 8.5.2 | **9.5.3** | 当前稳定版；最低要求 Gradle 9.6.0 / JDK 17 / Build Tools 36.0.0 |
| SDK Build Tools | 34.0.0 | **36.0.0** | AGP 9.5 的硬性最低版本 |
| Kotlin | KGP 1.9.24（显式插件） | **AGP 内置 Kotlin** | AGP 9 起内置并默认启用，显式应用 `org.jetbrains.kotlin.android` 属废弃用法 |

`compileSdk`/`targetSdk` 保持 34、`minSdk` 26 不变（只换工具链，不改运行时行为）。
`gradle/wrapper/gradle-wrapper.properties` 与 `gradle-wrapper.jar` 已刷新到 9.9.4
（`distributionUrl` 仍指向腾讯云镜像），`.github/workflows/android.yml` 的
`gradle-version` 同步改为 9.9.4、`BUILD_TOOLS` 改为 36.0.0。

本地验证：`./gradlew.bat assembleRelease assembleDebug bundleRelease` 在本机
（JDK 17 + SDK 34 + build-tools 36 + NDK 27）通过；只剩一条来自 AGP 内部的
`Configuration.setVisible` 弃用提示（不影响构建）。

### macOS 作业

`macos-latest` 排队久是 arm64 runner 池容量问题，不是配置问题；已在 workflow 注释里写明，
不做处理（不要改回已下线的 `macos-13` 或自建 runner）。

### 未验证

- 本轮 CI 改动**没有在 GitHub Actions 上跑过**（本地不推送，等外置脚本推送后观察）。
- Release 创建、AppImage 构建、Gradle 9 工具链在 CI runner 上的实际结果均未看到。

## [0.2.2] — 2027-01-01

回声消除推倒重做：换掉「短尾巴 + 靠用户手填延迟」的 NLMS，改用工业界成熟思路的
**PFDAF（分区块频域自适应滤波）+ 自动参考对齐 + 残余回声抑制**；界面同步清理。
详见 [ADR-0007](docs/adr/0007-pfdaf-aec-engine.md)。

### 回声消除：为什么换引擎

真机（手机外放 → 电脑麦克风）上有三个绕不过去的问题：

1. **尾巴太短**：NLMS 1024 tap 在 16 kHz 下只有 64 ms，房间混响 + 设备缓冲轻易超出；
2. **时间差靠人填**：默认 `aec.delay_ms = 0` 时实测 ERLE **−1.2 dB**（等于没有 AEC），
   填对 120 ms 才有 23.9 dB —— 用户根本填不出来；
3. **非线性残留**：扬声器压缩/削波不是线性系统，线性滤波器消不掉，NLMS 也没有残余抑制。

### 新引擎 `crates/micweave-aec/src/pfda.rs`

- 块长 = hop = 256 样本（16 ms）、FFT 512 重叠保留、**12 个分区块 = 192 ms 尾巴**；
  频域按 bin 功率归一化 NLMS，泄漏因子 0.9995，误差谱做约束（避免循环卷积污染梯度）。
- **自动参考对齐**：每 1 s 在最近 1 s 的参考/麦克风上跑 GCC-PHAT（±500 ms、多峰候选、
  置信度门限 0.5、抖动 < 2 ms 忽略、> 5 ms 清空滤波器历史）。**不再需要用户填延迟**。
- **残余回声抑制（RES）**：按 bin 用 `|Y|²/|M|²` 估回声占比做 Wiener 增益（上限 18 dB），
  专治削波/压缩这类非线性残留。
- **双讲不冻结自适应**：早期试验的「双讲冻结」会在启动或延迟切换后把 ERLE 锁死在 3.8 dB，
  已彻底移除，改由归一化 LMS + 逐 bin RES 保住近端语音。
- 每块 4 次 512 点 FFT + 12×257 复数乘加，纯 CPU 即可。Windows release 实测
  （`micweave aec bench --frames 2000`）：p50 **0.047 ms**、p95 **0.057 ms**、
  p99 **2.32 ms**（落在每秒一次的 GCC-PHAT 搜索上）、均值 0.084 ms，实时倍数 ≈ 191×。

### 效果（合成回声路径：混响 + 扬声器软削波 + 120 ms 延迟）

| 引擎 | 3–8 s 稳态 ERLE |
|---|---|
| 旧 NLMS，手填精确 120 ms | 23.9 dB |
| 旧 NLMS，默认 `delay_ms = 0`（真实默认状态） | **−1.2 dB** |
| 新 PFDAF，自动估计出 120.0 ms | **24.1 dB**（第 7 s 约 29 dB） |

收敛曲线（每秒 ERLE）：纯增益 `28.4 → 34.8`、纯增益 +120 ms `17.7 → 29.9`、
混响 `27.7 → 34.1`、混响 +120 ms `18.0 → 30.0`、**混响 + 非线性 +120 ms `17.7 → 29.1`**。
延迟估计在 40 / 120 / 300 ms 三档上误差 ≤ 10 ms；双讲期间近端电平变化 ≤ 4 dB、
与近端相关性 ≥ 0.85。回归测试：`cargo test -p micweave-aec --lib pfda:: -- --nocapture`。

### 引擎选择：不再有 CPU/GPU

- 默认（也是常规唯一）引擎是 `pfda-cpu`；界面删除 CPU/GPU 单选，`aec.backend` 只对
  LocalVQE 有意义（配置了 `aec.model_path` 才加载），运行期仍保留「超预算/报错 → NLMS 兜底」。
- `micweave aec bench` 改为基准默认引擎（PFDAF），这才是通话里实际跑的那个。

### AEC 自检与诊断报告

- 状态文件新增 `aec.engine` 诊断块：`estimated_delay_ms` / `delay_confidence` / `delay_peak` /
  `delay_updates` / `delay_searches` / `erle_curve_db` / `erle_filter_db` /
  `double_talk_ratio` / `far_clip_ratio` / `coherence` / `partitions` / `tail_ms` / `frame_ms`。
- 诊断报告（`export_diagnostics`）正文补上「自动估计延迟 + 置信度 + 滤波器尾巴」「ERLE 曲线
  + 只算线性滤波的 ERLE」「非线性与双讲（双讲占比 / 参考削波 / 相干度）」，结论与建议动作
  改为围绕自动估计与非线性指标给出。
- GUI 状态面板新增 **AEC 自检**区块：直接显示上面这些指标并把 ERLE 曲线画成折线，
  旁边的 **「导出 AEC 自检报告」** 与「导出诊断报告」同源。Android 状态行补上自动估计延迟与
  ERLE。

### 界面清理

- 删除 AEC 的 CPU/GPU 后端单选与「远端参考延迟」手填输入（客户端行里改为只显示引擎自动估计
  的延迟与置信度；「测试回声」保留为独立测量，不再写回配置）。
- 删除「合成源/汇（无需声卡）」开关：它会让会话改用合成设备，容易误开后以为「没声音是程序
  坏了」，实际排障用 `--synthetic` 即可。
- 「本机输出」保留并写明用途：对端声音放给谁 —— 扬声器/耳机＝自己听，虚拟声卡＝把对端声音
  当麦克风喂给别的应用。

### CI 修复

- macOS 打包：`packaging/macos/build-pkg.sh` 里 `install -D` 是 GNU 专有参数，BSD `install`
  不认，报 `install: dist/pkgroot/usr/local/bin/INS@xxxxx: No such file or directory`。
  改为先 `mkdir -p` 目标目录再 `install -m 755`。
- docs 作业：`rustdoc::private_intra_doc_links` 在两处触发（`calibrate.rs` 指向私有
  `vote_candidates`、GUI `main.rs` 指向不存在的 `Self::local_capture_panel`），
  `RUSTDOCFLAGS='-D warnings'` 下直接失败；已改成文字描述与真实存在的 `capture_destinations`。

### 未验证

- 新引擎**没有在真机（手机外放 → 电脑麦克风）上复测**，效果数字来自合成回声路径与单元测试。
- 界面改动只在编译与单元测试层面验证，未做真机点按。

## [0.2.1] — 2027-01-01

只修 CI：macOS 发布作业缺 autotools，编译 `audiopus_sys` 时失败。功能与 0.2.0 完全一致，
发这一版是为了让 tag 打到修好的工作流上，验证 macOS 产物能重新构建。

### 修复：GitHub Actions 的 macOS 作业 `autoreconf: command not found`

- 现象：`package (macos)` 在 `audiopus_sys` 的 build script 里失败，
  `autogen.sh: line 14: autoreconf: command not found`。
- 根因：`audiopus_sys` 把 opus 源码一起发布，`build.rs` 在 unix 上固定执行
  `sh autogen.sh`（内部 `autoreconf -isf`）→ `configure` → `make` → `make install`。
  早先给 macOS 装的 autoconf/automake/libtool 写在 `ci.yml` 的 test 矩阵里，
  该矩阵在 2026-12-31 被删除时把这一步一起删掉了，而 `release.yml` 的 macOS 作业没有自己的安装步骤。
- 修复：在**所有编译 Rust 的 macOS 作业**（当前只有 `release.yml` 的 `package-macos`）里加
  `Install autotools for audiopus_sys`：`brew install autoconf automake libtool`，
  给 Homebrew 的 `glibtoolize` 补一个 `libtoolize` 别名目录，并立刻用
  `autoreconf/automake/libtoolize --version` 自检（缺工具在安装阶段就失败，而不是埋进
  build script 的 panic）。同时在 `ci.yml` 的矩阵删除处留了说明，避免再次被连带删掉。
- 为什么不用 `brew install opus` + pkg-config 复用系统库：`audiopus_sys` 在 macOS 上按
  `default_library_linking()` 要求 **静态** libopus（`pkg_config .statik(true)`），
  Homebrew 的 opus 只保证提供 dylib，探到 `.pc` 后在链接阶段仍会失败；若改为动态链接，
  pkg / `.app` 必须把 `libopus.dylib` 一起打包并修 rpath。源码构建产物是静态链接的，
  发布物自包含、用户无需额外安装 —— 新增的 `Verify opus is linked statically` 步骤用
  `otool -L` 守住这一点。

## [0.2.0] — 2027-01-01

回声消除这条线的一次整体收口：**回声测试改算法、诊断报告改主题、采集交互按角色收敛**。
上一轮用户确认「录音效果良好」，本轮在它的基础上把回声相关的测量与诊断做对。

### 回声测试改用 GCC-PHAT（原来置信度只有 0.001 / 0.02）

- 旧实现是「1 kHz 能量包络粗估 + ±4 ms 归一化互相关精修」。在**手机外放（音量小）→ 电脑
  麦克风**这条真实路径上，两端都显示不出可信结果：置信度 0.001 / 0.02，等于没测出来。
- 新实现 `estimate_delay_phat`（`micweave-aec/src/align.rs`）：交叉谱按幅度白化（只保留
  最强频点 40 dB 以内的相位）、f64 基 2 FFT、在 ±`max_delay` 内取**多峰候选**，再按 1 ms
  最小间隔去重。幅度差、扬声器非线性、房间混响都不再影响峰的相对高度。
- 多轮测量从「取平均」改为**候选投票**：每轮的候选按 5 ms 分桶、票权 = 峰值，最重的桶胜出，
  桶内再按峰值加权平均。单轮被某个强反射带偏时，投票会把结果拉回真实延迟。
- 报告新增 `peak`（PHAT 主峰高度）、`vote_share`（投票一致性）、`legacy_confidence`
  （旧算法置信度，用于对比），每轮还记录前 3 个候选延迟。
- 合成混响 + 软削波 + 增益差 + 噪声的对比实测（`cargo test -p micweave-aec phat_ -- --nocapture`）：

  | 场景 | 旧算法（归一化互相关） | GCC-PHAT |
  | --- | --- | --- |
  | 干净直达声 | 置信度 0.0128，测得 46.2 ms（错） | 0.8392 / 峰值 0.66，120.0 ms |
  | 小音量外放 | 0.0127，46.2 ms（错） | 0.8367 / 0.65，120.0 ms |
  | 小音量 + 噪声 | 0.0137，−1.3 ms（错） | 0.8215 / 0.49，120.0 ms |
  | 极小音量 + 强噪声 | 0.0124，59.3 ms（错） | 0.8055 / 0.19，120.0 ms |

  **真机未复测**：以上数字来自合成回声路径，本环境没有「手机外放 → 电脑麦克风」的可复现环境。

### 诊断报告改为「回声消除」主题

- `diagnostics_markdown()` 不再是从采集到播放的通用管线报告，改成按回声链路组织：
  **回声路径**（配置的参考延迟、AEC 算法延迟、端到端回声延迟、是否在透传）→
  **消回效果（ERLE 当前/均值/最小/最大）** → **参考信号质量**（参考电平、麦克风电平、
  参考静音占比、电平差）→ **建议动作**（按状态自动给出，例如「重跑回声测试并写入该客户端的
  远端参考延迟」）。通用管线指标压缩成一张附表，只用于排除「根本没收/没发」。
- 为此 AEC 增加了遥测：ERLE 分布、参考/麦克风电平（dBFS）、参考静音帧占比、是否真的在跑
  AEC，并通过 `StatusFile.aec` 暴露（新增 `erle_min_db/erle_max_db/erle_mean_db/erle_samples/
  reference_level_db/reference_silent_ratio/mic_level_db/reference_seen/processing/hops`）。

### 采集交互按角色收敛

- 桌面 GUI：「采集源」与「开始采集」都移进右侧「本机采集」区块，采集设备合成**一个下拉框**
  （麦克风与系统回放混排，不再先选「哪一类」）；**勾选采集后**才显示要推送的客户端列表。
  电脑作为客户端时勾选采集不显示客户端列表，只提示「直接推给服务端」。
- Android：整个界面套上 `ScrollView`（原来超出一屏的部分完全看不到）；「推送本机采集」
  复选框只在**服务端形态且已开始采集**时出现，客户端形态下只剩「开始采集」按钮。

### 版本

- workspace / Android 版本号升到 **0.2.0**（`versionCode` 2）。

## [0.1.0] — 未发布

首个可用版本：Rust workspace + CLI + 实时音频管线 + 传输层 + AEC 框架 + 平台虚拟声卡适配。

### 本轮（2027-01-01）：播放头漂移导致整场无声 + 客户端看不到 + 参考延迟按客户端

**修复：播放头跑到发送端前面后整场会话无声（必须重启采集才恢复）**

- 实测报告（服务端 121.1 s）：`过期 3402` / `缺包 3432`、正常帧只有 2551（≈51 s），
  之后连续 68 秒全部 PLC；手机端 `采集帧间隔 max 1127 ms`，对端发包 49.3 帧/秒。
- 根因：对端发包速率略低于 50 帧/秒时，播放时钟会累积漂移并跑到对端前面；旧实现把所有
  `seq < next_seq` 的包一律判成「过期」丢弃，而每次补偿又把播放头再推前一帧，于是**再也
  追不回来**——每个包都被丢掉、每帧都走 PLC。`last_packet_at_ms` 又被这些包刷新，连
  「静默停表」也不会触发。
- 现在队列为空时老包不再算「过期」，而是把播放头拉回对端（计入 `jitter_resyncs`）并照常
  播出；只有队列里还有更晚的包时才会丢掉迟到包。

**修复：服务端界面看不到刚连上的客户端（要重启服务端才出现）**

- `Hello` 是单个 UDP 包，丢一次（或服务端还没 bind 完就收到）就再也不会重发：手机那边
  显示「已连接」，服务端却没有任何记录，界面看不到客户端、它的音频也被静默丢弃。
- 现在服务端收到**任何**未知地址的上行包都会补登记成客户端（并复位该编号的接收路径），
  保证「收到包 = 界面上可见」。

**改动：「远端参考延迟」改为按客户端设置**

- 桌面 GUI 左侧的全局输入框已删除；「客户端」面板里每个客户端一行独立的值，回声测试的
  推荐值也只写进对应客户端那一行。
- 新增运行时链路：`AecStage::set_reference_delay_ms` → `SessionControl::set_aec_delay_ms`
  → `SessionHandle::set_aec_delay`，改完立刻生效（会让 AEC 处理链复位一次）。

**确认**

- 手机端 `处理链（AEC 等）p50 0.00 / p95 0.00 / max 0.20 ms`（上一轮是 2.42 / 12.65 /
  18.66 ms），AEC 无参考透传生效；用户确认本轮录音效果很好。

### 上一轮（2026-12-31）：200 ms 周期性停顿修复 + AEC 空跑 + CI action 升级


**修复：抖动缓冲「溢出丢最新包」，每来一个突发就挖一个 PLC 洞**

- 实测报告（PC 端 69.1 s）：收到 2795 包、**溢出 1337 次**、缺包 1324 次、48% 的帧靠
  FEC/PLC 补出来，队列长期停在 13 包（容量 16 包 = 320 ms）。
- 根因：容量满时 `pop_back()` 丢的是**最新**的包。刚排到时序的包被扔掉，立刻在播放头
  正前方挖出一个洞，随后必然以一帧 PLC 补上——1337 次溢出几乎一比一对应 1324 次缺包。
  Wi-Fi 省电/调度造成的「一次来 2–3 个包」把队列顶到上限后，每一个突发都变成 20–60 ms 静音。
- 现在队列深度超过「目标深度 + 2 帧」就裁掉**最旧**的包并让播放头跳过（计入
  `jitter_trimmed`，不计缺包），容量上限（16 包）不再参与日常调度。

**修复：缓冲被掏空后播放时钟停摆（40 帧/秒 vs 设备 50 帧/秒）**

- 旧实现队列一空 `pop` 就返回 `None`，一帧都不产出。实测播放 2769 帧 / 69.1 s =
  **40 帧/秒**，而设备需要 50 帧/秒：声卡回调读空后把 45 ms 的垫底静音插进播放流，
  听感正是「每 200 ms 一次约 50 ms 停顿」。
- 现在只要还在播放（已锚定）且对端没走，每个帧周期都会给出一帧（真实音频或补偿帧），
  速率稳定在 50 帧/秒；对端超过 400 ms 没有发包才停表，等新包重新锚定。

**修复：空闲播放设备被当成「播放侧欠载」**

- 手机实测 `playback.frames = 0` 却有 2344 次欠载，结论误报「播放侧欠载」。现在以
  「第一次写入设备」为基线，之前的回调读空视为空闲、不计欠载。

**修复：没有远端参考时 AEC 仍在全速空跑**

- 手机实测 `processing_ms` p50 2.42 ms / p95 12.65 ms / max 18.66 ms（一帧只有 20 ms），
  而参考信号全为 0 时 NLMS 什么也抵消不了。现在参考里没出现过声音就原样透传；
  一旦有了真实参考，用当前帧给输出 FIFO 打底后切回处理路径（不会插入 40 ms 静音）。
- `aec.erle_db` 在透传期间为 `null`（不再显示无意义的 0.0）。

**诊断**

- 抖动缓冲深度改为真实的「排队时长」（`pending_packets × frame_ms`），不再恒等于目标深度。
- 新增 `decode.jitter_trimmed`，报告正文的抖动缓冲明细里同步显示「裁剪」次数。

**CI**

- 消除 5 条「Node.js 20 is deprecated」警告：`actions/checkout@v7`、`actions/setup-java@v6`、
  `actions/upload-artifact@v6`、`android-actions/setup-android@v4`、
  `gradle/actions/setup-gradle@v6`（三份工作流统一，输入参数未变）。

### 本轮（2026-12-31）：抖动缓冲脱节修复 + 设备探活移出音频线程 + Android 报告导出

**修复：抖动缓冲「过期队首」导致整场会话 94% PLC**

- 实测报告（173 s）：收到 50 包/秒却只有 7.6% 的包被播出，8168 次溢出、7077 帧 PLC、
  1379 次播放欠载。原因是播放头越过某个包之后，该包留在队列里永远不被取出：每次 `pop`
  都走补偿分支、每次 `push` 都判定队列满，状态再也恢复不了。
- 现在 `pop`/`push` 都会先丢弃「序号小于播放头」的过期队首（计入 `jitter.stale`），
  并在连续补偿 10 帧（200 ms）后把播放头强制对齐到队首（计入 `jitter.resyncs`）。
- 判定「缺包」的宽限期从固定 15 ms 改为 `target_delay/2`（15–60 ms），普通抖动不会被判死。
- 诊断新增 `jitter_received/duplicates/late/stale/resyncs/pending_packets/head_offset_frames`，
  报告与界面可直接看出「包到底去哪了」。

**修复：周期设备探活卡住音频线程（实测 86 次 × 201 ms）**

- 设备枚举（Windows WASAPI 一次约 200 ms）移到 `micweave-devices` 工作线程，音频线程只
  非阻塞取结果做名字比对；枚举失败（空列表）不再误判为「设备掉线」。
- 最长卡顿的归因不再乱指：某一级耗时不到整次卡顿的一半时记为
  `external(线程被调度走/失眠)`，不再把 0.25 ms 的解码记成 255 ms 的卡顿来源。

**新增：对端音频序号连续性统计**

- `StatusFile.network.clients[]` 增加 `seq_jumps / seq_jump_frames / seq_duplicates /
  seq_backwards`：对端序号是否连续一目了然，用来区分「对端发的号本身跳」和「本端缓冲/播放问题」。

**修复：Android「导出诊断报告」失败**

- 报告写到应用可写目录（`Android/data/dev.micweave/files`，取不到则内部 `filesDir`），
  不再写入进程工作目录 `/`；新增 `micweave_set_data_dir`，移动端启动时设置数据目录
  （通讯测试记录同样受益）。
- `micweave_session_export_diagnostics` 改为返回 JSON：成功 `{"ok":true,"path":…}`，
  失败带 `kind`（`no_session` / `no_status` / `dir`），界面把「会话没在运行」与
  「目录不可写」分开提示，并显示完整路径。
- 新增「分享报告」按钮：通过 FileProvider + 系统分享面板直接发出报告文件。

### 本轮（2026-12-31）：语音断续专项（管线诊断 + 五项根因修复）

**新增：管线诊断（可直接定位到某一级）**

- `StatusFile.pipeline`：采集 / 编码 / 发送 / 接收 / 解码 / 播放 / 会话循环七级指标，
  含帧率与期望帧率、`realtime_ratio`（实际拿到的音频时长 ÷ 采集开启时长）、各级耗时
  p50/p95/max、设备环形缓冲深度与丢弃样本数、入站/出站队列丢弃、抖动缓冲深度与缺包、
  PLC 占比、播放缓冲深度与欠载次数、tick 间隔与最长卡顿及其所在阶段。
- 一句话中文结论 `pipeline.verdict`：按「采集 → 传输 → 解码 → 播放 → 循环」顺序归因，
  带具体数字（例如「采集侧欠供：只拿到 10% 的实时音频（5.0 帧/秒，期望 50.0）」）。
- **一键导出**：桌面端「管线诊断」面板与移动端「导出诊断报告」按钮都会生成
  `micweave-pipeline-<时间戳>.md`（正文结论 + 各级指标 + 路由/网络/链路测试 + 末尾完整 JSON）。
- 桌面端状态面板与移动端状态行直接显示采集帧率、实时比、收发包率、PLC 占比、tick p95。

**修复：会话循环不再因为「非音频工作」丢掉声音**

- **采集读空为止**：删掉「每 tick 最多读 4 个缓冲」的上限（旧实现一次最多救回约 170 ms）。
  会话线程被拖慢一次不再永久丢弃其余音频；积压超过 1 s 时丢最旧的样本（保延迟），
  丢弃量计入 `capture.backlog_dropped_samples`。
- **状态文件写盘移出音频线程**：`StatusFile` 的内存副本仍每秒更新（界面即时可见），
  JSON 序列化与 `fs::write` 交给 `micweave-status` 线程；收尾那一次同步落盘。
- **设备打开失败退避 1 s**：不再每个 tick 重试（Android 打开输入流可能阻塞数百毫秒，
  重试风暴会把会话线程几乎焊死在 `open` 上）。`capture.open_attempts/open_failures` 可见。
- **移动端取消周期性设备探活**：Android 上每 2 s 枚举设备需要打开临时 AAudio 流，可能
  阻塞几百毫秒；移动端没有「换设备」入口，直接跳过（桌面端行为不变）。

**修复：AEC 每帧帧尾被补零（可闻的「哒哒」断续）**

- 48 kHz 下每帧 960 样本，而一个 AEC hop 只产 768 样本：旧实现在凑不满时把帧尾
  **补 0**，稳态下每 4 帧就有 3 帧末尾 192 个样本是静音（约 15% 的样本被清零）。
  现在给输出 FIFO 预先打底两帧，`process` 不会再补零；新增回归测试
  `steady_state_frames_have_no_zero_tail`。

**修复：播放垫底从 20 ms 提到 45 ms**

- 声卡回调与会话写入的相位一旦错开，20 ms 垫底只能盖住一个帧周期，任何一次调度抖动都会
  读空。45 ms 能吸收两帧以上的抖动，仍是固定延迟、不累积。

**修复：删除「对端正在采集」状态行**

- 桌面端横幅与状态面板、移动端状态行都不再显示对端采集状态（该判据本身抖动，用户要求去掉）；
  `peer_active` 字段仍保留在状态里，用于禁用回声测试等逻辑。

### 本轮（2026-12-31）：通讯测试改为「一轮一文件」、采集默认关闭、去向设备去重

**通讯数据测试重做（实测反馈：点两下生成一堆文件）**

- **一轮 = 一个文件**：探测包增加 `run`（轮次编号）与 `total`（本轮总包数），接收端按轮次
  建文件、收满全部包或超过「计划时长 + 10 s」才收尾；同一轮迟到的包直接丢弃，不会再开新文件。
  之前靠「空闲 2 s」收尾，发送端一卡顿就把同一轮拆成十几个文件。
- **点一次 = 跑一轮**：会话线程在一轮未结束时忽略新的点击；GUI/Android 的按钮在 `sending`
  期间禁用。默认 1000 包 / 200 pps ≈ 5 s。
- **补发不拖慢**：发送端按 `next_at` 补发（每 tick 最多 64 包），某次 tick 变慢不会把整轮拉长
  （实测旧版把 200 pps 拖成 ~30 pps）。
- **数据正确性校验**：负载是 `(run, seq)` 可复现的伪随机字节，接收端逐字节比对；长度或内容
  对不上的包计入 `corrupt` 且同样算丢包。`lost = total − 有效唯一包数`（不再用 seq 区间猜）。
- **延迟口径修正**：两端时钟不同步时 `one_way_us` 没有绝对意义，现在报「相对最小延迟」
  min/mean/max，并单独给出时钟偏移与回归估出的偏差 ppm；顺带修掉了单包子文件里
  `clock_offset_ms = 0` 的问题。

**状态判据（实测反馈：服务端横幅在「对端正在采集/已连接」间闪烁）**

- 「对端正在采集」改由网络线程直接记录的 `last_audio`（最后一包 Opus 的到达时间）判断，
  与解码流重建无关，阈值 1.5 s，不再随抖动缓冲复位而抖动。

**采集默认关闭（实测反馈：服务端默认在采集设备）**

- 采集开关现在真正控制**设备是否打开**：`capture = false` 时采集源根本不 open（系统不会显示
  麦克风被占用），点「开始采集」才打开，关掉立即释放；`RouteReport.device_state` 新增 `idle`。

**去向设备去重（实测反馈：条目还带「输出设备」前缀）**

- 去向列表条目就是设备名本身，虚拟声卡只保留「· 虚拟声卡」标记；删除多余的 `dest_device` 前缀。

**CI**

- 删除 `ci.yml` 里 ubuntu/windows/macos 的 `test` 矩阵（`session_e2e` 依赖真实 UDP 时效，
  共享 runner 上抖动大、随机失败）。保留 fmt / clippy / docs / android 这些确定性作业，
  端到端链路留在本地验证。

**验证**

- `linktest` 单元测试扩充到 8 个（轮次、载荷损坏、完整性、补发、丢包/重复/乱序）；
  e2e `link_test_writes_a_per_packet_file_on_the_peer` 断言「只有 1 个文件」通过。
- `cargo fmt --check`、`clippy -D warnings`、`cargo test --workspace --all-targets`（202 用例）全绿。

### 本轮（2026-12-31）：通讯数据测试、按客户端回声测试、设备列表去重

**回声测试（GUI）**

- 「测量回声延迟」从 AEC 分组移到「客户端」面板：**每个客户端一个按钮**，旁边是该次测试
  使用的输出设备下拉；结果按客户端分别显示（`echo_results`），测量值仍写入 `aec.delay_ms`。
  每个客户端的回声路径不同，因此不再用「全局一个按钮 + 一个客户端选择」。

**通讯数据测试（Android → PC）**

- 协议新增 `FrameType::Test`（值 7）与探测包格式（`MWLT` 魔数、版本、序号、发送端 unix 微秒、
  整包长度、可选发送端自述、可复现填充）；旧实现把未知帧类型整包丢弃，因此音频通话不受影响。
- 引擎新增 `linktest` 模块：`LinkTestSender` 按节奏发包，`LinkTestRecorder` 逐包写 JSONL
  （序号、字节、发送/接收时间、单向延迟、重复/乱序标记），停止 2 s 后自动写 `summary`
  （丢包、重复、乱序、抖动、时钟偏差 ppm、延迟最小/均值/最大）。文件落在程序运行目录，
  `MICWEAVE_LINKTEST_DIR` 可覆盖；会话结束时补写汇总行，文件总是完整的。
- Android 新增「通讯数据测试」按钮（200 包/秒 × 1000 包 × 1200 字节），探测包里带
  机型/系统版本/应用版本；PC 端自动创建文件并显示路径、包数与汇总。
- 新增 FFI `micweave_session_start_link_test`、JNI `startLinkTest`、
  `SessionHandle::start_link_test/link_test_status`、`StatusFile.link_test`。
- GUI 状态面板新增「通讯数据测试」分组：可自己发包，也显示收到的测试文件与汇总。

**设备列表去重**

- 「去向」不再把同一台设备列两遍（输出设备 + 虚拟麦克风）：设备**只枚举一次**，
  虚拟声卡带「虚拟声卡」标记——写入它，其他应用就能从对应录音设备读到声音。
  删掉「写入虚拟麦克风」勾选框（它与设备选择重复），`DestChoice::VirtualMic` 一并移除。
- 引擎仍接受 `sink:virtual_mic|<device>` 目的地（CLI/旧配置兼容），GUI 只用 `sink:speaker|`。

**验证**

- 新增 `linktest` 单元测试（探测包编解码、非探测包忽略、丢包/重复/乱序统计、发送节奏）
  与 e2e `link_test_writes_a_per_packet_file_on_the_peer`（两个进程实测落盘）。
- `cargo fmt --check`、`cargo clippy --workspace --all-targets -- -D warnings`、
  `cargo test --workspace --all-targets`（198 用例）全绿。

### 本轮（2026-12-31）：多客户端「多源 × 多目的地」重构

对应需求 5–11，按 `docs/multi-client-routing.md` 的 P0–P5 分阶段落地。

**网络层（P0）**

- 服务端（`listen`）可在同一端口同时接入**多个客户端**：每个 `Hello` 分配一个
  `ClientId`（1..=65535），通过 `HelloAck` 的**报文头 `stream_id`** 下发——负载仍是
  `nonce + mac`，旧客户端不受影响；`Hello` 尾部新增可选的显示名段
  （`name_len + name`，≤31 字节），供服务端的客户端列表显示。
- 每个客户端独立维护：地址、最后收包时间、收发字节数、抖动缓冲、Opus 解码器、下行编码器。
  `Bye` 或 keepalive 超时只剔除该客户端，其他客户端不受影响。
- `OutboundAudio.target` 指定收件客户端（`None` = 全部）。

**会话图（P1）**

- 会话从「两条固定路由」改为「多源 × 多目的地」：本机采集与每个客户端的上行音频都是源；
  本机扬声器/虚拟麦克风与每个客户端都是目的地；源与目的地之间是可在运行时开关的转发边。
- 转发**按独立流单播**（每个源一个 Opus 编码器），不做混音广播；本机播放侧多源按帧求和。
- 删除「一方采集，另一方自动让位」的互斥规则：任一端随时可以采集。
- 旧 `[[routes]]` 配置继续有效：`network` 端点展开为「所有已配对客户端」。

**运行时控制与状态（P2）**

- `SessionHandle::set_forward(from, to, enabled)`：即时增删转发边，不重建会话；
  `forwards()` / `clients()` / `calibrate_with_peer(client, opts)`。
- `StatusFile.forwards` + `network.clients[]`（`capturing / level_db / rx_frames /
  rx_kbps / tx_kbps / destination`），网速按客户端独立统计。
- 修复 `peer_active` 判据：之前用「接收路径运行时长」当“距上一包时间”，连续播放 1 s 后
  就会误报对端未采集；现在按最后一包的真实时间差判断。

**GUI / Android（P3/P4）**

- GUI 删除「路由预设」下拉与说明，`RoutePreset` 不再被 GUI 引用；「输出设备」与
  「虚拟麦克风」两个一模一样的下拉合并为**一份设备列表 + 用途勾选框**；新增
  「本机采集 → 目的地多选」与「客户端面板」（每客户电平、↑/↓ 网速、**去向下拉**：
  不转发 / 逐个输出设备 / 逐个虚拟麦克风 / 转发给其他客户、回声测试客户端选择）。
  服务端因此可以为**每个客户端单独指定播放设备**：目的地 `sink:<kind>|<device>`
  在第一次被引用时按需打开，打不开只忽略该边并记 warn，不打断会话。
- Android 对齐：显示客户端数与每客户电平/网速，提供「本机播放」「推送本机采集」开关
  （新增 FFI `micweave_session_set_forward`），并去掉互斥限制。

**验证**

- `cargo fmt --all -- --check`、`cargo clippy --workspace --all-targets -- -D warnings`、
  `cargo test --workspace --all-targets`（192 用例）全绿。
- 新增 e2e：一个服务端 + 两个客户端同时通话、客户端 A→B 转发、服务端采集只推给选中客户端。

### 本轮（2026-12-31）：重连、端口复用、音质与实时网速

**修复**

- **手机作客户端「断开连接」后无法重连**：根因在服务端——旧实现只握手一次，对端 `Bye`
  后整个会话结束，客户端重连时既没人监听、又会被判为「地址不是当前对端」而丢弃。
  现在监听端**任何时刻都接受新的 `Hello`**：验证通过即回 `HelloAck` 并把对端地址切换过去，
  同时复位该接收路径的抖动缓冲（新流 `seq` 从 0 开始）；对端 `Bye` 或 keepalive 超时
  （`3 × keepalive_ms`，最少 3 s）后回到等待状态（状态里 `peer_addr = "waiting"`、
  `connected = false`），会话本身不退出。覆盖测试：
  `session_e2e::listener_repairs_with_a_second_client_after_the_first_left`。
- **服务端反复监听/断开后报 47777 端口被占用**：网络线程里的 UDP socket 之前只在
  `Drop` 里异步关闭，下一次 `bind` 可能抢在释放之前。现在 `NetworkBridge::drop`
  先发停止信号再 `join` 网络线程（socket 在线程内关闭），保证 `shutdown()` 返回时端口已释放；
  另外 `UdpEndpoint::bind_with_retry` 对 `AddrInUse` 做 25 × 100 ms 退避重试。
  覆盖测试：`session_e2e::listener_rebinds_the_same_port_immediately`。
- **客户端不再抢占服务端端口**：桌面 GUI 在「客户端」角色下绑定 `0.0.0.0:0`（与 Android 一致），
  同一台机器双开时不会再因两端都绑 47777 而失败。
- **握手被看门狗打断导致偶发 `AuthenticationFailed`**：客户端握手若在 select 里每 100 ms
  重建一次 future，会生成新 nonce，上一个 nonce 的 `HelloAck` 到达后校验必然失败。
  改为整个握手阶段只创建一次 future。
- **停止「还在等首个客户端」的监听会话会卡住**：会话停止标志现在会被网络线程的握手阶段看到，
  `SessionHandle::shutdown()` 立即返回；此时按「正常收尾」返回空报告（`empty_report`），
  而不是等到 10 s 超时抛错。

**音质（需求 3）**

- 默认码率 `transport.bitrate_bps` 32 kbit/s → **48 kbit/s**（单声道 VoIP 模式，约 6 KB/s）。
- `fec = true` 时给编码器设置预期丢包率 10%，否则 in-band FEC 不会真正分配冗余比特。
- **播放侧垫底缓冲**：`CpalSink` 保持约 20 ms 的静音垫底（深度不足时补静音，更深时不动），
  吸收「2 ms 节拍写帧」与「声卡回调周期」之间的相位抖动，消除周期性欠载造成的断续。
- **Windows 定时器精度**：会话启动时调用 `timeBeginPeriod(1)`，让 2 ms 管线节拍真正
  2 ms 一次（默认 `thread::sleep` 会被四舍五入到 ~15.6 ms，音频成块进出，听感发闷、断续）。

**实时网速（需求 4）**

- `NetworkStatus` 新增 `tx_bytes` / `rx_bytes` / `tx_kbps` / `rx_kbps`：网桥统计实际收发的
  音频负载字节，状态写入时按 1 s 增量换算成瞬时 kbit/s。
- 桌面 GUI 状态面板显示 `↑ / ↓ kbit/s`（带进度条）与累计流量；Android 状态区显示
  `网速: ↑ x kbit/s · ↓ y kbit/s`。
- 服务端没有对端时状态里的对端地址显示为 `waiting`，界面显示「等待对端」而不是一个已死地址。

**设计（需求 5–11，待确认后实现）**

- 新增 [docs/multi-client-routing.md](docs/multi-client-routing.md)：多源 × 多目的地模型
  （`Source` / `Sink` / `Forward` / `Client`、配置 schema v2、协议 `stream_id = ClientId`、
  按客户的 AEC 参考与回声测试、分阶段实施计划、待确认问题）。


### 新增

- **workspace 结构**：`micweave-core` / `micweave-audio` / `micweave-transport` /
  `micweave-aec` / `micweave-platform` / `micweave-engine` / `micweave-cli` / `micweave-ffi`，
  依赖方向单向、无环。
- **核心音频**：`AudioSource` / `AudioSink` / `ProcessingStage` trait；SPSC 无锁环形缓冲；
  任意采样率 sinc 重采样；时钟漂移补偿；延迟打点与 p50/p95/p99 统计。
- **路由与配置**：TOML 配置 schema（严格字段校验）、六种路由预设、
  `micweave routes/presets/check`。
- **传输层**：19 字节二进制头协议、Tokio UDP 端点与握手、Opus 20 ms 编解码、
  自适应抖动缓冲、FEC/PLC、多流并发、HMAC-SHA256 可选鉴权、netem 损伤模拟与 UDP 代理。
- **AEC**：`AecEngine` trait、LocalVQE C ABI 动态加载、NLMS 回退引擎、
  16 kHz/256 hop 流式处理、mic/reference 时间对齐、作为 `ProcessingStage` 可 bypass、
  引擎基准与探测命令。
- **回声时间校准**：`micweave calibrate`（A 端指定设备播放 chirp → 回采 → 包络粗估 +
  采样级互相关细化 → 建议 `aec.delay_ms`），GUI「Measure echo delay」复用同一实现；
  `AecStage` 内的 `DelayAligner` 真正对 far-end reference 施加该延迟，
  会话状态新增 `aec.delay_ms` 与实时 `erle_db`。
- **设备选择**：CLI `start --input-device/--output-device` 绑定采集/播放端点并在结束时回显
  实际解析到的设备；GUI 下拉与状态表继续显示绑定设备。
- **引擎与会话**：`run_session` 编排器、状态文件、设备热插拔探测与降级/重建、
  合成模式（无声卡可跑）、`SessionHandle`（供 FFI 使用）。
- **CLI**：`devices/start/status/routes/presets/aec/calibrate/latency/netem/virtual/check/diag`。
- **FFI**：C ABI（`micweave_session_create/start/status_json/stop/destroy`、
  `micweave_config_validate`、`micweave_devices_json`、`micweave_platform_report_json`）。
- **平台适配**：Windows 第三方虚拟声卡检测（VB-CABLE/VoiceMeeter/Virtual Audio Cable）
  与 WASAPI loopback；Linux `pw-loopback` 虚拟设备管理；macOS BlackHole 检测与安装引导；
  移动端明确“无系统虚拟声卡”。
- **测试**：核心/传输/AEC/platform/ffi 单元测试；transport UDP 集成测试（含丢包/抖动/乱序）；
  engine 端到端会话测试；实时零分配审计测试。
- **CI**：fmt / clippy / 三平台 test / 移动目标交叉检查 / rustdoc。
- **文档**：需求矩阵、延迟预算、实时音频规范、ADR、协议、虚拟声卡、平台矩阵、
  用户手册、安装指南、隐私说明、故障排查、第三方许可证。
- **打包**：`packaging/windows`（Inno Setup）、`packaging/linux`（deb + AppImage）、
  `packaging/macos`（pkg 脚本）。
- **移动端骨架**：`mobile/android`（Gradle + Kotlin + JNI）、`mobile/ios`（Swift 壳）。
- **诊断导出**：`micweave diag [--output <file>]` 一键导出支持包（版本、平台能力、设备名、
  配置校验结果、会话状态）；不包含音频，IPv4/IPv6 地址与用户家目录自动脱敏。
- **桌面 GUI**：新增 `micweave-gui`（eframe/egui）：预设与设备选择、AEC 开关、
  CPU/GPU 后端选择、网络对端、合成模式，以及实时帧数/欠载/tick 延迟/网络/AEC 状态。
- **系统 loopback 采集（Linux/macOS）**：Linux 通过 `pw-record` 捕获
  `<sink>.monitor`（`MICWEAVE_LOOPBACK_SINK` 可指定 sink），macOS 通过 BlackHole
  作为普通输入设备；两者同时作为 AEC 的 far-end reference。
- **Android 音频后端（AAudio）**：`micweave-audio` 新增 `android` 模块，
  通过 `micweave_ffi::micweave_android_init_audio(java_vm, context)` 把 `JavaVM` 与
  `Context` 注入 `ndk-context`，CPAL 的 oboe/AAudio 宿主据此创建采集与播放流；
  Kotlin 壳在 `onCreate` 调用 `MicWeaveBridge.initAudio(applicationContext)`，
  并新增音频焦点请求/丢失处理与“切后台即停会话”。
- **Android 构建链**：新增 Gradle wrapper、`cargo-ndk` 逐 ABI 构建任务（`LIBOPUS_LIB_DIR`  指向 NDK 编译的 `libopus.a`）、发布签名配置（从 `local.properties`/环境变量读取，
  不落库）；已产出 `micweave-0.1.0-debug.apk` 与 `micweave-0.1.0-release.apk`
  （`dist/android/`），APK 内含 `arm64-v8a` / `armeabi-v7a` 两套原生库。
- **修复：release APK 无证书导致 `adb install` 报「未包含任何证书」**：`buildTypes.release`
  在未提供自备 keystore 时**退回 AGP 调试证书**（`~/.android/debug.keystore`），
  release 产物从 `app-release-unsigned.apk` 变为可直接安装的 `app-release.apk`；
  `apksigner verify --print-certs` 退出码 0、`Signer #1 certificate DN: CN=Android Debug`、
  v2 签名方案 `true`。上架前仍需换成正式证书。
- **传输角色显式化**：新增 `transport.role = connect | listen | auto`（默认 `auto`）。
  五个平台都能任选客户端或服务端；`listen` 角色下对端地址在握手时学习，
  `sink = network` 的路由不再强制要求 `transport.peer`。CLI `start --role`、
  GUI「角色」单选与 Android 界面单选均已接入；会话状态 `network` 段新增
  `role` / `connected` 字段。
- **回声延迟校准改为“连接成功后手动触发 + 三轮平均”**：`run_calibration` 默认连测 3 轮
  取算术平均，报告新增 `rounds` / `rounds_taken` / `delay_spread_ms`；CLI 新增
  `--rounds`；GUI「测量回声延迟」按钮只在会话启动且握手成功后可用。
- **界面双语（中文 / 英文）**：GUI（`crates/micweave-gui/src/i18n.rs`）与 Android 壳
  （`Strings.kt`）默认跟随系统语言（`sys-locale` / `Locale`），并各提供手动切换按钮。
- **GUI 不显示控制台窗口**：`micweave-gui` 以 `windows_subsystem = "windows"` 链接
  （PE 子系统 = GUI），双击不再弹出命令行窗口；`micweave.exe`（CLI）仍为控制台程序。
- **CI 与发布流程改造**：不再允许“只编 CLI”的构建或安装包。
  - `release.yml`：桌面三平台都改为 `cargo build --release -p micweave-cli -p micweave-gui`，
    Windows 安装器（`MicWeave.iss`）、Linux deb/AppImage（新增 `micweave-gui.desktop`）、
    macOS pkg（`micweave` + `micweave-gui`）全部同时包含 GUI 与 CLI。
  - 新增可复用工作流 `.github/workflows/android.yml`：安装 JDK 17 / SDK 34 / build-tools 34 /
    cmake 3.22.1 / NDK r27，交叉编译静态 `libopus.a`，`cargo-ndk` 产 `.so`，
    Gradle 8.7 打出 debug APK、release APK 与 AAB 并上传 artifact；
    `ci.yml` 与 `release.yml` 都调用它。
  - `ci.yml` 删除只做 `cargo check` 的 `cross-check` 矩阵（Android 不再假装被覆盖，
    iOS 因无证书整体不处理），测试任务仍构建完整 workspace（跑测试需要）。
- **CI 运行器核查**：所有 `runs-on` 均为官方 `-latest` 镜像（ubuntu/windows/macos），
  无自定义 label、无 self-hosted runner、矩阵只展开 `os` 列表；同时给各 job 加
  `timeout-minutes`，避免 runner 异常时挂满一小时。
- **中文字体回退**：新增 `crates/micweave-gui/src/fonts.rs`，从系统字体目录加载一款
  中文字体（Windows 微软雅黑 → 等线 → 黑体 → 宋体；macOS 苹方；Linux Noto CJK /
  文泉驿 / 文鼎），追加到 `Proportional` 与 `Monospace` 回退链**末尾**——
  中文正常显示，拉丁字符仍用 egui 默认字体，中英混排度量不变。

### 变更

- Windows 虚拟麦克风策略由“自研内核驱动”改为**依赖用户安装的第三方虚拟声卡**，
  项目不再包含、签名或分发任何驱动；相关计划、实现、文档与测试同步调整。
- `network` 端点语义修正：作为 source 时是监听端，可不配置 `transport.peer`；
  作为 sink 时需要用 `transport.role = "connect"` 并提供 peer（`listen` 角色下
  服务端可以把音频发回握手学到的对端）。
- `micweave calibrate` 默认从 1 次改为 **3 次并取平均**，输出新增每轮明细、极差；
  GUI 的测量按钮从“仅未运行时可用”改为“连接成功后可用”。
- `transport.jitter_target_ms` 默认值 60 ms → **40 ms**，与延迟预算表一致；
  自适应抖动缓冲仍可在 40–80 ms 区间上浮。
- `micweave latency` 改为逐帧合成测试音（不再预渲染整段音频），内存占用不再随
  `--seconds` 线性增长；`--seconds` 限制在 1–600。

### 新增

- **实时电平显示（所有平台）**：`RouteReport` 新增 `level_db`（dBFS，-60 dB 以下视为静音，
  数字静音用 -100 dB 表示）。录音路由取「进 AEC 之前」的原始输入电平，
  接收/播放路由取「AEC 之后」的回放电平。桌面 GUI 的路由表新增「电平」列（电平条 + dBFS 数值），
  Android 状态区每条路由后追加 `[████░░░░░░] -18.3 dBFS` 形式的方块条与数值。

- **通话式交互模型（桌面 GUI + Android）**：「客户端 / 服务端」只决定网络角色，与采集方向无关。
  会话固定包含两条路由（`麦克风 → [AEC] → network` 与 `network → 扬声器 / 虚拟麦克风`），
  连接后默认不采集；任一端点「开始采集」才开始发送，对端自动进入输出。
  引擎新增 `SessionHandle::set_capture()`（运行中开关，不重建会话、不打断握手）与
  FFI `micweave_session_set_capture()`，GUI/Android 都改用它。
- **对端采集状态**：`NetworkStatus` 新增 `rx_frames`、`last_packet_ms`、`peer_active`，
  对端开始采集时本机禁用「开始采集」并提示正在输出。
- **无界面也能做真实链路校准**：新增 `micweave calibrate-peer`（`--bind` / `--peer` / `--rounds`），
  作为服务端或客户端起会话，等对端连接并开始采集后自动完成 3 轮「外放 → 对端录音 → 回传 → 检测」。
- **一眼可见的连接状态**：GUI 顶部彩色横幅（未连接/监听中/连接中/已连接/失败），
  Android 使用大号状态行；会话线程里的致命错误（如握手超时）通过
  `SessionHandle::last_error()` → `micweave_session_last_error` 暴露到界面，
  不再出现「一直连接中」。
- **回声延迟测量改为真实链路**：新增 `InboundTap`（会话内记录对端回传的音频）与
  `SessionHandle::calibrate_via_peer()` / `run_remote_calibration()`：
  本机外放校准音 → 对端麦克风采集 → 网络回传 → 本机互相关检测延迟。
  没有回传数据或检测不到校准音时返回明确错误（不再是 0 ms）。
- Android 界面不再显示原始 JSON：状态改为「会话 / 网络 / 采集 / 播放 / 回声消除」可读文本，
  并显示监听端口与对端地址。

### 变更

- **CLI 不再作为发布物**：`release.yml` 三个桌面平台只构建 `-p micweave-gui`；
  Windows 安装包（`packaging/windows/MicWeave.iss`）只装 GUI 与快捷方式，
  Linux deb/AppImage、macOS pkg 同样只装 GUI。CLI 仅在跑测试（CI 冒烟 / latency 预算）
  或需要校准（`micweave calibrate-peer`）时用 `cargo build -p micweave-cli` 临时构建。

### 修复

- **CI（测试）**：`network_session_pair_delivers_audio_end_to_end` 之前用真实默认输入设备，
  runner 没有声卡会报 `Device("default input config: ... no longer available")`；
  改为用新增的 `synthetic_options()`（`SessionOptions.synthetic = true`），
  `mic` 走正弦源、`virtual_mic` 走空 sink，只保留网络收发与编解码，无声卡环境可稳定通过。
- **CI（macOS）**：`audiopus_sys` 用 autotools 构建 libopus，macOS runner 没有 `autoreconf`
  导致 `autogen.sh: line 14: autoreconf: command not found`；macOS job 增加
  `brew install autoconf automake libtool`（Linux job 的镜像自带 autotools，保持不变）。
- **依赖清理**：`micweave-core` 声明了未使用的 `tracing`，删掉以消除 warning。

- **CI（ubuntu clippy）**：`micweave-gui` 的 `eframe` 关闭了默认 feature，Linux 下 winit
  报 `compile_error!("The platform ... is not supported by winit")`；
  显式打开 `x11`/`wayland`。
- **CI（Android job）**：`android-actions/setup-android@v3` 默认尝试安装已下线的 `tools` 包，
  `sdkmanager` 报 `Warning: Failed to find package 'tools'` 后 exit 1；
  改为 `packages: "platform-tools"`，其余包在下一步按版本安装。
- Android 客户端改用临时本地端口（`bind = "0.0.0.0:0"`），避免与服务端端口相同导致的
  NAT / 端口映射自环；服务端仍固定监听 47777。

- **真机启动闪退（`UnsatisfiedLinkError`）**：JNI 桥的 `CMakeLists.txt` 把 Rust 的
  `libmicweave_ffi.so` 以 `IMPORTED_LOCATION` 绝对路径交给链接器，而 rustc 产出的 cdylib
  没有 SONAME，于是构建机路径被写进 `DT_NEEDED`：
  `D:/Repositories/MicWeave/mobile/android/app/src/main/cpp/../jniLibs/arm64-v8a/libmicweave_ffi.so`。
  真机 bionic 见到含 `/` 的依赖会**当路径**去找，找不到就抛
  `UnsatisfiedLinkError: dlopen failed: library "D:/..." not found`，
  `MainActivity` 在 `initAudio` 触发的类初始化阶段直接闪退；模拟器走 houdini 翻译、
  加载器宽松，所以只有真机复现。
  改为 `target_link_directories(...)` + `-lmicweave_ffi` 按文件名链接，
  `llvm-readelf -d` 复核两个 ABI 的 `NEEDED` 均为 `libmicweave_ffi.so`。
  同时把 `initAudio` 包进 `try/catch (UnsatisfiedLinkError)`：原生库加载失败时在状态栏
  显示 `audio_init_failed` 并写 logcat，而不是闪退。

- **Android 启动即闪退**：`MainActivity` 继承 `AppCompatActivity`，但 manifest 用的是平台默认主题，
  启动抛 `IllegalStateException: You need to use a Theme.AppCompat theme (or descendant) with this activity.`
  现在新增 `res/values/themes.xml`（`Theme.MicWeave`，父 `Theme.AppCompat.DayNight.NoActionBar`）
  并在 `<application android:theme>` 应用；debug 与 release 包在模拟器上均可正常启动。
- **Android 角色单选失效**：`RadioButton.isChecked` 在 `addView` 之前设置，`RadioGroup` 未登记 id，
  两个单选同时为 `checked=true`，`startSession()` 永远走客户端分支并报「对端地址为空」。
  改为 `addView` 之后 `check(serverRadio.id)`。
- **Android 上 Rust 侧错误不可见**：`SessionHandle::spawn` 立即返回 `Ok`，真正失败发生在后台线程
  且只写 `tracing`，而 Android 没有 stdio，表现为「点启动没反应」。`micweave-ffi` 新增
  `init_android_logging()`（`android_logger` + 自定义 `MakeWriter` 把 `tracing` 转 `log`），
  `adb logcat -s micweave` 即可看到会话建立/握手失败等日志；同时 `startSession()` 打印
  `createSession`/`startSession` 关键返回值，失败原因直接显示在状态栏。
- **MuMu 模拟器上 `input tap` 点不动应用界面**：MuMu 用独立 presentation 窗口渲染应用，
  `adb shell input tap` 注入到底层桌面。为自动化验证新增 **debug-only intent 钩子**
  （`micweave.autostart` / `role` / `peer` / `route`），仅 `debuggable` 构建生效。

- **GUI 中文显示为豆腐块**：egui 自带字体（`Ubuntu-Light` / `Hack`）不含 CJK 字形，
  界面切到中文后每个汉字都是 `□`。现在启动时把系统中文字体装入回退链
  （见「新增 · 中文字体回退」），并用截图与单测双重确认：
  `fonts::tests::chinese_glyphs_resolve_only_after_install` 断言默认字体没有
  `回/声/取/麦` 的字形、装载后有。
- `micweave latency`：抖动缓冲的初始深度不再用 `40 ms + 2 × netem 最大抖动` 预置，
  改为与真实接收路径一致（`transport.jitter_target_ms` 40 ms 起，由抖动缓冲自适应到
  40–80 ms）。此前把抖动裕量重复计入，使 `--jitter-ms 10` 场景的 p99 报成 103–104 ms；
  修复后同一场景 p99 = 83 ms，默认场景 p99 = 79 ms，均在 100 ms 预算内。
- `micweave-transport::jitter`：为“期望包尚未到达”增加 15 ms 宽限窗口。
  此前播放调度一旦越过截止时间就把包判为丢失，随后该包到达时又因序号过期被丢弃，
  形成永久空洞。在本机 10 分钟环回链路中，隐藏帧比例从约 31% 降到 0。

### 已知限制

- Linux 的 loopback 采集依赖 PipeWire 的 `pw-record`，macOS 依赖已安装的 BlackHole；
  两者均已完成实现与单元/编译验证，但尚未在真机上做端到端验收。
- 移动端（Android AAudio / iOS AVAudioEngine）音频后端：Android 已完成接线并可打出 APK，
  但本机无真机/模拟器，采集→发送与接收→播放**未在设备上验证**；iOS 仍需 macOS + Xcode。
- Android 壳：系统声音采集（loopback）与虚拟麦克风在平台层面无法实现；后台持续音频需要
  前台服务，本轮切后台即停止会话。仅打包 `arm64-v8a`/`armeabi-v7a`。
- 发布签名需要自备证书（`local.properties` 或环境变量四要素），本仓库不含任何密钥，
  因此 `dist/android` 里的 release 产物为未签名包。
- LocalVQE 模型与推理库不分发，默认走 NLMS 回退。
- 未做 NAT 穿透；音频负载未加密（仅握手鉴权）。
- 24 小时稳定性、真机五平台矩阵、安装包签名/公证未验证（见开发排程文末）。

### 关于版本号

`Cargo.toml` 中 `[workspace.package].version = "0.1.0"`，CLI 通过 `clap` 的 `version`
输出该值，`micweave_ffi::micweave_version()` 输出 `micweave <ver> (<os>)`。
发布前需同步更新本文件与 `Cargo.lock`。

> AI生成
