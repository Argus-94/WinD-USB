package io.github.windusb.ui

import android.app.Application
import android.content.BroadcastReceiver
import android.content.Context
import android.content.Intent
import android.content.IntentFilter
import android.hardware.usb.UsbManager
import android.net.Uri
import android.provider.OpenableColumns
import androidx.core.content.ContextCompat
import androidx.lifecycle.AndroidViewModel
import androidx.lifecycle.viewModelScope
import io.github.windusb.OperationLog
import io.github.windusb.core.Core
import io.github.windusb.usb.ACTION_USB_PERMISSION
import io.github.windusb.usb.DriveInfo
import io.github.windusb.usb.UsbDrive
import io.github.windusb.usb.findDrives
import io.github.windusb.usb.probe
import io.github.windusb.usb.requestDrivePermission
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.flow.update
import kotlinx.coroutines.launch
import kotlinx.coroutines.withContext

/** One row of the drive list. */
data class DriveRow(
    val drive: UsbDrive,
    /** null until we have USB permission and the drive answered. */
    val info: DriveInfo? = null,
    val error: String? = null,
    val probing: Boolean = false,
)

sealed interface IsoState {
    data object None : IsoState
    data object Checking : IsoState
    /**
     * [windows11]: offer the requirements bypass (Windows 11, or version unknown).
     * [dd]: not Windows but a hybrid ISO, written as-is; [label] is its volume label.
     */
    data class Valid(
        val uri: Uri,
        val name: String,
        val windows11: Boolean = false,
        val dd: Boolean = false,
        val label: String = "",
    ) : IsoState
    data class Invalid(val name: String, val reason: String) : IsoState
}

enum class Page { Drive, Iso, Progress }

data class UiState(
    val page: Page = Page.Drive,
    val drives: List<DriveRow> = emptyList(),
    val selected: String? = null,
    val iso: IsoState = IsoState.None,
    /** "Bypass Windows 11 requirements": off unless the user turns it on. */
    val bypass: Boolean = false,
) {
    /** Whether the flash applies the bypass: only for a Windows 11 ISO. */
    val bypassOn: Boolean
        get() = bypass && (iso as? IsoState.Valid)?.windows11 == true
    val selectedRow: DriveRow? get() = drives.firstOrNull { it.drive.key == selected }
}

class MainViewModel(app: Application) : AndroidViewModel(app) {
    private val usb = app.getSystemService(Context.USB_SERVICE) as UsbManager
    private val _state = MutableStateFlow(UiState())
    val state: StateFlow<UiState> = _state
    private val probeGenerations = mutableMapOf<String, Long>()
    private var isoCheckGeneration = 0L

    private val usbReceiver = object : BroadcastReceiver() {
        override fun onReceive(context: Context, intent: Intent) {
            if (intent.action == UsbManager.ACTION_USB_DEVICE_ATTACHED ||
                intent.action == UsbManager.ACTION_USB_DEVICE_DETACHED
            ) {
                OperationLog.info(
                    if (intent.action == UsbManager.ACTION_USB_DEVICE_ATTACHED) "USB device attached"
                    else "USB device detached",
                )
                refresh()
            }
        }
    }
    private val permissionReceiver = object : BroadcastReceiver() {
        override fun onReceive(context: Context, intent: Intent) {
            if (intent.action == ACTION_USB_PERMISSION) {
                val granted = intent.getBooleanExtra(UsbManager.EXTRA_PERMISSION_GRANTED, false)
                OperationLog.info("USB access permission result: granted=$granted")
                refresh()
            }
        }
    }

    init {
        OperationLog.info("registering USB device and permission listeners")
        val usbFilter = IntentFilter().apply {
            addAction(UsbManager.ACTION_USB_DEVICE_ATTACHED)
            addAction(UsbManager.ACTION_USB_DEVICE_DETACHED)
        }
        ContextCompat.registerReceiver(app, usbReceiver, usbFilter, ContextCompat.RECEIVER_EXPORTED)
        ContextCompat.registerReceiver(
            app, permissionReceiver, IntentFilter(ACTION_USB_PERMISSION), ContextCompat.RECEIVER_NOT_EXPORTED,
        )
        refresh()
    }

    override fun onCleared() {
        getApplication<Application>().unregisterReceiver(usbReceiver)
        getApplication<Application>().unregisterReceiver(permissionReceiver)
    }

