package dev.micweave

import android.Manifest
import android.content.Context
import android.content.Intent
import android.content.pm.ApplicationInfo
import android.content.pm.PackageManager
import android.media.AudioAttributes
import android.media.AudioFocusRequest
import android.media.AudioManager
import android.os.Build
import android.os.Bundle
import android.os.Handler
import android.os.Looper
import android.util.Log
import android.view.View
import android.widget.Button
import android.widget.CheckBox
import android.widget.EditText
import android.widget.LinearLayout
import android.widget.RadioButton
import android.widget.RadioGroup
import android.widget.ScrollView
import android.widget.TextView
import androidx.appcompat.app.AppCompatActivity
import androidx.core.app.ActivityCompat
import androidx.core.content.ContextCompat
import androidx.core.content.FileProvider
import org.json.JSONArray
import org.json.JSONException
import org.json.JSONObject
import java.io.File
import kotlin.math.roundToInt

/**
 * 最小移动端 UI：权限申请、AAudio 后端初始化、客户端/服务端角色选择、启动/停止会话、
 * 状态与延迟显示、中英文切换。
 *
 * 移动端只作为采集/播放端点：不提供系统级虚拟声卡，`virtual_mic` 端点会被
 * Rust 侧配置校验直接拒绝（见 docs/platform-matrix.md）。
 *
 * 角色与桌面端一致：
 * - 服务端（listen）：`network → speaker`，监听端口并对端地址在握手时学习；
 * - 客户端（connect）：`mic → network`，主动连接 `transport.peer`。
 */
class MainActivity : AppCompatActivity() {
    private var handle: Long = 0
    private var statusTicks = 0
    private var playbackOnly = false
    /// 本机是否正在采集并发送（对应「开始采集」按钮）。
    private var capturing = false
    /// 通讯数据测试是否正在发包（一轮未跑完时按钮禁用，避免连点产生多轮/多文件）。
    private var linkSending = false
    /// 最近一次网络状态（连接状态、对端地址、对端是否在采集）。
    private var lastNetwork: JSONObject? = null
    /// 用户刚点过的转发开关（键 `from|to`）：状态 JSON 刷新有约 1 s 延迟，
    /// 先用这里的期望值渲染，避免复选框出现「关 → 开 → 关」的抖动。
    private val edgeOverrides = HashMap<String, Boolean>()
    private var lang: String = Strings.detectLang()
    private var audioBackendReady = false
    private var audioManager: AudioManager? = null
    private var focusRequest: AudioFocusRequest? = null
    private val poller = Handler(Looper.getMainLooper())

    private lateinit var titleView: TextView
    private lateinit var statusView: TextView
    private lateinit var stateView: TextView
    private lateinit var roleLabel: TextView
    private lateinit var roleGroup: RadioGroup
    private lateinit var serverRadio: RadioButton
    private lateinit var clientRadio: RadioButton
    private lateinit var peerLabel: TextView
    private lateinit var peerInput: EditText
    private lateinit var startButton: Button
    private lateinit var stopButton: Button
    private lateinit var captureButton: Button
    private lateinit var devicesButton: Button
    private lateinit var langButton: Button
    /// 通讯数据测试：点一下就让本机按固定节奏发探测包，电脑端负责记录成文件。
    private lateinit var linkTestButton: Button
    /// 管线诊断：把采集/传输/播放每一级的实时指标与结论导出成一份 Markdown 报告。
    private lateinit var exportButton: Button
    /// 导出成功后可直接把报告分享出去（FileProvider）。
    private lateinit var shareButton: Button
    /// 最近一次导出成功后的报告路径（分享用）。
    private var lastReportPath: String? = null
    /// 客户端面板：每个已连接客户端一行（电平、网速、本机播放 / 推送采集两个开关）。
    private lateinit var clientPanel: LinearLayout

    companion object {
        private const val TAG = "MicWeave"
        /// 与 `buildConfig()` 里的 `transport.bind` 保持一致，用于在界面上显示监听端口。
        private const val LISTEN_PORT = "47777"
        private const val EXTRA_AUTOSTART = "micweave.autostart"
        private const val EXTRA_ROLE = "micweave.role"
        private const val EXTRA_PEER = "micweave.peer"
        private const val EXTRA_ROUTE = "micweave.route"
    }

