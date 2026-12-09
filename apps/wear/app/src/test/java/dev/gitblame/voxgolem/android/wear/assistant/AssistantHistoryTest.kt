package dev.gitblame.voxgolem.android.wear.assistant

import android.os.Looper
import android.view.ViewGroup
import androidx.activity.ComponentActivity
import androidx.activity.compose.setContent
import androidx.compose.foundation.layout.Column
import androidx.compose.ui.platform.ViewRootForTest
import androidx.compose.ui.semantics.SemanticsActions
import androidx.compose.ui.semantics.SemanticsNode
import androidx.compose.ui.semantics.SemanticsProperties
import androidx.compose.ui.semantics.getOrNull
import androidx.core.view.descendants
import dev.gitblame.voxgolem.assistant.runtime.AssistantState
import org.json.JSONArray
import org.json.JSONObject
import org.junit.Assert.*
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.Robolectric
import org.robolectric.Shadows.shadowOf
import org.robolectric.RobolectricTestRunner
import java.time.Duration
import org.robolectric.annotation.Config

@RunWith(RobolectricTestRunner::class)
@Config(sdk = [35])
class AssistantHistoryTest {
    private val conversation = id("synthetic-chat", "1")
    private val head = id("synthetic-turn", "30")
    private val state = AssistantState(conversation = conversation, selectedHead = head,
        viewJson = "{\"revision\":\"8\",\"conversations\":[],\"records\":[]}")
    private class FakeHistory {
        val calls = mutableListOf<Pair<String?, (String?, AssistantState) -> Unit>>()
        fun request(before: String?, settled: (String?, AssistantState) -> Unit) { calls += before to settled }
    }

    @Test fun completedHistoryProjectsExistingRequestIdentityWithoutChangingTurnIdentity() {
        val fake = FakeHistory()
        val history = AssistantHistory(fake::request) {}
        history.select(state)
        val raw = JSONObject(page(state, listOf("30"), null))
        val turnJson = raw.getJSONArray("turns").getJSONObject(0)
        turnJson.put("request_id", "synthetic-client-alias")
        turnJson.getJSONObject("execution_id").put("generation", "synthetic-request:7")
        val original = raw.toString()
        fake.calls[0].second(original, state)
        val turn = history.snapshot.turns.single()
        assertNull(history.snapshot.error)
        assertEquals(assistantIdKey(head), turn.id)
        assertEquals("synthetic-request:7", turn.requestKey)
        assertEquals("Synthetic question 30", turn.prompt)
        assertEquals("Synthetic answer 30", turn.answer)
    }

    @Test fun distinctNativeTurnIdsWithTheSameRequestRemainSeparateAndInNativeOrder() {
        val fake = FakeHistory()
        val history = AssistantHistory(fake::request) {}
        history.select(state)
        val raw = JSONObject(page(state, listOf("29", "30"), null))
        val turns = raw.getJSONArray("turns")
        for (index in 0 until turns.length()) turns.getJSONObject(index).getJSONObject("execution_id")
            .put("generation", "synthetic-import-request:7")
        fake.calls[0].second(raw.toString(), state)
        assertNull(history.snapshot.error)
        assertEquals(listOf("29", "30"), history.snapshot.turns.map { it.id.substringAfter(':') })
        assertEquals(listOf("synthetic-import-request:7", "synthetic-import-request:7"), history.snapshot.turns.map { it.requestKey })
        assertEquals(4, AssistantTurnItemKeys(history.snapshot.turns).rowKeys.size)
    }

    @Test fun answerTextHidesOnlyKnownSourceUrls() {
        val url = "https://example.test/spec"
        val sources = listOf(AssistantSource("Synthetic Spec", url))
        assertEquals("Read the guide.", watchAnswerText("Read [the guide]($url).", sources))
        assertEquals("Synthetic answer.", watchAnswerText("Synthetic answer.\n\nSources:\n- $url", sources))
        assertEquals("Synthetic answer.", watchAnswerText("Synthetic answer.\nSource: <$url>", sources))
        assertEquals("Keep $url/detail", watchAnswerText("Keep $url/detail", sources))
        assertEquals("Keep $url", watchAnswerText("Keep $url", emptyList()))
    }

