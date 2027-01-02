# 用户手册

MicWeave 把本机麦克风 / 系统声音，或网络另一端的声音，路由到扬声器或虚拟麦克风。
本手册覆盖 CLI 全部命令、配置格式与六种路由预设。

相关文档：[安装指南](install.md) · [虚拟声卡](virtual-audio.md) ·
[平台矩阵](platform-matrix.md) · [隐私说明](privacy.md) · [故障排查](troubleshooting.md)

## 1. 快速开始

```bash
# 1. 看看有哪些设备、平台支持什么
micweave devices

# 2. 查看六种内置路由预设
micweave presets

# 3. 不需要声卡的自检（合成音 440 Hz → 空输出）
micweave start --preset local-loopback --synthetic --duration-secs 5

# 4. 本机麦克风 → 扬声器（真实设备，Ctrl-C 停止）
micweave start --preset local-loopback --duration-secs 30

# 5. 另一台机器接收并暴露为虚拟麦克风
micweave start --preset network-to-virtual-mic
```

系统 loopback（扬声器声音）采集：

```bash
# Linux：捕获默认 sink 的 monitor
micweave start --preset speaker-to-speaker
MICWEAVE_LOOPBACK_SINK=alsa_output.pci-0000_00_1f.3.analog-stereo micweave start --preset speaker-to-virtual-mic

# macOS：先把系统输出切到 BlackHole，再以 BlackHole 作为输入源
micweave virtual backend status
micweave start --preset speaker-to-speaker
```

在配置文件中用 `device` 指定具体的 sink / 设备名（`loopback` 端点）。

图形界面：`micweave-gui`（见 2.11）。

## 2. 命令参考

```
micweave <命令> [选项]
```

全局选项：`--verbose` 提高日志级别（输出到 stderr）。

### 2.1 `devices`

列出输入/输出设备、默认设备标记，以及平台能力与虚拟麦克风/系统 loopback 状态。

```bash
micweave devices
micweave devices --json
```

### 2.2 `presets` / `routes`

```bash
micweave presets                      # 列出六种预设及其 source/sink
micweave routes --preset mic-to-speaker --peer 192.168.1.9:47777
micweave routes --config micweave.toml
```

`routes` 会校验配置后打印 JSON；不含 `--config` 且不含 `--preset` 时等价于 `presets`。

### 2.3 `start`

```bash
micweave start --preset mic-to-virtual-mic
micweave start --config micweave.toml --aec
micweave start --preset network-to-virtual-mic --aec --gpu --model /opt/localvqe/v1.4-aec
micweave start --preset local-loopback --synthetic --duration-secs 3 --status-file /tmp/status.json
```

| 选项 | 说明 |
|---|---|
| `--config <file>` | 从 TOML 载入完整配置（与 `--preset` 二选一） |
| `--preset <names>` | 逗号分隔的预设名，可重复 |
| `--peer <ip:port>` | 客户端模式的目标地址（`--role connect` 时必填） |
| `--role <listen\|connect\|auto>` | 客户端/服务端角色；所有平台都可任选。缺省 `auto`：给了 `--peer` 就是 `connect`，否则 `listen` |
| `--synthetic` | 用合成源/空输出替代真实设备（CI、无设备机器） |
| `--duration-secs <n>` | 到时自动结束 |
| `--status-file <path>` | 状态文件路径，默认 `micweave-status.json` |
| `--aec` | 在采集类路由前插入 AEC 阶段，并置 `aec.enabled = true` |
| `--aec-delay-ms <f>` | 手填的参考延迟覆盖值（正常不需要：引擎自动估计） |
| `--input-device <name>` | 把所有采集类端点（`mic` / `loopback`）绑定到该设备 |
| `--output-device <name>` | 把所有播放类端点（`speaker` / `virtual_mic`）绑定到该设备 |
| `--model <dir>` | LocalVQE 模型目录；缺省用内置 PFDAF（纯 CPU、自动参考对齐） |
| `--gpu` | LocalVQE 走 CUDA 后端（仅配置了 `--model` 时才有意义） |

运行中会周期性写状态文件；结束时逐条打印路由实际解析到的设备
（`route <name> device=<resolved> state=ok|degraded hotplug=<n>`）与 `SessionReport` JSON。
Ctrl-C 优雅停止。

### 2.4 `status`

```bash
micweave status
micweave status --json --status-file /tmp/status.json
```

