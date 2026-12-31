//! 界面文案（中文 / 英文）。
//!
//! 默认语言取自系统区域设置（`sys-locale`，Windows 读 `GetUserDefaultLocaleName`，
//! macOS/Linux 读 `NSLocale`/`LC_ALL` 等），用户可以在标题栏里手动切换，
//! 切换后立即重绘整个界面。
//!
//! 文案用 `(key, 中文, 英文)` 表存放：键名保持英文小写下划线，未知键回退为键名本身，
//! 这样漏翻译时界面上会出现可识别的键名而不是空白。

/// 支持的界面语言。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Lang {
    Zh,
    En,
}

impl Lang {
    /// 按系统语言选择默认值：中文环境用中文，其余一律英文。
    pub fn detect() -> Self {
        match sys_locale::get_locale() {
            Some(locale) if locale.to_ascii_lowercase().starts_with("zh") => Lang::Zh,
            _ => Lang::En,
        }
    }

    pub fn toggle(self) -> Self {
        match self {
            Lang::Zh => Lang::En,
            Lang::En => Lang::Zh,
        }
    }

    /// 语言名称本身用母语显示，方便用户在看不懂当前语言时也能切回来。
    pub fn label(self) -> &'static str {
        match self {
            Lang::Zh => "中文",
            Lang::En => "English",
        }
    }
}

