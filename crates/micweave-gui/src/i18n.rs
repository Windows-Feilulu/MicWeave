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
    ("input_device", "输入设备", "Input device"),
    ("output_device", "输出设备", "Output device"),
    ("no_input_device", "<无输入设备>", "<no input device>"),
    ("no_output_device", "<无输出设备>", "<no output device>"),
    ("refresh_devices", "刷新设备", "Refresh devices"),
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
        "需先启动会话并连接成功，再手动点击：播放 chirp 并从输入设备回采，三轮取平均后填入上方延迟。",
        "Start the session and wait for the connection first, then click: plays a chirp, records it from the input device and averages three rounds into the delay above.",
    ),
    (
        "measure_locked",
        "校准仅在连接成功后可用（会话未连接）。",
        "Calibration is available after the connection is established.",
    ),
    ("calibrating", "正在测量回声延迟…", "measuring echo delay…"),
    ("calibration_busy", "已有校正在进行", "a calibration is already running"),
    ("transport", "传输", "Transport"),
    ("role", "角色", "Role"),
    ("role_server", "服务端（监听）", "Server (listen)"),
    ("role_client", "客户端（连接）", "Client (connect)"),
    (
        "role_hint",
        "所有平台都可任选角色；服务端的对端地址在握手时自动学习。",
        "Every platform can be either side; a server learns its peer during the handshake.",
    ),
    ("peer_label", "对端地址（host:port，客户端必填）：", "Peer address (host:port, required for client):"),
    ("peer_disabled", "服务端模式下自动学习对端，无需填写。", "A server learns the peer automatically."),
    ("synthetic", "合成源/汇（无需声卡）", "Synthetic source/sink (no audio hardware)"),
    ("start_session", "启动会话", "Start session"),
    ("stop_session", "停止会话", "Stop session"),
    ("status_file", "状态文件：", "status file:"),
    ("live_status", "实时状态", "Live status"),
    ("no_session", "当前没有运行中的会话。", "No session running."),
    ("format", "格式：", "format:"),
    ("tick_latency", "tick 延迟：", "tick latency:"),
    ("network", "网络：", "network:"),
    ("col_route", "路由", "route"),
    ("col_mode", "模式", "mode"),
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
pub fn t<'a>(lang: Lang, key: &'a str) -> &'a str {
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
}
