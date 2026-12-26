package io.github.windusb

import android.app.Notification
import android.app.NotificationChannel
import android.app.NotificationManager
import android.app.PendingIntent
import android.app.Service
import android.content.Context
import android.content.Intent
import android.content.SharedPreferences
import android.content.pm.ServiceInfo
import android.hardware.usb.UsbManager
import android.net.Uri
import android.os.Handler
import android.os.IBinder
import android.os.Looper
import android.os.PowerManager
import androidx.core.app.NotificationCompat
import androidx.core.app.ServiceCompat
import io.github.windusb.core.Core
import io.github.windusb.core.t
import io.github.windusb.usb.DriveHold
import io.github.windusb.usb.findDrives
import io.github.windusb.usb.openDrive
import java.io.IOException
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.StateFlow
import kotlin.concurrent.thread

sealed interface FlashStatus {
    data object Idle : FlashStatus
    /** [fraction] < 0: busy without a percentage. [stage]: see FlashListener. */
    data class Running(
        val text: String,
        val fraction: Float,
        val stage: Int = 0,
        val startedAt: Long = System.currentTimeMillis(),
        /** DD mode (hybrid ISO written as-is) instead of a Windows install. */
        val dd: Boolean = false,
        val driveKey: String = "",
        val deviceId: Int = -1,
    ) : FlashStatus
    data class Done(
        val drive: String,
        val iso: String,
        val elapsedMs: Long,
        /** The Windows 11 requirements bypass was applied. */
        val bypass: Boolean = false,
        val dd: Boolean = false,
        val driveKey: String = "",
        val deviceId: Int = -1,
        val releaseState: UsbReleaseState = UsbReleaseState.Released,
        val releaseMessage: String? = null,
    ) : FlashStatus
    data class Failed(val message: String, val driveKey: String = "", val deviceId: Int = -1) : FlashStatus
}

internal fun FlashStatus.Running.withProgress(text: String, fraction: Float, stage: Int): FlashStatus.Running =
    copy(text = text, fraction = fraction, stage = stage)

enum class UsbReleaseState { Released, Failed }

/**
 * The flash state shown by the UI. Finished results are saved, so they are still
 * shown if the app was killed (update, low memory, swiped away) before the user
 * saw them; a run that was killed midway comes back as an "interrupted" error.
 */
object FlashState {
    private val _status = MutableStateFlow<FlashStatus>(FlashStatus.Idle)
    val status: StateFlow<FlashStatus> = _status
    private var prefs: SharedPreferences? = null

    fun init(context: Context) {
        if (prefs != null) return
        OperationLog.info("restoring saved flash state")
        val p = context.applicationContext.getSharedPreferences("flash_result", Context.MODE_PRIVATE)
        prefs = p
        if (_status.value != FlashStatus.Idle) return
        _status.value = when (p.getString("result", null)) {
            "done" -> {
                val driveKey = p.getString("drive_key", "").orEmpty()
                val deviceId = p.getInt("device_id", -1)
                val savedReleaseState = p.getString("release_state", null)
                val heldDrive = driveKey.isNotBlank() && deviceId >= 0 && DriveHold.holds(driveKey, deviceId)
                val released = when {
                    heldDrive -> DriveHold.release(context.applicationContext, driveKey, deviceId)
                    savedReleaseState == null || savedReleaseState == "released" -> true
                    else -> false
                }
                val releaseState = if (released) UsbReleaseState.Released else UsbReleaseState.Failed
                val releaseMessage = if (released) null else
                    t("WinD-USB no longer holds this USB connection. If Android shows the drive in storage, eject it there; otherwise you can unplug it.")
                p.edit().putString("release_state", releaseState.name.lowercase())
                    .putString("release_message", releaseMessage).apply()
                FlashStatus.Done(
                    drive = p.getString("drive", "").orEmpty(),
                    iso = p.getString("iso", "").orEmpty(),
                    elapsedMs = p.getLong("ms", 0),
                    bypass = p.getBoolean("bypass", false),
                    dd = p.getBoolean("dd", false),
                    driveKey = driveKey,
                    deviceId = deviceId,
                    releaseState = releaseState,
                    releaseMessage = releaseMessage,
                )
            }
            "failed" -> {
                val driveKey = p.getString("drive_key", "").orEmpty()
                val deviceId = p.getInt("device_id", -1)
                if (driveKey.isNotBlank() && deviceId >= 0) {
                    DriveHold.recover(context.applicationContext, driveKey, deviceId)
                }
                FlashStatus.Failed(p.getString("message", "")!!, driveKey, deviceId)
            }
            "running" -> {
                val driveKey = p.getString("drive_key", "").orEmpty()
                val deviceId = p.getInt("device_id", -1)
                if (driveKey.isNotBlank() && deviceId >= 0) {
                    DriveHold.recover(context.applicationContext, driveKey, deviceId)
                }
                FlashStatus.Failed(t("The app was closed while writing. Please flash the drive again."), driveKey, deviceId)
            }
            else -> FlashStatus.Idle
        }
    }

