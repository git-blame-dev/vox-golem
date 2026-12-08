package dev.gitblame.voxgolem.assistant.runtime

import android.content.Context
import android.content.Intent
import android.net.Uri
import android.provider.DocumentsContract
import android.system.Os
import android.system.OsConstants
import android.util.AtomicFile
import org.json.JSONObject
import java.io.File
import java.io.IOException
import java.text.SimpleDateFormat
import java.util.Date
import java.util.Locale

/** The assistant's single active local folder grant. This owner never exports a URI to the model. */
class AssistantFiles(context: Context) {
    private val app = context.applicationContext
    private val resolver = app.contentResolver
    private val preferences by lazy {
        app.getSharedPreferences("assistant-files", Context.MODE_PRIVATE).also {
            if (it.contains("instructions")) it.edit().remove("instructions").apply()
        }
    }
    private val journal by lazy { AtomicFile(File(app.noBackupFilesDir, "assistant-file-recovery.json")) }

    fun selected(): Boolean = selectedUri() != null

    fun agentsFound(): Boolean = selectedUri()?.let { runCatching { resolve(it, AGENTS_FILE) }.isSuccess } ?: false

    internal fun agentsDocument(folder: Uri): String? = runCatching {
        readBytes(resolve(folder, AGENTS_FILE), 64 * 1024).decodeToString(throwOnInvalidSequence = true)
    }.getOrNull()

    fun select(uri: Uri, flags: Int) = synchronized(writeLock) {
        require(!journal.baseFile.exists()) { "An interrupted edit needs recovery first" }
        require(DocumentsContract.isTreeUri(uri) && uri.authority == LOCAL_DOCUMENTS)
        require(flags and RW == RW)
        resolver.takePersistableUriPermission(uri, RW)
        check(preferences.edit().putString("folder", uri.toString()).commit())
    }

    fun clear() = synchronized(writeLock) {
        require(!journal.baseFile.exists()) { "An interrupted edit needs recovery first" }
        // Other app features may also own a system grant to this folder.
        check(preferences.edit().remove("folder").commit())
    }

    fun recoveryPending(): Boolean = synchronized(writeLock) {
        journal.baseFile.exists() && !runCatching { settleJournal() }.getOrDefault(false)
    }

    fun exportRecovery(destination: Uri) = synchronized(writeLock) {
        val entry = JSONObject(journal.readFully().decodeToString(throwOnInvalidSequence = true))
        val source = Uri.parse(entry.getString("uri"))
        require(destination != source)
        if (destination.authority == source.authority) {
            require(DocumentsContract.getDocumentId(destination) != DocumentsContract.getDocumentId(source))
        }
        val bytes = entry.getString("before").toByteArray(Charsets.UTF_8)
        resolver.openOutputStream(destination, "wt")?.use { it.write(bytes) } ?: throw IOException()
        check(readBytes(destination).contentEquals(bytes))
        journal.delete()
    }

    fun documentFolder(mayWrite: () -> Boolean): AssistantTextFolder? =
        selectedUri()?.let { SafTextFolder(this, it, mayWrite) }

    private fun selectedUri(): Uri? {
        val value = preferences.getString("folder", null) ?: return null
        val uri = Uri.parse(value)
        return uri.takeIf {
            it.authority == LOCAL_DOCUMENTS && resolver.persistedUriPermissions.any { grant ->
                grant.uri == uri && grant.isReadPermission && grant.isWritePermission
            }
        }
    }

    internal fun read(folder: Uri, path: String): String? = runCatching {
        val uri = resolve(folder, path)
        readBytes(uri).decodeToString(throwOnInvalidSequence = true)
    }.getOrNull()

    internal fun replace(folder: Uri, path: String, expected: String, replacement: String, mayWrite: () -> Boolean): String =
        synchronized(writeLock) {
            var mutationStarted = false
            try {
                if (path.equals(AGENTS_FILE, ignoreCase = true)) return@synchronized "access_denied"
                if (!mayWrite()) return@synchronized "cancelled"
                val uri = resolve(folder, path)
                if (journal.baseFile.exists() && !settleJournal()) return@synchronized "recovery_required"
                val before = expected.toByteArray(Charsets.UTF_8)
                val after = replacement.toByteArray(Charsets.UTF_8)
                require(before.size <= MAX_BYTES && after.size <= MAX_BYTES)
                if (!readBytes(uri).contentEquals(before)) return@synchronized "stale_revision"
                val entry = JSONObject().put("uri", uri.toString())
                    .put("before", expected).put("after", replacement)
                val recoveryBytes = entry.toString().toByteArray(Charsets.UTF_8)
                val output = journal.startWrite()
                try {
                    output.write(recoveryBytes)
                    output.fd.sync()
                    journal.finishWrite(output)
                } catch (error: Exception) {
                    journal.failWrite(output)
                    throw error
                }
                check(journal.readFully().contentEquals(recoveryBytes))
                resolver.openFileDescriptor(uri, "rw")?.use { descriptor ->
                    val fd = descriptor.fileDescriptor
                    val identity = Os.fstat(fd)
                    if (!OsConstants.S_ISREG(identity.st_mode)) throw IOException()
                    val currentIdentity = resolver.openFileDescriptor(uri, "r")?.use { Os.fstat(it.fileDescriptor) }
                    // Verify bytes on the writable descriptor and reject an already replaced URI.
                    if (selectedUri() != folder || currentIdentity?.st_dev != identity.st_dev ||
                        currentIdentity?.st_ino != identity.st_ino || !descriptorMatches(fd, before)) {
                        journal.delete()
                        return@synchronized "stale_revision"
                    }
                    if (!mayWrite()) {
                        journal.delete()
                        return@synchronized "cancelled"
                    }
                    Os.lseek(fd, 0, OsConstants.SEEK_SET)
                    mutationStarted = true
                    var offset = 0
                    while (offset < after.size) {
                        val written = Os.write(fd, after, offset, after.size - offset)
                        if (written <= 0) throw IOException()
                        offset += written
                    }
                    Os.ftruncate(fd, after.size.toLong())
                    Os.fsync(fd)
                } ?: throw IOException()
                if (!readBytes(uri).contentEquals(after)) return@synchronized "recovery_required"
                journal.delete()
                "saved"
            } catch (_: SecurityException) {
                if (mutationStarted) "recovery_required" else "access_denied"
            } catch (_: Exception) {
                if (mutationStarted || journal.baseFile.exists() && !runCatching { settleJournal() }.getOrDefault(false)) {
                    "recovery_required"
                } else "write_failed"
            }
        }

