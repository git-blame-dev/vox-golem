package dev.gitblame.voxgolem.assistant.phone

import android.app.Activity
import android.app.KeyguardManager
import android.content.Context
import android.Manifest
import android.content.Intent
import android.net.Uri
import android.content.pm.PackageManager
import android.os.Handler
import android.os.Looper
import android.os.PowerManager
import androidx.activity.result.ActivityResult
import android.webkit.WebView
import androidx.lifecycle.DefaultLifecycleObserver
import androidx.lifecycle.Lifecycle
import androidx.lifecycle.LifecycleOwner
import app.tauri.annotation.ActivityCallback
import app.tauri.annotation.Command
import app.tauri.annotation.Permission
import app.tauri.annotation.PermissionCallback
import app.tauri.annotation.InvokeArg
import app.tauri.annotation.TauriPlugin
import app.tauri.plugin.Channel
import app.tauri.plugin.Invoke
import app.tauri.plugin.JSObject
import app.tauri.plugin.Plugin
import org.json.JSONObject
import java.util.concurrent.atomic.AtomicBoolean
import java.util.concurrent.atomic.AtomicLong
import java.lang.ref.WeakReference
import dev.gitblame.voxgolem.assistant.runtime.AssistantFiles
import dev.gitblame.voxgolem.assistant.runtime.AssistantRuntime
import dev.gitblame.voxgolem.assistant.runtime.ChatGptAuth
import dev.gitblame.voxgolem.assistant.AssistantDraftBudget
import dev.gitblame.voxgolem.assistant.AssistantTiming.Stage

@InvokeArg
class SubmitArgs {
    lateinit var requestId: String
    lateinit var prompt: String
    lateinit var updates: Channel
}

@InvokeArg
class VoiceArgs {
    lateinit var sessionId: String
    var loopMode: Boolean = false
    var draft: String = ""
    var completionPolicy: String = "manual"
    var launchToken: String? = null
    lateinit var updates: Channel
}

private val localFileSettingsWorker by lazy {
    java.util.concurrent.Executors.newSingleThreadExecutor { Thread(it, "assistant-file-settings") }
}

@TauriPlugin(permissions = [Permission(alias = "assistantMic", strings = [Manifest.permission.RECORD_AUDIO])])
class AssistantPlugin(private val activity: Activity) : Plugin(activity) {
    internal constructor(activity: Activity, speech: PhoneSpeechSession) : this(activity) { suppliedSpeech = speech }
    internal constructor(activity: Activity, binding: PhoneActivityBinding) : this(activity) { suppliedBinding = binding }
    private val lock = Any()
    private val fileSettingsWorker get() = localFileSettingsWorker
    private var request: String? = null
    private var suppliedBinding: PhoneActivityBinding? = null
    private val activityBinding by lazy { suppliedBinding ?: PhoneActivityBindings.get(activity) }
    private val backend by lazy { activityBinding?.backend ?: AssistantPhoneBindings.get(activity) }
    private var suppliedSpeech: PhoneSpeechSession? = null
    private val speechOwner = lazy { activityBinding?.speech ?: suppliedSpeech ?: PhoneSpeechSession(activity.applicationContext, backend) }
    private val speech get() = speechOwner.value
    private val main = Handler(Looper.getMainLooper())
    private val uiThemePublication = (activity as? PhoneUiThemeOwner)?.let(::PhoneUiThemePublication)
    private val visible = AtomicBoolean(false)
    private val inputEpoch = AtomicLong()
    private var webViewReference: WeakReference<WebView>? = null
    private data class PendingVoice(val epoch: Long, val args: VoiceArgs, val invoke: Invoke, val owner: SpeechAdmissionSnapshot)
    private var pendingVoice: PendingVoice? = null
    private var promptWakeLock: PowerManager.WakeLock? = null
    private val promptProtection by lazy { PromptWakeProtection(::acquirePromptWakeLock, ::releasePromptWakeLock) }

    private fun isScreenOffOrLocked(): Boolean {
        val pm = activity.getSystemService(Context.POWER_SERVICE) as? PowerManager
        val km = activity.getSystemService(Context.KEYGUARD_SERVICE) as? KeyguardManager
        val screenOff = pm?.isInteractive == false
        val locked = km?.isKeyguardLocked == true
        return screenOff || locked
    }