    private val pollStatus = object : Runnable {
        override fun run() {
            if (handle != 0L) {
                // 会话线程里的致命错误（握手超时等）必须一眼看到，否则界面会永远停在“连接中”。
                val failure = MicWeaveBridge.lastError(handle)
                if (failure.isNotBlank()) {
                    failAndReset(failure.trim())
                    poller.postDelayed(this, 500)
                    return@run
                }
                val json = MicWeaveBridge.statusJson(handle)
                val status = try {
                    JSONObject(json)
                } catch (e: JSONException) {
                    null
                }
                if (status != null) {
                    applyStatus(status)
                } else {
                    statusView.text = json
                }
                // debug 构建每 5 秒把状态打到 logcat，便于无 UI 自动化时核对链路指标。
                if (isDebuggable && ++statusTicks % 10 == 0) {
                    Log.i(TAG, "status: $json")
                }
            }
            poller.postDelayed(this, 500)
        }
    }

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)

        val root = LinearLayout(this).apply {
            orientation = LinearLayout.VERTICAL
            setPadding(48, 96, 48, 48)
        }

        titleView = TextView(this).apply { textSize = 18f }
        langButton = Button(this).apply {
            setOnClickListener {
                lang = Strings.toggle(lang)
                applyLanguage()
            }
        }

        roleLabel = TextView(this)
        serverRadio = RadioButton(this)
        clientRadio = RadioButton(this)
        roleGroup = RadioGroup(this).apply {
            orientation = RadioGroup.HORIZONTAL
            addView(serverRadio)
            addView(clientRadio)
            // 默认选中服务端必须放在 addView 之后：RadioGroup 只在子视图加入时才登记 id，
            // 提前 `isChecked = true` 会让两个单选同时为 true，startSession 会误判成客户端。
            check(serverRadio.id)
            setOnCheckedChangeListener { _, checkedId ->
                peerInput.isEnabled = checkedId == clientRadio.id
            }
        }

        peerLabel = TextView(this)
        peerInput = EditText(this).apply {
            isEnabled = false
            setSingleLine(true)
        }

        startButton = Button(this).apply { setOnClickListener { connect() } }
        stopButton = Button(this).apply { setOnClickListener { disconnect() } }
        captureButton = Button(this).apply { setOnClickListener { toggleCapture() } }
        devicesButton = Button(this).apply {
            setOnClickListener { statusView.text = MicWeaveBridge.devicesJson() }
        }
        linkTestButton = Button(this).apply { setOnClickListener { startLinkTest() } }
        exportButton = Button(this).apply { setOnClickListener { exportDiagnostics() } }
        shareButton = Button(this).apply {
            isEnabled = false
            setOnClickListener { shareDiagnostics() }
        }

        stateView = TextView(this).apply {
            textSize = 16f
            setPadding(0, 24, 0, 24)
        }
        statusView = TextView(this).apply { textSize = 12f }
        clientPanel = LinearLayout(this).apply {
            orientation = LinearLayout.VERTICAL
            visibility = View.GONE
        }

        root.addView(titleView)
        root.addView(langButton)
        root.addView(roleLabel)
        root.addView(roleGroup)
        root.addView(peerLabel)
        root.addView(peerInput)
        root.addView(startButton)
        root.addView(stopButton)
        root.addView(captureButton)
        root.addView(devicesButton)
        root.addView(linkTestButton)
        root.addView(exportButton)
        root.addView(shareButton)
        root.addView(clientPanel)
        root.addView(stateView)
        root.addView(statusView)
        // 手机屏幕放不下这么长的控件列表（尤其展开客户端面板与诊断之后），必须可滚动，
        // 否则下半部分永远看不到。ScrollView 只留一个直接子 View，所以整块 LinearLayout 装进去。
        val scroller = ScrollView(this).apply {
            isFillViewport = true
            addView(root)
        }
        setContentView(scroller)

        audioManager = getSystemService(Context.AUDIO_SERVICE) as? AudioManager
        // AAudio/oboe 需要 JavaVM + Context，必须在任何采集/播放流创建之前注入。
        // 原生库加载失败（UnsatisfiedLinkError）时不要直接闪退，改为在界面上报错并留 logcat。
        audioBackendReady = try {
            MicWeaveBridge.initAudio(applicationContext)
        } catch (e: UnsatisfiedLinkError) {
            Log.e(TAG, "native libraries failed to load", e)
            false
        }
        // 报告与通讯测试记录都要写到应用可写目录：Android 的进程工作目录 `/` 不可写。
        // 必须在任何会话创建之前设置，引擎按它决定输出位置。
        try {
            MicWeaveBridge.setDataDir((getExternalFilesDir(null) ?: filesDir).absolutePath)
        } catch (e: UnsatisfiedLinkError) {
            Log.e(TAG, "setDataDir unavailable", e)
        }
        Log.i(TAG, "native audio init ok=$audioBackendReady version=$nativeVersion")

        applyLanguage()
        stopButton.isEnabled = false
        if (!audioBackendReady) {
            statusView.text = Strings.t(lang, "audio_init_failed")
        }

        requestMicPermission()
        poller.postDelayed(pollStatus, 500)
        applyIntentExtras(intent)
    }

    /** 再次收到 intent（`am start` 打给已存在实例）时同样处理自启动参数。 */
    override fun onNewIntent(intent: Intent?) {
        super.onNewIntent(intent)
        setIntent(intent)
        applyIntentExtras(intent)
    }

    /** debug 构建判定：AGP 8 默认不生成 BuildConfig，直接看 AndroidManifest 的 debuggable 标记。 */
    private val isDebuggable: Boolean
        get() = (applicationInfo.flags and ApplicationInfo.FLAG_DEBUGGABLE) != 0

    /**
     * 自动化入口（仅 debug 构建）：`adb shell am start -n dev.micweave/.MainActivity \
     *   --ez micweave.autostart true --es micweave.role connect --es micweave.peer 127.0.0.1:47777`
     *
     * 模拟器/CI 上 uiautomator 点击不可靠（MuMu 的窗口焦点由自身 shell 管理），
     * 用 intent 直接驱动角色与会话，才能稳定复现「采集→发送→接收→播放」链路。
     */
    private fun applyIntentExtras(intent: Intent?) {
        if (!isDebuggable || intent == null) return
        if (!intent.getBooleanExtra(EXTRA_AUTOSTART, false)) return
        val role = intent.getStringExtra(EXTRA_ROLE)
        playbackOnly = intent.getStringExtra(EXTRA_ROUTE) == "play"
        if (role == "connect") {
            roleGroup.check(clientRadio.id)
            peerInput.setText(intent.getStringExtra(EXTRA_PEER) ?: "")
        } else {
            roleGroup.check(serverRadio.id)
        }
        Log.i(TAG, "autostart: role=${role ?: "listen"} peer=${peerInput.text} playbackOnly=$playbackOnly")
        startButton.post {
            connect()
            if (!playbackOnly) {
                // 自动化：连接后直接开始采集，省掉一次点击。
                captureButton.post { toggleCapture(true) }
            }
        }
    }

    /** 原生库版本号；原生库不可用时返回 `unavailable`，避免取版本号本身导致闪退。 */
    private val nativeVersion: String by lazy {
        try {
            MicWeaveBridge.version()
        } catch (e: UnsatisfiedLinkError) {
            Log.e(TAG, "native version unavailable", e)
            "unavailable"
        }
    }

    /** 按当前语言刷新所有可见文本（切换语言后立即调用）。 */
    private fun applyLanguage() {
        titleView.text = Strings.t(lang, "app_name") + " v" + nativeVersion
        langButton.text = "${Strings.t(lang, "language")}: ${Strings.label(Strings.toggle(lang))}"
        roleLabel.text = Strings.t(lang, "role")
        serverRadio.text = Strings.t(lang, "role_server")
        clientRadio.text = Strings.t(lang, "role_client")
        peerLabel.text = Strings.t(lang, "peer")
        peerInput.hint = Strings.t(lang, "peer_hint")
        startButton.text = Strings.t(lang, "connect")
        stopButton.text = Strings.t(lang, "disconnect")
        captureButton.text = Strings.t(
            lang,
            if (capturing) "capture_stop" else "capture_start",
        )
        devicesButton.text = Strings.t(lang, "devices")
        linkTestButton.text = Strings.t(lang, "link_test")
        exportButton.text = Strings.t(lang, "export_diagnostics")
        shareButton.text = Strings.t(lang, "export_share")
        renderState()
    }

    private fun requestMicPermission() {
        val wanted = mutableListOf<String>()
        if (ContextCompat.checkSelfPermission(this, Manifest.permission.RECORD_AUDIO)
            != PackageManager.PERMISSION_GRANTED
        ) {
            wanted += Manifest.permission.RECORD_AUDIO
        }
        // Android 13+ 通知要用户授权：没有它前台服务的常驻通知不会显示（服务本身仍在跑，
        // 但用户看不到「会话进行中」，也就不知道息屏后还在采集）。
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.TIRAMISU &&
            ContextCompat.checkSelfPermission(this, Manifest.permission.POST_NOTIFICATIONS)
            != PackageManager.PERMISSION_GRANTED
        ) {
            wanted += Manifest.permission.POST_NOTIFICATIONS
        }
        if (wanted.isNotEmpty()) {
            ActivityCompat.requestPermissions(this, wanted.toTypedArray(), 1001)
        }
    }

    /**
     * 生成会话配置（与桌面端共用同一份 schema）。
     *
     * 「客户端 / 服务端」只决定**网络角色**（谁发起连接），与采集方向无关：
     * 每个会话同时带 `mic → network` 与 `network → speaker` 两条路由，
     * 是否真的发送由 `micweave_session_set_capture` 这个开关控制（对应「开始采集」）。
     */
    private fun buildConfig(): String {
        // 客户端绑定临时端口：若与服务端口相同（源端口 == 目的端口），MuMu 的 NAT 会丢弃报文。
        val bind = if (clientRadio.isChecked) "0.0.0.0:0" else "0.0.0.0:$LISTEN_PORT"
        val transport = StringBuilder(
            """
            [transport]
            bind = "$bind"
            """.trimIndent(),
        )
        if (clientRadio.isChecked) {
            transport.append("\nrole = \"connect\"\npeer = \"${peerInput.text.toString().trim()}\"")
        } else {
            transport.append("\nrole = \"listen\"")
        }
        // playbackOnly 仅用于 debug 自动化：只验证「接收 → 解码 → AAudio 播放」。
        val micRoute = if (playbackOnly) {
            ""
        } else {
            """
            [[routes]]
            name = "capture-to-network"
            source = { kind = "mic" }
            processing = []
            sink = { kind = "network" }
            """.trimIndent()
        }
        val playRoute = """
            [[routes]]
            name = "playback"
            source = { kind = "network" }
            sink = { kind = "speaker" }
        """.trimIndent()
        return """
            [session]
            name = "android-endpoint"
            sample_rate = 48000
            channels = 1
            frame_ms = 20

            [aec]
            enabled = true

            $transport

            $micRoute

            $playRoute
        """.trimIndent()
    }

    /** 语音通信用音频焦点；被系统中断时直接停会话，避免继续占用麦克风。 */
    private fun requestAudioFocus(): Boolean {
        val manager = audioManager ?: return false
        val request = AudioFocusRequest.Builder(AudioManager.AUDIOFOCUS_GAIN)
            .setAudioAttributes(
                AudioAttributes.Builder()
                    .setUsage(AudioAttributes.USAGE_VOICE_COMMUNICATION)
                    .setContentType(AudioAttributes.CONTENT_TYPE_SPEECH)
                    .build(),
            )
            .setOnAudioFocusChangeListener { change ->
                if (change == AudioManager.AUDIOFOCUS_LOSS ||
                    change == AudioManager.AUDIOFOCUS_LOSS_TRANSIENT
                ) {
                    poller.post {
                        statusView.text = Strings.t(lang, "focus_lost")
                        disconnect()
                    }
                }
            }
            .build()
        focusRequest = request
        return manager.requestAudioFocus(request) == AudioManager.AUDIOFOCUS_REQUEST_GRANTED
    }

    private fun abandonAudioFocus() {
        val manager = audioManager ?: return
        focusRequest?.let { manager.abandonAudioFocusRequest(it) }
        focusRequest = null
    }

    /** 建立会话（网络连接）。采集默认关闭，等用户点「开始采集」。 */
    private fun connect() {
        if (handle != 0L) return
        val role = if (clientRadio.isChecked) "connect" else "listen"
        Log.i(TAG, "connect: role=$role audioReady=$audioBackendReady")
        if (!audioBackendReady) {
            statusView.text = Strings.t(lang, "audio_not_ready")
            return
        }
        if (clientRadio.isChecked && peerInput.text.toString().trim().isEmpty()) {
            statusView.text = Strings.t(lang, "peer") + ": " + Strings.t(lang, "peer_hint")
            return
        }
        if (!requestAudioFocus()) {
            statusView.text = Strings.t(lang, "focus_denied")
            return
        }
        val statusPath = "${cacheDir.absolutePath}/micweave-status.json"
        val config = buildConfig()
        Log.i(TAG, "createSession: statusPath=$statusPath")
        handle = MicWeaveBridge.createSession(config, statusPath, false)
        Log.i(TAG, "createSession -> handle=$handle")
        if (handle == 0L) {
            statusView.text = Strings.t(lang, "create_failed")
            abandonAudioFocus()
            return
        }
        val started = MicWeaveBridge.startSession(handle)
        Log.i(TAG, "startSession -> $started lastError=${MicWeaveBridge.lastError(handle)}")
        if (!started) {
            statusView.text = MicWeaveBridge.lastError(handle)
            MicWeaveBridge.destroySession(handle)
            handle = 0
            abandonAudioFocus()
            return
        }
        // 连接后先不发音频：等用户点「开始采集」。
        val captureApplied = MicWeaveBridge.setCapture(handle, !playbackOnly)
        capturing = captureApplied && !playbackOnly
        // 会话已经建立：转成前台服务，息屏 / 切后台时系统才不会掐掉麦克风与网络。
        SessionService.start(this)
        startButton.isEnabled = false
        stopButton.isEnabled = true
        applyLanguage()
    }

    /** 切换「本机采集并发送」。不重建会话，因此对端握手不受影响。 */
    private fun toggleCapture(force: Boolean? = null) {
        if (handle == 0L) return
        val next = force ?: !capturing
        // 多客户端下采集完全自由：对端在采集也不影响本机，两边可以同时发。
        if (!MicWeaveBridge.setCapture(handle, next)) {
            statusView.text = MicWeaveBridge.lastError(handle)
            return
        }
        capturing = next
        Log.i(TAG, "setCapture -> $capturing")
        applyLanguage()
    }

    private fun disconnect() {
        if (handle == 0L) {
            SessionService.stop(this)
            return
        }
        MicWeaveBridge.stopSession(handle)
        MicWeaveBridge.destroySession(handle)
        handle = 0
        capturing = false
        lastNetwork = null
        abandonAudioFocus()
        SessionService.stop(this)
        startButton.isEnabled = true
        stopButton.isEnabled = false
        stateView.text = Strings.t(lang, "state_idle")
        stateView.setTextColor(0xFF666666.toInt())
        statusView.text = ""
    }

    /** 会话线程报错：释放句柄但把失败原因留在横幅上。 */
    private fun failAndReset(message: String) {
        MicWeaveBridge.stopSession(handle)
        MicWeaveBridge.destroySession(handle)
        handle = 0
        capturing = false
        lastNetwork = null
        abandonAudioFocus()
        SessionService.stop(this)
        startButton.isEnabled = true
        stopButton.isEnabled = false
        stateView.text = String.format(Strings.t(lang, "state_failed"), message)
        stateView.setTextColor(0xFFB00020.toInt())
        captureButton.text = Strings.t(lang, "capture_start")
        captureButton.isEnabled = false
        Log.e(TAG, "session failed: $message")
    }

    /**
     * 连接状态一眼可见：未连接 / 监听中 / 连接中 / 已连接 / 失败，以及当前谁在采集。
     * 状态文本用可读文案渲染，不再把原始 JSON 丢给用户。
     */
    private fun renderState() {
        val connected = lastNetwork?.optBoolean("connected") == true
        val text: String
        val color: Int
        if (handle == 0L) {
            text = Strings.t(lang, "state_idle")
            color = 0xFF666666.toInt()
        } else if (!connected) {
            text = if (clientRadio.isChecked) {
                String.format(Strings.t(lang, "state_connecting"), peerInput.text.toString().trim())
            } else {
                String.format(Strings.t(lang, "state_listening"), LISTEN_PORT)
            }
            color = 0xFFB26A00.toInt()
        } else if (capturing) {
            text = Strings.t(lang, "state_capturing")
            color = 0xFF1B7F3A.toInt()
        } else {
            text = String.format(
                Strings.t(lang, "state_connected"),
                lastNetwork?.optString("peer_addr").orEmpty(),
            )
            color = 0xFF1B7F3A.toInt()
        }
        stateView.text = text
        stateView.setTextColor(color)
        // 任一端随时都能采集，不再因为对端在采集而禁用按钮。
        captureButton.isEnabled = handle != 0L && connected
        captureButton.text = Strings.t(lang, if (capturing) "capture_stop" else "capture_start")
        // 没有对端时发探测包没有意义，直接置灰。
        linkTestButton.isEnabled = handle != 0L && connected && !linkSending
        // 诊断报告随时可导出（不依赖对端，采集/播放的指标本身就有意义）。
        exportButton.isEnabled = handle != 0L
    }

    /**
     * 一键导出管线诊断报告：写到应用自己的可写目录（Android 进程工作目录 `/` 不可写），
     * 成功后在状态区显示完整路径，并允许用系统分享把文件发出去。
     *
     * 失败分三种，界面分别提示：会话没在跑（`no_session`/`no_status`）与目录不可写（`dir`）。
     */
    private fun exportDiagnostics() {
        if (handle == 0L) {
            statusView.text = Strings.t(lang, "export_failed_no_session")
            shareButton.isEnabled = false
            return
        }
        // 外部私有目录 Android/data/dev.micweave/files 可写且无需存储权限；取不到就退回内部目录。
        val dir = (getExternalFilesDir(null) ?: filesDir).absolutePath
        val raw = try {
            MicWeaveBridge.exportDiagnostics(handle, dir)
        } catch (e: UnsatisfiedLinkError) {
            Log.e(TAG, "export diagnostics unavailable", e)
            ""
        }
        val result = try {
            JSONObject(raw)
        } catch (e: JSONException) {
            null
        }
        if (result == null) {
            statusView.text = String.format(Strings.t(lang, "export_failed_dir"), dir)
            shareButton.isEnabled = false
            return
        }
        if (!result.optBoolean("ok", false)) {
            val kind = result.optString("kind")
            val detail = result.optString("message")
            statusView.text = if (kind == "no_session" || kind == "no_status") {
                Strings.t(lang, "export_failed_no_session") + "\n" + detail
            } else {
                String.format(Strings.t(lang, "export_failed_dir"), if (detail.isBlank()) dir else detail)
            }
            shareButton.isEnabled = false
            return
        }
        val path = result.optString("path")
        lastReportPath = path
        statusView.text = String.format(Strings.t(lang, "export_ok"), path)
        shareButton.isEnabled = true
    }

    /** 用系统分享面板把刚导出的报告发出去（微信/邮件/文件管理器都可以）。 */
    private fun shareDiagnostics() {
        val path = lastReportPath ?: return
        val file = File(path)
        if (!file.exists()) {
            statusView.text = Strings.t(lang, "export_failed_no_session")
            return
        }
        val uri = try {
            FileProvider.getUriForFile(this, "$packageName.fileprovider", file)
        } catch (e: IllegalArgumentException) {
            Log.e(TAG, "cannot build content uri for $path", e)
            statusView.text = String.format(Strings.t(lang, "export_failed_dir"), file.parent ?: path)
            return
        }
        val intent = Intent(Intent.ACTION_SEND).apply {
            type = "text/markdown"
            putExtra(Intent.EXTRA_STREAM, uri)
            putExtra(Intent.EXTRA_SUBJECT, file.name)
            addFlags(Intent.FLAG_GRANT_READ_URI_PERMISSION)
        }
        startActivity(Intent.createChooser(intent, Strings.t(lang, "export_share")))
    }

    /**
     * 通讯数据测试：按 200 包/秒发 1000 个 1200 字节的探测包（约 5 s）。
     * 对端（电脑）会在它的程序运行目录写一份逐包记录文件，用于分析丢包/延迟/抖动。
     */
    private fun startLinkTest() {
        if (handle == 0L) return
        if (lastNetwork?.optBoolean("connected") != true) {
            statusView.text = Strings.t(lang, "link_test_needs_peer")
            return
        }
        if (linkSending) {
            // 一轮没跑完就不再发新请求：一次点击 = 一轮 = 对端一个文件。
            statusView.text = Strings.t(lang, "link_test_sending")
            return
        }
        val version = try {
            packageManager.getPackageInfo(packageName, 0).versionName ?: "?"
        } catch (_: Exception) {
            "?"
        }
        val label = "Android ${Build.VERSION.RELEASE} ${Build.MODEL} · micweave $version · " +
            if (clientRadio.isChecked) "client" else "server"
        if (!MicWeaveBridge.startLinkTest(handle, label, 1000, 200, 1200)) {
            statusView.text = MicWeaveBridge.lastError(handle)
            return
        }
        linkSending = true
        linkTestButton.isEnabled = false
        statusView.text = Strings.t(lang, "link_test_started")
    }

    /** 客户端面板：每个客户端一行，带电平、实时网速和两个转发开关。 */
    private fun renderClients(status: JSONObject, network: JSONObject?) {
        val clients = network?.optJSONArray("clients")
        val edges = status.optJSONArray("forwards")
        // 用户刚点过的开关值先覆盖引擎回填：状态 JSON 约 1 s 才刷新，直接按它渲染会让
        // 复选框「关 → 突然开 → 再关」抖一次。覆盖值在引擎状态与它一致后自动清掉。
        syncEdgeOverrides(edges)
        fun edgeOn(from: String, to: String): Boolean = edgeState(edges, from, to)
        clientPanel.removeAllViews()
        if (clients == null || clients.length() == 0) {
            clientPanel.visibility = View.GONE
            return
        }
        clientPanel.visibility = View.VISIBLE
        for (i in 0 until clients.length()) {
            val client = clients.optJSONObject(i) ?: continue
            val id = client.optInt("id")
            val name = client.optString("name")
            val addr = client.optString("addr")
            val who = if (name.isBlank()) addr else "$name ($addr)"
            val header = TextView(this).apply {
                textSize = 12f
                // 这一行是「这台手机和该客户端之间的收发」：接收 = 对端发来的，
                // 发送 = 本机发给对端的（都只算音频负载）。
                text = String.format(
                    "#%d %s · %s · %s %.1f / %s %.1f kbit/s",
                    id,
                    who,
                    levelBar(client.optDouble("level_db", -100.0)),
                    Strings.t(lang, "st_rx_rate"),
                    client.optDouble("rx_kbps", 0.0),
                    Strings.t(lang, "st_tx"),
                    client.optDouble("tx_kbps", 0.0),
                )
            }
            clientPanel.addView(header)
            val row = LinearLayout(this).apply { orientation = LinearLayout.HORIZONTAL }
            val play = CheckBox(this).apply {
                text = Strings.t(lang, "client_play_local")
                isChecked = edgeOn("remote:$id", "playback")
                setOnCheckedChangeListener { _, checked ->
                    onEdgeToggled("remote:$id", "playback", checked)
                }
            }
            row.addView(play)
            // 采集方向的开关只在「本机是服务端 + 已经在采集」时出现：
            // 客户端形态下采集只有一个去向（服务端），不需要也不该让用户选。
            if (!clientRadio.isChecked && capturing) {
                val push = CheckBox(this).apply {
                    text = Strings.t(lang, "client_push_capture")
                    isChecked = edgeOn("capture-to-network", "remote:$id")
                    setOnCheckedChangeListener { _, checked ->
                        onEdgeToggled("capture-to-network", "remote:$id", checked)
                    }
                }
                row.addView(push)
            }
            clientPanel.addView(row)
        }
    }

    /** 引擎状态里这条边的真实开关。 */
    private fun engineEdge(edges: JSONArray?, from: String, to: String): Boolean {
        if (edges == null) return false
        for (i in 0 until edges.length()) {
            val edge = edges.optJSONObject(i) ?: continue
            if (edge.optString("from") == from && edge.optString("to") == to) {
                return edge.optBoolean("enabled")
            }
        }
        return false
    }

    /** 渲染用的开关值：有用户点击覆盖就先用覆盖值。 */
    private fun edgeState(edges: JSONArray?, from: String, to: String): Boolean =
        edgeOverrides["$from|$to"] ?: engineEdge(edges, from, to)

    /** 用户点了开关：立刻记住期望值并下发给引擎（下一次状态刷新前都用它渲染）。 */
    private fun onEdgeToggled(from: String, to: String, checked: Boolean) {
        edgeOverrides["$from|$to"] = checked
        if (handle != 0L) {
            MicWeaveBridge.setForward(handle, from, to, checked)
        }
    }

    /** 引擎状态已经和用户的点击一致：丢掉覆盖值，回到纯状态驱动。 */
    private fun syncEdgeOverrides(edges: JSONArray?) {
        if (edges == null) return
        val iterator = edgeOverrides.entries.iterator()
        while (iterator.hasNext()) {
            val entry = iterator.next()
            val parts = entry.key.split('|', limit = 2)
            if (parts.size == 2 && engineEdge(edges, parts[0], parts[1]) == entry.value) {
                iterator.remove()
            }
        }
    }

    /** 把状态 JSON 翻译成可读信息（不再直接展示 JSON）。 */
    private fun applyStatus(status: JSONObject) {
        val network = status.optJSONObject("network")
        lastNetwork = network
        // 通讯数据测试：一轮的进度与最近一次汇总（文件在对端程序运行目录里）。
        val link = status.optJSONObject("link_test")
        linkSending = link?.optBoolean("sending") == true
        renderState()
        renderClients(status, network)

        val lines = mutableListOf<String>()
        val t = { key: String -> Strings.t(lang, key) }
        link?.let { info ->
            if (info.optBoolean("sending")) {
                lines += String.format(
                    "%s #%d %d/%d",
                    t("link_test_sending"),
                    info.optInt("run"),
                    info.optInt("sent"),
                    info.optInt("planned"),
                )
            }
            info.optJSONObject("summary")?.let { summary ->
                lines += String.format(
                    "%s lost=%d corrupt=%d dup=%d reorder=%d jitter=%.2fms",
                    summary.optString("path"),
                    summary.optLong("lost"),
                    summary.optLong("corrupt"),
                    summary.optLong("duplicates"),
                    summary.optLong("reordered"),
                    summary.optDouble("jitter_ms", 0.0),
                )
            }
        }
        val format = status.optJSONObject("session_format")
        val rate = format?.optInt("sample_rate") ?: 0
        val ch = format?.optInt("channels") ?: 0
        lines += "${t("st_session")}: ${status.optString("name")} · " +
            String.format("%.1f s · %d Hz/%d ch", status.optDouble("uptime_secs"), rate, ch)

        if (network == null) {
            lines += "${t("st_network")}: ${t("st_none")}"
        } else {
            val role = network.optString("role")
            val roleText = if (role == "listen") t("role_server") else t("role_client")
            val peer = if (network.optString("peer_addr") == "waiting") {
                t("state_listening").format(LISTEN_PORT)
            } else {
                network.optString("peer_addr")
            }
            lines += "${t("st_network")}: ${t("st_routerole")} $roleText · " +
                "${t("st_listen")} ${network.optString("local_addr")} · " +
                "${t("st_peer")} $peer · " +
                "${t("st_rx")} ${network.optLong("rx_frames")} ${t("st_frames")} · " +
                "${t("st_clients")} ${network.optJSONArray("clients")?.length() ?: 0}"
            // 实时网速：发送 = 本机发出的，接收 = 本机收到的（都是音频负载，不含包头）。
            lines += String.format(
                "%s: %s %.1f kbit/s · %s %.1f kbit/s",
                t("st_speed"),
                t("st_tx"),
                network.optDouble("tx_kbps", 0.0),
                t("st_rx_rate"),
                network.optDouble("rx_kbps", 0.0),
            )
            lines += t("st_payload_only")
            // 出站构成：总速率只有一条数字，看不出这些字节是谁发的。
            val streams = network.optJSONArray("tx_streams")
            if (streams != null && streams.length() > 0) {
                lines += "${t("st_tx_breakdown")}:"
                for (i in 0 until streams.length()) {
                    val stream = streams.optJSONObject(i) ?: continue
                    val kind = when (stream.optString("kind")) {
                        "push" -> t("kind_push")
                        "aec" -> t("kind_aec")
                        "forward" -> t("kind_forward")
                        else -> t("kind_linktest")
                    }
                    val targets = stream.optJSONArray("targets")?.let { arr ->
                        (0 until arr.length()).joinToString(",") { "#${arr.optInt(it)}" }
                    }.orEmpty().ifEmpty { "-" }
                    lines += String.format(
                        "    %s · %s · stream %d · %.1f kbit/s · %s",
                        stream.optString("label"),
                        kind,
                        stream.optInt("stream_id"),
                        stream.optDouble("kbps", 0.0),
                        targets,
                    )
                }
            }
        }

        val routes = status.optJSONArray("routes")
        if (routes != null) {
            for (i in 0 until routes.length()) {
                val route = routes.optJSONObject(i) ?: continue
                val name = route.optString("name")
                val mode = route.optString("mode")
                // 路由改名后按方向判断：network-out = 本机采集，network-in = 播放。
                val label = when (mode) {
                    "network-out" -> t("st_capture")
                    "network-in" -> t("st_playback")
                    else -> name
                }
                val state = if (mode == "network-out") {
                    if (capturing) t("st_on") else t("st_off")
                } else {
                    t("st_on")
                }
                val device = route.optString("device")
                val deviceText = if (device.isEmpty() || device == "null") "" else " · $device"
                lines += "$label: $state · $name ${route.optLong("frames")} ${t("st_frames")}" +
                    " · ${route.optString("device_state")}$deviceText" +
                    " · ${levelBar(route.optDouble("level_db", -100.0))}"
            }
        }

        val aec = status.optJSONObject("aec")
        if (aec != null) {
            // 参考延迟由引擎自动估计：这里只展示引擎给出的值，不再需要手工填写。
            val engine = aec.optJSONObject("engine")
            var text = "${t("st_aec")}: ${aec.optString("backend")} · " +
                String.format("%.1f ms", aec.optDouble("algorithmic_latency_ms"))
            if (engine != null) {
                text += String.format(
                    " · delay %.1f ms (conf %.2f)",
                    engine.optDouble("estimated_delay_ms", 0.0),
                    engine.optDouble("delay_confidence", 0.0),
                )
            }
            if (!aec.isNull("erle_db")) {
                text += String.format(" · ERLE %.1f dB", aec.optDouble("erle_db", 0.0))
            }
            lines += text
        }
        // 管线诊断：一眼看出瓶颈在哪一级（界面上一行，完整数据可一键导出）。
        status.optJSONObject("pipeline")?.let { pipeline ->
            val capture = pipeline.optJSONObject("capture")
            val receive = pipeline.optJSONObject("receive")
            val decode = pipeline.optJSONObject("decode")
            val playback = pipeline.optJSONObject("playback")
            val loopStats = pipeline.optJSONObject("loop_stats")
            lines += String.format(
                "%s: %.1f/%.1f fps · realtime %.2f · recv %.1f pkt/s · %.0f%% PLC · tick p95 %.0f ms",
                t("st_pipeline"),
                capture?.optDouble("frames_per_sec", 0.0) ?: 0.0,
                capture?.optDouble("expected_frames_per_sec", 0.0) ?: 0.0,
                capture?.optDouble("realtime_ratio", 0.0) ?: 0.0,
                receive?.optDouble("packets_per_sec", 0.0) ?: 0.0,
                (decode?.optDouble("conceal_ratio", 0.0) ?: 0.0) * 100.0,
                loopStats?.optJSONObject("tick_ms")?.optDouble("p95_ms", 0.0) ?: 0.0,
            )
            lines += "${t("st_verdict")}: ${pipeline.optString("verdict")}"
            if ((playback?.optLong("underruns", 0) ?: 0) > 0) {
                lines += String.format(
                    "%s: underrun %d · buffer %.0f ms",
                    t("st_playback"),
                    playback?.optLong("underruns", 0) ?: 0,
                    playback?.optDouble("ring_depth_ms", 0.0) ?: 0.0,
                )
            }
        }
        statusView.text = lines.joinToString("\n")
    }

    /**
     * dBFS 电平条：-60 dB 以下视为静音，-60..0 线性映射成 10 格方块条，右侧给数值。
     * 录音端读的是进 AEC 前的输入电平，接收端读的是 AEC 之后的回放电平（由引擎侧给出）。
     */
    private fun levelBar(db: Double): String {
        val ratio = ((db.coerceIn(-60.0, 0.0) + 60.0) / 60.0)
        val filled = (ratio * 10).roundToInt().coerceIn(0, 10)
        val bar = "█".repeat(filled) + "░".repeat(10 - filled)
        val text = if (db <= -99.0) "-∞ dBFS" else String.format("%.1f dBFS", db)
        return "[$bar] $text"
    }

    /**
     * 只有真正销毁（用户划掉任务、Activity finish）才断开会话。
     *
     * 切后台 / 息屏**不**走这里：会话由前台服务（[SessionService]，`microphone` 类型）
     * 保活，并持有 CPU 唤醒锁与 Wi-Fi 锁，采集与收发在息屏后继续。停止请用「断开」按钮。
     */
    override fun onDestroy() {
        poller.removeCallbacks(pollStatus)
        disconnect()
        abandonAudioFocus()
        super.onDestroy()
    }
}