人类可读输出包含：会话名、pid、运行时长、采样格式、每条路由的
`frames/underruns/concealed`、设备与 `device_state`（`ok` / `degraded`）、
热插拔事件数、tick 延迟分位数、网络地址与丢弃计数。

### 2.5 `aec`

```bash
micweave aec bench --frames 500      # 默认引擎（PFDAF）每 hop 处理耗时、实时倍数、是否在 16 ms 预算内
micweave aec probe --model /opt/localvqe/v1.4-aec --gpu
```

`bench` 跑的就是通话里实际使用的引擎（内置 PFDAF，纯 CPU）。
`probe` 输出：桥接库是否找到、候选路径、请求的后端、**实际选中的后端与引擎**、
hop size 与采样率。没有桥接库时会明确显示回退到 NLMS。

### 2.5.1 `calibrate`

```bash
# 真实设备：从输出设备播放 chirp，从输入设备回采，测回环延迟
micweave calibrate --input-device "Microphone" --output-device "Headphones"
# 无硬件时验证算法闭环（合成回环，模拟 120 ms 回声）
micweave calibrate --synthetic --simulated-delay-ms 120 --json
```

默认**连续测三轮并取平均**（`--rounds 3`，可改），因为单次测量容易被一次点击声或
设备缓冲抖动带偏。输出会逐个列出每轮结果，再给出平均值、极差与置信度，并给出可直接
复制的 `micweave start ... --aec-delay-ms <建议值>` 命令。

> 校准是一次**手动**动作：GUI 里「测量回声延迟」按钮只有在会话启动且网络握手成功后
> 才可点击（此时远端参考信号真实存在）；CLI 由用户显式执行。测量原理与验证边界见
> `docs/latency-budget.md` 2.3.1。

### 2.6 `latency`

```bash
micweave latency --seconds 5 --delay-ms 20 --jitter-ms 5 --loss 0.02 --reorder 0
```

在合成链路上注入延迟/抖动/丢包/乱序，输出 p50/p95/p99 与预算判定。
口径见 [latency-budget.md](latency-budget.md)。

### 2.7 `netem`

```bash
micweave netem simulate --packets 1000 --loss 0.02 --jitter-ms 5 --reorder 0.01
micweave netem proxy --listen 127.0.0.1:5000 --target 127.0.0.1:47777 --loss 0.02
```

`simulate` 离线跑包序列并给出统计；`proxy` 是双向 UDP 损伤代理，
把客户端连到代理端口再转发给真实服务端，用于复现弱网。

### 2.8 `virtual`

```bash
micweave virtual list
micweave virtual create                 # Linux: pw-loopback；Windows/macOS: 报告已装设备
micweave virtual destroy --name "MicWeave Virtual Mic"
micweave virtual backend status
micweave virtual backend install        # macOS: brew install blackhole-2ch
micweave virtual backend uninstall
```

Windows **不会创建任何设备**，只检测用户安装的第三方虚拟声卡；细节见
[virtual-audio.md](virtual-audio.md)。

### 2.9 `check`

```bash
micweave check --config micweave.toml
```

校验配置、平台能力与 AEC 可用性，失败时给出具体原因。

### 2.10 `diag`

```bash
micweave diag                                  # 输出到 stdout
micweave diag --output micweave-diag.json      # 写入文件，便于附在问题反馈里
micweave diag --config micweave.toml --status-file /tmp/status.json
```

导出支持包：版本与构建信息、平台能力、输入/输出设备名、配置校验结果（有效/错误原因/
路由与 AEC 设置）、会话状态文件内容。**不包含任何音频**，并且：

- IPv4 只保留前两段（`192.168.1.10:5000` → `192.168.x.x:5000`，回环地址保留原样）；
- IPv6 最多保留前两组（`::1` 保留原样）；
- 用户家目录替换为 `~`（`C:\Users\<name>`、`/home/<name>`、`/Users/<name>`）。

细节见 [privacy.md](privacy.md)。

### 2.11 桌面 GUI（`micweave-gui`）

```bash
cargo run -p micweave-gui      # 或运行打包后的 micweave-gui
```

同一套引擎与配置 schema 的图形界面。会话内部是「多源 × 多目的地」的音频图：采集源、每个
客户端的上行音频都是源，本机扬声器/虚拟麦克风、每个客户端都是目的地，界面上的勾选框就是
在运行时增删它们之间的转发边（不重连、不重建会话）。