    internal fun set(s: FlashStatus) {
        val previous = _status.value
        val wasRunning = previous is FlashStatus.Running
        _status.value = s
        when (s) {
            is FlashStatus.Running -> if (!wasRunning) {
                OperationLog.info("flash started; mode=${if (s.dd) "raw image" else "Windows installer"}")
            }
            is FlashStatus.Done -> OperationLog.info(
                "flash completed; USB release=${s.releaseState.name.lowercase()}; elapsed=${s.elapsedMs}ms",
            )
            is FlashStatus.Failed -> OperationLog.error("flash failed: ${s.message}")
            FlashStatus.Idle -> if (previous != FlashStatus.Idle) OperationLog.info("flash result cleared")
        }
        val p = prefs ?: return
        when (s) {
            is FlashStatus.Running -> p.edit().apply {
                if (!wasRunning) clear()
                putString("result", "running")
                if (s.driveKey.isNotBlank() && s.deviceId >= 0) {
                    putString("drive_key", s.driveKey)
                    putInt("device_id", s.deviceId)
                }
                apply()
            }
            is FlashStatus.Done -> p.edit().clear().putString("result", "done").putString("drive", s.drive)
                .putString("iso", s.iso).putLong("ms", s.elapsedMs).putBoolean("bypass", s.bypass).putBoolean("dd", s.dd)
                .putString("drive_key", s.driveKey).putInt("device_id", s.deviceId)
                .putString("release_state", s.releaseState.name.lowercase())
                .putString("release_message", s.releaseMessage).apply()
            is FlashStatus.Failed -> p.edit().clear().putString("result", "failed").putString("message", s.message)
                .putString("drive_key", s.driveKey).putInt("device_id", s.deviceId).apply()
            FlashStatus.Idle -> p.edit().clear().apply()
        }
    }

    /** The user has seen the result: back to idle. */
    fun reset() { if (_status.value !is FlashStatus.Running) set(FlashStatus.Idle) }
}

/**
 * Runs Core.flash() in the foreground (a Windows install takes many minutes
 * over USB), holding a wake lock and showing progress in a notification.
 */
class FlashService : Service() {
    @Volatile private var worker: Thread? = null
    private val mainHandler = Handler(Looper.getMainLooper())
    private val detachPoll = object : Runnable {
        override fun run() {
            DriveHold.releaseDetached(applicationContext)
            if (worker != null) return
            if (DriveHold.hasHeldDrives()) mainHandler.postDelayed(this, DETACH_POLL_MS)
            else finishService()
        }
    }

    override fun onBind(intent: Intent?): IBinder? = null

