package dev.gitblame.voxgolem.assistant.runtime

import android.content.pm.ApplicationInfo
import dev.gitblame.voxgolem.assistant.AssistantTiming
import dev.gitblame.voxgolem.assistant.AssistantTiming.Kind
import dev.gitblame.voxgolem.assistant.AssistantTiming.Operation
import dev.gitblame.voxgolem.assistant.AssistantTiming.Stage
import org.junit.Assert.assertEquals
import org.junit.Assert.assertTrue
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.RobolectricTestRunner
import org.robolectric.RuntimeEnvironment
import org.robolectric.annotation.Config

@RunWith(RobolectricTestRunner::class)
@Config(sdk = [35], manifest = Config.NONE)
class AssistantFileTimingTest {
    @Test fun relatesVerifiedSaveToSubmissionAndSeparatesFailedAttempts() {
        val context = RuntimeEnvironment.getApplication()
        context.applicationInfo.flags = context.applicationInfo.flags or ApplicationInfo.FLAG_DEBUGGABLE
        var now = 0L
        val events = mutableListOf<AssistantTiming.Event>()
        val timing = AssistantTiming.begin(context, Operation.GENERATION, { now }, AssistantTiming.Sink { events += it })
        val worker = AssistantRequestWorker({ it.run() }, object : ProviderNativeCalls {
            override fun respond(requestId: String, authPath: String, requestJson: String, callback: ProviderDeltaCallback): String {
                fun observe(time: Long, status: String) {
                    now = time
                    callback.onStatus(status)
                }
                observe(10, "Reading file")
                observe(12, "File read")
                observe(30, "Editing file")
                observe(34, "File operation failed")
                observe(60, "Editing file")
                observe(65, "File saved")
                now = 90
                return """{"status":"complete"}"""
            }

            override fun cancel(requestId: String) {}
        })
        assertTrue(worker.submit("synthetic-file-timing", "/synthetic/auth", "{}", object : AssistantRequestListener {
            override fun onDelta(requestId: String, text: String) = error("Unexpected delta")
            override fun onOutcome(requestId: String, outcomeJson: String) { timing.finish(Stage.SETTLED) }
        }, timing))
        val attempts = events.filter { it.kind == Kind.END && it.parentRun == timing.run }
        assertEquals(
            listOf(
                Triple(Operation.FILE_READ, Stage.SETTLED, 2L),
                Triple(Operation.FILE_EDIT, Stage.FAILED, 4L),
                Triple(Operation.FILE_EDIT, Stage.SETTLED, 5L),
            ),
            attempts.map { Triple(it.operation, it.stage, it.elapsedNanos) },
        )
        val saved = events.single { it.operation == Operation.GENERATION && it.stage == Stage.FILE_SAVED }
        assertEquals(65L, saved.elapsedNanos)
    }
}