左侧面板：

- **本机输出**：一份设备列表（不再有「输出设备」和「虚拟麦克风」两个一模一样的下拉，也**不再**
  判断哪台是虚拟声卡、不提示它是否存在——只如实枚举系统里的设备）。用途是「对端的声音放给谁」：
  选扬声器/耳机＝自己听；选虚拟声卡＝把对端声音当麦克风喂给别的应用；
- **回声消除**：开关。引擎固定为内置 PFDAF（纯 CPU，分区块频域自适应滤波），**参考延迟由
  引擎自动估计**（搜索上限 1000 ms），界面不再有 CPU/GPU 后端选择，也没有手填延迟的输入框。
  参考 = **该客户端选定的系统回环设备**（电脑实际放出来的声音），近端 = 该客户端上传的音频，
  **与本机麦克风无关**；
- **传输**：`服务端（监听）` / `客户端（连接）` 角色、对端地址、监听端口，
  以及 `连接` / `断开`。

右侧状态面板：

- **本机采集**：勾选即开始采集（默认不采集）。下面是一个**设备下拉框**，麦克风与系统回放
  （桌面混音）排在同一个列表里，不需要先选「哪一类」；采集设备在连接前选择，改设备要重连。
  **勾选采集之后**才会出现「这份声音推给哪些客户端」的多选框；本机是客户端时不显示客户端
  列表（直接推给服务端）。
- **客户端**（服务端为主，客户端只会看到一条「服务端」）：每客户一行，显示
  `#编号 名字 (地址)`、电平条、`↑/↓ kbit/s` 实时网速，以及「去向」单选下拉。去向只有
  **三选一**，外加一个「暂不输出」：**指定输入设备**（写进虚拟声卡，系统里出现一个麦克风，
  `sink:virtual_mic|<设备>`）、**指定输出设备**（扬声器 / 耳机，本机听，
  `sink:speaker|<设备>`），或**转发给另一个客户端**（独立流，不做混音广播）。
  三者互斥：同一个客户端在任一时刻只有一个落地目标，换一个就自动关掉原来那个（引擎层同样
  强制，不存在组合）。设备**只枚举一次**：程序不检测哪台是虚拟声卡，只如实列出全部输出端点，
  由用户按名字自己选（写进虚拟声卡的播放端点，对应的录音端点就是麦克风）。
  这一行的**电平条显示的是「处理后」那一路**（AEC + 音量之后的信号，状态字段
  `processed_level_db`），**不是**原始上行；**音量滑块**也只有一个，作用就是这一路的增益
  （0–200%，默认 100%），拖动即时生效、不需要重连。**采集端（手机 / 本机采集）那一侧看到的
  是原始电平**（采集路由的 `level_db`，进 AEC 之前）。状态的内存副本 10 Hz 刷新（界面读的是
  它），状态**文件**仍按 1 s 落盘（外部工具读它）；界面按 20 Hz 重绘并对电平做指数平滑，
  因此电平表是连续变化的，而不是一秒跳一格。
- **回声测试在客户端行里**：每个客户端各有一个「测试回声」按钮和「测试输出」设备下拉，
  测出的延迟按客户端分别显示（每个客户端的回声路径不同）。算法是 GCC-PHAT（白化互相关 +
  多峰候选 + 多轮投票），结果显示候选延迟、置信度（主峰/次峰）、投票一致性与旧算法置信度对比。
  该测量只用于**信息展示**：AEC 的参考延迟由引擎自动估计（客户端行里同处显示自动估计值与
  置信度），不需要把测量值填进配置。
- **通讯数据测试**：点一次跑一轮（1000 包 / 200 pps ≈ 5 s），**轮次进行中按钮禁用**，
  对端只产出一个文件 `micweave-linktest-<轮次>-<时间>.jsonl`（在**接收端**的程序运行目录，
  `MICWEAVE_LINKTEST_DIR` 可覆盖）。逐包记录序号、字节、发送/接收时间、单向延迟、重复/乱序，
  并用可复现填充**校验载荷一致性**；汇总行给出丢包（按声明总包数算，含损坏包）、损坏、重复、
  乱序、抖动、时钟偏移与偏差 ppm、相对延迟 min/mean/max。两端时钟不同步时请以「相对延迟 +
  时钟偏移」为准。
