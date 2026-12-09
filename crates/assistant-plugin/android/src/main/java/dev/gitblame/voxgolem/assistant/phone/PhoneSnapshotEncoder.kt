package dev.gitblame.voxgolem.assistant.phone

import dev.gitblame.voxgolem.assistant.runtime.AssistantState
import org.json.JSONArray
import org.json.JSONObject

/** The caller transfers ownership of the Rust display page so session request aliases can be applied in place. */
object PhoneSnapshotEncoder {
    fun encode(state: AssistantState, selectedContext: JSONObject?, preferences: JSONObject,
        clientRequestId: (String) -> String? = { null }, activeRequest: JSONObject? = null,
        providerAvailable: Boolean = false, providerReason: String = "Access credential status is unavailable",
        optionalProviders: Map<String, dev.gitblame.voxgolem.assistant.runtime.OptionalProviderReadiness> = emptyMap(),
    ): JSONObject {
        val view = JSONObject(state.viewJson)
        val turns = selectedContext?.getJSONArray("turns") ?: JSONArray()
        require(turns.length() <= 20)
        for (index in 0 until turns.length()) {
            val turn = turns.getJSONObject(index)
            val durableId = turn.getJSONObject("execution_id").getString("generation")
            clientRequestId(durableId)?.let { turn.put("request_id", it) }
        }
        val conversations = JSONArray()
        val canonical = view.getJSONArray("conversations")
        var conversationCount = 0
        var selectedConversation: JSONObject? = null
        var nextConversationOffset = 128
        for (index in 0 until canonical.length()) {
            val item = canonical.getJSONObject(index)
            if (!item.optBoolean("deleted") && !item.isNull("title")) {
                conversationCount++
                val projected = JSONObject().put("id", wireId(item.getJSONObject("id"))).put("title", item.getString("title"))
                if (state.conversation?.let { wireId(JSONObject(it)) } == projected.getString("id")) selectedConversation = projected
                if (conversations.length() < 128) conversations.put(projected)
            }
        }
        selectedConversation?.let { selected ->
            if (!(0 until conversations.length()).any { conversations.getJSONObject(it).getString("id") == selected.getString("id") }) {
                conversations.put(127, selected)
                nextConversationOffset = 127
            }
        }
        val totalConversations = view.optInt("conversation_count", conversationCount).coerceAtLeast(conversationCount)
        val conversationOffset = if (view.has("conversation_offset")) {
            view.getInt("conversation_offset")
        } else if (totalConversations > conversations.length()) {
            nextConversationOffset
        } else {
            totalConversations
        }
        val totalBranches = view.optInt("branch_count", state.branchChoices.size).coerceAtLeast(state.branchChoices.size)
        val branchOffset = if (view.has("branch_offset") && state.branchChoices.isNotEmpty()) {
            view.getInt("branch_offset")
        } else {
            state.branchChoices.size.coerceAtMost(128)
        }
        val capabilities = JSONArray()
        for ((id, reason) in mapOf(
            "custom_provider" to providerReason, "opencode" to "OpenCode is unavailable on Android",
            "local_fast" to "Local models are unavailable on Android", "local_quality" to "Local models are unavailable on Android",
            "qwen_prediction" to "Prediction is unavailable on Android", "wake_word" to "Wake word is unavailable on Android",
            "vad" to "Voice activity detection is unavailable on Android", "parakeet" to "Desktop transcription is unavailable on Android",
            "tts" to "Text to speech is unavailable on Android", "deep" to "Deep execution is disabled on Android", "review" to "Review execution is disabled on Android",
        )) {
            val available = id == "custom_provider" && providerAvailable
            capabilities.put(JSONObject().put("id", id).put("state", if (available) "available" else "unavailable")
                .put("reason", if (available) "ready" else reason).put("actual_provider", if (available) "custom_openai" else JSONObject.NULL))
        }
        val options = JSONArray()
        for ((id, label) in dev.gitblame.voxgolem.assistant.runtime.AssistantModels.optionalLabels) {
            val readiness = optionalProviders[id]
            val policyAllowed = id == dev.gitblame.voxgolem.assistant.runtime.GeminiNanoProvider.MODEL_NAME || state.webEnabled
            val available = readiness?.available == true && policyAllowed
            options.put(JSONObject().put("id", id).put("label", label).put("available", available)
                .put("unavailable_reason", if (available) JSONObject.NULL else if (!policyAllowed) "Agy cannot enforce disabled web tools" else readiness?.reason ?: "Provider readiness is not published"))
        }
        for ((id, label) in dev.gitblame.voxgolem.assistant.runtime.AssistantModels.customLabels) {
            options.put(JSONObject().put("id", id).put("label", label).put("available", providerAvailable)
                .put("unavailable_reason", if (providerAvailable) JSONObject.NULL else providerReason))
        }
        val active = activeRequest ?: if (state.busy) JSONObject()
            .put("request_id", requireNotNull(state.clientRequestToken)).put("prompt", state.draft)
            .put("execution_id", JSONObject().put("session_id", wireId(JSONObject(requireNotNull(state.conversation))))
                .put("generation", requireNotNull(state.providerRequestId))) else null
        return JSONObject().put("session_id", state.conversation?.let { wireId(JSONObject(it)) } ?: "0")
            .put("runtime_phase", if (state.busy) "executing" else "sleeping")
            .put("transcript", turns).put("active_request", active ?: JSONObject.NULL)
            .put("unsaved_result", JSONObject.NULL)
            .put("capabilities", capabilities).put("model_options", options).put("preferences", preferences)
            .put("assistant", JSONObject().put("revision", view.getString("revision")).put("conversations", conversations)
                .put("conversation_count", totalConversations)
                .put("conversation_offset", conversationOffset)
                .put("selected_head", state.selectedHead?.let { wireId(JSONObject(it)) } ?: JSONObject.NULL)
                .put("branch_choices", JSONArray(state.branchChoices.take(128).map { wireId(JSONObject(it)) }))
                .put("branch_count", totalBranches).put("branch_offset", branchOffset)
                .put("draft", state.draft).put("interrupted", state.interrupted).put("error", state.error ?: JSONObject.NULL))
    }

    fun wireId(id: JSONObject): String = "${id.getString("replica")}:${id.getString("sequence")}"
}