    private fun acquirePromptWakeLock(timeoutMs: Long) {
        try {
            if (promptWakeLock == null) {
                val pm = activity.getSystemService(Context.POWER_SERVICE) as? PowerManager
                promptWakeLock = pm?.newWakeLock(PowerManager.PARTIAL_WAKE_LOCK, "VoxGolem:PromptExecution")
                promptWakeLock?.setReferenceCounted(false)
            }
            promptWakeLock?.acquire(timeoutMs)
        } catch (_: RuntimeException) {}
    }

    private fun releasePromptWakeLock() {
        try {
            promptWakeLock?.takeIf { it.isHeld }?.release()
        } catch (_: RuntimeException) {}
    }

    override fun load(webView: WebView) {
        val startupTiming = (activity as? PhoneStartupTimingOwner)?.startupTiming?.trace
        startupTiming?.mark(Stage.PLUGIN_LOAD_STARTED)
        if (activityBinding?.backend?.isIngressRetired() == true) {
            webViewReference = WeakReference(webView)
            startupTiming?.mark(Stage.PLUGIN_LOAD_COMPLETED)
            return
        }
        AssistantRuntime.configureCaptureResourceAdmission(true)
        if (activityBinding == null) {
            NewVoiceShortcutLauncher.retirePinnedShortcut(activity)
            AssistantRuntime.get(activity, startupTiming, preparePhoneContext = true)
        }
        webViewReference = WeakReference(webView)
        (activity as? LifecycleOwner)?.lifecycle?.addObserver(object : DefaultLifecycleObserver {
            override fun onResume(owner: LifecycleOwner) = setForeground(true)
            override fun onPause(owner: LifecycleOwner) {
                setForeground(false, isScreenOffOrLocked())
            }
            override fun onStop(owner: LifecycleOwner) {
                setForeground(false, isScreenOffOrLocked())
            }
            override fun onDestroy(owner: LifecycleOwner) {
                try { setForeground(false); speech.close() }
                finally { promptProtection.close() }
                // Worker-retired settlement releases request protection, not Activity destruction.
            }
        })
        setForeground((activity as? LifecycleOwner)?.lifecycle?.currentState?.isAtLeast(Lifecycle.State.RESUMED) == true)
        startupTiming?.mark(Stage.PLUGIN_LOAD_COMPLETED)
    }

    override fun onNewIntent(intent: Intent) {
        if (activityBinding != null) return
        val token = intent.getStringExtra(NewVoiceShortcutLauncher.TOKEN_EXTRA)
        if (intent.action == NewVoiceShortcutLauncher.MAIN_ACTION && intent.data == null &&
            intent.flags and Intent.FLAG_ACTIVITY_LAUNCHED_FROM_HISTORY == 0 &&
            token != null && ShortcutActionGate.valid(token)) notifyShortcut(token)
    }
    private fun notifyShortcut(token: String? = null) { main.post {
        val webView = webViewReference?.get() ?: return@post
        if (visible.get() && NewVoiceShortcutLauncher.actions.notifyPending(token)) {
            webView.evaluateJavascript("window.dispatchEvent(new Event('${NewVoiceShortcutLauncher.NOTIFICATION_EVENT}'))", null)
        }
    } }

    private fun setForeground(visible: Boolean, llmEligible: Boolean = visible) {
        if (activityBinding?.backend?.isIngressRetired() == true) return
        val wasVisible = this.visible.get()
        this.visible.set(visible)
        if (!visible) { inputEpoch.incrementAndGet(); pendingVoice = null }
        if (activityBinding == null && !visible && wasVisible) {
            if (NewVoiceShortcutLauncher.actions.hasAction()) reportVoiceEntryStage(activity, Stage.ENTRY_BACKGROUND_RETIRED)
            NewVoiceShortcutLauncher.cancelEntries()
        }
        try { backend.foreground(llmEligible) } catch (_: AssistantPhoneFailure) { /* Commands report the unavailable binding. */ }
        speech.foreground(visible, retainGeneration = llmEligible)
        if (activityBinding == null && visible && NewVoiceShortcutLauncher.actions.hasPending()) notifyShortcut()
    }

    private fun execute(invoke: Invoke, name: String = invoke.command) {
        try { backend.command(name, JSONObject(invoke.getRawArgs())) { result -> reply(invoke, result) } }
        catch (error: RuntimeException) { reply(invoke, Result.failure(error)) }
    }