- **默认不采集**：会话连接成功后本机采集是**关闭**的，设备也没有被打开（系统不会显示麦克风
  被占用）；点「开始采集」才打开设备，再点一次立即释放。
- **管线诊断（屏幕）**：面板给出采集帧率/期望帧率、实时比、发送与接收包率、抖动缓冲深度、
  PLC 补偿占比、播放缓冲与欠载、tick 间隔与慢 tick 次数，用一句结论指出瓶颈落在哪一级。
  两个读法要记住：**实时比的分母是「采集开启时长」**（不是会话时长），并且 `empty_reads`
  偏高是正常的（2 ms tick 对上 10～20 ms 设备回调），它本身不代表丢音；详见
  [实时音频约束](realtime-audio.md) 的 1.5 节。
- **AEC 自检**：状态面板底部一块，直接摊开引擎级诊断——引擎名与算法延迟、**自动估计的参考
  延迟 + 置信度 + 估计/采信次数**、滤波器尾巴（`12 × 16 ms = 192 ms`）、ERLE（含「只算线性
  滤波器」的值）、双讲占比、参考削波占比、相干度，并把最近约 4 s 的 ERLE 曲线画成折线；
  旁边的 **「导出 AEC 自检报告」** 与「导出诊断报告」同源（同一份文件）。
- **诊断报告（回声消除主题）**：点 **「导出诊断报告」** 生成
  `micweave-pipeline-<时间戳>.md`（程序运行目录，`MICWEAVE_LINKTEST_DIR` 可覆盖），正文按
  **回声路径（自动估计延迟/置信度/滤波器尾巴）→ 消回效果（ERLE 当前/均值/最小/最大 + 曲线 +
  只算线性滤波的值）→ 参考信号质量（参考/麦克风电平、静音占比）→ 非线性与双讲（双讲占比、
  参考削波、相干度）→ 建议动作** 组织；通用管线指标压成一张附表（只用于排除「根本没收/没发」），
  末尾附完整状态 JSON。状态文件里对应的字段是 `aec`（含 `aec.engine` 诊断块）与 `pipeline`。
  「回声路径」里有一节 **AEC 输出路径（先看这里）**：近端（= 该客户端上行）输入样本数 vs 输出
  样本数、重采样比例、补零/超丢样本、输出与近端的互相关与对齐延迟。**开了 AEC 反而听不清时先看
  这一节**——样本数不等、比例不是 3.000、互相关 < 0.5，说明是输出路径把声音做坏了，而不是消回不够；
  报告还会按客户端列出**参考设备**（该客户端选定的系统回环设备 / 实际打开的设备名 / 已采多少
  样本 / 换过几次）与必须显式写明的状态：**无参考 → 未处理**（回环打不开或一直没采到样本，
  AEC 整条透传，不假装已消；打不开时把具体错误——例如设备被别的程序独占——写在那一行）；
  「附：链路快照」里的 **采集设备** 一行给出设备名、电平、打开/失败次数与空读比例——
  注意本机采集**与 AEC 无关**（参考取输出设备、近端取客户端上行），服务端不采集时这一行是空的，
  属正常；
  「路由」一节还会列出每个本机目的地上每一路混音道（帧数 / 期望帧数），据此判断 AEC 结果是否
  与原始音频叠在同一个设备上。播放写出超过 1.2 倍实时（20 ms 帧即 > 60 帧/秒）时，
  「链路快照」会追加警示：那是「断断续续、像颤音、延迟约 2 s」的直接指纹。
- 运行时统计：帧数 / 欠载 / 隐藏帧 / tick 延迟 / 网络吞吐 / AEC 引擎与 ERLE。

任意一端随时都可以采集，不再有「一方采集另一方让位」的限制。

- **角色**：`服务端（监听）` / `客户端（连接）`，与 CLI `--role` 等价，所有平台都能任选；
  服务端不需要填对端地址，对端在握手时学习，并可为每个客户端单独选去向。
- **语言**：默认跟随系统语言（中文环境中文、其余英文），标题栏的按钮可手动切换中/英文。
- **无控制台窗口**：Windows 发布版按 `windows_subsystem = "windows"` 链接，
  双击 `micweave-gui.exe` 不会弹出命令行窗口；`micweave.exe`（CLI）仍是控制台程序。

