package dev.hidock.sync.usb

import android.Manifest
import android.app.Activity
import android.app.PendingIntent
import android.content.BroadcastReceiver
import android.content.Context
import android.content.Intent
import android.content.IntentFilter
import android.content.pm.PackageManager
import android.hardware.usb.UsbDevice
import android.hardware.usb.UsbManager
import android.os.Build
import android.os.Handler
import android.util.Log
import android.webkit.WebView
import androidx.activity.result.ActivityResult
import androidx.activity.result.IntentSenderRequest
import androidx.appcompat.app.AppCompatActivity
import androidx.lifecycle.Lifecycle
import app.tauri.annotation.ActivityCallback
import app.tauri.annotation.Command
import app.tauri.annotation.TauriPlugin
import app.tauri.plugin.Invoke
import app.tauri.plugin.JSObject
import app.tauri.plugin.Plugin
import com.google.android.gms.auth.api.identity.AuthorizationResult
import java.io.File
import org.json.JSONObject

@TauriPlugin
class HidockUsbPlugin(private val owner: Activity) : Plugin(owner) {
    private var resumed = false
    private var registered = false
    private var googleBusy = false
    private var lastAutomatic: String? = null
    private var permissionRequest: Request? = null
    private var readyRequest: Request? = null
    private var requestNumber = 0
    private var checkedStartupQueue = false
    private val handler = Handler(owner.mainLooper)
    private val rescan = Runnable { if (resumed) automatic() }

    private sealed class DeviceAction(val invoke: Invoke) {
        class Probe(invoke: Invoke) : DeviceAction(invoke)
        class Setting(invoke: Invoke, val changeJson: String) : DeviceAction(invoke)
    }

    private data class Request(
        val name: String,
        val manual: Boolean,
        val action: DeviceAction? = null,
        val id: Int = 0,
    )

    private val permissionAction get() = "${owner.packageName}.HIDOCK_USB_PERMISSION"

    private val permissions = object : BroadcastReceiver() {
        override fun onReceive(context: Context, intent: Intent) {
            val request = permissionRequest ?: return
            if (intent.action != permissionAction || intent.getIntExtra("request_id", -1) != request.id) return
            permissionRequest = null
            val device = UsbRuntime.devices(owner).firstOrNull { it.deviceName == request.name }
            // hasPermission is authoritative. Immutable PendingIntents do not
            // need to accept arbitrary result extras from another process.
            if (device == null || !UsbRuntime.manager(owner).hasPermission(device)) {
                rejectRequest(request, "P1 の USB アクセスが許可されませんでした。")
                return
            }
            if (!resumed) readyRequest = request else begin(request)
        }
    }

    private val detached = object : BroadcastReceiver() {
        override fun onReceive(context: Context, intent: Intent) {
            if (intent.action != UsbManager.ACTION_USB_DEVICE_DETACHED) return
            val current = UsbRuntime.devices(owner)
            if (current.none { it.deviceName == lastAutomatic }) lastAutomatic = null
            if (current.isEmpty() && !UsbRuntime.serviceRequested.get()) {
                UsbRuntime.patch(JSONObject().put("phase", "waiting").put("message", "待機中")
                    .put("connected", false).put("busy", false))
            } else {
                UsbRuntime.patch(JSONObject().put("connected", current.isNotEmpty()))
            }
        }
    }

    override fun load(webView: WebView) {
        owner.runOnUiThread {
            registerReceivers()
            resumed = (owner as? AppCompatActivity)?.lifecycle?.currentState
                ?.isAtLeast(Lifecycle.State.RESUMED) == true
            if (resumed) handleResume()
        }
    }

    override fun onResume(activity: AppCompatActivity) {
        resumed = true
        registerReceivers()
        handleResume()
    }

    override fun onPause(activity: AppCompatActivity) {
        resumed = false
        handler.removeCallbacks(rescan)
    }

    override fun onDestroy(activity: AppCompatActivity) {
        handler.removeCallbacks(rescan)
        val message = "HiDock Sync を開いてから、P1 の操作をやり直してください。"
        permissionRequest?.action?.invoke?.reject(message)
        readyRequest?.action?.invoke?.reject(message)
        permissionRequest = null
        readyRequest = null
        if (registered) {
            owner.unregisterReceiver(permissions)
            owner.unregisterReceiver(detached)
            registered = false
        }
    }

