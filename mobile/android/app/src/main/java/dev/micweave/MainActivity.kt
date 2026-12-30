package dev.micweave

import android.Manifest
import android.content.Context
import android.content.pm.PackageManager
import android.media.AudioAttributes
import android.media.AudioFocusRequest
import android.media.AudioManager
import android.os.Bundle
import android.os.Handler
import android.os.Looper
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
    private var lang: String = Strings.detectLang()
    private var audioBackendReady = false
    private var audioManager: AudioManager? = null
    private var focusRequest: AudioFocusRequest? = null
    private val poller = Handler(Looper.getMainLooper())

    private lateinit var titleView: TextView
    private lateinit var statusView: TextView
    private lateinit var roleLabel: TextView
    private lateinit var serverRadio: RadioButton
    private lateinit var clientRadio: RadioButton
    private lateinit var peerLabel: TextView
    private lateinit var peerInput: EditText
    private lateinit var startButton: Button
    private lateinit var stopButton: Button
    private lateinit var devicesButton: Button
    private lateinit var langButton: Button

    private val pollStatus = object : Runnable {
        override fun run() {
            if (handle != 0L) {
                statusView.text = MicWeaveBridge.statusJson(handle)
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
        serverRadio = RadioButton(this).apply { isChecked = true }
        clientRadio = RadioButton(this)
        val roleGroup = RadioGroup(this).apply {
            orientation = RadioGroup.HORIZONTAL
            addView(serverRadio)
            addView(clientRadio)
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
        audioBackendReady = MicWeaveBridge.initAudio(applicationContext)

        applyLanguage()
        if (!audioBackendReady) {
            statusView.text = Strings.t(lang, "audio_init_failed")
        }

        requestMicPermission()
        poller.postDelayed(pollStatus, 500)
    }

    /** 按当前语言刷新所有可见文本（切换语言后立即调用）。 */
    private fun applyLanguage() {
        titleView.text = Strings.t(lang, "app_name") + " v" + MicWeaveBridge.version()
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
            """
            [[routes]]
            name = "mic-to-network"
            source = { kind = "mic" }
            processing = [ { kind = "aec" } ]
            sink = { kind = "network" }
            """.trimIndent()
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
        handle = MicWeaveBridge.createSession(buildConfig(), statusPath, false)
        if (handle == 0L) {
            statusView.text = Strings.t(lang, "create_failed")
            abandonAudioFocus()
            return
        }
        if (!MicWeaveBridge.startSession(handle)) {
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
