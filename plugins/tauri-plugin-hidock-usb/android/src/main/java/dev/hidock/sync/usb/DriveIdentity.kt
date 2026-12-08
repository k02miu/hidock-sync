package dev.hidock.sync.usb

import android.app.Activity
import android.content.Context
import android.content.Intent
import android.os.Looper
import android.security.keystore.KeyGenParameterSpec
import android.security.keystore.KeyProperties
import android.util.AtomicFile
import com.google.android.gms.auth.api.identity.AuthorizationRequest
import com.google.android.gms.auth.api.identity.AuthorizationResult
import com.google.android.gms.auth.api.identity.Identity
import com.google.android.gms.common.api.Scope
import com.google.android.gms.tasks.Task
import com.google.android.gms.tasks.Tasks
import java.io.File
import java.io.FileNotFoundException
import java.io.IOException
import java.net.URL
import java.security.GeneralSecurityException
import java.security.KeyStore
import java.util.UUID
import java.util.concurrent.CancellationException
import java.util.concurrent.ExecutionException
import java.util.concurrent.Executors
import java.util.concurrent.TimeUnit
import java.util.concurrent.TimeoutException
import javax.crypto.Cipher
import javax.crypto.KeyGenerator
import javax.crypto.SecretKey
import javax.crypto.spec.GCMParameterSpec
import javax.net.ssl.HttpsURLConnection
import org.json.JSONException
import org.json.JSONObject

/**
 * On-device Drive authorization. Google Play services renews short-lived access
 * tokens. This process stores its selected-account binding in Android Keystore.
 */
object DriveIdentity {
    private const val DRIVE_SCOPE = "https://www.googleapis.com/auth/drive.file"
    private const val DRIVE_ABOUT = "https://www.googleapis.com/drive/v3/about?fields=user%28permissionId%29"
    private const val KEY_ALIAS = "dev.hidock.sync.credentials.v1"
    private const val GOOGLE = "drive-authorization"
    private const val COORDINATOR = "coordinator-token"
    private const val IV_BYTES = 12
    private const val TAG_BITS = 128
    private const val MAX_SECRET_BYTES = 16_384
    private const val MAX_ABOUT_BYTES = 4_096
    private val storageLock = Any()
    private val bindingExecutor = Executors.newSingleThreadExecutor { task ->
        Thread(task, "hidock-drive-account").apply { isDaemon = true }
    }

    fun authorize(activity: Activity): Task<AuthorizationResult> =
        Identity.getAuthorizationClient(activity).authorize(request(interactive = true))

    fun resultFromIntent(activity: Activity, data: Intent?): AuthorizationResult =
        Identity.getAuthorizationClient(activity).getAuthorizationResultFromIntent(data)

    fun save(context: Context, result: AuthorizationResult) {
        val token = resultToken(result)
        require(token != null) { "Google Drive のファイル権限が許可されていません。" }
        val app = context.applicationContext
        val selection = Selection(UUID.randomUUID().toString(), token, null)
        synchronized(storageLock) { writeSelection(app, selection) }
        // Resolve the identity of the token explicitly selected by the user as
        // early as possible, even if no recordings need to be uploaded yet.
        bindingExecutor.execute {
            // A temporary Keystore or network failure is retried by the next upload worker.
            runCatching { pinAccount(app, selection) }
        }
    }

    fun isConnected(context: Context): Boolean =
        synchronized(storageLock) { readSelection(context) != null }

    fun disconnect(context: Context) {
        // Remote revocation affects every client of the Google Cloud project.
        // The app's disconnect operation only removes this device's selection.
        synchronized(storageLock) { secretFile(context, GOOGLE).delete() }
    }

    /** Called by a worker only. No consent UI can be started from this method. */
    fun accessToken(context: Context): String? {
        check(Looper.myLooper() != Looper.getMainLooper())
        val app = context.applicationContext
        val selected = synchronized(storageLock) { readSelection(app) } ?: return null
        val pinned = pinAccount(app, selected) ?: return null
        val candidate = silentToken(app)
        val token = if (candidate != null && driveAccountId(candidate) == pinned.accountId) {
            candidate
        } else {
            // Play services may ask for interaction or pick a different default
            // account. The prior token can still be used if Drive accepts it.
            pinned.token.takeIf { driveAccountId(it) == pinned.accountId } ?: return null
        }
        return synchronized(storageLock) {
            val current = readSelection(app)
            if (current == null || current.generation != pinned.generation) {
                null
            } else {
                if (current.token != token) writeSelection(app, current.copy(token = token))
                token
            }
        }
    }

    fun coordinatorToken(context: Context): String? = synchronized(storageLock) {
        readSecret(context, COORDINATOR)
    }

    fun setCoordinatorToken(context: Context, token: String) {
        require(token.length in 32..1_024 && token.all { it in '!'..'~' }) {
            "共有 ID サーバーのトークンは空白を含まない32文字以上の ASCII を指定してください。"
        }
        synchronized(storageLock) { writeSecret(context, COORDINATOR, token) }
    }

    private fun request(interactive: Boolean): AuthorizationRequest {
        val request = AuthorizationRequest.builder()
            .setRequestedScopes(listOf(Scope(DRIVE_SCOPE)))
            .setOptOutIncludingGrantedScopes(true)
        if (interactive) request.setPrompt(AuthorizationRequest.Prompt.SELECT_ACCOUNT)
        return request.build()
    }

    private fun resultToken(result: AuthorizationResult): String? =
        result.accessToken?.takeIf {
            !result.hasResolution() && DRIVE_SCOPE in result.grantedScopes &&
                it.length in 1..8_192 && it.all { ch -> ch in '!'..'~' }
        }