    override fun onNewIntent(intent: Intent) {
        owner.runOnUiThread {
            if (intent.action == UsbManager.ACTION_USB_DEVICE_ATTACHED) {
                lastAutomatic = null
                if (resumed) automatic()
            }
        }
    }

    private fun registerReceivers() {
        if (registered) return
        val permission = IntentFilter(permissionAction)
        val detach = IntentFilter(UsbManager.ACTION_USB_DEVICE_DETACHED)
        if (Build.VERSION.SDK_INT >= 33) {
            owner.registerReceiver(permissions, permission, Context.RECEIVER_NOT_EXPORTED)
            owner.registerReceiver(detached, detach, Context.RECEIVER_EXPORTED)
        } else {
            @Suppress("DEPRECATION")
            owner.registerReceiver(permissions, permission)
            @Suppress("DEPRECATION")
            owner.registerReceiver(detached, detach)
        }
        registered = true
    }

    private fun handleResume() {
        val request = readyRequest
        readyRequest = null
        if (request != null) begin(request) else automatic()
        if (!checkedStartupQueue) {
            checkedStartupQueue = true
            if (UsbRuntime.devices(owner).isEmpty()) drainExistingQueue()
        }
    }

    private fun automatic() {
        val devices = UsbRuntime.devices(owner)
        UsbRuntime.patch(JSONObject().put("connected", devices.isNotEmpty()))
        val settings = try {
            UsbRuntime.settings(owner)
        } catch (_: Exception) {
            UsbRuntime.status("error", "HiDock の設定を読み取れませんでした。")
            return
        }
        if (devices.isEmpty() || !settings.optBoolean("auto_sync", true)) return
        val device = devices.singleOrNull()
        if (device == null) {
            UsbRuntime.status("error", "P1 が複数接続されています。同期する P1 を1台だけ接続してください。")
            return
        }
        if (lastAutomatic == device.deviceName || permissionRequest != null) return
        if (UsbRuntime.serviceRequested.get()) {
            handler.removeCallbacks(rescan)
            handler.postDelayed(rescan, 1000)
            return
        }
        lastAutomatic = device.deviceName
        request(device, false)
    }

    private fun request(device: UsbDevice, manual: Boolean, action: DeviceAction? = null) {
        if (permissionRequest != null || readyRequest != null || UsbRuntime.serviceRequested.get()) {
            action?.invoke?.reject("接続または転送を処理中です。")
            return
        }
        val request = Request(device.deviceName, manual, action)
        val manager = UsbRuntime.manager(owner)
        if (manager.hasPermission(device)) {
            begin(request)
            return
        }
        // A write requires an existing grant. Never retain it across a
        // permission dialog or replay it when Android grants access.
        if (action is DeviceAction.Setting) {
            action.invoke.reject("「状態を更新」で P1 の USB アクセスを許可してから、設定変更をやり直してください。")
            return
        }
        requestNumber += 1
        permissionRequest = request.copy(id = requestNumber)
        val callback = PendingIntent.getBroadcast(
            owner, requestNumber,
            Intent(permissionAction).setPackage(owner.packageName).putExtra("request_id", requestNumber),
            PendingIntent.FLAG_IMMUTABLE or PendingIntent.FLAG_ONE_SHOT,
        )
        if (action == null) UsbRuntime.status("connecting", "P1 の USB アクセス許可を待っています", true)
        try {
            manager.requestPermission(device, callback)
        } catch (_: RuntimeException) {
            callback.cancel()
            permissionRequest = null
            rejectRequest(request, "USB アクセス許可を要求できませんでした。")
        }
    }

    private fun rejectRequest(request: Request, message: String) {
        if (request.action == null) UsbRuntime.status("error", message)
        else request.action.invoke.reject(message)
    }