    override fun onStartCommand(intent: Intent?, flags: Int, startId: Int): Int {
        OperationLog.initialize(applicationContext, BuildConfig.VERSION_NAME, android.os.Build.VERSION.SDK_INT)
        FlashState.init(this)
        if (intent?.action == ACTION_CANCEL) {
            OperationLog.warning("write cancellation requested")
            Core.cancel()
            return if (worker != null) START_STICKY else START_NOT_STICKY
        }
        if (intent == null) {
            OperationLog.warning("flash service restarted; checking retained USB connection")
            if (!DriveHold.hasHeldDrives()) return START_NOT_STICKY
            val message = (FlashState.status.value as? FlashStatus.Failed)?.message
                ?: t("The app was closed while writing. Please flash the drive again.")
            createChannel()
            ServiceCompat.startForeground(
                this, NOTIFICATION_ID,
                baseNotification().setContentText(message).setOngoing(true).setOnlyAlertOnce(true).build(),
                ServiceInfo.FOREGROUND_SERVICE_TYPE_CONNECTED_DEVICE,
            )
            mainHandler.post { waitForPhysicalDetach(message) }
            return START_STICKY
        }
        if (worker != null) return START_NOT_STICKY
        mainHandler.removeCallbacks(detachPoll)
        val driveKey = intent.getStringExtra(EXTRA_DRIVE) ?: return START_NOT_STICKY
        val driveName = intent.getStringExtra(EXTRA_DRIVE_NAME) ?: driveKey
        val iso = intent.data ?: return START_NOT_STICKY
        val isoName = intent.getStringExtra(EXTRA_ISO_NAME) ?: ""
        val bypass = intent.getBooleanExtra(EXTRA_BYPASS, false)
        val dd = intent.getBooleanExtra(EXTRA_DD, false)
        OperationLog.info("write requested; mode=${if (dd) "raw image" else "Windows installer"}; requirements bypass=$bypass")

        createChannel()
        ServiceCompat.startForeground(
            this, NOTIFICATION_ID, notification(t("Waiting..."), -1f),
            ServiceInfo.FOREGROUND_SERVICE_TYPE_CONNECTED_DEVICE,
        )
        val startedAt = System.currentTimeMillis()
        val deviceId = (getSystemService(Context.USB_SERVICE) as UsbManager).deviceList[driveKey]?.deviceId ?: -1
        FlashState.set(FlashStatus.Running(t("Waiting..."), -1f, 0, startedAt, dd, driveKey, deviceId))
        Core.resetCancel()
        worker = thread(name = "windusb-flash") { run(driveKey, driveName, iso, isoName, bypass, dd, startedAt) }
        return START_STICKY
    }

