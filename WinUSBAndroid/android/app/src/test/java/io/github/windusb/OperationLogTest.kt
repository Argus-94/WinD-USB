package io.github.windusb

import java.nio.file.Files
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertTrue
import org.junit.Test

class OperationLogTest {
    @Test
    fun progressUpdatesPreserveUsbIdentityAndRunMetadata() {
        val initial = FlashStatus.Running(
            text = "Starting",
            fraction = 0.0f,
            stage = 0,
            startedAt = 1234L,
            dd = false,
            driveKey = "usb-device-key",
            deviceId = 42,
        )

        val updated = initial.withProgress("Writing install image", 0.5f, 2)

        assertEquals("usb-device-key", updated.driveKey)
        assertEquals(42, updated.deviceId)
        assertEquals(1234L, updated.startedAt)
        assertFalse(updated.dd)
        assertEquals("Writing install image", updated.text)
        assertEquals(0.5f, updated.fraction)
        assertEquals(2, updated.stage)
    }

    @Test
    fun redactionRemovesContentUrisLocalPathsAndControlCharacters() {
        val message = "selected content://provider/private/document/77 at /storage/emulated/0/Private/install.iso\u0000\nnext"

        val clean = sanitizeOperationLogMessage(message)

        assertTrue(clean.contains("[URI]"))
        assertTrue(clean.contains("[local path]"))
        assertFalse(clean.contains("content://"))
        assertFalse(clean.contains("/storage/emulated"))
        assertFalse(clean.contains("install.iso"))
        assertFalse(clean.contains('\n'))
    }

    @Test
    fun redactionRemovesUnsupportedUrisDevicePathsAndIdentifiers() {
        val message = listOf(
            "https://example.test/private.iso",
            "android.resource://pkg/raw/private",
            "/dev/sda1",
            "/dev/serial/by-id/usb-Acme_123",
            "/sys/bus/usb/devices/1-2",
            "primary:Documents/secret.iso",
            "driveKey=USB-serial-991",
            "vid=1234 pid=ABCD",
        ).joinToString(" ")

        val clean = sanitizeOperationLogMessage(message)

        assertTrue(clean.contains("[URI]"))
        assertTrue(clean.contains("[local path]"))
        assertTrue(clean.contains("[device id]"))
        listOf(
            "https://",
            "android.resource://",
            "/dev/sda1",
            "usb-Acme_123",
            "/sys/bus/usb",
            "primary:Documents",
            "USB-serial-991",
            "1234",
            "ABCD",
        ).forEach { assertFalse("Leaked sensitive value: $it", clean.contains(it)) }
    }

    @Test
    fun textLogRotatesAndReturnsNewestEntriesWithinTheBoundedWindow() {
        val directory = Files.createTempDirectory("windusb-operation-log").toFile()
        try {
            val store = TextLogStore(directory, maxBytes = 25)
            listOf("line 1", "line 2", "line 3", "line 4", "line 5").forEach(store::append)

            val all = store.readAllText()
            assertTrue(all.contains("line 1"))
            assertTrue(all.contains("line 5"))
            assertEquals(listOf("line 3", "line 4", "line 5"), store.readTail(3))
            assertTrue(directory.resolve("operations.log").length() <= 25)
            assertTrue(directory.resolve("operations.log.1").length() <= 25)
        } finally {
            directory.deleteRecursively()
        }
    }
}
