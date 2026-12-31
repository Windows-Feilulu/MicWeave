package dev.micweave

import android.content.Context

/**
 * JNI 桥：只做 Kotlin ↔ C ABI 的类型转换，所有音频/网络逻辑都在 Rust 引擎
 * （`micweave-ffi`）里。对应实现见 src/main/cpp/micweave_jni.cpp。
 *
 * 返回的字符串由 Rust 分配、在本层释放；句柄为 0 表示创建失败。
 */
object MicWeaveBridge {
    init {
        System.loadLibrary("micweavejni")
    }

    @JvmStatic external fun version(): String

    /**
     * 指定数据目录（通讯测试记录、诊断报告的默认位置）。
     *
     * 必须在创建会话前调用：Android 进程的工作目录是 `/`，不可写。
     */
    @JvmStatic external fun setDataDir(dir: String)

    @JvmStatic external fun devicesJson(): String

    @JvmStatic external fun platformReportJson(): String

    /**
     * 注入 AAudio（oboe）后端需要的 JavaVM 与 Context，必须在 [createSession] 之前调用。
     * 重复调用是幂等的；返回 false 表示上下文无效。
     */
    @JvmStatic external fun initAudio(context: Context): Boolean

    /** 创建会话；失败返回 0，原因通过 [lastError] 获取。 */
    @JvmStatic external fun createSession(
        configToml: String,
        statusPath: String,
        synthetic: Boolean,
    ): Long

    @JvmStatic external fun lastError(handle: Long): String

    @JvmStatic external fun startSession(handle: Long): Boolean

    @JvmStatic external fun isRunning(handle: Long): Boolean

    @JvmStatic external fun statusJson(handle: Long): String

    /** 开启/关闭本机采集并发送（「开始采集」开关）；不会重建会话，对端握手保持不变。 */
    @JvmStatic external fun setCapture(handle: Long, enabled: Boolean): Boolean

    /**
     * 开关一条转发边：`from`/`to` 用引擎状态里的名字（本机采集路由名 / `playback` /
     * `remote:<客户端编号>`）。运行中即时生效，不重建会话。
     */
    @JvmStatic external fun setForward(handle: Long, from: String, to: String, enabled: Boolean): Boolean

    /**
     * 通讯数据测试：按节奏发 [packets] 个 [payloadBytes] 字节的探测包，
     * 电脑端会把逐包记录写到它的程序运行目录（含丢包/乱序/抖动/时钟偏差汇总）。
     * [label] 是本机自述（型号 / 系统版本），会写进对方的文件里。
     */
    @JvmStatic external fun startLinkTest(
        handle: Long,
        label: String,
        packets: Int,
        packetsPerSec: Int,
        payloadBytes: Int,
    ): Boolean

    @JvmStatic external fun stopSession(handle: Long)

    @JvmStatic external fun destroySession(handle: Long)

    /**
     * 一键导出管线诊断报告（Markdown，末尾附完整 JSON）。
     *
     * [dir] 必须是应用自己的可写目录（Android 进程工作目录 `/` 不可写）。返回 JSON：
     * `{"ok":true,"path":"…"}` 或 `{"ok":false,"kind":"no_session|no_status|dir","message":"…"}`。
     */
    @JvmStatic external fun exportDiagnostics(handle: Long, dir: String): String
}
