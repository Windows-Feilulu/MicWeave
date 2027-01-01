package dev.micweave

import android.app.Notification
import android.app.NotificationChannel
import android.app.NotificationManager
import android.app.PendingIntent
import android.app.Service
import android.content.Context
import android.content.Intent
import android.content.pm.ServiceInfo
import android.net.wifi.WifiManager
import android.os.Build
import android.os.IBinder
import android.os.PowerManager
import android.util.Log
import androidx.core.app.NotificationCompat
import androidx.core.app.ServiceCompat

/**
 * 会话前台服务：息屏 / 切后台时连接与采集都要继续。
 *
 * 之前没有前台服务，`MainActivity.onStop()` 直接 `disconnect()`——息屏即断开，这条路
 * 走不通。Android 从 8.0 起对后台应用限制麦克风访问，从 12 起前台服务必须声明类型；
 * 所以这里做两件事：
 *
 * 1. 以 `microphone` 类型的前台服务运行（常驻通知），进程在息屏后不会被降级/杀掉；
 * 2. 持有 `PARTIAL_WAKE_LOCK`（CPU 不睡，音频线程才能按时收发）与 Wi-Fi 高性能锁
 *    （屏幕关掉后 Wi-Fi 不会进入省电断流）。
 *
 * 服务的生命周期由 `MainActivity` 的会话句柄驱动：连接成功后 start，断开/失败时 stop，
 * 因此不会出现「没会话却常驻通知」。
 */
class SessionService : Service() {
    private var wakeLock: PowerManager.WakeLock? = null
    private var wifiLock: WifiManager.WifiLock? = null

    override fun onBind(intent: Intent?): IBinder? = null

    override fun onCreate() {
        super.onCreate()
        createChannel()
    }

    override fun onStartCommand(intent: Intent?, flags: Int, startId: Int): Int {
        startInForeground()
        acquireLocks()
        return START_NOT_STICKY
    }

    override fun onDestroy() {
        releaseLocks()
        super.onDestroy()
    }

    private fun startInForeground() {
        val notification = buildNotification()
        // startForeground 在 API 34 上必须给出与 Manifest 一致的 foregroundServiceType，
        // ServiceCompat 会把低版本的差异吃掉。
        val type = if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.Q) {
            ServiceInfo.FOREGROUND_SERVICE_TYPE_MICROPHONE
        } else {
            0
        }
        try {
            ServiceCompat.startForeground(this, NOTIFICATION_ID, notification, type)
        } catch (e: RuntimeException) {
            // 前台服务被系统拒绝（例如用户在后台撤销了麦克风权限）：不要因此让进程崩溃，
            // 会话本身还在跑，只是失去了息屏保活。
            Log.e(TAG, "startForeground failed", e)
        }
    }

    private fun buildNotification(): Notification {
        val lang = Strings.detectLang()
        val open = PendingIntent.getActivity(
            this,
            0,
            Intent(this, MainActivity::class.java),
            PendingIntent.FLAG_UPDATE_CURRENT or PendingIntent.FLAG_IMMUTABLE,
        )
        return NotificationCompat.Builder(this, CHANNEL_ID)
            .setSmallIcon(android.R.drawable.ic_btn_speak_now)
            .setContentTitle(Strings.t(lang, "service_title"))
            .setContentText(Strings.t(lang, "service_text"))
            .setContentIntent(open)
            .setOngoing(true)
            .setShowWhen(false)
            .setPriority(NotificationCompat.PRIORITY_LOW)
            .build()
    }

    private fun createChannel() {
        val manager = getSystemService(Context.NOTIFICATION_SERVICE) as? NotificationManager
            ?: return
        if (manager.getNotificationChannel(CHANNEL_ID) != null) return
        val lang = Strings.detectLang()
        val channel = NotificationChannel(
            CHANNEL_ID,
            Strings.t(lang, "service_channel"),
            NotificationManager.IMPORTANCE_LOW,
        ).apply {
            description = Strings.t(lang, "service_text")
            setShowBadge(false)
        }
        manager.createNotificationChannel(channel)
    }

    private fun acquireLocks() {
        if (wakeLock == null) {
            val power = getSystemService(Context.POWER_SERVICE) as? PowerManager
            wakeLock = power?.newWakeLock(PowerManager.PARTIAL_WAKE_LOCK, "$TAG:session")?.apply {
                setReferenceCounted(false)
                acquire()
            }
        }
        if (wifiLock == null) {
            val wifi = applicationContext.getSystemService(Context.WIFI_SERVICE) as? WifiManager
            val mode = if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.Q) {
                WifiManager.WIFI_MODE_FULL_LOW_LATENCY
            } else {
                @Suppress("DEPRECATION")
                WifiManager.WIFI_MODE_FULL_HIGH_PERF
            }
            wifiLock = wifi?.createWifiLock(mode, "$TAG:session")?.apply {
                setReferenceCounted(false)
                acquire()
            }
        }
    }

    private fun releaseLocks() {
        wakeLock?.let { if (it.isHeld) it.release() }
        wakeLock = null
        wifiLock?.let { if (it.isHeld) it.release() }
        wifiLock = null
    }

    companion object {
        private const val TAG = "MicWeave"
        private const val CHANNEL_ID = "micweave.session"
        private const val NOTIFICATION_ID = 1001

        /** 连接成功后调用：以麦克风类型的前台服务运行，息屏不再断开。 */
        fun start(context: Context) {
            val intent = Intent(context, SessionService::class.java)
            try {
                if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.O) {
                    context.startForegroundService(intent)
                } else {
                    context.startService(intent)
                }
            } catch (e: RuntimeException) {
                // 后台启动前台服务被拒（极小概率，正常是在按钮回调里调）：只记录，不影响会话。
                Log.e(TAG, "cannot start session service", e)
            }
        }

        /** 断开 / 失败时调用：撤掉通知并释放唤醒锁与 Wi-Fi 锁。 */
        fun stop(context: Context) {
            context.stopService(Intent(context, SessionService::class.java))
        }
    }
}