    private fun descriptorMatches(fd: java.io.FileDescriptor, expected: ByteArray): Boolean {
        if (Os.fstat(fd).st_size != expected.size.toLong()) return false
        Os.lseek(fd, 0, OsConstants.SEEK_SET)
        val bytes = ByteArray(expected.size)
        var offset = 0
        while (offset < bytes.size) {
            val count = Os.read(fd, bytes, offset, bytes.size - offset)
            if (count <= 0) return false
            offset += count
        }
        return bytes.contentEquals(expected)
    }

    private fun settleJournal(): Boolean {
        val entry = JSONObject(journal.readFully().decodeToString(throwOnInvalidSequence = true))
        val current = readBytes(Uri.parse(entry.getString("uri"))).decodeToString(throwOnInvalidSequence = true)
        if (current != entry.getString("before") && current != entry.getString("after")) return false
        journal.delete()
        return true
    }

    private fun resolve(folder: Uri, path: String): Uri {
        require(selectedUri() == folder && path.length <= 1024 && path.none { it == ':' || it == '\\' || it.isISOControl() })
        val components = path.split('/')
        require(components.all { it.isNotEmpty() && !it.startsWith('.') })
        var id = DocumentsContract.getTreeDocumentId(folder)
        components.forEachIndexed { index, component ->
            val children = DocumentsContract.buildChildDocumentsUriUsingTree(folder, id)
            val columns = arrayOf(DocumentsContract.Document.COLUMN_DOCUMENT_ID,
                DocumentsContract.Document.COLUMN_DISPLAY_NAME, DocumentsContract.Document.COLUMN_MIME_TYPE)
            id = resolver.query(children, columns, null, null, null)?.use { cursor ->
                var found: String? = null
                while (cursor.moveToNext()) {
                    if (cursor.getString(1) != component) continue
                    val directory = cursor.getString(2) == DocumentsContract.Document.MIME_TYPE_DIR
                    require(found == null && directory == (index < components.lastIndex))
                    found = cursor.getString(0)
                }
                found
            } ?: throw IOException()
        }
        return DocumentsContract.buildDocumentUriUsingTree(folder, id)
    }

    private fun readBytes(uri: Uri, maxBytes: Int = MAX_BYTES): ByteArray = resolver.openInputStream(uri)?.use { input ->
        val output = java.io.ByteArrayOutputStream()
        val chunk = ByteArray(8192)
        while (true) {
            val count = input.read(chunk)
            if (count < 0) break
            if (count == 0 || output.size() + count > maxBytes) throw IOException()
            output.write(chunk, 0, count)
        }
        output.toByteArray()
    } ?: throw IOException()

    companion object {
        private const val LOCAL_DOCUMENTS = "com.android.externalstorage.documents"
        private const val AGENTS_FILE = "AGENTS.md"
        private const val MAX_BYTES = 256 * 1024
        private const val RW = Intent.FLAG_GRANT_READ_URI_PERMISSION or Intent.FLAG_GRANT_WRITE_URI_PERMISSION
        private val writeLock = Any()
    }
}

/** JNI boundary. The Rust executor supplies only grant-relative text paths. */
interface AssistantTextFolder {
    fun read(path: String): String?
    fun replace(path: String, expected: String, replacement: String): String
    fun grantKey(): String? = null
    fun agentsDocument(): String? = null
    fun timestamp(): String
    val saved: Boolean
}

private class SafTextFolder(
    private val owner: AssistantFiles, private val uri: Uri, private val mayWrite: () -> Boolean,
) : AssistantTextFolder {
    @Volatile override var saved: Boolean = false
        private set

    override fun read(path: String): String? = owner.read(uri, path)
    override fun replace(path: String, expected: String, replacement: String): String =
        owner.replace(uri, path, expected, replacement, mayWrite).also { if (it == "saved") saved = true }
    override fun grantKey(): String = uri.toString()
    override fun agentsDocument(): String? = owner.agentsDocument(uri)
    override fun timestamp(): String = SimpleDateFormat("yyyy-MM-dd EEE HH:mm", Locale.ROOT).format(Date())
}