    private fun rejectRetiredVoice(invoke: Invoke): Boolean {
        if (activityBinding?.backend?.isIngressRetired() != true) return false
        reject(invoke, "unavailable", "This isolated phone operation has retired")
        return true
    }

    private fun publishUiTheme(result: Result<Any?>, preferences: Boolean) {
        if (uiThemePublication == null) return
        val theme = PhoneUiThemePublication.readTheme(result, preferences) ?: return
        activity.runOnUiThread {
            if (!activity.isFinishing && !activity.isDestroyed) {
                uiThemePublication.publish(theme, preferences)
            }
        }
    }

    private val localFiles by lazy { AssistantFiles(activity.applicationContext) }

    private fun fileSettingsValue() = JSObject()
        .put("selected", localFiles.selected())
        .put("agentsFound", localFiles.agentsFound())
        .put("recoveryPending", localFiles.recoveryPending())

    @Command fun local_file_settings(invoke: Invoke) {
        val args = JSONObject(invoke.getRawArgs())
        if (args.optBoolean("exportRecovery")) {
            val intent = Intent(Intent.ACTION_CREATE_DOCUMENT).setType("text/plain")
                .addCategory(Intent.CATEGORY_OPENABLE)
                .putExtra(Intent.EXTRA_TITLE, "VoxGolem recovered text.txt")
            activity.runOnUiThread { startActivityForResult(invoke, intent, "fileRecoveryResult") }
            return
        }
        fileSettingsWorker.execute {
            try {
                if (args.optBoolean("clear")) localFiles.clear()
                invoke.resolve(fileSettingsValue())
            } catch (_: Exception) {
                invoke.reject("Could not update local file access.")
            }
        }
    }

    @ActivityCallback
    private fun fileRecoveryResult(invoke: Invoke, result: ActivityResult) {
        fileSettingsWorker.execute {
            try {
                val uri = result.data?.data
                if (result.resultCode == Activity.RESULT_OK && uri != null) localFiles.exportRecovery(uri)
                invoke.resolve(fileSettingsValue())
            } catch (_: Exception) {
                invoke.reject("Could not export the original file.")
            }
        }
    }

    @Command fun pick_local_folder(invoke: Invoke) {
        val intent = Intent(Intent.ACTION_OPEN_DOCUMENT_TREE).addFlags(
            Intent.FLAG_GRANT_READ_URI_PERMISSION or Intent.FLAG_GRANT_WRITE_URI_PERMISSION or
                Intent.FLAG_GRANT_PERSISTABLE_URI_PERMISSION,
        )
        activity.runOnUiThread { startActivityForResult(invoke, intent, "localFolderResult") }
    }

    @ActivityCallback
    private fun localFolderResult(invoke: Invoke, result: ActivityResult) {
        val data = result.data
        val uri = data?.data
        if (result.resultCode != Activity.RESULT_OK || uri == null) {
            fileSettingsWorker.execute { invoke.resolve(fileSettingsValue()) }
            return
        }
        fileSettingsWorker.execute {
            try {
                localFiles.select(uri, data.flags)
                invoke.resolve(fileSettingsValue())
            } catch (_: Exception) {
                invoke.reject("Choose a local folder with read and write access.")
            }
        }
    }

