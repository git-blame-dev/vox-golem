package dev.gitblame.voxgolem.assistant.phone

import android.content.Intent
import android.content.pm.ProviderInfo
import android.database.MatrixCursor
import android.os.CancellationSignal
import android.os.ParcelFileDescriptor
import android.provider.DocumentsContract
import android.provider.DocumentsProvider
import dev.gitblame.voxgolem.assistant.runtime.AssistantFiles
import java.io.File
import org.junit.Assert.*
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.RobolectricTestRunner
import org.robolectric.RuntimeEnvironment
import org.robolectric.annotation.Config
import org.robolectric.shadows.ShadowContentResolver

@RunWith(RobolectricTestRunner::class)
@Config(sdk = [25], manifest = Config.NONE)
class AssistantFilesTest {
    @Test fun resolvesOnlyUnambiguousFilesUnderActiveFolder() {
        val context = RuntimeEnvironment.getApplication()
        val authority = "com.android.externalstorage.documents"
        val document = File(context.cacheDir, "assistant-file-fixture").apply { writeText("Synthetic text\n") }
        val agents = File(context.cacheDir, "assistant-agents-fixture").apply { writeText("## Personal notes\nUse synthetic.txt.\n") }
        val provider = FixtureProvider(mapOf("synthetic.txt" to document, "AGENTS.md" to agents))
        provider.attachInfo(context, ProviderInfo().apply {
            this.authority = authority
            exported = true
            grantUriPermissions = true
            readPermission = "android.permission.MANAGE_DOCUMENTS"
            writePermission = "android.permission.MANAGE_DOCUMENTS"
        })
        ShadowContentResolver.registerProviderInternal(authority, provider)
        val files = AssistantFiles(context)
        val tree = DocumentsContract.buildTreeDocumentUri(authority, "root")
        files.select(tree, Intent.FLAG_GRANT_READ_URI_PERMISSION or Intent.FLAG_GRANT_WRITE_URI_PERMISSION)
        var mayWrite = true
        val folder = checkNotNull(files.documentFolder { mayWrite })
        assertTrue(files.selected())
        assertTrue(files.agentsFound())
        assertEquals(agents.readText(), folder.agentsDocument())
        assertEquals("access_denied", folder.replace("AGENTS.md", agents.readText(), "Changed"))
        assertEquals("## Personal notes\nUse synthetic.txt.\n", agents.readText())
        assertEquals("Synthetic text\n", folder.read("synthetic.txt"))
        assertNull(folder.read("../synthetic.txt"))
        assertNull(folder.read("/synthetic.txt"))
        assertNull(folder.read("synthetic.txt/child"))
        assertEquals("stale_revision", folder.replace("synthetic.txt", "Other text", "New text"))
        assertEquals("Synthetic text\n", document.readText())
        mayWrite = false
        assertEquals("cancelled", folder.replace("synthetic.txt", "Synthetic text\n", "Short\n"))
        assertEquals("Synthetic text\n", document.readText())
        files.clear()
        assertFalse(files.selected())
        assertFalse(files.agentsFound())
        assertNull(folder.agentsDocument())
        assertNull(folder.read("synthetic.txt"))
    }

    private class FixtureProvider(private val documents: Map<String, File>) : DocumentsProvider() {
        override fun onCreate() = true
        override fun isChildDocument(parentDocumentId: String, documentId: String) =
            parentDocumentId == "root" && documentId in documents
        override fun queryRoots(projection: Array<out String>?) =
            MatrixCursor(projection ?: emptyArray())
        override fun queryDocument(documentId: String, projection: Array<out String>?) =
            rows(listOf(documentId), projection)
        override fun queryChildDocuments(parentDocumentId: String, projection: Array<out String>?, sortOrder: String?) =
            rows(documents.keys, projection)
        override fun openDocument(documentId: String, mode: String, signal: CancellationSignal?): ParcelFileDescriptor {
            return ParcelFileDescriptor.open(documents.getValue(documentId), ParcelFileDescriptor.parseMode(mode))
        }

        private fun rows(ids: Iterable<String>, projection: Array<out String>?): MatrixCursor {
            val columns = projection ?: arrayOf(DocumentsContract.Document.COLUMN_DOCUMENT_ID,
                DocumentsContract.Document.COLUMN_DISPLAY_NAME, DocumentsContract.Document.COLUMN_MIME_TYPE)
            return MatrixCursor(columns).apply {
                ids.forEach { id ->
                    addRow(columns.map {
                        when (it) {
                            DocumentsContract.Document.COLUMN_DOCUMENT_ID, DocumentsContract.Document.COLUMN_DISPLAY_NAME -> id
                            DocumentsContract.Document.COLUMN_MIME_TYPE -> "text/plain"
                            else -> null
                        }
                    }.toTypedArray())
                }
            }
        }
    }
}