「回声消除」分组里的 **测量回声延迟** 在客户端面板（每客户端一个按钮 + 输出设备下拉），
因为每个客户端的回声路径与延迟都不同；按钮在**会话连接成功且对端正在采集**时才可点击，
命中后本机从该客户端选定的输出设备外放校准音，客户端麦克风采到后经网络回传，本机检测延迟
（3 轮取平均）。结果仅用于对照：**AEC 的参考延迟由引擎自动估计**，正常情况下不需要任何
手工配置（`aec.delay_ms` 只作为自动估计失效时的后备覆盖）。

### 2.12 Android 端（APK）

Android 只作为采集/播放端点（网络远端音频 → 扬声器，或麦克风 → 网络），不提供系统虚拟声卡。

构建（需要 SDK 34 + NDK r27 + JDK 17 + Gradle wrapper，详见
[platform-matrix.md](platform-matrix.md) 第 5 节）：

```powershell
cd mobile/android
.\gradlew.bat assembleDebug       # 调试包，AGP 用调试证书签名
.\gradlew.bat assembleRelease     # 发布包；未配置签名时用 AGP 调试证书签名（可直接 adb install）
```

安装与运行：

```powershell
adb install -r dist/android/micweave-0.2.0-release.apk
adb shell am start -n dev.micweave/.MainActivity
```

应用启动时会申请 `RECORD_AUDIO`；界面提供三项设置：

- **角色**：`服务端（监听）` → 路由 `capture-to-network` + `playback`（默认监听 UDP 47777，
  对端握手时学习，可同时接入多个客户端）；`客户端（连接）` → 同样的两条路由，需要在输入框
  填写对端 `host:port`。
- **语言**：默认跟随系统语言，按钮可在中文/英文之间切换。
- **会话**：点「启动会话」后请求音频焦点并开始收发；「查看设备」列出 CPAL 枚举到的输入/输出端点；
  「停止会话」释放麦克风与音频焦点。
- **客户端面板**：显示客户端数与每个客户端的电平、`↑/↓ kbit/s`。每行都有「本机播放」
  （`remote:N → playback`）；「推送本机采集」（`capture-to-network → remote:N`）只在**本机是
  服务端且已经开始采集**时出现——客户端形态下采集只有一个去向（服务端），不再需要这个复选框。
  开关即时生效，不重连。任一端随时都可以采集。
- **界面可滚动**：控件比一屏长，整页套在 `ScrollView` 里，下半部分（客户端面板、状态、
  诊断结论）不会再被屏幕截断。
- **通讯数据测试**：点一次跑一轮（1000 包 / 200 pps ≈ 5 s，按钮在这轮结束前禁用），
  对端只产出一个文件 `micweave-linktest-<轮次>-<时间>.jsonl`。
  探测包里带机型/系统/应用版本；**电脑端**会在它的程序运行目录生成
  `micweave-linktest-<轮次>-<时间>.jsonl`（一个文件，逐包记录 + 丢包/损坏/乱序/抖动/时钟偏差
  汇总），把这个文件交给他人即可分析链路质量。
- **导出诊断报告**：状态区显示采集帧率/期望、实时比、收发包率、PLC 占比、tick p95 与中文结论；
  点「导出诊断报告」写出一份 **回声消除主题**的报告
  `micweave-pipeline-<时间戳>.md`（回声路径 → ERLE → 参考信号质量 → 建议动作，附管线快照与
  完整状态 JSON），落在应用自己的可写目录
  （`Android/data/dev.micweave/files/`，界面会显示完整路径），随后可用「分享报告」通过系统
  分享面板发出。失败时界面会区分「会话未运行」与「目录不可写」。回声没消掉时优先看这份文件。

- **息屏 / 切后台继续运行**：连接成功后应用会以 `microphone` 类型的前台服务常驻（状态栏有
  「MicWeave 会话进行中」通知），并持有 CPU 唤醒锁与 Wi-Fi 高性能锁，因此**息屏后连接与采集
  都不断**。要停止请点「断开」（或把任务从最近任务里划掉）。Android 13+ 会一并申请通知权限，
  拒绝后服务仍在跑，只是看不到常驻通知。

已知限制：

- 来电等音频焦点被抢占时自动停止会话，不会崩溃。
- 不打包 x86_64 ABI，模拟器需要自行加 ABI 与 Rust target。
- 系统声音采集（loopback）与虚拟麦克风在 Android 上无法实现，原因见
  [platform-matrix.md](platform-matrix.md) 5.5。