    @Command fun get_app_snapshot(invoke: Invoke) {
        val timing = (activity as? PhoneStartupTimingOwner)?.startupTiming?.trace
        timing?.mark(Stage.INITIAL_SNAPSHOT_REQUESTED)
        try { backend.command(invoke.command, JSONObject(invoke.getRawArgs())) { result ->
            if (result.isSuccess) {
                timing?.mark(Stage.INITIAL_SNAPSHOT_REPLIED)
                publishUiTheme(result, preferences = false)
            }
            reply(invoke, result)
        } } catch (error: RuntimeException) { reply(invoke, Result.failure(error)) }
    }
    @Command fun report_startup_stage(invoke: Invoke) {
        val stage = invoke.getArgs().optString("stage")
        val entryStage = voiceEntryFrontendStage(stage)
        if (entryStage != null) {
            reportVoiceEntryStage(activity, entryStage)
            invoke.resolve(); return
        }
        if (stage !in setOf("frontend_ready", "first_response_dom")) {
            reject(invoke, "invalid_input", "Unknown startup timing stage"); return
        }
        (activity as? PhoneStartupTimingOwner)?.startupTiming?.trace?.reportFrontendStage(stage)
        invoke.resolve()
    }
    @Command fun new_conversation(invoke: Invoke) {
        if (rejectRetiredVoice(invoke)) return
        if (pendingVoice != null || speech.active() && speech.status().optString("mode") != "shortcut") reject(invoke, "busy", "Stop voice before changing conversations") else execute(invoke)
    }
    @Command fun set_preferences(invoke: Invoke) {
        try { backend.command(invoke.command, JSONObject(invoke.getRawArgs())) { result ->
            publishUiTheme(result, preferences = true)
            reply(invoke, result)
        } } catch (error: RuntimeException) { reply(invoke, Result.failure(error)) }
    }
    @Command fun select_conversation(invoke: Invoke) {
        if (rejectRetiredVoice(invoke)) return
        if (speech.active() || pendingVoice != null) reject(invoke, "busy", "Stop voice before changing conversations") else execute(invoke)
    }
    @Command fun select_conversation_head(invoke: Invoke) {
        if (rejectRetiredVoice(invoke)) return
        if (speech.active() || pendingVoice != null) reject(invoke, "busy", "Stop voice before changing continuation") else execute(invoke)
    }
    @Command fun save_assistant_draft(invoke: Invoke) = execute(invoke)
    @Command fun list_assistant_conversations(invoke: Invoke) = execute(invoke)
    @Command fun list_assistant_heads(invoke: Invoke) = execute(invoke)
    @Command fun assistant_pairing_status(invoke: Invoke) = execute(invoke)

    @Command fun chatgpt_auth(invoke: Invoke) {
        if (activityBinding != null) { reject(invoke, "unavailable", "Command is unavailable in the isolated trial"); return }
        val action = invoke.getArgs().optString("action")
        if (action !in setOf("start", "status", "cancel", "sign_out")) {
            reject(invoke, "invalid_input", "Unknown authentication action"); return
        }
        ChatGptAuth.command(activity.applicationContext, action) { status ->
            main.post { invoke.resolve(JSObject(status.toString())) }
        }
    }

    @Command fun open_chatgpt_sign_in(invoke: Invoke) {
        if (activityBinding != null) { reject(invoke, "unavailable", "Command is unavailable in the isolated trial"); return }
        main.post {
            try {
                activity.startActivity(Intent(Intent.ACTION_VIEW, Uri.parse(ChatGptAuth.VERIFICATION_URL)))
                invoke.resolve()
            } catch (_: RuntimeException) { reject(invoke, "unavailable", "Unable to open the sign-in browser") }
        }
    }

