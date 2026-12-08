package dev.hidock.sync.usb

object NativeBridge {
    init {
        // JobScheduler can start the process without constructing a Tauri activity.
        System.loadLibrary("hidock_sync_lib")
    }

    @JvmStatic external fun run(
        fd: Int,
        dataDir: String,
        configJson: String,
        accessToken: String,
        coordinatorToken: String,
        allowUpload: Boolean,
    ): String

    @JvmStatic external fun setUploadAllowed(allowed: Boolean)
    @JvmStatic external fun probe(fd: Int): String
    @JvmStatic external fun setSetting(fd: Int, changeJson: String): String
    @JvmStatic external fun updateStatus(json: String)
}