    private fun silentToken(context: Context): String? =
        try {
            val task = Identity.getAuthorizationClient(context).authorize(request(interactive = false))
            resultToken(Tasks.await(task, 8, TimeUnit.SECONDS))
        } catch (_: TimeoutException) {
            null
        } catch (_: ExecutionException) {
            null
        } catch (_: CancellationException) {
            null
        } catch (_: SecurityException) {
            null
        } catch (_: InterruptedException) {
            Thread.currentThread().interrupt()
            null
        }

    /** Google authorization intentionally omits profile information. */
    private fun driveAccountId(token: String): String? {
        val connection = URL(DRIVE_ABOUT).openConnection() as HttpsURLConnection
        return try {
            connection.setRequestProperty("Authorization", "Bearer $token")
            connection.setRequestProperty("Accept", "application/json")
            connection.connectTimeout = 4_000
            connection.readTimeout = 4_000
            connection.instanceFollowRedirects = false
            if (connection.responseCode != HttpsURLConnection.HTTP_OK) return null
            val bytes = ByteArray(MAX_ABOUT_BYTES + 1)
            var used = 0
            connection.inputStream.use { stream ->
                while (used < bytes.size) {
                    val read = stream.read(bytes, used, bytes.size - used)
                    if (read == -1) break
                    used += read
                }
            }
            if (used > MAX_ABOUT_BYTES) return null
            JSONObject(String(bytes, 0, used, Charsets.UTF_8))
                .getJSONObject("user")
                .getString("permissionId")
                .takeIf { it.isNotEmpty() }
        } catch (_: IOException) {
            null
        } catch (_: JSONException) {
            null
        } finally {
            connection.disconnect()
        }
    }

    private fun pinAccount(context: Context, selection: Selection): Selection? {
        if (selection.accountId != null) return selection
        val accountId = driveAccountId(selection.token) ?: return null
        return synchronized(storageLock) {
            val current = readSelection(context) ?: return@synchronized null
            if (current.generation != selection.generation) return@synchronized null
            if (current.accountId != null) return@synchronized current
            val pinned = current.copy(accountId = accountId)
            writeSelection(context, pinned)
            pinned
        }
    }

    private data class Selection(val generation: String, val token: String, val accountId: String?)

    private fun readSelection(context: Context): Selection? {
        val json = readSecret(context, GOOGLE) ?: return null
        return try {
            val values = JSONObject(json)
            Selection(
                values.getString("generation"),
                values.getString("token"),
                values.optString("accountId").takeIf { it.isNotEmpty() },
            )
        } catch (_: JSONException) {
            null
        }
    }

    private fun writeSelection(context: Context, selection: Selection) {
        writeSecret(
            context,
            GOOGLE,
            JSONObject()
                .put("generation", selection.generation)
                .put("token", selection.token)
                .put("accountId", selection.accountId)
                .toString(),
        )
    }

    private fun secretFile(context: Context, name: String): AtomicFile =
        AtomicFile(File(context.noBackupFilesDir, "hidock-$name.bin"))

    private fun readSecret(context: Context, name: String): String? {
        return try {
            val file = secretFile(context, name)
            val data = file.readFully()
            if (data.size !in IV_BYTES + TAG_BITS / 8 + 1..MAX_SECRET_BYTES) return null
            val key = keyStore().getKey(KEY_ALIAS, null) as? SecretKey ?: return null
            val cipher = Cipher.getInstance("AES/GCM/NoPadding")
            cipher.init(Cipher.DECRYPT_MODE, key, GCMParameterSpec(TAG_BITS, data, 0, IV_BYTES))
            cipher.updateAAD(name.toByteArray(Charsets.UTF_8))
            String(cipher.doFinal(data, IV_BYTES, data.size - IV_BYTES), Charsets.UTF_8)
        } catch (_: FileNotFoundException) {
            null
        } catch (_: IOException) {
            null
        } catch (_: GeneralSecurityException) {
            null
        }
    }

    private fun writeSecret(context: Context, name: String, plaintext: String) {
        val key = keyStore().getKey(KEY_ALIAS, null) as? SecretKey ?: createKey()
        val cipher = Cipher.getInstance("AES/GCM/NoPadding")
        cipher.init(Cipher.ENCRYPT_MODE, key)
        cipher.updateAAD(name.toByteArray(Charsets.UTF_8))
        check(cipher.iv.size == IV_BYTES)
        val encrypted = cipher.doFinal(plaintext.toByteArray(Charsets.UTF_8))
        check(cipher.iv.size + encrypted.size <= MAX_SECRET_BYTES)
        val file = secretFile(context, name)
        val stream = file.startWrite()
        try {
            stream.write(cipher.iv)
            stream.write(encrypted)
            file.finishWrite(stream)
        } catch (error: IOException) {
            file.failWrite(stream)
            throw error
        }
    }

    private fun keyStore(): KeyStore = KeyStore.getInstance("AndroidKeyStore").apply { load(null) }

    private fun createKey(): SecretKey =
        KeyGenerator.getInstance(KeyProperties.KEY_ALGORITHM_AES, "AndroidKeyStore").run {
            init(
                KeyGenParameterSpec.Builder(
                    KEY_ALIAS,
                    KeyProperties.PURPOSE_ENCRYPT or KeyProperties.PURPOSE_DECRYPT,
                )
                    .setBlockModes(KeyProperties.BLOCK_MODE_GCM)
                    .setEncryptionPaddings(KeyProperties.ENCRYPTION_PADDING_NONE)
                    .setKeySize(256)
                    .build(),
            )
            generateKey()
        }
}