    @OptIn(androidx.compose.ui.InternalComposeUiApi::class)
    @Test fun onlySourcedRepliesShowANoninteractivePhoneHint() {
        val turns = JSONArray(requireNotNull(javaClass.getResource("/citations.json")).readText())
        val replica = "11111111-1111-4111-8111-111111111111"
        val selected = state.copy(conversation = id(replica, "1"), selectedHead = id(replica, "7"))
        val raw = JSONObject(page(selected, emptyList(), null)).put("turns", turns)
        val history = AssistantHistory({ _, settled -> settled(raw.toString(), selected) }) {}
        history.select(selected)
        assertNull(history.snapshot.error)
        val (sourced, refusal, plain) = history.snapshot.turns
        assertEquals(listOf(
            AssistantSource("Synthetic Spec", "https://example.test/spec"),
            AssistantSource("Synthetic Guide", "https://example.test/guide"),
        ), sourced.sources)
        assertTrue(refusal.refusal)
        assertEquals("Synthetic refusal.", refusal.answer)
        assertTrue(refusal.sources.isEmpty())
        assertFalse(plain.refusal)
        assertTrue(plain.sources.isEmpty())
        val controller = Robolectric.buildActivity(ComponentActivity::class.java).setup()
        try {
            val activity = controller.get()
            activity.setContent {
                AssistantTheme {
                    Column { history.snapshot.turns.forEach { AssistantSavedReply(it, { null }, {}, {}) } }
                }
            }
            val looper = shadowOf(Looper.getMainLooper())
            fun rendered(): List<SemanticsNode> {
                looper.idleFor(Duration.ofMillis(100))
                val root = (activity.window.decorView as ViewGroup).descendants.filterIsInstance<ViewRootForTest>().single()
                root.measureAndLayoutForTest()
                fun SemanticsNode.flatten(): List<SemanticsNode> = listOf(this) + children.flatMap { it.flatten() }
                return root.semanticsOwner.rootSemanticsNode.flatten()
            }
            fun SemanticsNode.label() = config.getOrNull(SemanticsProperties.Text)?.joinToString { it.text }
            val nodes = rendered()
            val labels = nodes.mapNotNull { it.label() }
            assertTrue(labels.containsAll(listOf(sourced.answer, refusal.answer, plain.answer)))
            val hint = nodes.single { it.label() == "Sources on phone" }
            assertNull(hint.config.getOrNull(SemanticsActions.OnClick))
            assertTrue(sourced.sources.none { it.title in labels || it.url in labels })
        } finally {
            controller.pause().stop().destroy()
        }
    }

    @Test fun requestProjectionDoesNotChangeOverlapMergeEligibilityOrNativeOrder() {
        val fake = FakeHistory()
        val history = AssistantHistory(fake::request) {}
        history.select(state)
        val raw = JSONObject(page(state, listOf("30"), "synthetic-older"))
        raw.getJSONArray("turns").getJSONObject(0).getJSONObject("execution_id")
            .put("generation", "synthetic-request:7")
        fake.calls[0].second(raw.toString(), state)
        history.older()
        fake.calls[1].second(page(state, listOf("29", "30"), null), state)
        assertNull(history.snapshot.error)
        assertEquals(listOf("29", "30"), history.snapshot.turns.map { it.id.substringAfter(':') })
        assertEquals("synthetic-turn:29", history.snapshot.turns.first().requestKey)
        assertEquals("synthetic-request:7", history.snapshot.turns.last().requestKey)
    }

    @Test fun nativeOrderAndOpaqueCursorArePreservedWithoutSortingOrSiblingProjection() {
        val fake = FakeHistory()
        val history = AssistantHistory(fake::request) {}
        history.select(state)
        fake.calls[0].second(page(state, listOf("9", "10", "30"), "opaque-older"), state)
        assertEquals(listOf("9", "10", "30"), history.snapshot.turns.map { it.id.substringAfter(':') })
        history.older(); history.older()
        assertEquals(2, fake.calls.size)
        assertEquals("opaque-older", fake.calls[1].first)
        fake.calls[1].second(page(state, listOf("1", "2"), null), state)
        assertEquals(listOf("1", "2", "9", "10", "30"), history.snapshot.turns.map { it.id.substringAfter(':') })
        assertNull(history.snapshot.olderBefore)
    }

