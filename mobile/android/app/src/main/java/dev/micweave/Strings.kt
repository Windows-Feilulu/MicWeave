package dev.micweave

import java.util.Locale

/**
 * 界面文案（中文 / 英文）。
 *
 * 默认语言取系统区域设置（`Locale.getDefault().language`），用户可以在界面上手动切换；
 * 未知键回退为键名本身，漏翻译时界面上会显示可识别的键名而不是空白。
 */
object Strings {
    const val ZH = "zh"
    const val EN = "en"

    /** 系统语言是中文就用中文，其余一律英文。 */
    fun detectLang(): String =
        if (Locale.getDefault().language.lowercase(Locale.ROOT).startsWith("zh")) ZH else EN

    fun toggle(lang: String): String = if (lang == ZH) EN else ZH

    /** 语言名称用母语显示，切换按钮上始终能看懂。 */
    fun label(lang: String): String = if (lang == ZH) "中文" else "English"

    private val table: List<Triple<String, String, String>> = listOf(
        Triple("app_name", "MicWeave 移动端", "MicWeave Mobile"),
        Triple("language", "语言", "Language"),
        Triple("role", "角色", "Role"),
        Triple("role_server", "服务端（监听）", "Server (listen)"),
        Triple("role_client", "客户端（连接）", "Client (connect)"),
        Triple("peer", "对端地址（host:port）", "Peer address (host:port)"),
        Triple("peer_hint", "例如 192.168.1.10:47777", "e.g. 192.168.1.10:47777"),
        Triple("start", "启动会话", "Start session"),
        Triple("stop", "停止会话", "Stop session"),
        Triple("devices", "查看设备", "Devices"),
        Triple("connect", "连接", "Connect"),
        Triple("disconnect", "断开", "Disconnect"),
        Triple("capture_start", "开始采集", "Start capture"),
        Triple("capture_stop", "停止采集", "Stop capture"),
        Triple("state_idle", "未连接", "Not connected"),
        Triple("state_listening", "正在监听端口 %s，等待对端连接", "Listening on port %s, waiting for peer"),
        Triple("state_connecting", "正在连接 %s …", "Connecting to %s …"),
        Triple("state_connected", "已连接：对端 %s", "Connected: peer %s"),
        Triple("state_failed", "连接失败：%s", "Connection failed: %s"),
        Triple("state_peer_capturing", "对端正在采集，本机播放对端声音", "Peer is capturing; playing peer audio"),
        Triple("state_capturing", "本机正在采集并发送给对端", "Capturing and sending to peer"),
        Triple("state_connected_idle", "已连接，等待一方点击「开始采集」", "Connected; press \"Start capture\" on one side"),
        Triple("st_session", "会话", "Session"),
        Triple("st_network", "网络", "Network"),
        Triple("st_routerole", "角色", "Role"),
        Triple("st_listen", "监听", "listen"),
        Triple("st_peer", "对端", "peer"),
        Triple("st_rx", "接收", "received"),
        Triple("st_speed", "网速", "speed"),
        Triple("st_tx", "发送", "send"),
        Triple("st_rx_rate", "接收", "receive"),
        Triple(
            "st_payload_only",
            "只算音频负载，不含 UDP/IP 包头与保活包",
            "audio payload only; no packet headers or keepalives",
        ),
        Triple("st_tx_breakdown", "出站构成", "outbound breakdown"),
        Triple("kind_push", "原始推流", "raw push"),
        Triple("kind_aec", "AEC 落地", "AEC output"),
        Triple("kind_forward", "客户端转发", "client relay"),
        Triple("kind_linktest", "通讯测试", "link test"),
        Triple("st_frames", "帧", "frames"),
        Triple("st_capture", "采集", "capture"),
        Triple("st_playback", "播放", "playback"),
        Triple("st_aec", "回声消除", "AEC"),
        Triple("st_on", "开", "on"),
        Triple("st_off", "关", "off"),
        Triple("st_none", "无", "none"),
        Triple("st_clients", "客户端数", "clients"),
        Triple("client_play_local", "本机播放", "play locally"),
        Triple("client_push_capture", "推送本机采集", "send my capture"),
        Triple("link_test", "通讯数据测试", "Link test"),
        Triple("export_diagnostics", "导出诊断报告", "Export diagnostics"),
        Triple("export_share", "分享报告", "Share report"),
        Triple(
            "export_ok",
            "诊断报告已写入：%s",
            "Diagnostics report written to: %s",
        ),
        Triple(
            "export_failed_no_session",
            "导出失败：会话未运行（请先点「连接」并在运行中再导出）",
            "Export failed: session is not running (connect first, then export while it runs)",
        ),
        Triple(
            "export_failed_dir",
            "导出失败：目录不可写或写文件出错（%s）",
            "Export failed: directory not writable or write error (%s)",
        ),
        Triple("st_pipeline", "管线", "Pipeline"),
        Triple("st_verdict", "诊断结论", "Diagnosis"),
        Triple(
            "link_test_started",
            "已开始发送测试数据（一轮 1000 包，约 5 秒），电脑端会在其程序运行目录生成一个记录文件。",
            "Sending one test round (1000 packets, ~5 s); the PC writes exactly one record file.",
        ),
        Triple("link_test_sending", "通讯数据测试进行中，请等这一轮结束。", "A link test round is still running."),
        Triple("link_test_needs_peer", "未连接对端，无法发送测试数据。", "No peer connected; cannot run the link test."),
        Triple(
            "audio_init_failed",
            "音频后端初始化失败：无法创建 AAudio 流",
            "Audio backend init failed: cannot create AAudio streams",
        ),
        Triple(
            "audio_not_ready",
            "音频后端未就绪（AAudio 上下文缺失），无法启动",
            "Audio backend not ready (missing AAudio context)",
        ),
        Triple("focus_denied", "申请音频焦点失败，无法启动会话", "Audio focus denied; cannot start"),
        Triple(
            "focus_lost",
            "音频焦点被占用，已停止会话",
            "Audio focus lost; session stopped",
        ),
        Triple("create_failed", "创建失败：配置或设备不可用", "Create failed: config or device unavailable"),
        Triple("permission_needed", "需要麦克风权限才能采集", "Microphone permission is required"),
        Triple("running", "运行中", "running"),
        Triple("stopped", "已停止", "stopped"),
        Triple("service_channel", "会话常驻", "Session ongoing"),
        Triple(
            "service_title",
            "MicWeave 会话进行中",
            "MicWeave session active",
        ),
        Triple(
            "service_text",
            "息屏后连接与采集继续；断开连接即停止",
            "Connection and capture keep running with the screen off; disconnect to stop",
        ),
    )

    fun t(lang: String, key: String): String {
        val row = table.firstOrNull { it.first == key } ?: return key
        return if (lang == ZH) row.second else row.third
    }
}