    @Command fun assistant_voice_status(invoke: Invoke) {
        if (!rejectRetiredVoice(invoke)) invoke.resolve(JSObject(speech.status().toString()))
    }
    @Command fun open_speech_services_store(invoke: Invoke) {
        if (activityBinding != null) { reject(invoke, "unavailable", "Command is unavailable in the isolated trial"); return }
        val opened = dev.gitblame.voxgolem.assistant.speech.SpeechServiceRequirement.openPlayStore(activity)
        if (opened) invoke.resolve()
        else reject(invoke, "unavailable", "Unable to open Play Store or browser")
    }
    @Command fun consume_new_voice_shortcut(invoke: Invoke) {
        if (activityBinding != null) { invoke.resolve(JSObject().put("token", JSONObject.NULL).put("error", JSONObject.NULL)); return }
        if (!visible.get()) { reportVoiceEntryStage(activity, Stage.ENTRY_FOREGROUND_REJECTED); invoke.resolve(JSObject().put("token", JSONObject.NULL).put("error", JSONObject.NULL)); return }
        val token = NewVoiceShortcutLauncher.actions.consume()
        val mode = token?.let(NewVoiceShortcutLauncher.actions::mode) ?: VoiceEntryMode.ASK
        val busy = token != null && (backend.busy() || speech.active() || pendingVoice != null)
        if (busy) NewVoiceShortcutLauncher.actions.release(token!!)
        reportVoiceEntryStage(activity, if (busy) Stage.ENTRY_BUSY else if (token == null) Stage.ENTRY_EMPTY else Stage.ENTRY_CLAIMED)
        invoke.resolve(JSObject().put("token", if (busy) JSONObject.NULL else token ?: JSONObject.NULL).put("mode", mode.wireValue).put("error", if (busy) "Voice chat is busy; existing work was not cancelled" else JSONObject.NULL))
    }
    @Command fun release_new_voice_shortcut(invoke: Invoke) {
        if (activityBinding != null) { invoke.resolve(); return }
        val token = invoke.getArgs().optString("token")
        if (ShortcutActionGate.valid(token)) {
            if (NewVoiceShortcutLauncher.actions.active(token)) reportVoiceEntryStage(activity, Stage.ENTRY_RELEASED)
            NewVoiceShortcutLauncher.actions.release(token)
        }
        invoke.resolve()
    }
    @Command fun prepare_new_voice_shortcut(invoke: Invoke) {
        if (rejectRetiredVoice(invoke)) return
        try { speech.shortcutPrepared(invoke.getArgs().getString("sessionId")); invoke.resolve() } catch (error: RuntimeException) { reply(invoke, Result.failure(error)) }
    }
    @Command fun stop_send_new_voice_shortcut(invoke: Invoke) {
        if (rejectRetiredVoice(invoke)) return
        try { speech.stopAndSendShortcut(); invoke.resolve() } catch (error: RuntimeException) { reply(invoke, Result.failure(error)) }
    }
    @Command fun start_assistant_voice(invoke: Invoke) {
        if (rejectRetiredVoice(invoke)) return
        reportVoiceEntryStage(activity, Stage.ENTRY_START_REQUESTED)
        try {
            val args = invoke.parseArgs(VoiceArgs::class.java)
            require(args.sessionId.isNotBlank() && args.sessionId.toByteArray(Charsets.UTF_8).size <= 128 && AssistantDraftBudget.accepts(args.draft))
            require(args.completionPolicy in setOf("manual", "stop_send_new", "single_turn", "repeat_after_reply"))
            activityBinding?.admitVoice(args.completionPolicy, args.draft, args.loopMode, args.launchToken)
            if (args.completionPolicy == "stop_send_new" && (args.loopMode || args.launchToken == null || !NewVoiceShortcutLauncher.actions.active(args.launchToken!!))) {
                reportVoiceEntryStage(activity, Stage.ENTRY_POLICY_REJECTED)
                reject(invoke, "invalid_input", "A deliberate voice shortcut launch is required"); return
            }
            if (args.launchToken != null && !NewVoiceShortcutLauncher.actions.permits(args.launchToken!!, args.loopMode, args.completionPolicy)) {
                reportVoiceEntryStage(activity, Stage.ENTRY_POLICY_REJECTED)
                reject(invoke, "invalid_input", "A deliberate voice shortcut launch is required"); return
            }
            if (!visible.get()) { reportVoiceEntryStage(activity, Stage.ENTRY_FOREGROUND_REJECTED); reject(invoke, "unavailable", "Voice input requires the visible app"); return }
            if (pendingVoice != null) { reportVoiceEntryStage(activity, Stage.ENTRY_BUSY); reject(invoke, "busy", "Microphone permission admission is already pending"); return }
            if (backend.busy() || speech.active()) { reportVoiceEntryStage(activity, Stage.ENTRY_BUSY); reject(invoke, "busy", "Voice chat is busy; existing work was not cancelled"); return }
            if (!speech.status().getBoolean("available")) { reportVoiceEntryStage(activity, Stage.ENTRY_INPUT_UNAVAILABLE); reject(invoke, "unavailable", "Native dictation is unavailable under the configured speech policy"); return }
            val epoch = inputEpoch.incrementAndGet()
            pendingVoice = PendingVoice(epoch, args, invoke, backend.speechAdmissionSnapshot())
            if (activity.checkSelfPermission(Manifest.permission.RECORD_AUDIO) != PackageManager.PERMISSION_GRANTED) {
                reportVoiceEntryStage(activity, Stage.ENTRY_PERMISSION_REQUESTED)
                requestPermissionForAlias("assistantMic", invoke, "assistantMicGranted")
            } else startVoice(invoke)
        } catch (error: RuntimeException) { reportVoiceEntryStage(activity, Stage.ENTRY_NATIVE_REJECTED); reply(invoke, Result.failure(error)) }
    }
    @PermissionCallback private fun assistantMicGranted(invoke: Invoke) = startVoice(invoke)
    private fun startVoice(invoke: Invoke) {
        val pending = pendingVoice
        if (pending != null && pending.invoke !== invoke) {
            reportVoiceEntryStage(activity, Stage.ENTRY_CONTEXT_REJECTED)
            reject(invoke, "unavailable", "Microphone permission admission was cancelled"); return
        }
        pendingVoice = null
        if (pending == null || pending.epoch != inputEpoch.get() || !visible.get() || activity.checkSelfPermission(Manifest.permission.RECORD_AUDIO) != PackageManager.PERMISSION_GRANTED ||
            backend.speechAdmissionSnapshot() != pending.owner ||
            (pending.args.launchToken != null && pending.args.launchToken?.let(NewVoiceShortcutLauncher.actions::active) != true)) {
            reportVoiceEntryStage(activity, when {
                !visible.get() -> Stage.ENTRY_FOREGROUND_REJECTED
                activity.checkSelfPermission(Manifest.permission.RECORD_AUDIO) != PackageManager.PERMISSION_GRANTED -> Stage.ENTRY_PERMISSION_REJECTED
                else -> Stage.ENTRY_CONTEXT_REJECTED
            })
            pending?.args?.launchToken?.let(NewVoiceShortcutLauncher.actions::release)
            reject(invoke, "unavailable", "Microphone permission or foreground admission was cancelled"); return
        }
        try {
            speech.start(pending.args.sessionId, pending.args.loopMode, pending.args.draft,
                { event -> pending.args.updates.send(JSObject(event.toString())) }, pending.args.launchToken, pending.args.completionPolicy)
            reportVoiceEntryStage(activity, Stage.ENTRY_START_ADMITTED)
            invoke.resolve(JSObject(speech.status().toString()))
        } catch (error: RuntimeException) { reportVoiceEntryStage(activity, Stage.ENTRY_NATIVE_REJECTED); pending.args.launchToken?.let(NewVoiceShortcutLauncher.actions::release); reply(invoke, Result.failure(error)) }
    }
    @Command fun finish_assistant_dictation(invoke: Invoke) {
        if (rejectRetiredVoice(invoke)) return
        if (Looper.myLooper() != Looper.getMainLooper()) { main.post { finish_assistant_dictation(invoke) }; return }
        val args = invoke.getArgs()
        if (!args.has("sessionId")) { speech.finish(); invoke.resolve(); return }
        val id = args.opt("sessionId") as? String
        if (id == null || id.isBlank() || id.toByteArray(Charsets.UTF_8).size > 128) {
            reject(invoke, "invalid_input", "Voice session ID is invalid"); return
        }
        val current = if (speechOwner.isInitialized()) speechOwner.value else suppliedSpeech
        // Compare and finish on main without creating an owner for a stale request.
        if (current?.ownsSession(id) == true) current.finish()
        invoke.resolve()
    }
    @Command fun stop_assistant_voice(invoke: Invoke) {
        if (rejectRetiredVoice(invoke)) return
        if (Looper.myLooper() != Looper.getMainLooper()) { main.post { stop_assistant_voice(invoke) }; return }
        val args = invoke.getArgs()
        if (!args.has("sessionId")) {
            // Deliberate legacy Stop, unlike observer-owned cleanup, retires current input consent.
            inputEpoch.incrementAndGet(); pendingVoice = null
            if (activityBinding == null) NewVoiceShortcutLauncher.cancelEntries()
            speech.stop(); invoke.resolve(); return
        }
        val id = args.opt("sessionId") as? String
        if (id == null || id.isBlank() || id.toByteArray(Charsets.UTF_8).size > 128) {
            reject(invoke, "invalid_input", "Voice session ID is invalid"); return
        }
        val pending = pendingVoice?.takeIf { it.args.sessionId == id }
        val current = if (speechOwner.isInitialized()) speechOwner.value else suppliedSpeech
        val ownsSpeech = current?.ownsSession(id) == true
        if (pending == null && !ownsSpeech) { invoke.resolve(); return }
        if (pending != null) {
            inputEpoch.incrementAndGet(); pendingVoice = null
            pending.args.launchToken?.let(NewVoiceShortcutLauncher.actions::release)
        }
        // Main-thread compare and stop are one ownership decision. Never touch a newer session.
        if (ownsSpeech) current?.stop()
        invoke.resolve()
    }

