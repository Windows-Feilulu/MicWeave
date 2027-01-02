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
    ("capture_source", "采集源：", "Capture source:"),
    (
        "source_loopback",
        "系统输出（桌面混音）",
        "System output (desktop mix)",
    ),
    (
        "capture_device",
        "采集设备",
        "Capture device",
    ),
    (
        "capture_device_hint",
        "下拉框里是全部可采集设备（麦克风与系统回放混在一起）。采集设备在连接前选择，改设备需要重连。",
        "The list holds every capturable device (microphones and system playback together). Pick it before connecting; changing it needs a reconnect.",
    ),
    (
        "capture_direct_to_server",
        "客户端模式：采集的声音直接推给服务端，不需要选择客户端。",
        "Client mode: captured audio goes straight to the server, no client selection needed.",
    ),
    ("local_capture", "本机采集", "Local capture"),
    (
        "capture_dest_hint",
        "勾选这份声音要推给哪些客户端（服务端可随时增删，不影响已建立的连接）。",
        "Tick the clients this audio is forwarded to; changes apply live without reconnecting.",
    ),
    ("clients", "客户端", "Clients"),
    ("no_clients", "当前没有客户端连接。", "No client connected yet."),
    ("client_label", "客户端", "client"),
    ("client_destination", "去向：", "destination:"),
    ("volume", "音量", "volume"),
    ("dest_local_output", "本机输出", "local output"),
    ("dest_forward_to", "转发给", "forward to"),
    ("dest_none", "暂不输出", "no output"),
    ("dest_input_device", "指定输入设备", "input device"),
    ("dest_output_device", "指定输出设备", "output device"),
    (
        "dest_group_input_device",
        "指定输入设备：写进虚拟声卡 → 系统里出现一个麦克风",
        "Input device: write into a virtual audio device → it shows up as a microphone",
    ),
    (
        "dest_group_output_device",
        "指定输出设备：扬声器 / 耳机（本机听）",
        "Output device: speakers / headphones (listen locally)",
    ),
    ("dest_group_forward", "转发给另一个客户端", "Forward to another client"),
    (
        "client_dest_hint",
        "每个客户端三选一：指定输入设备（写进虚拟声卡，成为系统麦克风）、指定输出设备（扬声器/耳机），\
         或转发给另一个客户端；也可以先「暂不输出」。三者互斥，换一个就自动关掉原来那个。",
        "Each client picks exactly one: an input device (write into a virtual audio device so it becomes a \
         system microphone), an output device (speakers/headphones), or forwarding to another client. \
         \"No output\" is also available. They are mutually exclusive: picking one closes the previous.",
    ),
    ("output_device", "输出设备", "Output device"),
    ("no_input_device", "<无输入设备>", "<no input device>"),
    ("no_output_device", "<无输出设备>", "<no output device>"),
    ("refresh_devices", "刷新设备", "Refresh devices"),
    ("output_endpoint", "本机输出：", "Local output:"),
    (
        "output_endpoint_hint",
        "用途：对端的声音放给谁。选扬声器/耳机＝自己听；选虚拟声卡＝把对端声音当成麦克风喂给别的应用（例如会议软件）。",
        "What plays the peer's audio: speakers/headphones for listening yourself, or a virtual audio device to feed the peer's audio into other apps (e.g. a meeting client) as a microphone.",
    ),
    ("echo_test", "测试回声", "Test echo"),
    ("echo_device", "测试输出", "Test output"),
    ("echo_result", "回声延迟", "echo delay"),
    ("link_test", "通讯数据测试", "Link test"),
    (
        "link_test_hint",
        "点一次跑一轮：1000 个包 / 200 包每秒（约 5 s），对端只产出一个文件。文件落在对端程序运行目录，\
         逐包记录序号、字节、发送/接收时间并校验载荷一致性；汇总包含丢包、损坏、重复、乱序、抖动、时钟偏差与相对延迟：",
        "One click runs one round (1000 packets at 200 pps, ~5 s) and the peer writes exactly one file. \
         It records seq/bytes/timestamps per packet, verifies payload integrity, and summarises loss, corruption, \
         duplicates, reordering, jitter, clock skew and relative delay:",
    ),
    ("link_test_start", "发送测试数据", "Send test data"),
    ("link_test_started", "已开始发送测试数据。", "Test data is being sent."),
    ("link_test_sending", "发送中", "sending"),
    ("link_test_file", "记录文件：", "record file:"),
    ("link_test_packets", "已记录包数：", "recorded packets:"),
    ("link_test_received", "已收到", "received"),
    ("link_test_corrupt", "损坏", "corrupt"),
    ("link_test_delay", "相对延迟 min/mean/max", "relative delay min/mean/max"),
    ("link_test_offset", "时钟偏移", "clock offset"),
    ("link_test_lost", "丢包", "lost"),
    ("link_test_dup", "重复", "duplicates"),
    ("link_test_reorder", "乱序", "reordered"),
    ("link_test_jitter", "抖动", "jitter"),
    ("link_test_skew", "时钟偏差", "clock skew"),
    ("pipeline_diag", "管线诊断", "Pipeline diagnostics"),
    (
        "diag_capture",
        "采集帧率",
        "capture fps",
    ),
    ("diag_realtime", "实时比", "realtime ratio"),
    ("diag_tick", "tick p50", "tick p50"),
    ("diag_send", "发送", "sent"),
    ("diag_recv", "接收", "received"),
    ("diag_jitter", "抖动缓冲", "jitter buffer"),
    ("diag_conceal", "PLC 占比", "PLC share"),
    ("diag_playback", "播放帧率", "playback fps"),
    ("diag_buffer", "播放缓冲", "playback buffer"),
    ("diag_underrun", "欠载", "underruns"),
    ("diag_stall", "慢 tick", "slow ticks"),
    ("diag_export", "导出诊断报告", "Export diagnostics"),
    ("diag_export_ok", "诊断报告已写入", "Diagnostics report written to"),
    ("diag_export_failed", "导出诊断报告失败：", "Failed to export diagnostics:"),
    ("echo_cancellation", "回声消除", "Echo cancellation"),
    ("aec_on", "已启用", "on"),
    ("aec_off", "未启用", "off"),
    (
        "client_aec_toggle",
        "AEC（本客户端）",
        "AEC (this client)",
    ),
    (
        "client_aec_off",
        "该客户端未启用 AEC：它的上行里会带着本机外放的回声",
        "AEC is off for this client: its uplink keeps the echo of this machine's playback",
    ),
    (
        "client_aec_waiting_reference",
        "未处理：没有参考（参考设备＝系统回环，没打开或没采到样本）",
        "not processed: no reference (the system-loopback reference device is not open or silent)",
    ),
    (
        "client_aec_reference_error",
        "未处理：参考回环打不开（{reason}）",
        "not processed: the reference loopback cannot open ({reason})",
    ),
    (
        "client_aec_reference_silent",
        "未处理：参考设备已打开，但还没采到样本（那台设备上暂时没有声音在放）",
        "not processed: the reference device is open but has not delivered samples yet (nothing is playing on it)",
    ),
    (
        "client_aec_waiting_mic",
        "等待中：客户端还没上传音频（近端 = 它的上行）",
        "waiting: the client has not sent audio yet (the near end is its uplink)",
    ),
    (
        "reference_device",
        "参考设备：",
        "reference device:",
    ),
    (
        "reference_system_default",
        "系统默认（跟随默认播放设备）",
        "system default (follows the default playback device)",
    ),
    (
        "client_aec_realigning",
        "正在重新对齐（换过参考设备，滤波器重新收敛中）",
        "realigning (reference device changed, the filter is reconverging)",
    ),
    (
        "aec_initial_delay_applied",
        "已作为该客户端 AEC 的初始延迟",
        "applied as this client's initial AEC delay",
    ),
    ("aec_processed_hops", "已处理 hop", "processed hops"),
    (
        "far_end_delay",
        "参考延迟（自动估计）：",
        "Reference delay (auto-estimated):",
    ),
    (
        "aec_delay_auto_pending",
        "尚未估计（AEC 还没处理到参考信号）",
        "not estimated yet (no reference signal seen)",
    ),
    (
        "aec_delay_auto_no_input",
        "参考延迟由 AEC 自动估计，无需手填",
        "the reference delay is auto-estimated, nothing to fill in",
    ),
    ("aec_selfcheck", "AEC 自检", "AEC self-check"),
    ("aec_est_delay", "估计延迟", "estimated delay"),
    ("aec_delay_searches", "估计/采信次数", "searches/adopted"),
    ("aec_tail", "回声尾巴", "echo tail"),
    ("aec_erle_filter", "线性滤波 ERLE", "linear-filter ERLE"),
    ("aec_double_talk", "双讲占比", "double-talk share"),
    ("aec_clip", "参考削波", "reference clipping"),
    ("aec_coherence", "相干度", "coherence"),
    ("aec_curve", "ERLE 曲线", "ERLE curve"),
    ("aec_export", "导出 AEC 自检报告", "Export AEC self-check report"),
    (
        "aec_selfcheck_hint",
        "自检报告包含：参考（该客户端选定的系统回环，即电脑实际放出来的声音）与近端（客户端上行）的电平、自动估计的延迟与置信度、ERLE 曲线、双讲占比、削波与相干度、结论与建议动作。让音频真正外放十几秒后导出最准确。",
        "The self-check report covers the reference (the client's system-loopback capture, i.e. what the machine actually plays) and near-end (client uplink) levels, the auto-estimated delay and its confidence, the ERLE curve, double-talk share, clipping and coherence, plus a verdict and suggested actions. Let audio play out loud for ~10 s first for the most accurate numbers.",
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
    ("connect", "连接", "Connect"),
    ("disconnect", "断开", "Disconnect"),
    (
        "capture_start",
        "开始推送（采集音频）",
        "Start pushing (capture audio)",
    ),
    ("capture_stop", "停止采集", "Stop capture"),
    (
        "capture_started",
        "已开始采集：勾选的客户端会收到本机声音（默认一个都不勾）",
        "capture started: only the clients you tick receive local audio (none are ticked by default)",
    ),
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
    ("on", "开", "on"),
    ("off", "关", "off"),
    ("dropped", "出站丢帧：", "dropped outbound:"),
    ("throughput", "实时网速：", "throughput:"),
    ("rate_tx", "发送", "send"),
    ("rate_rx", "接收", "receive"),
    (
        "payload_note",
        "（只算音频负载，不含 UDP/IP 包头与保活包）",
        "(audio payload only; no packet headers or keepalives)",
    ),
    ("tx_breakdown", "出站构成", "outbound breakdown"),
    ("kind_push", "原始推流", "raw push"),
    ("kind_forward", "客户端转发", "client relay"),
    ("kind_linktest", "通讯测试", "link test"),
    ("col_targets", "去向", "targets"),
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
    ("confidence", "置信度（主峰/次峰）", "confidence (peak / next peak)"),
    ("vote_share", "投票一致性", "vote share"),
    ("peak", "峰值", "peak"),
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
        assert_eq!(t(Lang::Zh, "echo_test"), "测试回声");
        assert_eq!(t(Lang::En, "echo_test"), "Test echo");
        assert_eq!(t(Lang::Zh, "link_test"), "通讯数据测试");
        // 未知键回退为键名，便于发现漏翻译。
        assert_eq!(t(Lang::En, "not_a_real_key"), "not_a_real_key");
    }

    #[test]
    fn toggle_flips_language() {
        assert_eq!(Lang::Zh.toggle(), Lang::En);
        assert_eq!(Lang::En.toggle(), Lang::Zh);
    }
}
