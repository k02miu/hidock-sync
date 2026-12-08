package dev.hidock.sync.usb

import android.app.Notification
import android.app.NotificationChannel
import android.app.NotificationManager
import android.app.PendingIntent
import android.app.Service
import android.content.BroadcastReceiver
import android.content.Context
import android.content.Intent
import android.content.IntentFilter
import android.content.pm.ServiceInfo
import android.hardware.usb.UsbDeviceConnection
import android.hardware.usb.UsbManager
import android.net.ConnectivityManager
import android.net.Network
import android.net.NetworkCapabilities
import android.os.Build
import android.os.IBinder
import android.os.ParcelFileDescriptor
import android.os.PowerManager
import android.util.Log
import java.util.concurrent.atomic.AtomicBoolean
import org.json.JSONObject

class UsbSyncService : Service() {
    private val started = AtomicBoolean(false)
    private val stopping = AtomicBoolean(false)
    private val connectionLock = Any()
    private var connection: UsbDeviceConnection? = null
    @Volatile private var deviceName: String? = null

    private val detachReceiver = object : BroadcastReceiver() {
        override fun onReceive(context: Context, intent: Intent) {
            val name = deviceName ?: return
            if (intent.action == UsbManager.ACTION_USB_DEVICE_DETACHED &&
                UsbRuntime.devices(context).none { it.deviceName == name }) {
                closeConnection()
                UsbRuntime.patch(JSONObject().put("connected", false))
            }
        }
    }

    override fun onCreate() {
        super.onCreate()
        UsbNotifications.createChannel(this)
        val filter = IntentFilter(UsbManager.ACTION_USB_DEVICE_DETACHED)
        if (Build.VERSION.SDK_INT >= 33) {
            registerReceiver(detachReceiver, filter, Context.RECEIVER_EXPORTED)
        } else {
            @Suppress("DEPRECATION")
            registerReceiver(detachReceiver, filter)
        }
    }

    override fun onBind(intent: Intent?): IBinder? = null

    override fun onStartCommand(intent: Intent?, flags: Int, startId: Int): Int {
        if (!started.compareAndSet(false, true)) return START_NOT_STICKY
        deviceName = intent?.getStringExtra(EXTRA_DEVICE)
        val manual = intent?.getBooleanExtra(EXTRA_MANUAL, false) == true
        val notification = UsbNotifications.ongoing(this, "同期待機中")
        try {
            if (Build.VERSION.SDK_INT >= 29) {
                val types = ServiceInfo.FOREGROUND_SERVICE_TYPE_DATA_SYNC or
                    if (deviceName != null) ServiceInfo.FOREGROUND_SERVICE_TYPE_CONNECTED_DEVICE else 0
                startForeground(UsbNotifications.ONGOING_ID, notification, types)
            } else {
                startForeground(UsbNotifications.ONGOING_ID, notification)
            }
        } catch (_: RuntimeException) {
            UsbRuntime.status("error", "転送サービスを開始できませんでした。P1 の権限を確認し、アプリを開いてもう一度お試しください。")
            UsbRuntime.serviceRequested.set(false)
            stopSelf()
            return START_NOT_STICKY
        }

        UsbRuntime.worker.execute {
            val wakeLock = getSystemService(PowerManager::class.java)
                .newWakeLock(PowerManager.PARTIAL_WAKE_LOCK, "HiDockSync:transfer")
            try {
                wakeLock.acquire(30 * 60 * 1000L)
                if (!stopping.get()) performSync(manual)
            } catch (_: Exception) {
                val message = "同期を続行できませんでした。アプリで状態を確認して再試行してください。"
                UsbRuntime.status("error", message)
                UsbNotifications.complete(this, "同期エラー", message)
            } finally {
                closeConnection()
                if (wakeLock.isHeld) wakeLock.release()
                mainExecutorCompat {
                    stopForeground(STOP_FOREGROUND_REMOVE)
                    UsbRuntime.serviceRequested.set(false)
                    stopSelf()
                }
            }
        }
        return START_NOT_STICKY
    }