    @Command fun cancel_prompt(invoke: Invoke) {
        val id = invoke.getArgs().optString("requestId")
        synchronized(lock) { if (request == id) backend.cancelDelivery(id) }
        execute(invoke)
    }

    @Command fun ack_delivery(invoke: Invoke) {
        val args = invoke.getArgs()
        val accepted = synchronized(lock) {
            val id = args.optString("requestId")
            if (request == id) backend.acknowledge(id, args.optString("providerRequestId"), args.optString("revision"), args.optBoolean("accepted", false)) else false
        }
        invoke.resolve(JSObject().put("accepted", accepted))
    }

    @Command fun submit_prompt(invoke: Invoke) {
        if (rejectRetiredVoice(invoke)) return
        val args = try { invoke.parseArgs(SubmitArgs::class.java) }
        catch (_: RuntimeException) { reject(invoke, "invalid_input", "Invalid prompt request"); return }
        if (args.requestId.isEmpty() || args.requestId.toByteArray(Charsets.UTF_8).size > 128 || args.prompt.isBlank() || !AssistantDraftBudget.accepts(args.prompt)) {
            reject(invoke, "invalid_input", "Prompt or request ID is empty or too long"); return
        }
        val isAlive = !activity.isFinishing && !activity.isDestroyed
        val isForeground = (activity as? LifecycleOwner)?.lifecycle?.currentState?.isAtLeast(Lifecycle.State.RESUMED) == true
        if (!isAlive || (!isForeground && !isScreenOffOrLocked())) {
            reject(invoke, "unavailable", "The app must be in the foreground to send a request"); return
        }
        val nativeVoice = args.requestId.startsWith("voice-") || args.requestId.startsWith("shortcut-")
        val speechOwner = if (nativeVoice) speech.submissionOwner(args.requestId) else null
        if (nativeVoice && speechOwner == null) {
            reject(invoke, "unavailable", "Voice submission was cancelled or its conversation changed"); return
        }
        try { activityBinding?.admitPrompt(args.requestId, args.prompt) }
        catch (error: RuntimeException) { reply(invoke, Result.failure(error)); return }
        synchronized(lock) {
            if (request != null) { reject(invoke, "busy", "A request is already active"); return }
            request = args.requestId
        }
        val ended = AtomicBoolean(false)
        val replyTicket = speech.onRequestSubmitted(args.requestId)
        if (nativeVoice && replyTicket == 0L) {
            synchronized(lock) { if (request == args.requestId) request = null }
            reject(invoke, "unavailable", "Voice submission was cancelled or its conversation changed"); return
        }
        promptProtection.begin(args.requestId)
        val terminal: (Result<Any?>) -> Unit = { result ->
            if (ended.compareAndSet(false, true)) {
                promptProtection.retired(args.requestId)
                synchronized(lock) { if (request == args.requestId) request = null }
                speech.onRequestResult(args.requestId, result, replyTicket)
                activityBinding?.terminal(args.requestId, result)
                reply(invoke, result)
            }
        }
        try {
            val update: (JSONObject) -> Unit = { update ->
                if (!ended.get()) {
                    args.updates.send(JSObject(update.toString()))
                }
            }
            if (speechOwner == null) backend.submit(args.requestId, args.prompt, update, terminal)
            else backend.submitOwnedSpeech(args.requestId, args.prompt, update, terminal, speechOwner)
        } catch (error: RuntimeException) { terminal(Result.failure(error)) }
    }

    private fun reply(invoke: Invoke, result: Result<Any?>) {
        result.fold({ value ->
            when (value) {
                null -> invoke.resolve()
                is JSONObject -> invoke.resolve(JSObject(value.toString()))
                else -> invoke.resolveObject(value)
            }
        }, { error ->
            val failure = error as? AssistantPhoneFailure
            reject(invoke, failure?.code ?: "internal", failure?.boundedMessage ?: "Native command failed")
        })
    }

    private fun reject(invoke: Invoke, code: String, message: String) {
        val safe = code in setOf("invalid_input", "not_found", "busy", "unavailable", "internal") && message.isNotEmpty() && message.toByteArray(Charsets.UTF_8).size <= 512
        invoke.reject(if (safe) message else "Native command failed", if (safe) code else "internal")
    }
}
