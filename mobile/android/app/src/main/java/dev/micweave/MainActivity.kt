package dev.micweave

import android.Manifest
import android.content.Context
import android.content.Intent
import android.content.pm.ApplicationInfo
import android.content.pm.PackageManager
import android.media.AudioAttributes
import android.media.AudioFocusRequest
import android.media.AudioManager
import android.os.Bundle
import android.os.Handler
import android.os.Looper
import android.util.Log
import android.widget.Button
import android.widget.EditText
import android.widget.LinearLayout
import android.widget.RadioButton
import android.widget.RadioGroup
import android.widget.TextView
import androidx.appcompat.app.AppCompatActivity
import androidx.core.app.ActivityCompat
import androidx.core.content.ContextCompat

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
    private var lang: String = Strings.detectLang()
    private var audioBackendReady = false
    private var audioManager: AudioManager? = null
    private var focusRequest: AudioFocusRequest? = null
    private val poller = Handler(Looper.getMainLooper())

    private lateinit var titleView: TextView
    private lateinit var statusView: TextView
    private lateinit var roleLabel: TextView
    private lateinit var roleGroup: RadioGroup
    private lateinit var serverRadio: RadioButton
    private lateinit var clientRadio: RadioButton
    private lateinit var peerLabel: TextView
    private lateinit var peerInput: EditText
    private lateinit var startButton: Button
    private lateinit var stopButton: Button
    private lateinit var devicesButton: Button
    private lateinit var langButton: Button

    companion object {
        private const val TAG = "MicWeave"
        private const val EXTRA_AUTOSTART = "micweave.autostart"
        private const val EXTRA_ROLE = "micweave.role"
        private const val EXTRA_PEER = "micweave.peer"
        private const val EXTRA_ROUTE = "micweave.route"
    }

    private val pollStatus = object : Runnable {
        override fun run() {
            if (handle != 0L) {
                statusView.text = MicWeaveBridge.statusJson(handle)
                // debug 构建每 5 秒把状态打到 logcat，便于无 UI 自动化时核对链路指标。
                if (isDebuggable && ++statusTicks % 10 == 0) {
                    Log.i(TAG, "status: ${statusView.text}")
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

        startButton = Button(this).apply { setOnClickListener { startSession() } }
        stopButton = Button(this).apply { setOnClickListener { stopSession() } }
        devicesButton = Button(this).apply {
            setOnClickListener { statusView.text = MicWeaveBridge.devicesJson() }
        }

        statusView = TextView(this).apply { textSize = 12f }

        root.addView(titleView)
        root.addView(langButton)
        root.addView(roleLabel)
        root.addView(roleGroup)
        root.addView(peerLabel)
        root.addView(peerInput)
        root.addView(startButton)
        root.addView(stopButton)
        root.addView(devicesButton)
        root.addView(statusView)
        setContentView(root)

        audioManager = getSystemService(Context.AUDIO_SERVICE) as? AudioManager
        // AAudio/oboe 需要 JavaVM + Context，必须在任何采集/播放流创建之前注入。
        // 原生库加载失败（UnsatisfiedLinkError）时不要直接闪退，改为在界面上报错并留 logcat。
        audioBackendReady = try {
            MicWeaveBridge.initAudio(applicationContext)
        } catch (e: UnsatisfiedLinkError) {
            Log.e(TAG, "native libraries failed to load", e)
            false
        }
        Log.i(TAG, "native audio init ok=$audioBackendReady version=$nativeVersion")

        applyLanguage()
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
        Log.i(TAG, "autostart: role=${role ?: "listen"} peer=${peerInput.text}")
        startButton.post { startSession() }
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
        startButton.text = Strings.t(lang, "start")
        stopButton.text = Strings.t(lang, "stop")
        devicesButton.text = Strings.t(lang, "devices")
    }

    private fun requestMicPermission() {
        if (ContextCompat.checkSelfPermission(this, Manifest.permission.RECORD_AUDIO)
            != PackageManager.PERMISSION_GRANTED
        ) {
            ActivityCompat.requestPermissions(
                this,
                arrayOf(Manifest.permission.RECORD_AUDIO, Manifest.permission.INTERNET),
                1001,
            )
        }
    }

    /** 生成当前角色对应的 TOML 配置（与桌面端共用同一份 schema）。 */
    private fun buildConfig(): String {
        val transport = StringBuilder(
            """
            [transport]
            bind = "0.0.0.0:47777"
            """.trimIndent(),
        )
        val route = if (clientRadio.isChecked) {
            transport.append("\nrole = \"connect\"\npeer = \"${peerInput.text.toString().trim()}\"")
            if (playbackOnly) {
                // debug 自动化专用：客户端只收不发，用来验证「接收 → 解码 → AAudio 播放」。
                """
                [[routes]]
                name = "network-to-speaker"
                source = { kind = "network" }
                sink = { kind = "speaker" }
                """.trimIndent()
            } else {
                """
                [[routes]]
                name = "mic-to-network"
                source = { kind = "mic" }
                processing = [ { kind = "aec" } ]
                sink = { kind = "network" }
                """.trimIndent()
            }
        } else {
            transport.append("\nrole = \"listen\"")
            """
            [[routes]]
            name = "network-to-speaker"
            source = { kind = "network" }
            sink = { kind = "speaker" }
            """.trimIndent()
        }
        return """
            [session]
            name = "android-endpoint"
            sample_rate = 48000
            channels = 1
            frame_ms = 20

            [aec]
            enabled = true
            backend = "cpu"

            $transport

            $route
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
                        stopSession()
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

    private fun startSession() {
        if (handle != 0L) return
        Log.i(TAG, "startSession: role=${if (clientRadio.isChecked) "connect" else "listen"} audioReady=$audioBackendReady")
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
        }
    }

    private fun stopSession() {
        if (handle == 0L) return
        statusView.text = MicWeaveBridge.statusJson(handle)
        MicWeaveBridge.stopSession(handle)
        MicWeaveBridge.destroySession(handle)
        handle = 0
        abandonAudioFocus()
    }

    /**
     * 切后台即停会话：本轮没有实现前台服务（`FOREGROUND_SERVICE_MICROPHONE`），
     * 长时间后台录音会被系统限制甚至杀死，直接停止比留下半死的音频线程更可靠。
     */
    override fun onStop() {
        stopSession()
        super.onStop()
    }

    override fun onDestroy() {
        poller.removeCallbacks(pollStatus)
        stopSession()
        abandonAudioFocus()
        super.onDestroy()
    }
}
