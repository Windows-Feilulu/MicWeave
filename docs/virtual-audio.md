# 虚拟声卡与系统 loopback 指南

本文档是 `5.1`–`5.12` 的平台说明书，也是代码中多处错误提示所指向的路径。
核心原则：**虚拟声卡不是“软件能凭空创建的东西”**，按平台分别采用成熟方案，
MicWeave 只做“设备检测 + 适配 + 路由”，不开发内核驱动。

## 1. Windows：复用用户已安装的第三方虚拟声卡

Windows 没有用户态 API 可以创建音频端点，因此 MicWeave **不提供、不分发、不签名任何内核驱动**。

### 1.1 需要用户做什么

1. 安装第三方虚拟音频设备（推荐 **VB-Audio Virtual Cable**，<https://vb-audio.com/Cable/>；
   也可用 VoiceMeeter、Virtual Audio Cable 等）。
2. 按厂商说明重启系统。安装成功后系统会多出一对端点：
   - 播放端：`CABLE Input (VB-Audio Virtual Cable)`
   - 采集端：`CABLE Output (VB-Audio Virtual Cable)`
3. 在需要录音的应用里把麦克风选为 **CABLE Output**。

### 1.2 MicWeave 做什么

- `micweave devices` 列出所有端点并标注默认设备。
- `micweave virtual list` 汇报检测结果：已装/未装、厂商、播放端名、采集端名。
- `micweave virtual backend status` 显示当前后端与推荐设备。
- 路由中 `sink = { kind = "virtual_mic" }` 时，引擎通过
  `windows::resolve_virtual_mic_sink()` 解析目标播放端：
  - 未显式指定 `device`：使用检测到的第一个已知虚拟播放端；
  - 显式指定：按名称打开该端点；
  - 都没找到：返回带安装引导的错误（不会崩溃，也不会静默降级成扬声器）。
- 已知设备名片段：`CABLE Input`、`VoiceMeeter Input`、`VoiceMeeter Aux Input`、
  `Virtual Audio Cable`、`Virtual Audio`、`VB-Audio`。
- 检测到播放端后，按 `Input → Output` 名称替换推断配对的采集端。

### 1.3 卸载

第三方设备由厂商卸载程序负责，例如 VB-CABLE 运行 `VBCABLE_Setup` 并选择
`Remove Driver`。MicWeave 不参与，`micweave virtual destroy` 会提示这一点。

### 1.4 系统 loopback

WASAPI shared-mode loopback（`AUDCLNT_STREAMFLAGS_LOOPBACK`）由
`micweave-audio::WasapiLoopbackSource` 实现，**不需要**虚拟声卡参与，
用于 `speaker-to-*` 预设与 AEC 的 far-end reference。

## 2. Linux：PipeWire 用户态节点

不需要内核模块。虚拟麦克风是一对 `pw-loopback` 节点：

```
应用/MicWeave ──▶ [Audio/Sink] "MicWeave Virtual Mic Sink"
                        │ (PipeWire 内部链接)
                        ▼
                  [Audio/Source] "MicWeave Virtual Mic" ──▶ 任意应用录音
```

```bash
micweave virtual create                 # 默认名 "MicWeave Virtual Mic"
micweave virtual create --name "共享麦克风" --json
micweave virtual list
micweave virtual destroy --name "MicWeave Virtual Mic"
```

- `create` 会 spawn `pw-loopback`，把记录（名称、sink 名、pid、backend）写到
  `$TMPDIR/micweave-virtual-<slug>.json`，进程 detach 后继续运行。
  `--foreground` 可让它在当前终端前台运行（Ctrl-C 结束）。
- `destroy` 读取记录并 `kill` 对应 pid，然后删除记录。
- 路由中 `virtual_mic` 默认绑定 `MicWeave Virtual Mic Sink`；
  未创建时引擎会报错并提示先执行 `micweave virtual create`。