    private fun run(driveKey: String, driveName: String, iso: Uri, isoName: String, bypass: Boolean, dd: Boolean, startedAt: Long) {
        val wake = (getSystemService(Context.POWER_SERVICE) as PowerManager)
            .newWakeLock(PowerManager.PARTIAL_WAKE_LOCK, "windusb:flash")
        wake.acquire(4 * 60 * 60 * 1000L)
        val nm = getSystemService(NotificationManager::class.java)
        var lastNotify = 0L
        var lastProgressLog = 0L
        var lastLoggedStage = -1
        var completedDeviceId = -1
        var releaseState = UsbReleaseState.Released
        var releaseMessage: String? = null
        val error: String? = try {
            // Temp folders left by older versions (they extracted install.wim here).
            noBackupFilesDir.listFiles()?.filter { it.name.startsWith("windusb_") }?.forEach { it.deleteRecursively() }

            val um = getSystemService(Context.USB_SERVICE) as UsbManager
            val drive = um.findDrives().firstOrNull { it.key == driveKey }
                ?: throw IllegalStateException("Drive disconnected before formatting")
            OperationLog.info("selected USB storage device is available for writing")
            completedDeviceId = drive.device.deviceId
            (FlashState.status.value as? FlashStatus.Running)?.let {
                FlashState.set(it.copy(driveKey = driveKey, deviceId = completedDeviceId))
            }
            val isoPfd = contentResolver.openFileDescriptor(iso, "r")
                ?: throw IllegalStateException("ISO not found: $iso")
            val d = try {
                DriveHold.take(this, drive) ?: um.openDrive(drive)
            } catch (e: Exception) {
                runCatching { isoPfd.close() }
                throw e
            }
            var writeCompleted = false
            try {
                val flashError = Core.flash(
                        d.fd, drive.iface.id, drive.epIn.address, drive.epOut.address,
                        driveName, isoPfd.detachFd(), bypass,
                    ) { text, fraction, stage ->
                        val current = FlashState.status.value as? FlashStatus.Running
                        val prev = current?.stage ?: 0
                        // Core's stage codes -> index in the UI's step list (Windows: as is; DD: write, finish).
                        val index = if (dd) when (stage) { 4 -> 0; 3 -> 1; else -> -1 } else stage
                        val stageIndex = if (index < 0) prev else index
                        val updated = current?.withProgress(text, fraction.toFloat(), stageIndex)
                            ?: FlashStatus.Running(text, fraction.toFloat(), stageIndex, startedAt, dd, driveKey, completedDeviceId)
                        FlashState.set(updated)
                        val now = System.currentTimeMillis()
                        if (stageIndex != lastLoggedStage || now - lastProgressLog >= 15_000) {
                            lastLoggedStage = stageIndex
                            lastProgressLog = now
                            OperationLog.info("write progress stage=$stageIndex: $text")
                        }
                        if (now - lastNotify > 1000) {
                            lastNotify = now
                            nm.notify(NOTIFICATION_ID, notification(text, fraction.toFloat()))
                        }
                    }
                    if (flashError != null) throw IOException(flashError.ifBlank { "Flash failed." })
                    writeCompleted = true
                    OperationLog.info("write and core verification completed; releasing USB connection")
                } finally {
                    runCatching { isoPfd.close() }
                    if (writeCompleted) {
                        if (runCatching { d.close() }.isFailure) {
                            OperationLog.error("USB connection release failed after successful write")
                            releaseState = UsbReleaseState.Failed
                            releaseMessage = t("WinD-USB no longer holds this USB connection. If Android shows the drive in storage, eject it there; otherwise you can unplug it.")
                        } else {
                            OperationLog.info("USB connection released after successful write")
                        }
                    } else {
                        // Keep a partially written drive claimed so Android cannot mount and modify it.
                        OperationLog.warning("write did not complete; retaining USB connection")
                        DriveHold.keep(applicationContext, d)
                    }
                }
            null
        } catch (e: Exception) {
            val message = e.message ?: e.toString()
            OperationLog.error("write operation ended with ${e.javaClass.simpleName}: $message")
            Core.trMsg(message)
        } finally {
            if (wake.isHeld) wake.release()
        }

        ServiceCompat.stopForeground(this, ServiceCompat.STOP_FOREGROUND_REMOVE)
        nm.notify(
            DONE_NOTIFICATION_ID,
            baseNotification()
                .setContentTitle(
                    when {
                        error != null -> "WinD-USB"
                        dd -> t("Your bootable drive is ready")
                        else -> t("Your Windows installer is ready")
                    },
                )
                .setContentText(error ?: releaseMessage ?: t("WinD-USB released the USB connection. You can now safely unplug it. If Android shows the drive in storage, eject it there first."))
                .setAutoCancel(true)
                .build(),
        )
        worker = null
        FlashState.set(
            if (error == null) FlashStatus.Done(
                drive = driveName,
                iso = isoName,
                elapsedMs = System.currentTimeMillis() - startedAt,
                bypass = bypass,
                dd = dd,
                driveKey = driveKey,
                deviceId = completedDeviceId,
                releaseState = releaseState,
                releaseMessage = releaseMessage,
            )
            else FlashStatus.Failed(error, driveKey, completedDeviceId),
        )
        mainHandler.post { waitForPhysicalDetach(error ?: releaseMessage) }
    }