/// `(key, 中文, 英文)`
const STRINGS: &[(&str, &str, &str)] = &[
    ("app_title", "MicWeave 控制面板", "MicWeave Control Panel"),
    ("language", "语言", "Language"),
    ("running", "运行中", "running"),
    ("stopped", "已停止", "stopped"),
    ("session", "会话", "Session"),
    ("route_preset", "路由预设", "Route preset"),
    // 预设说明：逐条解释当前预设到底做什么（采集源 / 发送方向 / 对端声音默认输出）。
    (
        "preset_desc_mic_to_virtual_mic",
        "采集本机麦克风（可选 AEC 消除对端回放），发送给对端；对端声音默认写入虚拟麦克风。",
        "Captures the local microphone (optional AEC) and sends it to the peer; peer audio goes to a virtual microphone by default.",
    ),
    (
        "preset_desc_mic_to_speaker",
        "采集本机麦克风（可选 AEC 消除对端回放），发送给对端；对端声音默认从扬声器播放。",
        "Captures the local microphone (optional AEC) and sends it to the peer; peer audio is played on the speakers by default.",
    ),
    (
        "preset_desc_speaker_to_virtual_mic",
        "采集系统正在播放的声音（loopback）发送给对端；对端声音默认写入虚拟麦克风。",
        "Captures system playback (loopback) and sends it to the peer; peer audio goes to a virtual microphone by default.",
    ),
    (
        "preset_desc_speaker_to_speaker",
        "采集系统正在播放的声音（loopback）发送给对端；对端声音默认从扬声器播放。",
        "Captures system playback (loopback) and sends it to the peer; peer audio is played on the speakers by default.",
    ),
    (
        "preset_desc_local_loopback",
        "本机自测：麦克风采集后发送给对端，对端声音从扬声器播放（不写入虚拟麦克风）。",
        "Local self test: microphone audio is sent to the peer and peer audio is played on the speakers (no virtual microphone).",
    ),
    (
        "preset_desc_network_to_virtual_mic",
        "纯接收：只把对端声音写入虚拟麦克风；本机不点「开始采集」就不会向外发送麦克风。",
        "Receive only: peer audio is written to a virtual microphone; nothing is sent unless you press \"Start capture\".",
    ),
    ("input_device", "采集设备（麦克风）", "Capture device (microphone)"),
    ("output_device", "输出设备（扬声器）", "Output device (speakers)"),
    ("no_input_device", "<无输入设备>", "<no input device>"),
    ("no_output_device", "<无输出设备>", "<no output device>"),
    ("refresh_devices", "刷新设备", "Refresh devices"),
    ("output_endpoint", "对端声音输出：", "Peer audio output:"),
    (
        "write_virtual_mic",
        "写入虚拟麦克风（把对端声音当作麦克风给其他应用）",
        "Write to a virtual microphone (expose peer audio as a microphone)",
    ),
    ("virtual_mic_device", "虚拟麦克风设备：", "Virtual microphone device:"),
    (
        "virtual_mic_unavailable",
        "当前平台/环境不能写入虚拟麦克风（已改用扬声器输出）：",
        "A virtual microphone is not available here (falling back to speakers):",
    ),
    ("virtual_mic_enabled_hint", "对端声音写入所选虚拟麦克风，扬声器输出关闭。", "Peer audio goes to the selected virtual microphone; speakers stay silent."),
    ("echo_cancellation", "回声消除", "Echo cancellation"),
    ("enable_aec", "启用 AEC（远端参考信号）", "Enable AEC (far-end reference)"),
    ("backend_cpu", "CPU（NLMS / LocalVQE CPU）", "CPU (NLMS / LocalVQE CPU)"),
    ("backend_gpu", "GPU（LocalVQE CUDA）", "GPU (LocalVQE CUDA)"),
    (
        "gpu_hint",
        "LocalVQE 推理库缺失时自动回退 CPU。",
        "Falls back to CPU automatically when the LocalVQE bridge is missing.",
    ),
    ("far_end_delay", "远端参考延迟（毫秒）：", "Far-end reference delay (ms):"),
    ("measure_delay", "测量回声延迟", "Measure echo delay"),
    (
        "measure_hint",
        "需「已连接且对端正在采集」：点击后本机通过所选输出设备外放校准音，对端麦克风录到后经网络回传，本机检测延迟（3 轮取平均）。",
        "Requires a connected peer that is capturing: the probe is played on the selected output device, recorded by the peer microphone and sent back over the network; three rounds are averaged.",
    ),
    (
        "measure_locked",
        "校准仅在连接成功后可用（会话未连接）。",
        "Calibration is available after the connection is established.",
    ),
    (
        "measure_locked_peer",
        "校准需要对端正在采集：请让对方点击「开始采集」，本机再从扬声器外放校准音。",
        "Calibration needs the peer to capture: ask the other side to press \"Start capture\" first.",
    ),
    ("calibrating", "正在测量回声延迟（外放 → 对端麦克风 → 网络回传）…", "measuring echo delay (speaker → peer microphone → network)…"),
    ("calibration_busy", "已有校正在进行", "a calibration is already running"),
    ("calibration_note", "校准详情：", "calibration detail:"),
    ("transport", "传输", "Transport"),
    ("role", "角色", "Role"),
    ("role_server", "服务端（监听）", "Server (listen)"),
    ("role_client", "客户端（连接）", "Client (connect)"),
    (
        "role_hint",
        "客户端/服务端只决定谁发起连接，与采集方向无关：连接成功后任一端都能点「开始采集」。",
        "Client/server only decides who dials; either side can press \"Start capture\" once connected.",
    ),
    ("peer_label", "对端地址（host:port，客户端必填）：", "Peer address (host:port, required for client):"),
    ("peer_disabled", "服务端模式下自动学习对端，无需填写。", "A server learns the peer automatically."),
    ("listen_port", "监听端口：", "listen port:"),
    (
        "listen_port_local",
        "本端端口：临时分配（客户端不应与服务端抢同一端口）",
        "local port: ephemeral (a client must not compete with the server for the same port)",
    ),
    ("synthetic", "合成源/汇（无需声卡）", "Synthetic source/sink (no audio hardware)"),
    ("connect", "连接", "Connect"),
    ("disconnect", "断开", "Disconnect"),
    ("capture_start", "开始采集", "Start capture"),
    ("capture_stop", "停止采集", "Stop capture"),
    ("capture_started", "已开始采集：本机声音实时发送给对端", "capture started: local audio is sent to the peer"),
    ("capture_stopped", "已停止采集", "capture stopped"),
    (
        "capture_peer_busy",
        "对端正在采集，本机只输出对端声音，不再发送",
        "The peer is capturing; this side only plays peer audio",
    ),
    (
        "capture_needs_connection",
        "请先连接对端，再点击「开始采集」",
        "Connect to the peer before capturing",
    ),
    // 状态横幅（顶部一眼可见）。
    ("state_idle", "未连接：点「连接」开始", "Not connected: press \"Connect\""),
    ("state_connecting", "正在连接 {peer} …", "Connecting to {peer} …"),
    (
        "state_listening",
        "正在监听端口 {port}，等待对端连接",
        "Listening on port {port}, waiting for the peer",
    ),
    (
        "state_connected_idle",
        "已连接 {peer}，等待一方点击「开始采集」",
        "Connected to {peer}; press \"Start capture\" on one side",
    ),
    (
        "state_capturing",
        "本机正在采集并发送到 {peer}",
        "Capturing and sending to {peer}",
    ),
    (
        "state_peer_capturing",
        "对端正在采集，本机输出到 {device}",
        "Peer is capturing; playing to {device}",
    ),
    ("state_failed", "连接失败：{reason}", "Connection failed: {reason}"),
    ("state_error", "出错：{reason}", "Error: {reason}"),
    ("status_file", "状态文件：", "status file:"),
    ("live_status", "实时状态", "Live status"),
    ("no_session", "当前没有运行中的会话。", "No session running."),
    ("format", "格式：", "format:"),
    ("tick_latency", "tick 延迟：", "tick latency:"),
    ("network", "网络：", "network:"),
    ("listen_addr", "监听地址：", "listen address:"),
    ("peer_addr", "对端地址：", "peer address:"),
    ("rx_frames", "接收帧数：", "received frames:"),
    ("last_packet", "上次收到音频：", "last packet:"),
    ("never", "从未收到", "never"),
    ("ms_ago", " 毫秒前", " ms ago"),
    ("capture_state", "本机采集：", "local capture:"),
    ("peer_capture_state", "对端采集：", "peer capture:"),
    ("aec_stage_latency", "算法延迟", "algorithmic latency"),
    ("aec_delay", "参考延迟", "reference delay"),
    ("on", "开", "on"),
    ("off", "关", "off"),
    ("dropped", "出站丢帧：", "dropped outbound:"),
    ("throughput", "实时网速：", "throughput:"),
    ("total_bytes", "累计流量：", "total traffic:"),
    ("waiting_peer", "等待对端", "waiting"),
    ("col_route", "路由", "route"),
    ("col_mode", "模式", "mode"),
    ("col_level", "电平", "level"),
    ("col_frames", "帧数", "frames"),
    ("col_underruns", "欠载", "underruns"),
    ("col_concealed", "隐藏帧", "concealed"),
    ("col_device", "设备", "device"),
    ("session_started", "会话已启动", "session started"),
    ("session_stopped", "会话已停止", "session stopped"),
    ("session_active", "已有会话在运行，请先停止", "a session is already active; stop it first"),
    ("routes_count", "条路由", "route(s)"),
    ("uptime", "已运行", "uptime"),
    ("echo_delay_result", "回声延迟", "echo delay"),
    ("rounds_avg", "轮平均", "round average"),
    ("confidence", "置信度", "confidence"),
    ("spread", "极差", "spread"),
    ("config_invalid", "配置无效：", "config invalid:"),
    ("calibration_failed", "校准失败：", "calibration:"),
    ("worker_stopped", "校准线程已退出", "calibration worker stopped"),
    ("device_error", "设备枚举失败：", "device enumeration failed:"),
];

