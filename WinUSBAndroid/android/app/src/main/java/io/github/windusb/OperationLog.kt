package io.github.windusb

import android.content.ContentResolver
import android.net.Uri
import android.util.Log
import java.io.File
import java.io.FileOutputStream
import java.io.IOException
import java.nio.charset.StandardCharsets
import java.time.LocalDateTime
import java.time.format.DateTimeFormatter
import java.util.concurrent.Executors
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.SupervisorJob
import kotlinx.coroutines.asCoroutineDispatcher
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.flow.asStateFlow
import kotlinx.coroutines.launch
import kotlinx.coroutines.withContext

private const val LOG_TAG = "WinD-USB-Operations"
private const val MAX_LOG_BYTES = 1024L * 1024L
private const val MAX_LOG_LINES = 2_000

/** A two-generation, bounded text log. Kept independent of Android for unit testing. */
internal class TextLogStore(
    private val directory: File,
    private val maxBytes: Long = MAX_LOG_BYTES,
) {
    private val current = File(directory, "operations.log")
    private val previous = File(directory, "operations.log.1")

    init {
        require(maxBytes > 0)
    }

    @Synchronized
    fun append(line: String) {
        if (!directory.exists() && !directory.mkdirs()) {
            throw IOException("Could not create operation log directory")
        }
        val cleanLine = sanitizeOperationLogMessage(line)
        val bytes = (cleanLine + "\n").toByteArray(StandardCharsets.UTF_8)
        if (current.exists() && current.length() + bytes.size > maxBytes) rotate()
        FileOutputStream(current, true).use { it.write(bytes) }
    }

    @Synchronized
    fun readTail(maxLines: Int = MAX_LOG_LINES): List<String> {
        require(maxLines >= 0)
        return listOf(previous, current)
            .filter(File::isFile)
            .flatMap { file -> file.bufferedReader(StandardCharsets.UTF_8).useLines { it.toList() } }
            .filter(String::isNotBlank)
            .takeLast(maxLines)
    }

    @Synchronized
    fun readAllText(): String = listOf(previous, current)
        .filter(File::isFile)
        .mapNotNull { file ->
            if (file.length() == 0L) null else file.readText(StandardCharsets.UTF_8).trimEnd('\n', '\r')
        }
        .joinToString(separator = "\n")
        .let { if (it.isEmpty()) "" else "$it\n" }

    private fun rotate() {
        if (!current.exists()) return
        if (previous.exists() && !previous.delete()) {
            throw IOException("Could not rotate operation log")
        }
        if (!current.renameTo(previous)) {
            current.copyTo(previous, overwrite = true)
            if (!current.delete()) throw IOException("Could not rotate operation log")
        }
    }
}

private val uriPattern = Regex("""(?i)\b[a-z][a-z0-9+.-]*://[^\s\"'<>]+""")
private val privatePathPattern = Regex(
    """(?<![A-Za-z0-9])/(?:[^\s\"'<>;,()\[\]]+/)*[^\s\"'<>;,()\[\]]+""",
)
private val windowsPathPattern = Regex("""(?i)\b[A-Z]:\\(?:[^\s\"'<>;,]+\\)*[^\s\"'<>;,]+""")
private val androidDocumentPathPattern = Regex("""(?i)\b(?:primary|[0-9a-f]{4}-[0-9a-f]{4}):[^\s\"'<>;,]+""")
private val deviceIdentifierPattern = Regex(
    """(?i)\b(?:drive[_ -]?key|device[_ -]?id|serial(?:[_ -]?number)?|vendor[_ -]?id|product[_ -]?id|usb[_ -]?(?:id|serial)|vid|pid)(?:\s*[:=]\s*|\s+)[^\s,;]+""",
)
private val usbVendorProductPattern = Regex("""(?i)\b(?:0x)?[a-f0-9]{4}:(?:0x)?[a-f0-9]{4}\b""")
private val controlCharactersPattern = Regex("[\\u0000-\\u001F\\u007F]+")
private val whitespacePattern = Regex("\\s+")

/** Removes local file/USB paths and control characters before anything is persisted or displayed. */
internal fun sanitizeOperationLogMessage(message: String): String = message
    .replace(uriPattern, "[URI]")
    .replace(privatePathPattern, "[local path]")
    .replace(windowsPathPattern, "[local path]")
    .replace(androidDocumentPathPattern, "[local path]")
    .replace(deviceIdentifierPattern, "[device id]")
    .replace(usbVendorProductPattern, "[device id]")
    .replace(controlCharactersPattern, " ")
    .replace(whitespacePattern, " ")
    .trim()
    .take(1_000)

/** App-wide event journal. Entries are serialized on one worker so UI and native events stay ordered. */
object OperationLog {
    private val dispatcher by lazy {
        Executors.newSingleThreadExecutor { runnable ->
            Thread(runnable, "windusb-operation-log").apply { isDaemon = true }
        }.asCoroutineDispatcher()
    }
    private val scope by lazy { CoroutineScope(SupervisorJob() + dispatcher) }
    private val mutableEntries = MutableStateFlow<List<String>>(emptyList())
    private val timestampFormat = DateTimeFormatter.ofPattern("yyyy-MM-dd HH:mm:ss.SSS")
    private val filenameFormat = DateTimeFormatter.ofPattern("yyyyMMdd-HHmmss")

    @Volatile
    private var store: TextLogStore? = null

    val entries: StateFlow<List<String>> = mutableEntries.asStateFlow()

    @Synchronized
    fun initialize(context: android.content.Context, version: String, sdk: Int) {
        if (store != null) return
        val newStore = TextLogStore(File(context.applicationContext.noBackupFilesDir, "operation-log"))
        store = newStore
        scope.launch {
            try {
                mutableEntries.value = newStore.readTail()
                appendOnWorker(newStore, "INFO", "app started; version=$version; Android API=$sdk")
            } catch (e: Exception) {
                Log.e(LOG_TAG, "Could not initialize operation log", e)
            }
        }
    }

    fun info(message: String) = append("INFO", message)

    fun warning(message: String) = append("WARN", message)

    fun error(message: String) = append("ERROR", message)

    /** Called by Rust through JNI. Keep this public static entry point stable for R8. */
    @JvmStatic
    fun fromNative(tag: String, message: String) {
        info("core[$tag]: $message")
    }

    fun exportFileName(): String = "windusb-log-${LocalDateTime.now().format(filenameFormat)}.txt"

    suspend fun export(resolver: ContentResolver, uri: Uri) {
        val target = store ?: throw IllegalStateException("Operation log is not initialized")
        val text = withContext(dispatcher) {
            appendOnWorker(target, "INFO", "text log export started")
            target.readAllText()
        }
        withContext(Dispatchers.IO) {
            val output = resolver.openOutputStream(uri, "wt")
                ?: throw IOException("Could not open destination for text log")
            output.bufferedWriter(StandardCharsets.UTF_8).use { it.write(text) }
        }
        info("text log export completed")
    }

    private fun append(level: String, message: String) {
        val target = store ?: return
        val clean = sanitizeOperationLogMessage(message)
        scope.launch {
            try {
                appendOnWorker(target, level, clean)
            } catch (e: Exception) {
                Log.e(LOG_TAG, "Could not append operation log entry", e)
            }
        }
    }

    private fun appendOnWorker(target: TextLogStore, level: String, message: String) {
        val line = "${LocalDateTime.now().format(timestampFormat)} $level ${sanitizeOperationLogMessage(message)}"
        target.append(line)
        mutableEntries.value = (mutableEntries.value + line).takeLast(MAX_LOG_LINES)
    }
}