    private fun performSync(manual: Boolean) {
        val values = UsbRuntime.settings(this)
        val target = deviceName
        var captureError: String? = null
        if (target != null) {
            UsbRuntime.status("connecting", "P1 に接続中", true)
            captureError = try {
                withUsbFd(target) { fd ->
                    UsbNotifications.progress(this, "P1 から取り込み中")
                    val read = UsbRuntime.runNative(this, fd, values, manual)
                    Log.i(UsbRuntime.TAG, "USB capture phase=${read.optString("phase")}, pending=${read.optInt("pending")}")
                    if (read.optString("phase") == "error") read.optString("message") else null
                }
            } catch (_: Exception) {
                "P1 を開けませんでした。USB 権限を確認し、HiNotes で接続中なら切断してください。"
            }
        }
        if (stopping.get()) return
        UsbNotifications.progress(this, "Google Drive 同期を確認中")
        var result = syncQueued(this, values, manual)
        DriveRetryService.schedule(this, values, result)
        if (!stopping.get() && target != null && captureError == null
            && values.optBoolean("delete_after_upload", false)
            && result.optInt("pending", -1) == 0 && result.optString("phase") != "error") {
            result = try {
                withUsbFd(target) { fd ->
                    UsbNotifications.progress(this, "P1 本体の削除対象を確認中")
                    syncQueued(this, values, manual, cleanupFd = fd)
                }
            } catch (_: Exception) {
                UsbRuntime.status("error", "P1 本体の削除を確認できませんでした。")
                UsbRuntime.readStatus()
            }
        }
        when {
            captureError != null -> {
                UsbRuntime.status("error", captureError)
                UsbNotifications.complete(this, "取り込みエラー", captureError)
            }
            result.optString("phase") == "complete" ->
                UsbNotifications.complete(this, "同期完了", result.optString("message", "録音を Google Drive に保存しました。"))
            result.optString("phase") == "error" ->
                UsbNotifications.complete(this, "同期エラー", result.optString("message", "アプリで詳細を確認してください。"))
        }
    }

    private fun <T> withUsbFd(target: String, operation: (Int) -> T): T {
        val device = checkNotNull(UsbRuntime.devices(this).firstOrNull { it.deviceName == target })
        val manager = UsbRuntime.manager(this)
        check(manager.hasPermission(device))
        val opened = checkNotNull(manager.openDevice(device))
        try {
            val duplicate = synchronized(connectionLock) {
                connection = opened
                check(!stopping.get() && opened.fileDescriptor >= 0)
                // Keep a descriptor stable even if a detach closes the Java connection.
                ParcelFileDescriptor.fromFd(opened.fileDescriptor)
            }
            duplicate.use { return operation(it.fd) }
        } finally {
            closeConnection()
        }
    }

    private fun closeConnection() {
        synchronized(connectionLock) {
            connection?.close()
            connection = null
        }
    }

    private fun mainExecutorCompat(task: () -> Unit) {
        android.os.Handler(mainLooper).post(task)
    }

    override fun onTimeout(startId: Int, fgsType: Int) {
        stopping.set(true)
        closeConnection()
        NativeBridge.setUploadAllowed(false)
        UsbRuntime.status("retrying", "転送サービスの実行時間に達しました。キューから再試行します。")
        stopForeground(STOP_FOREGROUND_REMOVE)
        stopSelf(startId)
    }

    override fun onDestroy() {
        stopping.set(true)
        closeConnection()
        unregisterReceiver(detachReceiver)
        super.onDestroy()
    }

    companion object {
        private const val EXTRA_DEVICE = "hidock_device"
        private const val EXTRA_MANUAL = "hidock_manual"

        /** Call from a visible activity or the resumed USB permission callback. */
        fun start(context: Context, deviceName: String?, manual: Boolean): Boolean {
            if (!UsbRuntime.serviceRequested.compareAndSet(false, true)) return false
            val intent = Intent(context, UsbSyncService::class.java)
                .putExtra(EXTRA_DEVICE, deviceName)
                .putExtra(EXTRA_MANUAL, manual)
            try {
                if (Build.VERSION.SDK_INT >= 26) context.startForegroundService(intent) else context.startService(intent)
                return true
            } catch (_: RuntimeException) {
                UsbRuntime.serviceRequested.set(false)
                UsbRuntime.status("error", "Android が転送の開始を制限しました。アプリを開いて再試行してください。")
                return false
            }
        }
    }
}