    @Test fun staleConversationOrHeadCallbackCannotReplaceTheNewSelectionAndReadsNeverOverlap() {
        val fake = FakeHistory()
        val history = AssistantHistory(fake::request) {}
        history.select(state)
        val next = state.copy(conversation = id("synthetic-other-chat", "1"), selectedHead = id("synthetic-other-turn", "2"))
        history.select(next)
        assertEquals(1, fake.calls.size)
        fake.calls[0].second(page(state, listOf("30"), null), state)
        assertTrue(history.snapshot.turns.isEmpty())
        assertEquals(2, fake.calls.size)
        fake.calls[1].second(page(next, listOf("2"), null), next)
        assertEquals(1, history.snapshot.turns.size)
        assertEquals(next.conversation, history.snapshot.conversation)
    }

    @Test fun pauseRetiresCallbacksAndResumeWaitsForOutstandingReadBeforeReloading() {
        val fake = FakeHistory()
        val history = AssistantHistory(fake::request) {}
        history.select(state)
        history.suspendReads()
        history.select(state)
        assertEquals(1, fake.calls.size)
        fake.calls[0].second(page(state, listOf("30"), null), state)
        assertEquals(2, fake.calls.size)
        assertTrue(history.snapshot.turns.isEmpty())
    }

    @Test fun wrongPageHeadDuplicateRecordsAndCursorCyclesAreErrorsNotMixedHistory() {
        val fake = FakeHistory()
        val history = AssistantHistory(fake::request) {}
        history.select(state)
        fake.calls[0].second(page(state.copy(selectedHead = id("synthetic-turn", "99")), listOf("99"), null), state)
        assertNotNull(history.snapshot.error)
        assertTrue(history.snapshot.turns.isEmpty())
        history.retry()
        fake.calls[1].second(page(state, listOf("30", "30"), null), state)
        assertNotNull(history.snapshot.error)
        history.retry()
        fake.calls[2].second(page(state, listOf("30"), "opaque-cycle"), state)
        history.older()
        fake.calls[3].second(page(state, listOf("29"), "opaque-cycle"), state)
        assertNotNull(history.snapshot.error)
        assertEquals(1, history.snapshot.turns.size)
    }

    @Test fun fastForwardRetainsLoadedOlderMessagesButForkDoesNotReuseThem() {
        val fake = FakeHistory()
        val history = AssistantHistory(fake::request) {}
        history.select(state)
        fake.calls[0].second(page(state, listOf("1", "2", "30"), "opaque-first"), state)
        val advanced = state.copy(selectedHead = id("synthetic-turn", "31"))
        history.select(advanced)
        fake.calls[1].second(page(advanced, listOf("30", "31"), "opaque-new"), advanced)
        assertEquals(listOf("1", "2", "30", "31"), history.snapshot.turns.map { it.id.substringAfter(':') })
        // Rebase pagination to the new head; never send the old branch's cursor.
        assertEquals("opaque-new", history.snapshot.olderBefore)
        val fork = advanced.copy(selectedHead = id("synthetic-turn", "40"))
        history.select(fork)
        fake.calls[2].second(page(fork, listOf("2", "40"), null), fork)
        assertEquals(listOf("2", "40"), history.snapshot.turns.map { it.id.substringAfter(':') })
    }

    @Test fun unselectedAndUnresolvedBranchesNeverRequestOrDisplayFlattenedRecords() {
        val fake = FakeHistory()
        val history = AssistantHistory(fake::request) {}
        history.select(state.copy(conversation = null))
        history.select(state.copy(branchChoices = listOf(head)))
        assertTrue(fake.calls.isEmpty())
        assertTrue(history.snapshot.turns.isEmpty())
    }

