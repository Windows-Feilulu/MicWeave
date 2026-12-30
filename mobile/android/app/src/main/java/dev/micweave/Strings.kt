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
    )

    fun t(lang: String, key: String): String {
        val row = table.firstOrNull { it.first == key } ?: return key
        return if (lang == ZH) row.second else row.third
    }
}
