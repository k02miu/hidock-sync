package dev.hidock.sync.usb

import android.content.Context
import android.hardware.usb.UsbDevice
import android.hardware.usb.UsbManager
import android.net.ConnectivityManager
import android.net.NetworkCapabilities
import java.io.File
import java.util.concurrent.Executors
import java.util.concurrent.atomic.AtomicBoolean
import org.json.JSONObject

internal object UsbRuntime {
    const val TAG = "HiDockUsb"
    private const val P1_VENDOR = 0x10d6
    private const val P1_PRODUCT = 0xb00e
    private const val SETTINGS_FILE = "settings.json"
    private const val PREFS = "hidock_usb"
    private const val DATA_DIRECTORY = "data_directory"
    private val statusLock = Any()
    private var statusJson = JSONObject().put("phase", "waiting").put("message", "待機中")
        .put("connected", false).put("busy", false).put("pending", 0).toString()

    val serviceRequested = AtomicBoolean(false)
    val worker = Executors.newSingleThreadExecutor { task -> Thread(task, "hidock-usb") }

    fun manager(context: Context): UsbManager = context.getSystemService(UsbManager::class.java)

    fun matches(device: UsbDevice): Boolean =
        device.vendorId == P1_VENDOR && device.productId == P1_PRODUCT

    fun devices(context: Context): List<UsbDevice> =
        manager(context).deviceList.values.filter(::matches)

    fun configure(context: Context, path: String) {
        val parent = context.dataDir.canonicalFile
        val requested = File(path).canonicalFile
        require(requested.path == parent.path || requested.path.startsWith(parent.path + File.separator)) {
            "アプリの作業領域が不正です。"
        }
        check(context.getSharedPreferences(PREFS, Context.MODE_PRIVATE).edit()
            .putString(DATA_DIRECTORY, requested.path).commit()) { "作業領域を保存できませんでした。" }
    }

    fun dataDir(context: Context): File {
        val configured = context.getSharedPreferences(PREFS, Context.MODE_PRIVATE)
            .getString(DATA_DIRECTORY, null)
        return configured?.let(::File) ?: File(context.dataDir, context.packageName)
    }

    fun settings(context: Context): JSONObject {
        val settings = File(dataDir(context), SETTINGS_FILE)
        return if (settings.isFile) JSONObject(settings.readText()) else JSONObject()
    }

    fun uploadAllowed(context: Context, settings: JSONObject): Boolean {
        val manager = context.getSystemService(ConnectivityManager::class.java)
        val active = manager.activeNetwork ?: return false
        val capabilities = manager.getNetworkCapabilities(active) ?: return false
        return capabilities.hasCapability(NetworkCapabilities.NET_CAPABILITY_INTERNET) &&
            capabilities.hasCapability(NetworkCapabilities.NET_CAPABILITY_VALIDATED) &&
            (settings.optBoolean("mobile_data", false) || !manager.isActiveNetworkMetered)
    }

    fun readStatus(): JSONObject = synchronized(statusLock) { JSONObject(statusJson) }

    fun patch(delta: JSONObject) {
        synchronized(statusLock) {
            val current = JSONObject(statusJson)
            delta.keys().forEach { current.put(it, delta.get(it)) }
            statusJson = current.toString()
        }
        NativeBridge.updateStatus(delta.toString())
    }

    fun status(phase: String, message: String, busy: Boolean = false) =
        patch(JSONObject().put("phase", phase).put("message", message).put("busy", busy))

    fun nativeResult(raw: String): JSONObject {
        val result = JSONObject(raw)
        patch(result)
        return result
    }

    fun runNative(
        context: Context,
        fd: Int,
        settings: JSONObject,
        manual: Boolean,
        accessToken: String = "",
        coordinatorToken: String = "",
        allowUpload: Boolean = false,
        cleanupOnly: Boolean = false,
    ): JSONObject {
        val values = JSONObject(settings.toString()).put("manual", manual).put("cleanup_only", cleanupOnly)
        return nativeResult(NativeBridge.run(
            fd, dataDir(context).path, values.toString(), accessToken, coordinatorToken, allowUpload,
        ))
    }
}