internal fun syncQueued(context: Context, values: JSONObject, manual: Boolean, cleanupFd: Int = -1): JSONObject {
    val coordinator = DriveIdentity.coordinatorToken(context).orEmpty()
    val configured = values.optString("coordinator_url").isNotBlank() && coordinator.isNotBlank()
    val policy = UploadPolicy(context, values, configured)
    return try {
        policy.start()
        val token = if (policy.refresh()) DriveIdentity.accessToken(context).orEmpty() else ""
        val allowUpload = policy.refresh()
        UsbRuntime.runNative(
            context, cleanupFd, values, manual, token, coordinator,
            allowUpload && token.isNotBlank(), cleanupOnly = cleanupFd >= 0,
        )
    } finally {
        policy.close()
    }
}

/** Rechecks the active network before each pass and updates Rust's request gate on changes. */
private class UploadPolicy(
    private val context: Context,
    private val settings: JSONObject,
    private val configured: Boolean,
) : ConnectivityManager.NetworkCallback() {
    private val manager = context.getSystemService(ConnectivityManager::class.java)
    private var registered = false

    @Synchronized fun start() {
        if (!configured) return
        registered = try {
            manager.registerDefaultNetworkCallback(this)
            true
        } catch (_: RuntimeException) {
            false
        }
    }

    @Synchronized fun refresh(): Boolean {
        val allowed = registered && UsbRuntime.uploadAllowed(context, settings)
        NativeBridge.setUploadAllowed(allowed)
        return allowed
    }

    override fun onAvailable(network: Network) { refresh() }
    override fun onLost(network: Network) { refresh() }
    override fun onCapabilitiesChanged(network: Network, capabilities: NetworkCapabilities) { refresh() }

    @Synchronized fun close() {
        val wasRegistered = registered
        registered = false
        NativeBridge.setUploadAllowed(false)
        if (wasRegistered) manager.unregisterNetworkCallback(this)
    }
}

internal object UsbNotifications {
    private const val CHANNEL = "hidock_sync"
    const val ONGOING_ID = 7001
    private const val RESULT_ID = 7002

    fun createChannel(context: Context) {
        if (Build.VERSION.SDK_INT >= 26) {
            manager(context).createNotificationChannel(
                NotificationChannel(CHANNEL, "HiDock 同期", NotificationManager.IMPORTANCE_LOW),
            )
        }
    }

    @Suppress("DEPRECATION")
    private fun builder(context: Context): Notification.Builder {
        val launch = context.packageManager.getLaunchIntentForPackage(context.packageName)
        val builder = if (Build.VERSION.SDK_INT >= 26) Notification.Builder(context, CHANNEL) else Notification.Builder(context)
        if (launch != null) builder.setContentIntent(PendingIntent.getActivity(
            context, 0, launch, PendingIntent.FLAG_UPDATE_CURRENT or PendingIntent.FLAG_IMMUTABLE,
        ))
        return builder.setSmallIcon(R.drawable.ic_hidock_notification)
    }

    fun ongoing(context: Context, content: String): Notification =
        builder(context).setContentTitle("HiDock Sync").setContentText(content)
            .setOnlyAlertOnce(true).setOngoing(true).build()

    fun progress(context: Context, content: String) {
        try {
            manager(context).notify(ONGOING_ID, ongoing(context, content))
        } catch (_: SecurityException) {
            // An Android 13 notification denial must not interrupt the service.
        }
    }

    fun complete(context: Context, title: String, message: String) {
        createChannel(context)
        try {
            manager(context).notify(RESULT_ID, builder(context).setContentTitle(title).setContentText(message)
                .setStyle(Notification.BigTextStyle().bigText(message)).setAutoCancel(true).build())
        } catch (_: SecurityException) {
            Log.i(UsbRuntime.TAG, "Notification permission unavailable")
        }
    }

    private fun manager(context: Context): NotificationManager =
        context.getSystemService(NotificationManager::class.java)
}