    private fun begin(request: Request) {
        val action = request.action
        if (action == null) {
            if (UsbSyncService.start(owner, request.name, request.manual)) requestNotifications()
            return
        }
        // Share the same single worker as recording transfer and queue retries.
        UsbRuntime.worker.execute {
            try {
                val manager = UsbRuntime.manager(owner)
                val found = UsbRuntime.devices(owner).firstOrNull { it.deviceName == request.name }
                if (found == null || !manager.hasPermission(found)) {
                    action.invoke.reject("P1 は接続されていないか、権限がありません。")
                    return@execute
                }
                val connection = manager.openDevice(found)
                if (connection == null) {
                    action.invoke.reject("P1 を開けませんでした。HiNotes が接続中であれば切断してください。")
                    return@execute
                }
                val reply = try {
                    val fd = connection.fileDescriptor
                    if (fd < 0) {
                        action.invoke.reject("P1 の USB ハンドルが無効です。")
                        return@execute
                    }
                    JSONObject(when (action) {
                        is DeviceAction.Probe -> NativeBridge.probe(fd)
                        is DeviceAction.Setting -> NativeBridge.setSetting(fd, action.changeJson)
                    })
                } finally {
                    connection.close()
                }
                when {
                    reply.has("error") -> action.invoke.reject(reply.optString("error"))
                    action is DeviceAction.Probe -> action.invoke.resolve(JSObject.fromJSONObject(reply))
                    reply.optBoolean("ok", false) -> action.invoke.resolve()
                    else -> action.invoke.reject("P1 の設定変更結果を確認できませんでした。状態を更新してください。")
                }
            } catch (_: Exception) {
                val message = when (action) {
                    is DeviceAction.Probe -> "P1 の読み取り専用診断に失敗しました。"
                    is DeviceAction.Setting -> "P1 の設定変更結果を確認できませんでした。状態を更新してください。"
                }
                action.invoke.reject(message)
            }
        }
    }

    private fun requestNotifications() {
        if (Build.VERSION.SDK_INT < 33 || owner.checkSelfPermission(Manifest.permission.POST_NOTIFICATIONS) ==
            PackageManager.PERMISSION_GRANTED) return
        val prefs = owner.getSharedPreferences("hidock_usb", Context.MODE_PRIVATE)
        if (prefs.getBoolean("notifications_requested", false)) return
        prefs.edit().putBoolean("notifications_requested", true).apply()
        owner.requestPermissions(arrayOf(Manifest.permission.POST_NOTIFICATIONS), 7310)
    }

    @Command
    fun configure(invoke: Invoke) {
        try {
            val dataDir = invoke.getArgs().optString("data_dir")
            if (dataDir.isNotBlank()) UsbRuntime.configure(owner, dataDir)
            invoke.resolve()
        } catch (_: Exception) {
            invoke.reject("Android の作業領域を設定できませんでした。")
        }
    }

    @Command
    fun status(invoke: Invoke) = invoke.resolve(JSObject.fromJSONObject(UsbRuntime.readStatus()))

    @Command
    fun getPresence(invoke: Invoke) {
        val devices = UsbRuntime.devices(owner)
        val manager = UsbRuntime.manager(owner)
        invoke.resolve(JSObject().put("connected", devices.isNotEmpty())
            .put("permission", devices.singleOrNull()?.let(manager::hasPermission) == true))
    }

    @Command
    fun startUsb(invoke: Invoke) {
        owner.runOnUiThread {
            if (!resumed) {
                invoke.reject("HiDock Sync を開いてから同期してください。")
                return@runOnUiThread
            }
            val manual = invoke.getArgs().optBoolean("manual", true)
            val devices = UsbRuntime.devices(owner)
            if (devices.size > 1) {
                invoke.reject("同期する P1 を1台だけ接続してください。")
                return@runOnUiThread
            }
            val device = devices.singleOrNull()
            val settings = try {
                UsbRuntime.settings(owner)
            } catch (_: Exception) {
                invoke.reject("HiDock の設定を読み取れませんでした。")
                return@runOnUiThread
            }
            if (device != null && (manual || settings.optBoolean("auto_sync", true))) {
                request(device, manual)
            } else if (manual) {
                if (UsbSyncService.start(owner, null, true)) requestNotifications()
            } else {
                drainExistingQueue()
            }
            invoke.resolve()
        }
    }

    @Command
    fun probeUsb(invoke: Invoke) = requestDeviceAction(DeviceAction.Probe(invoke))

    @Command
    fun setDeviceSetting(invoke: Invoke) =
        requestDeviceAction(DeviceAction.Setting(invoke, invoke.getArgs().toString()))

    private fun requestDeviceAction(action: DeviceAction) {
        owner.runOnUiThread {
            val device = UsbRuntime.devices(owner).singleOrNull()
            if (!resumed || device == null) action.invoke.reject("USB 接続した P1 を1台検出する必要があります。")
            else request(device, true, action)
        }
    }