    @Test fun moreThanTwentyTurnsRemainReadableAcrossOverlappingRefreshPages() {
        val fake = FakeHistory()
        val history = AssistantHistory(fake::request) {}
        history.select(state)
        fake.calls[0].second(page(state, (11..30).map(Int::toString), "synthetic-older"), state)
        history.older()
        fake.calls[1].second(page(state, (1..10).map(Int::toString), null), state)
        assertEquals(30, history.snapshot.turns.size)
        val advanced = state.copy(selectedHead = id("synthetic-turn", "31"))
        history.select(advanced)
        fake.calls[2].second(page(advanced, (12..31).map(Int::toString), "synthetic-refreshed"), advanced)
        history.older()
        fake.calls[3].second(page(advanced, (1..11).map(Int::toString), null), advanced)
        assertEquals((1..31).map(Int::toString), history.snapshot.turns.map { it.id.substringAfter(':') })
    }

    @Test fun duplicateAndRevisionStaleSettlementsCannotOverwriteAcceptedHistory() {
        val fake = FakeHistory()
        val history = AssistantHistory(fake::request) {}
        history.select(state)
        fake.calls[0].second(page(state, listOf("30"), null), state)
        fake.calls[0].second(null, state)
        assertNull(history.snapshot.error)
        assertEquals(1, history.snapshot.turns.size)
        history.retry()
        fake.calls[1].second(page(state, listOf("30"), null), state.copy(viewJson = state.viewJson.replace("\"8\"", "\"9\"")))
        assertNotNull(history.snapshot.error)
        assertEquals(1, history.snapshot.turns.size)
    }

    @Test fun retryWhileUnselectedCannotLeaveHistoryWaitingForAPageThatWillNeverBeRequested() {
        val fake = FakeHistory()
        val history = AssistantHistory(fake::request) {}
        history.select(state.copy(conversation = null, selectedHead = null))
        history.retry()
        assertFalse(history.snapshot.loading)
        assertTrue(fake.calls.isEmpty())
        history.select(state)
        assertEquals(1, fake.calls.size)
    }

    @Test fun configurationRestorationKeepsLoadedPagesButRevalidatesTheNativeSelectionAndCursor() {
        val fake = FakeHistory()
        val initial = AssistantHistoryState(conversation, head,
            (1..30).map { AssistantTurn("synthetic-turn:$it", "Synthetic question $it", "Synthetic answer $it", false) },
            "synthetic-retired-cursor")
        val history = AssistantHistory(fake::request, initial) {}
        history.select(state)
        assertEquals(30, history.snapshot.turns.size)
        history.older()
        assertEquals(1, fake.calls.size)
        assertNull(fake.calls[0].first)
        fake.calls[0].second(page(state, (11..30).map(Int::toString), "synthetic-fresh-cursor"), state)
        assertEquals(30, history.snapshot.turns.size)
        assertEquals("synthetic-fresh-cursor", history.snapshot.olderBefore)
        val other = AssistantHistory(fake::request, initial) {}
        other.select(state.copy(conversation = id("synthetic-other-chat", "1")))
        assertTrue(other.snapshot.turns.isEmpty())
    }

    private fun page(selected: AssistantState, sequences: List<String>, before: String?): String = JSONObject()
        .put("revision", "8").put("conversation", JSONObject(selected.conversation!!))
        .put("head", selected.selectedHead?.let(::JSONObject) ?: JSONObject.NULL)
        .put("older_before", before ?: JSONObject.NULL)
        .put("turns", JSONArray(sequences.map { sequence ->
            projectedTestTurn(selected.conversation!!, id("synthetic-turn", sequence),
                "Synthetic question $sequence", "Synthetic answer $sequence")
        }))
        .toString()

    private fun id(replica: String, sequence: String) = JSONObject().put("replica", replica).put("sequence", sequence).toString()
}


internal fun projectedTestTurn(conversation: String, id: String, prompt: String, answer: String): JSONObject {
    val wireId = assistantIdKey(id)
    fun message(role: String, text: String) = JSONObject().put("id", wireId).put("role", role)
        .put("content", JSONObject().put("kind", "text").put("text", text))
    return JSONObject().put("request_id", wireId).put("execution_id", JSONObject()
        .put("session_id", assistantIdKey(conversation)).put("generation", wireId))
        .put("user", message("user", prompt)).put("answer", message("assistant", answer))
        .put("sources", JSONArray()).put("final_stage", "instant")
}