调试自动化（仅 `debuggable` 构建生效，release 包会忽略这些 extra）：
模拟器/自动化环境里 `adb shell input tap` 常常点不动应用界面（如 MuMu 用独立显示窗口），
可以用 intent 直接指定角色与对端并自动启动会话：

```powershell
# 客户端采集→发送：连到 10.0.2.2:47777（模拟器 NAT 下的宿主机）
adb shell am start -n dev.micweave/.MainActivity --ez micweave.autostart true `
  --es micweave.role connect --es micweave.peer 10.0.2.2:47777

# 客户端只收不发（验证 接收→解码→AAudio 播放）
adb shell am start -n dev.micweave/.MainActivity --ez micweave.autostart true `
  --es micweave.role connect --es micweave.peer 10.0.2.2:47777 --es micweave.route play

# 日志：Rust 引擎的 tracing 已转到 logcat
adb logcat -s micweave
```

## 3. 配置文件
```toml
[session]
name = "desk"
sample_rate = 48000      # 8000/12000/16000/24000/48000
channels = 1             # 1 或 2
frame_ms = 20            # 10/20/40/60

[transport]
bind = "0.0.0.0:47777"   # 本地绑定
role = "connect"         # connect（客户端）| listen（服务端）| auto（默认：看 peer）
peer = "192.168.1.9:47777"  # connect 角色必填；listen 角色必须留空
stream_id = 1
bitrate_bps = 32000
fec = true
jitter_target_ms = 40
keepalive_ms = 1000
shared_key = "至少八个字符"   # 可选；为空则不做握手鉴权

[aec]
enabled = true           # 客户端默认是否启用 AEC（桌面界面已无总开关，只能按客户端勾选；
                         # 移动端把这一项当作「本机默认开启」）
# backend / model_path 只对 LocalVQE 有效；缺省（省略 model_path）用内置 PFDAF（纯 CPU）
model_path = "/opt/localvqe/v1.4-aec"
bypass = false
delay_ms = 0.0           # 初始延迟，正常保持 0：参考延迟由引擎自动估计（界面的「测试回声」会按客户端写回实测值）

[[routes]]
name = "mic-to-virtual"
source = { kind = "mic" }
processing = [ { kind = "resample", target_rate = 16000 } ]
sink = { kind = "virtual_mic" }

[[routes]]
name = "net-in"
source = { kind = "network" }
sink = { kind = "speaker" }
```

### 3.1 端点类型

| `kind` | 可作为 source | 可作为 sink | 说明 |
|---|---|---|---|
| `mic` | ✅ | ❌ | 麦克风，`device` 可选 |
| `loopback` | ✅ | ❌ | 系统声音，`device` 可选 |
| `speaker` | ❌ | ✅ | 扬声器/耳机 |
| `virtual_mic` | ❌ | ✅ | 虚拟麦克风（Windows 走第三方设备） |
| `network` | ✅ | ✅ | source = 监听端，sink = 发送端 |
| `null` | ❌ | ✅ | 丢弃数据（自检） |
| `test_tone` | ✅ | ❌ | 合成正弦，`frequency_hz` / `amplitude` |

### 3.2 处理阶段

| `kind` | 参数 | 说明 |
|---|---|---|
| `aec` | — | 回声消除（16 kHz / 256 hop） |
| `resample` | `target_rate`（8000–192000） | 采样率转换 |
| `drift_compensation` | — | 时钟漂移补偿 |
| `gain` | `db` | 增益 |

配置严格校验（未知字段直接报错），常见错误见 [troubleshooting.md](troubleshooting.md)。

## 4. 六种路由预设

| 预设 | 链路 | 典型用途 |
|---|---|---|
| `mic-to-virtual-mic` | 麦克风 → 虚拟麦克风 | 把本机麦克风共享给会议软件 |
| `mic-to-speaker` | 麦克风 → 扬声器 | 本机监听、AEC 自测 |
| `speaker-to-virtual-mic` | 系统声音 → 虚拟麦克风 | 把系统声音当麦克风共享 |
| `speaker-to-speaker` | 系统声音 → 扬声器 | 系统声音中继 |
| `local-loopback` | 麦克风 → 扬声器 | 链路自检 |
| `network-to-virtual-mic` | 网络 → 虚拟麦克风 | 接收远端音频并暴露为麦克风 |

## 5. AEC 使用建议