    @Command
    fun getDriveStatus(invoke: Invoke) {
        try {
            invoke.resolve(JSObject().put("drive_connected", DriveIdentity.isConnected(owner))
                .put("has_coordinator_token", !DriveIdentity.coordinatorToken(owner).isNullOrBlank()))
        } catch (_: Exception) {
            invoke.reject("Google Drive の認証状態を読み取れませんでした。")
        }
    }

    @Command
    fun setCoordinatorToken(invoke: Invoke) {
        try {
            DriveIdentity.setCoordinatorToken(owner, invoke.getArgs().getString("token"))
            invoke.resolve()
        } catch (_: Exception) {
            invoke.reject("共有 ID サーバーのトークンを保存できませんでした。")
        }
    }

    @Command
    fun connectGoogle(invoke: Invoke) {
        owner.runOnUiThread {
            if (!resumed || googleBusy) {
                invoke.reject("Google の接続操作を開始できません。")
                return@runOnUiThread
            }
            googleBusy = true
            try {
                DriveIdentity.authorize(owner).addOnSuccessListener { result ->
                    try {
                        if (result.hasResolution()) {
                            val pendingIntent = checkNotNull(result.pendingIntent)
                            startIntentSenderForResult(invoke, IntentSenderRequest.Builder(pendingIntent.intentSender).build(), "onDriveConsent")
                        } else {
                            finishGoogleConnection(invoke, result)
                        }
                    } catch (_: Exception) {
                        failGoogleConnection(invoke)
                    }
                }.addOnFailureListener {
                    failGoogleConnection(invoke)
                }
            } catch (_: Exception) {
                failGoogleConnection(invoke)
            }
        }
    }

    @ActivityCallback
    fun onDriveConsent(invoke: Invoke, activityResult: ActivityResult) {
        try {
            if (activityResult.resultCode != Activity.RESULT_OK) {
                googleBusy = false
                invoke.reject("Google のアクセス許可がキャンセルされました。")
                return
            }
            finishGoogleConnection(invoke, DriveIdentity.resultFromIntent(owner, activityResult.data))
        } catch (_: Exception) {
            failGoogleConnection(invoke)
        }
    }

    private fun finishGoogleConnection(invoke: Invoke, result: AuthorizationResult) {
        try {
            DriveIdentity.save(owner, result)
            drainExistingQueue()
            invoke.resolve()
        } catch (_: Exception) {
            invoke.reject("Google Drive のアクセス許可を保存できませんでした。")
        } finally {
            googleBusy = false
        }
    }

    private fun failGoogleConnection(invoke: Invoke) {
        googleBusy = false
        Log.w(UsbRuntime.TAG, "Google Drive authorization did not complete")
        invoke.reject("Google Drive の認可を完了できませんでした。Android OAuth クライアントの設定をご確認ください。")
    }

    private fun drainExistingQueue() {
        if (!resumed || UsbRuntime.serviceRequested.get()) return
        if (UsbRuntime.readStatus().optInt("pending") > 0) {
            if (UsbSyncService.start(owner, null, true)) requestNotifications()
            return
        }
        val context = owner.applicationContext
        if (!File(UsbRuntime.dataDir(context), "queue/queue.sqlite3").isFile) return
        UsbRuntime.worker.execute {
            if (UsbRuntime.serviceRequested.get()) return@execute
            val report = try {
                UsbRuntime.runNative(context, -1, UsbRuntime.settings(context), false)
            } catch (_: Exception) {
                return@execute
            }
            if (report.optInt("pending") > 0) owner.runOnUiThread {
                if (resumed && UsbSyncService.start(owner, null, true)) requestNotifications()
            }
        }
    }

    @Command
    fun disconnectGoogle(invoke: Invoke) {
        if (UsbRuntime.serviceRequested.get()) {
            invoke.reject("同期が終了してから接続を解除してください。")
            return
        }
        UsbRuntime.worker.execute {
            try {
                DriveRetryService.cancel(owner)
                DriveIdentity.disconnect(owner)
                invoke.resolve()
            } catch (_: Exception) {
                invoke.reject("Google Drive との接続を解除できませんでした。")
            }
        }
    }
}
