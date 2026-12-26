package io.github.windusb.usb

import android.content.BroadcastReceiver
import android.content.Context
import android.content.Intent
import android.content.IntentFilter
import android.hardware.usb.UsbManager
import android.util.Log
import androidx.core.content.ContextCompat
import io.github.windusb.OperationLog

/**
 * Keeps a drive claimed after an interrupted or failed write until it is physically
 * unplugged. On success the service closes the connection automatically after sync.
 * Releasing one device must never close a different selected device's connection.
 */
object DriveHold {
    private val held = linkedMapOf<String, OpenDrive>()
    private var receiver: BroadcastReceiver? = null

    @Synchronized
    fun keep(context: Context, drive: OpenDrive) {
        val app = context.applicationContext
        val key = drive.drive.device.deviceName
        if (receiver == null) {
            val r = object : BroadcastReceiver() {
                override fun onReceive(c: Context, intent: Intent) {
                    @Suppress("DEPRECATION")
                    val dev = intent.getParcelableExtra<android.hardware.usb.UsbDevice>(UsbManager.EXTRA_DEVICE)
                    if (intent.action == UsbManager.ACTION_USB_DEVICE_DETACHED && dev != null) {
                        release(c.applicationContext, dev.deviceName, dev.deviceId)
                    }
                }
            }
            try {
                // The OS protects this action; EXPORTED is needed for system-originated detach broadcasts.
                ContextCompat.registerReceiver(
                    app, r, IntentFilter(UsbManager.ACTION_USB_DEVICE_DETACHED),
                    ContextCompat.RECEIVER_EXPORTED,
                )
                receiver = r
            } catch (e: Exception) {
                // The foreground service also polls deviceList; retain the claim rather than
                // letting Android mount a partially written volume.
                Log.e("DriveHold", "Could not register the USB detach receiver; retaining the claim.", e)
            }
        }

        held.remove(key)?.let { runCatching { it.close() } }
        held[key] = drive
        OperationLog.warning("USB connection retained until physical detach after an incomplete write")

        // A detach may race receiver registration; don't retain a dead connection.
        val usb = app.getSystemService(Context.USB_SERVICE) as UsbManager
        if (usb.deviceList.values.none { it.deviceName == key }) release(app, key)
    }

    /** Transfer a still-attached held connection to a new write without releasing the interface. */
    @Synchronized
    fun take(context: Context, drive: UsbDrive): OpenDrive? {
        val key = drive.key
        val current = held[key] ?: return null
        if (current.drive.device.deviceId != drive.device.deviceId) {
            OperationLog.warning("held USB connection no longer matches the selected device")
            release(context, key, current.drive.device.deviceId)
            return null
        }
        held.remove(key)
        unregisterReceiverIfEmpty(context)
        OperationLog.info("retained USB connection reclaimed for writing")
        return current
    }

    /** Reclaim an interrupted write's attached device when the app process starts again. */
    @Synchronized
    fun recover(context: Context, deviceName: String, deviceId: Int): Boolean {
        if (deviceName.isBlank() || deviceId < 0) return false
        if (holds(deviceName, deviceId)) return true
        OperationLog.warning("attempting to recover USB hold after process restart")
        val app = context.applicationContext
        val usb = app.getSystemService(Context.USB_SERVICE) as UsbManager
        val drive = usb.findDrives().firstOrNull {
            it.device.deviceName == deviceName && it.device.deviceId == deviceId
        } ?: run {
            OperationLog.error("USB hold recovery failed: device is not attached")
            return false
        }
        if (!usb.hasPermission(drive.device)) {
            OperationLog.error("USB hold recovery failed: Android access permission is missing")
            return false
        }
        val open = runCatching { usb.openDrive(drive) }.getOrElse {
            OperationLog.error("USB hold recovery failed: ${it.javaClass.simpleName}")
            return false
        }
        keep(app, open)
        val recovered = holds(deviceName, deviceId)
        if (recovered) OperationLog.info("USB hold recovered after process restart")
        return recovered
    }

    /** Release stale handles if the protected detach broadcast was missed. */
    @Synchronized
    fun releaseDetached(context: Context) {
        val app = context.applicationContext
        val usb = app.getSystemService(Context.USB_SERVICE) as UsbManager
        val attached = runCatching { usb.deviceList.values.map { it.deviceName to it.deviceId }.toSet() }
            .getOrNull() ?: return
        val stale = held.values
            .filter { (it.drive.device.deviceName to it.drive.device.deviceId) !in attached }
            .map { it.drive.device.deviceName to it.drive.device.deviceId }
        if (stale.isNotEmpty()) OperationLog.info("detached USB device handle(s) found: ${stale.size}")
        stale.forEach { (name, id) -> release(app, name, id) }
    }

    @Synchronized
    fun hasHeldDrives(): Boolean = held.isNotEmpty()

    /** Release the named device, optionally only if this detach is for its deviceId. */
    @Synchronized
    fun release(context: Context, deviceName: String, expectedDeviceId: Int? = null): Boolean {
        val current = held[deviceName]
        var released = false
        if (current != null && (expectedDeviceId == null || current.drive.device.deviceId == expectedDeviceId)) {
            held.remove(deviceName)
            released = runCatching { current.close() }.isSuccess
            if (released) OperationLog.info("retained USB connection released")
            else OperationLog.error("could not close retained USB connection")
        }
        unregisterReceiverIfEmpty(context)
        return released
    }

    @Synchronized
    fun holds(deviceName: String, deviceId: Int): Boolean =
        held[deviceName]?.drive?.device?.deviceId == deviceId

    private fun unregisterReceiverIfEmpty(context: Context) {
        if (held.isEmpty()) {
            receiver?.let { runCatching { context.applicationContext.unregisterReceiver(it) } }
            receiver = null
        }
    }
}
