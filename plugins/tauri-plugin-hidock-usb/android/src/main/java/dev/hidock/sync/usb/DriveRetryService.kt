package dev.hidock.sync.usb

import android.app.job.JobInfo
import android.app.job.JobParameters
import android.app.job.JobScheduler
import android.app.job.JobService
import android.content.ComponentName
import android.content.Context
import android.os.Handler
import android.util.Log
import java.util.concurrent.atomic.AtomicInteger
import org.json.JSONObject

/** Persistent queue-only recovery. It never opens USB or starts a foreground service. */
class DriveRetryService : JobService() {
    private val generation = AtomicInteger()

    override fun onStartJob(params: JobParameters): Boolean {
        val current = generation.incrementAndGet()
        UsbRuntime.worker.execute {
            if (generation.get() != current) return@execute
            val result = try {
                val config = UsbRuntime.settings(this)
                config to syncQueued(this, config, false)
            } catch (_: Exception) {
                null
            }
            Handler(mainLooper).post {
                if (generation.get() != current) return@post
                if (result == null) {
                    jobFinished(params, true)
                } else {
                    val (config, report) = result
                    jobFinished(params, false)
                    if (report.optString("phase") == "complete") {
                        UsbNotifications.complete(this, "同期完了", report.optString("message"))
                    }
                    schedule(this, config, report)
                }
            }
        }
        return true
    }

    override fun onStopJob(params: JobParameters): Boolean {
        generation.incrementAndGet()
        return true
    }

    companion object {
        private const val JOB_ID = 7190

        fun schedule(context: Context, values: JSONObject, report: JSONObject) {
            val scheduler = context.getSystemService(JobScheduler::class.java)
            val pending = report.optInt("pending")
            if (pending <= 0 || values.optString("coordinator_url").isBlank() ||
                !DriveIdentity.isConnected(context) || DriveIdentity.coordinatorToken(context).isNullOrBlank()) {
                scheduler.cancel(JOB_ID)
                return
            }
            val now = System.currentTimeMillis()
            val retryAt = report.optLong("next_retry_at", 0)
            val delay = if (retryAt > 0) (retryAt * 1000 - now).coerceAtLeast(5_000) else 60_000
            val info = JobInfo.Builder(JOB_ID, ComponentName(context, DriveRetryService::class.java))
                .setMinimumLatency(delay)
                .setRequiredNetworkType(if (values.optBoolean("mobile_data", false))
                    JobInfo.NETWORK_TYPE_ANY else JobInfo.NETWORK_TYPE_UNMETERED)
                .setPersisted(true)
                .build()
            if (scheduler.schedule(info) != JobScheduler.RESULT_SUCCESS) {
                Log.w(UsbRuntime.TAG, "Unable to schedule upload queue recovery")
            }
        }

        fun cancel(context: Context) =
            context.getSystemService(JobScheduler::class.java).cancel(JOB_ID)
    }
}