- AEC **按客户端**运行，两条信号的定义是全套文档/界面/报告统一的一套：
  **参考** = **该客户端选定的系统回环设备**的回放混音（电脑实际放出来的声音）；**近端** =
  该客户端**上传并解码后的音频**（人声 + 房间里被它收回去的外放声 + 环境噪声）。
  **两者都不是本机麦克风**——服务端电脑通常没有麦克风，
  AEC 也完全不需要它。因此每个客户端都有自己的参考设备、延迟估计、滤波器与 ERLE，互不影响。
- **参考设备按客户端各选一个**：在「AEC（本客户端）」勾选框**旁边**的下拉框里选，
  候选 = **系统默认（跟随默认播放设备）+ 全部输出设备**。参考与该客户端的声音落到哪里**无关**；
  运行中换设备**立即生效**（不重连），切换后滤波器重置，状态与报告会提示「正在重新对齐」。
- 界面在「客户端」面板里每客户端一行：勾选「AEC（本客户端）」、选参考设备、看自动估计
  延迟/置信度/ERLE，以及**参考设备 / 参考样本数 / 正在重新对齐**。
  桌面端**没有**「默认对客户端启用」总开关，`aec.enabled` 只对移动端/配置文件生效。
- **无参考 = 未处理**：参考回环打不开（设备不存在、被别的程序独占、被禁用）或一直没采到样本时，
  `reference_frames = 0`，AEC 原样透传，界面与报告都直接写「未处理」，绝不假装已经消了。
  界面按情况分三种文案：**打不开**（后面带 WASAPI 的具体错误，例如 `0x8889000A` 设备被独占）、
  **已打开但还没采到样本**（那台设备上暂时没有声音在放）、**还没打开**（正在按退避重试）；
  诊断报告里同一原因写在每个客户端那一行与「无参考」小节。
- **AEC 是本地处理**：消完回声的上行按该客户端那一行**唯一的**「去向」落地（指定输入设备 /
  指定输出设备）或转发（另一个客户端），三选一互斥，**不会编码后回传给该客户端自己**。
  勾上 AEC 不会让该客户端多收一个字节。
- **勾 AEC 不再打开本机麦克风**：参考取系统回环、近端取客户端上行，「开始采集」只负责
  「把本机采集推给勾选的客户端」，两者互不依赖；勾 AEC 本身不产生任何发往对端的数据
  （去向里显式含别的客户端时才有转发流）。
- 想消掉「回声」只需两件事：勾上该客户端的 AEC，且**那台参考设备真的在出声**
  （选「系统默认」即跟随默认播放设备；常见错误是把参考选在一台静音的虚拟声卡上，
  而声音其实从扬声器出来）。
- 路由上的 `processing = [ { kind = "aec" } ]` 不再是 AEC 的落点（保留只为兼容旧配置，
  不会插处理阶段），`aec.use_loopback_reference` 已移除。
- 关闭 AEC 最快的方式是 `--config` 中设 `bypass = true`，无需改动路由。
- 默认引擎 PFDAF 覆盖 **192 ms** 回声尾巴（12 × 16 ms），并**自动估计参考-近端延迟**，
  **搜索上限 1000 ms**（参考与近端之间隔着设备缓冲 + 系统混音 + 网络抖动缓冲，500 ms 不够用）。
  1000 ms 的延迟由环形缓冲承担，**不增加滤波器抽头**；代价是每个客户端约 270 KB 常驻内存
  与每秒一次的对齐搜索（单核个位数毫秒）。正常不需要手填 `aec.delay_ms`；「测试回声」的实测值
  会作为该客户端的初始延迟下发。
- 低端 CPU 上先跑 `micweave aec bench`，确认 p95 在 16 ms 以内（Windows release 实测
  p50 0.047 ms / p95 0.057 ms / p99 2.32 ms，实时倍数约 191×）。多客户端时按 N 倍估算
  （10 个客户端仍在 1 ms/帧以内），每客户端约 150 KB 常驻内存（加上参考环形缓冲约 270 KB）。
- 想量化效果就导出「AEC 自检报告」：报告按客户端列出自动估计延迟与置信度、ERLE、参考
  削波占比、**参考设备（选择 / 实际打开）、换过几次参考、音量、去向、原始与处理后电平**，
  并给出下一步该查什么。**报告里不设 dB 门槛**：验收口径是你实际听到的结果，ERLE 之类的
  数字只用于定位问题（颤音、破音、断续、卡顿在数字里看不出来）。
