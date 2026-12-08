package dev.gitblame.voxgolem.assistant.runtime

import org.junit.Assert.assertEquals
import org.junit.Assert.assertTrue
import org.junit.Test

class AssistantFileReceiptTest {
    @Test fun cancellationAfterCommittedEditKeepsTheReceipt() {
        lateinit var worker: AssistantRequestWorker
        val synthetic = object : AssistantTextFolder {
            override var saved = false
            override fun read(path: String) = "Original"
            override fun timestamp() = ""
            override fun replace(path: String, expected: String, replacement: String): String {
                saved = true
                return "saved"
            }
        }
        val native = object : ProviderNativeCalls {
            override fun respond(requestId: String, authPath: String, requestJson: String, callback: ProviderDeltaCallback): String {
                callback.onReady()
                assertEquals("saved", checkNotNull(callback.textFolder()).replace("synthetic.txt", "Original", "Updated"))
                worker.cancel()
                return """{"status":"cancelled"}"""
            }
            override fun cancel(requestId: String) {}
        }
        worker = AssistantRequestWorker({ it.run() }, native) { synthetic }
        val receipts = mutableListOf<String>()
        assertTrue(worker.submit("synthetic-request", "/synthetic/auth", "{}", object : AssistantRequestListener {
            override fun onDelta(requestId: String, text: String) = error("Unexpected delta")
            override fun onOutcome(requestId: String, outcomeJson: String) = error("Cancelled response delivered")
            override fun onFileSaved(requestId: String) { receipts += "saved:$requestId" }
            override fun onRetired(requestId: String) { receipts += "retired:$requestId" }
        }))
        assertEquals(listOf("saved:synthetic-request", "retired:synthetic-request"), receipts)
    }
}
