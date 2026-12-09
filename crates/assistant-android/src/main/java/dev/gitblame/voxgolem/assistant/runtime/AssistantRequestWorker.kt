package dev.gitblame.voxgolem.assistant.runtime

import java.util.concurrent.Executor
import dev.gitblame.voxgolem.assistant.AssistantDiagnosticJournal.Metadata
import dev.gitblame.voxgolem.assistant.AssistantDiagnosticJournal.WorkerPrewarm
import dev.gitblame.voxgolem.assistant.AssistantTiming
import dev.gitblame.voxgolem.assistant.AssistantTiming.Operation
import dev.gitblame.voxgolem.assistant.AssistantTiming.Stage

interface AssistantRequestListener {
    fun onDelta(requestId: String, text: String)
    fun onStatus(requestId: String, status: String) {}
    fun onOutcome(requestId: String, outcomeJson: String)
    fun onRetired(requestId: String) {}
    fun onFileSaved(requestId: String) {}
    fun onFirstText(requestId: String, milliseconds: Long) {}
    fun onRequestDispatched(requestId: String) {}
}

/** Transport-only owner. Supply a background executor and promptly returning listeners. */
class AssistantRequestWorker(
    private val executor: Executor,
    private val native: ProviderNativeCalls = AssistantProviderNative,
    private val openFolder: ((() -> Boolean) -> AssistantTextFolder?)? = null,
) : AutoCloseable {
    companion object { internal const val MAX_CALLBACK_BYTES = 256 * 1024 }
    private class Request(val id: String, val prewarmAtSubmit: WorkerPrewarm) {
        var cancelled = false
        var cancellationRegistered = false
        var deliveredBytes = 0L
        var deliveredStatuses = 0
        var firstTextMeasured = false
        var dispatchMeasured = false
        var returned = false
        var retired = false
    }

    private val lock = Any()
    private var active: Request? = null
    private var closed = false
    private var prewarmSequence = 0L
    private var workerPrewarm = WorkerPrewarm.UNOBSERVED

    /** Rust checks requestId against the request projection; IDs must not be reused. */
    fun submit(
        requestId: String,
        authPath: String,
        requestJson: String,
        listener: AssistantRequestListener,
        timing: AssistantTiming? = null,
    ): Boolean {
        val request = synchronized(lock) {
            if (closed || active != null) return false
            ++prewarmSequence
            Request(requestId, workerPrewarm).also {
                active = it
                if (workerPrewarm == WorkerPrewarm.QUEUED || workerPrewarm == WorkerPrewarm.RESOLVING)
                    workerPrewarm = WorkerPrewarm.INVALIDATED
            }
        }
        try {
            executor.execute {
                try {
                    val admitted = synchronized(lock) { active === request && !request.cancelled }
                    if (!admitted) return@execute
                    timing?.mark(Stage.WORKER_STARTED)
                    if (timing?.enabled == true) timing.metadata(Metadata(workerPrewarmAtSubmit = request.prewarmAtSubmit))
                    val fileAccess = lazy { openFolder?.invoke {
                        synchronized(lock) { active === request && !request.cancelled && !request.returned }
                    } }
                    var fileTiming: AssistantTiming? = null
                    val callback = object : ProviderDeltaCallback {
                        override fun textFolder(): AssistantTextFolder? = fileAccess.value
                        override fun onRequestDispatched() = synchronized(lock) {
                            if (active !== request || request.returned || request.cancelled || request.dispatchMeasured) return@synchronized
                            request.dispatchMeasured = true
                            // Android elapsed-realtime receipt, not the Rust dispatch instant or network headers.
                            timing?.mark(Stage.REQUEST_DISPATCHED)
                            listener.onRequestDispatched(request.id)
                        }
                        override fun onFirstText(milliseconds: Long) = synchronized(lock) {
                            if (active !== request || request.returned || request.cancelled || request.firstTextMeasured) return@synchronized
                            check(milliseconds in 0..86_400_000) { "Invalid provider first-text duration" }
                            request.firstTextMeasured = true
                            listener.onFirstText(request.id, milliseconds)
                        }
                        override fun onReady() = synchronized(lock) {
                            if (active !== request || request.returned) return@synchronized
                            request.cancellationRegistered = true
                            timing?.mark(Stage.NATIVE_READY)
                            if (request.cancelled) native.cancel(request.id)
                        }

                        override fun onDelta(text: String) = synchronized(lock) {
                            if (active !== request || request.returned || request.cancelled) return@synchronized
                            request.deliveredBytes += text.toByteArray(Charsets.UTF_8).size
                            check(request.deliveredBytes <= MAX_CALLBACK_BYTES) { "Native output exceeds callback budget" }
                            listener.onDelta(request.id, text)
                        }

                        override fun onStatus(status: String) = synchronized(lock) {
                            if (active !== request || request.returned || request.cancelled) return@synchronized
                            check(AssistantToolStatuses.isValidStatus(status)) { "Invalid native tool status" }
                            check(++request.deliveredStatuses <= AssistantToolStatuses.MAX_STATUS_EVENTS) { "Native status exceeds callback budget" }
                            if (timing?.enabled == true) {
                                when (status) {
                                    "Reading file", "Editing file" -> {
                                        fileTiming?.finish(Stage.FAILED)
                                        fileTiming = timing.fork(
                                            if (status == "Reading file") Operation.FILE_READ else Operation.FILE_EDIT,
                                        )
                                    }
                                    "File read", "File saved" -> {
                                        fileTiming?.finish(Stage.SETTLED)
                                        fileTiming = null
                                        if (status == "File saved") timing.mark(Stage.FILE_SAVED)
                                    }
                                    "Access denied", "File operation failed", "File recovery required" -> {
                                        fileTiming?.finish(Stage.FAILED)
                                        fileTiming = null
                                    }
                                }
                            }
                            listener.onStatus(request.id, status)
                        }
                    }
                    val outcome = try {
                        native.respond(request.id, authPath, requestJson, callback)
                    } catch (_: RuntimeException) {
                        """{"status":"error","code":"internal_error"}"""
                    }
                    synchronized(lock) {
                        fileTiming?.finish(if (request.cancelled) Stage.CANCELLED else Stage.FAILED)
                    }
                    if (fileAccess.isInitialized() && fileAccess.value?.saved == true) listener.onFileSaved(request.id)
                    // Shared Rust may have rotated a phone-owned refresh token during this request.
                    // Only enqueue a bounded peer-sync hint; never wait on GMS on the provider path.
                    dev.gitblame.voxgolem.assistant.replication.ChatGptAccessSync.changed()
                    val deliverOutcome = synchronized(lock) { request.returned = true; active === request && !request.cancelled }
                    if (deliverOutcome) listener.onOutcome(request.id, outcome)
                } finally {
                    synchronized(lock) { request.returned = true }
                    native.whenRetired(request.id) {
                        val first = synchronized(lock) {
                            if (request.retired) false else {
                                request.retired = true
                                if (active === request) active = null
                                true
                            }
                        }
                        if (first) listener.onRetired(request.id)
                    }
                }
            }
        } catch (error: RuntimeException) {
            synchronized(lock) { if (active === request) active = null }
            throw error
        }
        return true
    }

    fun prewarm(model: String, authPath: () -> String = { "" }) = prewarm(model, true, authPath)

    fun prewarm(model: String, webEnabled: Boolean, authPath: () -> String = { "" }) {
        val sequence = synchronized(lock) {
            if (closed || active != null) return
            workerPrewarm = WorkerPrewarm.QUEUED
            ++prewarmSequence
        }
        try {
            executor.execute {
                synchronized(lock) {
                    if (closed || active != null || prewarmSequence != sequence) return@execute
                    workerPrewarm = WorkerPrewarm.RESOLVING
                }
                try {
                    val path = authPath()
                    synchronized(lock) {
                        if (closed || active != null || prewarmSequence != sequence) return@execute
                        workerPrewarm = WorkerPrewarm.HANDED_OFF
                    }
                    native.prewarm(model, path, webEnabled)
                } catch (_: RuntimeException) { markPrewarmFailed(sequence) }
            }
        } catch (_: RuntimeException) { markPrewarmFailed(sequence) }
    }

    private fun markPrewarmFailed(sequence: Long) = synchronized(lock) {
        if (sequence == prewarmSequence) workerPrewarm = WorkerPrewarm.FAILED
    }

    fun invalidatePrewarm() = synchronized(lock) {
        ++prewarmSequence
        workerPrewarm = WorkerPrewarm.INVALIDATED
    }

    fun cancel(): Unit = synchronized(lock) {
        active?.let { request ->
            if (!request.cancelled) {
                request.cancelled = true
                if (request.cancellationRegistered) native.cancel(request.id)
            }
        }
    }

    override fun close(): Unit = synchronized(lock) {
        closed = true
        cancel()
    }
}