- 导出时同时把每个客户端的**参考/近端原始 PCM** 写在报告旁边：**原始采样率**（48 kHz 会话
  就是 48 kHz，不重采样、不调增益）· 16 bit · 单声道 WAV，各保留最近 10 s；其中
  `-ref.wav` 是**该客户端选定的系统回环采样**（电脑实际放出来的声音），`-mic.wav` 是
  **该客户端上传并解码后的音频（进 AEC 之前）**。两个文件名不变，含义已按新语义对齐，
  界面上取自哪一路完全一致。
  **不设总量上限**，覆盖掉的更早时间段会写进报告的「截断说明」，不会静默丢弃。
  想核对接线：`-ref.wav` 的电平应当与遥测 `reference_mean_level_db` 一致、样本数随
  `reference_frames` 增长；`-mic.wav` 应当与「客户端 #N 电平」、遥测 `mic_mean_level_db` 一致。
  `-mic.wav` 全是 0（rms −100 dBFS）意味着该客户端这段没上传音频，与「本机没在采集」无关。

## 6. 状态文件字段

| 字段 | 含义 |
|---|---|
| `pid` / `name` / `running` / `uptime_secs` | 进程与会话基本信息 |
| `session_format` | 采样率与声道 |
| `routes[].mode` | `local` / `network-out` / `network-in` |
| `routes[].underruns` | 源供给不足次数 |
| `routes[].concealed_frames` | PLC + FEC 恢复帧数 |
| `routes[].device` / `device_state` / `hotplug_events` | 绑定设备、`ok`/`degraded`、热插拔次数 |
| `tick_latency` | 单次调度耗时 p50/p95/p99 |
| `network` | 本地/对端地址与出站丢弃数 |
| `network.tx_kbps` / `rx_kbps` | 实时出站/入站速率（kbit/s，**只算音频负载**，不含 UDP/IP 包头与保活包）；界面按本端视角标注「发送 / 接收」 |
| `network.tx_streams[]` | **出站构成**：每条出站流一行（`label` 流名、`kind` = `push` 原始推流 / `aec` AEC 落地 / `forward` 客户端转发 / `linktest` 通讯测试、`stream_id`、`targets` 收件客户端、`bytes` 累计负载字节、`kbps`）。空闲会话这里应当没有任何非 0 行 |
| `aec` | 是否启用/旁路、实际引擎（`pfda-cpu` / `nlms-cpu` / `localvqe-*`）、手填 `delay_ms`、算法延迟、实时 `erle_db` |
| `aec.engine` | 引擎级诊断：`estimated_delay_ms` / `delay_confidence` / `delay_correlation` / `delay_peak` / `delay_accepts` / `delay_updates` / `delay_searches` / `erle_curve_db` / `erle_filter_db` / `double_talk_ratio` / `far_clip_ratio` / `coherence` / `headroom_db` / `headroom_achieved` / `partitions` / `tail_ms` / `frame_ms`（引擎不提供时为 `null`）；`headroom_db` 是麦克风噪声底法在线估计的**理论 ERLE 上限**，`headroom_achieved` 是已吃到的比例——**验收主指标**（≥0.9 达标，见 [troubleshooting.md](troubleshooting.md)）；延迟有两条采信证据（`delay_confidence` 主峰清晰度 / `delay_correlation` 主峰 lag 上的归一化互相关），`delay_accepts` 是采信次数、`delay_updates` 是真正改写的次数 |
| `pipeline` | 管线诊断：`capture` / `send` / `receive` / `decode` / `playback` / `loop_stats` 六级指标 + `verdict` 中文结论（详见 [troubleshooting.md §3.1](troubleshooting.md)）；`decode.jitter_*` 是抖动缓冲明细（入队/重复/过期/溢出/裁剪/重对齐/队列深度），`jitter_depth_ms` 是真实的排队时长（`pending_packets × frame_ms`） |
| `network.clients[]` | 每个客户端一行：`level_db` 是**原始上行**（解码后、进 AEC 之前）的电平，`processed_level_db` 是**处理之后**（AEC + 音量）那一路的电平（界面客户端行显示的是后者），外加 `rx/tx_kbps`、`destination`（唯一落地目标）与序号跳变计数 |

## 7. 退出码

| 码 | 含义 |
|---|---|
| 0 | 正常结束 |
| 非 0 | 配置错误、设备不可用、平台不支持等；stderr 有具体原因 |

> AI生成