- 依赖：`pipewire`、`pipewire-bin`（提供 `pw-loopback`、`pw-cli`、`pw-record`）。

### 系统 loopback（Linux）

采集某个 sink 的 monitor：`monitor_source("<sink>")` 生成 `<sink>.monitor`，
可用 `pw-record --target <sink>.monitor` 验证。桌面端默认 sink 的 monitor
即为“系统正在播放的声音”。

## 3. macOS：BlackHole HAL 插件

```bash
micweave virtual backend install      # 等价于 brew install blackhole-2ch
micweave virtual backend status
micweave virtual list                 # 检测 "BlackHole 2ch" 等设备
```

- BlackHole 是开源虚拟音频 HAL 插件，安装后系统出现 `BlackHole 2ch` / `16ch` 等设备。
- MicWeave 把音频播放进 BlackHole 设备，其他应用把 BlackHole 选为麦克风即可录音。
- 安装后通常需要重启 `coreaudiod`（`sudo killall coreaudiod`）或重启系统。
- 卸载：`micweave virtual backend uninstall`（`brew uninstall blackhole-2ch`）。
- **分发合规**：BlackHole 自带签名与公证，MicWeave 通过 Homebrew 引导用户安装，
  不重新分发其二进制；因此本项目自身不需要为音频驱动做签名/公证。
- 系统 loopback：BlackHole 回环，或 macOS 14+ 的 ScreenCaptureKit / process tap
  （`macos::screen_capture_available()` 判断可用性）。

## 4. Android / iOS：明确不提供系统虚拟声卡

移动操作系统不允许普通应用创建系统级音频端点，MicWeave 在移动端只作为
**采集端点** 与 **播放端点**：

- 采集：麦克风 → 编码 → 发送；
- 播放：接收 → 解码 → 扬声器/耳机；
- `virtual_mic` 端点在配置校验阶段即被拒绝，`micweave virtual` 子命令会给出
  “不提供系统虚拟声卡”的明确错误；
- Android 若要捕获系统输出，需要 `MediaProjection` 授权（后续可选项，不在当前范围）。

## 5. 端到端验证清单

| 平台 | 步骤 | 期望结果 |
|---|---|---|
| Windows | 装 VB-CABLE → `micweave virtual list` | 报告 `CABLE Input` / `CABLE Output` |
| Windows | `micweave start --preset network-to-virtual-mic --peer <远端>` | 远端声音出现在 CABLE Output，任意应用可录到 |
| Linux | `micweave virtual create` → `micweave virtual list` | 出现 `MicWeave Virtual Mic` source 与 Sink |
| Linux | `micweave start --preset mic-to-virtual-mic` | 应用录音收到本机麦克风 |
| macOS | `micweave virtual backend install` → `micweave virtual list` | 出现 `BlackHole 2ch` |
| macOS | `micweave start --preset network-to-virtual-mic` | 应用把 BlackHole 选为麦克风可听到远端 |

## 6. 常见问题

| 现象 | 原因 | 处理 |
|---|---|---|
| Windows 报 “no third-party virtual audio device” | 未安装或未重启 | 安装 VB-CABLE 并重启，再 `micweave virtual list` |
| Windows 虚拟麦克风有声音但音量很小 | 系统把 CABLE Input 设为默认播放且音量低 | 提高 CABLE Input 音量，或改用 VoiceMeeter 的混音路由 |
| Linux `pw-loopback not found` | 未装 pipewire-bin | `sudo apt install pipewire pipewire-bin` |
| Linux 设备消失 | `pw-loopback` 进程被结束 | 重新 `micweave virtual create` |
| macOS 找不到 BlackHole | 未安装或 coreaudiod 未刷新 | `micweave virtual backend install` 后重启 coreaudiod |
| 远端音频有回声 | 本机扬声器被麦克风拾取 | 开启 `--aec`，或使用 `--preset network-to-virtual-mic` 不走扬声器 |