/// 取文案；未知键回退为键名。
pub fn t(lang: Lang, key: &str) -> &str {
    match STRINGS.iter().find(|(k, _, _)| *k == key) {
        Some((_, zh, _)) if lang == Lang::Zh => zh,
        Some((_, _, en)) => en,
        None => key,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_key_has_both_languages() {
        for (key, zh, en) in STRINGS {
            assert!(!zh.is_empty(), "{key} has no Chinese text");
            assert!(!en.is_empty(), "{key} has no English text");
        }
    }

    #[test]
    fn lookup_switches_language() {
        assert_eq!(t(Lang::Zh, "measure_delay"), "测量回声延迟");
        assert_eq!(t(Lang::En, "measure_delay"), "Measure echo delay");
        // 未知键回退为键名，便于发现漏翻译。
        assert_eq!(t(Lang::En, "not_a_real_key"), "not_a_real_key");
    }

    #[test]
    fn toggle_flips_language() {
        assert_eq!(Lang::Zh.toggle(), Lang::En);
        assert_eq!(Lang::En.toggle(), Lang::Zh);
    }

    #[test]
    fn every_preset_has_a_description() {
        // 每个路由预设都要有中英说明，界面上才能解释清楚它做什么。
        for key in [
            "preset_desc_mic_to_virtual_mic",
            "preset_desc_mic_to_speaker",
            "preset_desc_speaker_to_virtual_mic",
            "preset_desc_speaker_to_speaker",
            "preset_desc_local_loopback",
            "preset_desc_network_to_virtual_mic",
        ] {
            assert_ne!(t(Lang::Zh, key), key, "{key} has no Chinese text");
            assert_ne!(t(Lang::En, key), key, "{key} has no English text");
        }
    }
}