    fun refresh() {
        val found = usb.findDrives()
        OperationLog.info("USB scan found ${found.size} mass-storage candidate(s)")
        val previous = _state.value.drives.associateBy { it.drive.key }
        val foundKeys = found.mapTo(mutableSetOf()) { it.key }
        previous.keys.filterNot(foundKeys::contains).forEach(::invalidateProbe)
        val rows = found.map { drive ->
            val old = previous[drive.key]
            if (old != null && old.drive.device.deviceId != drive.device.deviceId) {
                invalidateProbe(drive.key)
            }
            if (!usb.hasPermission(drive.device)) {
                invalidateProbe(drive.key)
                DriveRow(drive)
            } else if (
                old != null && old.drive.device.deviceId == drive.device.deviceId &&
                (old.info != null || old.probing)
            ) {
                old.copy(drive = drive)
            } else {
                DriveRow(drive)
            }
        }
        _state.update { s ->
            s.copy(drives = rows, selected = s.selected?.takeIf { k -> rows.any { it.drive.key == k } })
        }
        // Probe drives we may talk to and haven't identified yet.
        _state.value.drives.filter { it.info == null && !it.probing && usb.hasPermission(it.drive.device) }
            .forEach { probe(it.drive) }
    }

    private fun probe(drive: UsbDrive) {
        val generation = (probeGenerations[drive.key] ?: 0L) + 1
        probeGenerations[drive.key] = generation
        setRow(drive.key) { it.copy(probing = true, error = null) }
        viewModelScope.launch {
            val r = withContext(Dispatchers.IO) { runCatching { usb.probe(drive) } }
            if (r.isSuccess) OperationLog.info("USB storage probe completed")
            else OperationLog.warning("USB storage probe failed: ${r.exceptionOrNull()?.message ?: "unknown error"}")
            if (probeGenerations[drive.key] != generation) return@launch
            val current = _state.value.drives.firstOrNull { it.drive.key == drive.key } ?: return@launch
            if (current.drive.device.deviceId != drive.device.deviceId) return@launch
            if (!usb.hasPermission(current.drive.device)) {
                setRow(drive.key) { it.copy(probing = false, info = null, error = null) }
                return@launch
            }
            setRow(drive.key) {
                it.copy(probing = false, info = r.getOrNull(), error = r.exceptionOrNull()?.message)
            }
        }
    }

    private fun invalidateProbe(key: String) {
        probeGenerations[key] = (probeGenerations[key] ?: 0L) + 1
    }

    private fun setRow(key: String, f: (DriveRow) -> DriveRow) = _state.update { s ->
        s.copy(drives = s.drives.map { if (it.drive.key == key) f(it) else it })
    }

    fun select(row: DriveRow) {
        OperationLog.info("USB target selected")
        _state.update { it.copy(selected = row.drive.key) }
        if (!usb.hasPermission(row.drive.device)) {
            OperationLog.info("requesting Android access to selected USB device")
            usb.requestDrivePermission(getApplication(), row.drive)
        } else if (row.info == null && !row.probing) {
            probe(row.drive)
        }
    }

    fun go(page: Page) {
        OperationLog.info("navigation: ${page.name.lowercase()}")
        _state.update { it.copy(page = page) }
    }

    fun setBypass(on: Boolean) {
        OperationLog.info("Windows requirements bypass set to $on")
        _state.update { it.copy(bypass = on) }
    }

    /** After a flash: back to the drive list (the ISO stays chosen for the next drive). */
    fun startOver() {
        OperationLog.info("starting another USB-writing operation")
        _state.update { it.copy(page = Page.Drive, selected = null) }
        refresh()
    }

    fun pickIso(uri: Uri) {
        val generation = ++isoCheckGeneration
        val app = getApplication<Application>()
        val persisted = runCatching {
            app.contentResolver.takePersistableUriPermission(uri, Intent.FLAG_GRANT_READ_URI_PERMISSION)
        }.isSuccess
        OperationLog.info("ISO selected; persistent read access=$persisted; checking image")
        _state.update { it.copy(iso = IsoState.Checking) }
        viewModelScope.launch {
            val (name, result) = withContext(Dispatchers.IO) {
                val name = runCatching {
                    app.contentResolver.query(uri, arrayOf(OpenableColumns.DISPLAY_NAME), null, null, null)
                        ?.use { c -> if (c.moveToFirst()) c.getString(0) else null }
                }.getOrNull() ?: uri.lastPathSegment ?: "ISO"
                val result = try {
                    val fd = app.contentResolver.openFileDescriptor(uri, "r")?.detachFd()
                        ?: return@withContext name to "E\tISO not found: $name"
                    Core.checkIso(fd)
                } catch (e: Exception) {
                    "E\t" + (e.message ?: e.toString())
                }
                name to result
            }
            if (generation != isoCheckGeneration) return@launch
            val (kind, detail) = result.split('\t', limit = 2).let { it[0] to it.getOrElse(1) { "" } }
            when (kind) {
                "W" -> OperationLog.info("ISO validation passed; type=Windows")
                "D" -> OperationLog.info("ISO validation passed; type=hybrid image")
                else -> OperationLog.warning("ISO validation failed: $detail")
            }
            _state.update {
                it.copy(
                    iso = when (kind) {
                        "W" -> IsoState.Valid(uri, name, windows11 = detail == "1")
                        "D" -> IsoState.Valid(uri, name, dd = true, label = detail)
                        else -> IsoState.Invalid(name, detail)
                    },
                )
            }
        }
    }
}
