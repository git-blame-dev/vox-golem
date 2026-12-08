package dev.gitblame.voxgolem.assistant

import android.content.Context
import android.content.pm.ApplicationInfo
import android.content.pm.PackageManager
import android.os.Build
import android.os.SystemClock
import android.os.Trace
import android.util.Log
import java.util.EnumSet
import java.util.concurrent.atomic.AtomicInteger

/** Process-local monotonic diagnostics; only fixed vocabulary and ephemeral ordinals are emitted. */
class AssistantTiming private constructor(
    val operation: Operation,
    val run: Int,
    private val parentRun: Int?,
    val enabled: Boolean,
    private val clock: () -> Long,
    private val sink: Sink,
    origin: Long? = null,
) {
    enum class Operation { PREPARATION, SPEECH, TTS_INITIALIZATION, TTS_UTTERANCE, RECOGNITION, SUPPORT_CHECK, GENERATION, ACTIVITY,
        VOICE_FLOW, VOICE_TURN, MICROPHONE_CUE, TTS_WARMUP, VOICE_INVENTORY, PRESENTATION, VOICE_ENTRY, STORAGE, FILE_READ, FILE_EDIT }
    enum class Stage {
        REQUESTED, ADMITTED, READY_REUSED, PENDING_REUSED,
        CREATE_REQUESTED, INIT_CALLBACK, INIT_MAIN_DELIVERED, INIT_READY, INIT_FAILED, VOICES_READY,
        LOCAL_ROUTE_SELECTED, NETWORK_ROUTE_SELECTED, LEASE_ACQUIRED, LEASE_DENIED, FOCUS_ACQUIRED, FOCUS_DENIED,
        QUEUE_REQUESTED, QUEUE_ACCEPTED, QUEUE_REJECTED, ON_START, ON_DONE, ON_ERROR, ON_STOP,
        SETTLED, FAILED, CANCELLED, REPLACED, SESSION_RETIRED, RETIREMENT_FAILED,
        SDK_CREATED, SUPPORT_REQUESTED, SUPPORT_CALLBACK, SUPPORTED, UNSUPPORTED,
        LISTENING_REQUESTED, READY_CALLBACK, READY_MAIN_DELIVERED, FIRST_PARTIAL, END_OF_SPEECH,
        FINISH_REQUESTED, FINAL_CALLBACK, FINAL_MAIN_DELIVERED, TIMED_OUT,
        WORKER_STARTED, NATIVE_READY, REQUEST_DISPATCHED, FIRST_TEXT, PROVISIONAL_STATE_APPLIED, OUTCOME_RECEIVED, DELIVERY_WAIT, DELIVERY_READY, DURABLE_COMMITTED,
        ACTIVITY_CREATED, RESUMED, FIRST_PROJECTION,
        WEBVIEW_CREATED, PLUGIN_LOAD_STARTED, PLUGIN_LOAD_COMPLETED,
        RUNTIME_CREATE_STARTED, RUNTIME_CREATED, RUNTIME_REUSED,
        HYDRATION_QUEUED, HYDRATION_STARTED, LOCAL_STATE_LOADED, DRAFT_LOADED,
        CREDENTIAL_STATUS_READ, CANONICAL_SNAPSHOT_LOADED, DOMAIN_PROJECTION_COMPLETED, HYDRATION_COMPLETED,
        INITIAL_SNAPSHOT_REQUESTED, INITIAL_SNAPSHOT_REPLIED, FRONTEND_READY_ACK, FIRST_RESPONSE_DOM_ACK,
        ADMISSION_QUEUED, ADMISSION_STARTED, ADMISSION_LOCK_REQUESTED, ADMISSION_LOCK_ACQUIRED,
        SETTLEMENT_QUEUED, SETTLEMENT_DEQUEUED, SETTLEMENT_LOCK_REQUESTED, SETTLEMENT_LOCK_ACQUIRED,
        COMMIT_LOCK_REQUESTED, COMMIT_LOCK_ACQUIRED, DRAFT_PERSISTED, CREDENTIAL_CHECKED, PROJECTION_REFRESHED,
        CONTEXT_PREPARED, ADMISSION_PERSISTED, REQUEST_SERIALIZED,
        SETTLEMENT_STARTED, SELECTION_PERSISTED, SETTLEMENT_PROJECTED,
        CAPTURE_OPEN_REQUESTED, CAPTURE_RECORDING, DIRECT_MIC_FALLBACK, PROVIDER_READY_CALLBACK,
        SUPPORT_CACHE_HIT, SUPPORT_CACHE_MISS, SUPPORT_MAIN_DELIVERED, RETIREMENT_STARTED,
        VOICE_INVENTORY_REQUESTED, VOICE_INVENTORY_READY, VOICE_SELECTED,
        PRIME_REQUESTED, PRIME_ACCEPTED, PRIME_REJECTED, PRIME_COMPLETED, PRIME_FAILED,
        CUE_PLAY_REQUESTED, CUE_LOAD_READY, CUE_PLAY_SUBMITTED,
        FIRST_CLAUSE_READY, TEXT_LAYOUT_OBSERVED, TEXT_DRAW_SUBMITTED,
        SEARCH_PREPARED, SEARCH_SKIPPED,
        ENTRY_REQUESTED, ENTRY_REJECTED, ENTRY_OFFERED, ENTRY_BUSY, ENTRY_BACKGROUND_RETIRED,
        ENTRY_CLAIMED, ENTRY_EMPTY, ENTRY_RELEASED, ENTRY_START_REQUESTED, ENTRY_START_ADMITTED,
        ENTRY_POLICY_REJECTED, ENTRY_FOREGROUND_REJECTED, ENTRY_INPUT_UNAVAILABLE,
        ENTRY_PERMISSION_REQUESTED, ENTRY_PERMISSION_REJECTED, ENTRY_CONTEXT_REJECTED,
        ENTRY_FRONTEND_READY, ENTRY_FRONTEND_CLAIMED, ENTRY_FRONTEND_INVALIDATED,
        ENTRY_FRONTEND_BUSY, ENTRY_FRONTEND_UNAVAILABLE, ENTRY_DRAFT_REQUESTED,
        ENTRY_DRAFT_ADMITTED, ENTRY_DRAFT_REJECTED, ENTRY_CHANNEL_UNAVAILABLE,
        ENTRY_DISPATCHED, ENTRY_RESOLVED, ENTRY_NATIVE_REJECTED, ENTRY_EVENT_INVALID,
        FILE_SAVED,
    }
    enum class Kind { BEGIN, MARK, END }
    data class Event(val operation: Operation, val run: Int, val parentRun: Int?, val kind: Kind,
        val stage: Stage?, val elapsedNanos: Long, val observedNanos: Long)
    fun interface Sink { fun emit(event: Event) }
    interface MetadataSink : Sink {
        fun emitMetadata(operation: Operation, run: Int, parentRun: Int?, observedNanos: Long,
            metadata: AssistantDiagnosticJournal.Metadata)
    }
    interface StorageSink : Sink {
        fun emitStorage(run: Int, parentRun: Int, observedNanos: Long, summary: AssistantDiagnosticJournal.Storage)
        fun storageDropped(count: Long) {}
    }

    /** Lexical thread scope; storage records are offered only after the caller's locks have retired. */
    fun <T> scoped(action: () -> T): T {
        val previous = storageScope.get()
        if (!enabled) {
            storageScope.remove()
            try { return action() } finally { storageScope.set(previous) }
        }
        val scope = StorageScope(this)
        storageScope.set(scope)
        try { return action() } finally {
            storageScope.set(previous)
            scope.records.forEach { summary ->
                try { (sink as? StorageSink)?.emitStorage(sequence.incrementAndGet(), run, now(), summary) }
                catch (_: RuntimeException) { /* Optional diagnostics. */ }
            }
            if (scope.dropped > 0) try { (sink as? StorageSink)?.storageDropped(scope.dropped) }
            catch (_: RuntimeException) { /* Optional diagnostics. */ }
        }
    }

    private class StorageScope(val timing: AssistantTiming) {
        val records = ArrayList<AssistantDiagnosticJournal.Storage>()
        var dropped = 0L
    }

    private val startedAt = if (enabled) origin ?: now() else 0L
    private val stages = if (enabled) EnumSet.noneOf(Stage::class.java) else null
    @Volatile private var finished = false
    val isFinished: Boolean get() = finished

    init { if (enabled) emit(Kind.BEGIN, null) }

    fun mark(stage: Stage) {
        if (!enabled || finished) return
        synchronized(this) { if (!finished && stages!!.add(stage)) emit(Kind.MARK, stage) }
    }

    fun finish(stage: Stage) {
        if (finished) return
        synchronized(this) {
            if (finished) return
            finished = true
            if (enabled) {
                if (stages!!.add(stage)) emit(Kind.MARK, stage)
                emit(Kind.END, stage)
            }
        }
    }

    /** Receipt of a frontend observation, including IPC delay; never a native pixel timestamp. */
    fun reportFrontendStage(stage: String): Boolean {
        if (operation != Operation.ACTIVITY) return false
        when (stage) {
            "frontend_ready" -> mark(Stage.FRONTEND_READY_ACK)
            "first_response_dom" -> finish(Stage.FIRST_RESPONSE_DOM_ACK)
            else -> return false
        }
        return true
    }

    /** Children share the root's monotonic origin and observer, but retire independently (including warm SDKs). */
    fun child(operation: Operation): AssistantTiming = AssistantTiming(operation,
        if (enabled) sequence.incrementAndGet() else 0, if (enabled) run else null, enabled, clock, sink, startedAt)

    /** A correlated operation with its own origin, on the same process-local monotonic observer. */
    fun fork(operation: Operation): AssistantTiming = AssistantTiming(operation,
        if (enabled) sequence.incrementAndGet() else 0, if (enabled) run else null, enabled, clock, sink)

    /** Typed public SDK/configuration metadata goes only to the bounded local journal, never logcat. */
    fun metadata(metadata: AssistantDiagnosticJournal.Metadata) {
        if (!enabled || finished) return
        synchronized(this) {
            if (finished) return
            try { (sink as? MetadataSink)?.emitMetadata(operation, run, parentRun, now(), metadata) }
            catch (_: RuntimeException) { /* Optional evidence cannot change application ownership. */ }
        }
    }

    private fun now(): Long = try { clock() } catch (_: RuntimeException) { 0L }
    private fun emit(kind: Kind, stage: Stage?) {
        try {
            val observed = now()
            sink.emit(Event(operation, run, parentRun, kind, stage, (observed - startedAt).coerceAtLeast(0), observed))
        }
        catch (_: RuntimeException) { /* Diagnostics must not alter resource or callback ownership. */ }
    }

    companion object {
        const val TAG = "VoxGolemAssistantTiming"
        const val ENABLED_METADATA = "dev.gitblame.voxgolem.assistant.TIMING_ENABLED"
        private val sequence = AtomicInteger()
        private val storageScope = ThreadLocal<StorageScope?>()
        fun storageEnabled(): Boolean = storageScope.get()?.timing?.enabled == true
        fun storage(summary: AssistantDiagnosticJournal.Storage) {
            storageScope.get()?.let {
                if (it.records.size < 256) it.records.add(summary)
                else it.dropped = (it.dropped + 1).coerceAtMost(1_000_000)
            }
        }

        fun begin(context: Context?, operation: Operation,
            clock: () -> Long = SystemClock::elapsedRealtimeNanos, sink: Sink = AndroidSink,
            originNanos: Long? = null): AssistantTiming {
            val enabled = context != null && (context.applicationInfo.flags and ApplicationInfo.FLAG_DEBUGGABLE != 0 ||
                context.applicationInfo.metaData?.getBoolean(ENABLED_METADATA, false) == true ||
                runCatching {
                    context.packageManager.getApplicationInfo(context.packageName, PackageManager.GET_META_DATA)
                        .metaData?.getBoolean(ENABLED_METADATA, false) == true
                }.getOrDefault(false))
            val effectiveSink = if (enabled && sink === AndroidSink) {
                val journal = AssistantDiagnosticJournal.forContext(context)
                object : MetadataSink, StorageSink {
                    override fun emit(event: Event) {
                        try { AndroidSink.emit(event) } finally { journal.offer(event) }
                    }
                    override fun emitMetadata(operation: Operation, run: Int, parentRun: Int?, observedNanos: Long,
                        metadata: AssistantDiagnosticJournal.Metadata) =
                         journal.offerMetadata(operation, run, parentRun, observedNanos, metadata)
                    override fun emitStorage(run: Int, parentRun: Int, observedNanos: Long,
                        summary: AssistantDiagnosticJournal.Storage) = journal.offerStorage(run, parentRun, observedNanos, summary)
                    override fun storageDropped(count: Long) = journal.storageDropped(count)
                }
            } else sink
            return AssistantTiming(operation, if (enabled) sequence.incrementAndGet() else 0, null, enabled, clock, effectiveSink, originNanos)
        }
    }

    private object AndroidSink : Sink {
        override fun emit(event: Event) {
            val name = "VoxGolem/assistant/${event.operation.name}"
            when (event.kind) {
                Kind.BEGIN -> if (Build.VERSION.SDK_INT >= 29) Trace.beginAsyncSection(name, event.run)
                Kind.END -> if (Build.VERSION.SDK_INT >= 29) Trace.endAsyncSection(name, event.run)
                Kind.MARK -> Log.i(TAG, "operation=${event.operation.name} run=${event.run}" +
                    (event.parentRun?.let { " parent=$it" } ?: "") +
                    " stage=${event.stage!!.name} elapsed_ms=${event.elapsedNanos / 1_000_000}" +
                    " observed_ms=${event.observedNanos / 1_000_000}")
            }
        }
    }
}