    private fun waitForPhysicalDetach(error: String?) {
        if (worker != null) return
        DriveHold.releaseDetached(applicationContext)
        if (!DriveHold.hasHeldDrives()) {
            finishService()
            return
        }
        ServiceCompat.startForeground(
            this, NOTIFICATION_ID,
            baseNotification()
                .setContentText(error ?: t("WinD-USB released the USB connection. You can now safely unplug it. If Android shows the drive in storage, eject it there first."))
                .setOngoing(true)
                .setOnlyAlertOnce(true)
                .build(),
            ServiceInfo.FOREGROUND_SERVICE_TYPE_CONNECTED_DEVICE,
        )
        mainHandler.removeCallbacks(detachPoll)
        mainHandler.postDelayed(detachPoll, DETACH_POLL_MS)
    }

    private fun finishService() {
        if (worker != null) return
        mainHandler.removeCallbacks(detachPoll)
        ServiceCompat.stopForeground(this, ServiceCompat.STOP_FOREGROUND_REMOVE)
        stopSelf()
    }

    override fun onDestroy() {
        mainHandler.removeCallbacks(detachPoll)
        super.onDestroy()
    }


    private fun createChannel() {
        val nm = getSystemService(NotificationManager::class.java)
        nm.createNotificationChannel(
            NotificationChannel(CHANNEL, "WinD-USB", NotificationManager.IMPORTANCE_LOW),
        )
    }

    private fun baseNotification(): NotificationCompat.Builder {
        val open = PendingIntent.getActivity(
            this, 0, Intent(this, MainActivity::class.java).addFlags(Intent.FLAG_ACTIVITY_SINGLE_TOP),
            PendingIntent.FLAG_IMMUTABLE,
        )
        return NotificationCompat.Builder(this, CHANNEL)
            .setSmallIcon(R.drawable.ic_usb)
            .setContentTitle("WinD-USB")
            .setContentIntent(open)
    }

    private fun notification(text: String, fraction: Float): Notification {
        val cancel = PendingIntent.getService(
            this, 1, Intent(this, FlashService::class.java).setAction(ACTION_CANCEL),
            PendingIntent.FLAG_IMMUTABLE,
        )
        return baseNotification()
            .setContentText(text)
            .setOngoing(true)
            .setOnlyAlertOnce(true)
            .setProgress(1000, (fraction.coerceAtLeast(0f) * 1000).toInt(), fraction < 0)
            .addAction(0, t("Cancel"), cancel)
            .build()
    }

    companion object {
        private const val CHANNEL = "flash"
        private const val NOTIFICATION_ID = 1
        private const val DONE_NOTIFICATION_ID = 2
        private const val DETACH_POLL_MS = 3_000L
        private const val ACTION_CANCEL = "io.github.windusb.CANCEL"
        private const val EXTRA_DRIVE = "drive"
        private const val EXTRA_DRIVE_NAME = "drive_name"
        private const val EXTRA_ISO_NAME = "iso_name"
        private const val EXTRA_BYPASS = "bypass"
        private const val EXTRA_DD = "dd"

        /** [bypass]: apply the Windows 11 requirements bypass. [dd]: hybrid ISO, DD mode. */
        fun start(context: Context, driveKey: String, driveName: String, iso: Uri, isoName: String, bypass: Boolean, dd: Boolean) {
            val i = Intent(context, FlashService::class.java)
                .setData(iso)
                .addFlags(Intent.FLAG_GRANT_READ_URI_PERMISSION)
                .putExtra(EXTRA_DRIVE, driveKey)
                .putExtra(EXTRA_DRIVE_NAME, driveName)
                .putExtra(EXTRA_ISO_NAME, isoName)
                .putExtra(EXTRA_BYPASS, bypass)
                .putExtra(EXTRA_DD, dd)
            context.startForegroundService(i)
        }

        fun cancel() = Core.cancel()
    }
}
