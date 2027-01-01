#![deny(unsafe_op_in_unsafe_fn)]
#![deny(unused_must_use)]

use futures_util::StreamExt;
use serde::{Deserialize, Serialize};
use std::fs::{self, File};
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tauri::ipc::Channel;
use tauri::{Emitter, Manager};

#[cfg(feature = "app-benchmark")]
mod app_benchmark;
mod app_updates;
mod chatgpt_auth;
#[cfg(test)]
mod conversation_runtime_tests;
mod desktop_observation;
mod desktop_speech_adapter;
mod desktop_voice;
mod desktop_voice_adapter;
#[cfg(test)]
mod desktop_voice_integration_tests;
mod livekit_wakeword;
mod partial_transcription;
mod reply_speech;
mod search_runtime;
mod state_store;
mod update_activity;
use update_activity::{UpdateActivity, UpdateOperationLease};
mod diagnostics;
mod telemetry;
#[cfg(feature = "app-benchmark")]
use diagnostics::FrontendKind as FrontendRuntimeDiagnosticKind;
mod neural_speech;
mod transcription;
#[allow(dead_code)]
mod tts;
mod voice_activity;
mod voice_cues;
mod wake_clips;
mod wake_diagnostics;
mod wake_word;

const DEFAULT_INITIAL_SILENCE_TIMEOUT_MS: u64 = 2_500;
const DEFAULT_SILENCE_TIMEOUT_MS: u64 = 750;
const DEFAULT_PREROLL_MAX_SAMPLES: usize = 4_000;
const DEFAULT_UTTERANCE_MAX_SAMPLES: usize = 4_800_000;
const PARTIAL_TRANSCRIPTION_MINIMUM_SAMPLES: usize = 8_000;
const PARTIAL_TRANSCRIPTION_MAXIMUM_SAMPLES: usize = 480_000;
const PARTIAL_TRANSCRIPTION_THROTTLE: Duration = Duration::from_millis(350);
const NATIVE_MICROPHONE_FRAME_SAMPLES: usize = 480;
const COMPLETION_PROMPT_MAX_BYTES: usize = 32 * 1024;
const DEFAULT_TELEMETRY_MAX_BYTES: usize = 10 * 1024 * 1024;
const DEFAULT_TELEMETRY_BACKUP_COUNT: u8 = 3;
const LLAMA_CPP_MODEL_ALIAS: &str = "default";
const LLAMA_CPP_MAX_TOKENS: u16 = 512;
const LLAMA_CPP_CONTEXT_WINDOW_TOKENS: usize = 8_192;
const LLAMA_CPP_CONTEXT_SAFETY_MARGIN_TOKENS: usize = 512;
const LLAMA_CPP_CHAT_WRAPPER_TOKENS: usize = 64;
const RESPONSE_PROFILE_STATE_FILE: &str = "state.toml";
const PROMPT_MAX_BYTES: usize = 64 * 1024;
const PROVIDER_HISTORY_MAX_BYTES: usize = 512 * 1024;
const WINDOWS_SOUL_FILE_NAME: &str = "SOUL.md";
const OPENCODE_PROMPT_INACTIVITY_TIMEOUT: Duration = Duration::from_secs(300);
const START_LISTENING_CUE_WAV: &[u8] = include_bytes!("../resources/start-listening.wav");
const STOP_LISTENING_CUE_WAV: &[u8] = include_bytes!("../resources/stop-listening.wav");
const STARTUP_READY_MARKER: &str = "VOXGOLEM_STARTUP_READY";

#[derive(Clone, Debug, PartialEq, Eq)]
struct LlamaConversationTurn {
    user: String,
    assistant: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct LlamaPromptInput {
    user_prompt: String,
    rolled_over: bool,
}

type LlamaStartupRegistry = Arc<
    Mutex<
        Vec<(
            voxgolem_platform::llama_cpp::LlamaCppStartupCancellation,
            std::thread::JoinHandle<()>,
        )>,
    >,
>;

struct AppState {
    network_preferences: Arc<Mutex<NetworkPreferences>>,
    conversation: DesktopConversationRuntime,
    startup_state: Arc<Mutex<StartupStatePayload>>,
    runtime_config: Option<voxgolem_core::config::RuntimeConfig>,
    selected_response_profile: Arc<Mutex<ResponseProfilePayload>>,
    ui_preferences: Arc<Mutex<UiPreferencesState>>,
    settings_operation_lock: Arc<tokio::sync::Mutex<()>>,
    ui_preferences_operation_lock: Mutex<()>,
    supported_response_profiles: Vec<ResponseProfilePayload>,
    response_profile_switch_generation: Arc<AtomicU64>,
    response_backend_operation_lock: Mutex<()>,
    voice_pipeline_config: voxgolem_core::voice_pipeline::VoicePipelineConfig,
    voice_pipeline_state: Arc<Mutex<voxgolem_core::voice_pipeline::VoicePipelineState>>,
    wake_word_runtime: WakeWordRuntimeSlot,
    voice_activity_runtime: VoiceActivityRuntimeSlot,
    microphone_capture: Arc<voxgolem_audio::capture::AudioCaptureService>,
    native_voice: Arc<desktop_voice::DesktopVoiceRuntime>,
    native_observation: Mutex<desktop_observation::DesktopObservation>,
    native_reply: Arc<Mutex<reply_speech::ReplySpeech>>,
    native_speech_delivery: Arc<Mutex<voxgolem_core::speech_delivery::SpeechDelivery>>,
    native_speech_notify: Arc<Condvar>,
    native_speech_running: AtomicBool,
    native_reply_execution: Mutex<Option<voxgolem_core::conversation::ExecutionId>>,
    native_speech_worker: Arc<tokio::sync::Semaphore>,
    native_voice_work: Arc<PromptCleanupTracker>,
    native_final_asr: Arc<tokio::sync::Semaphore>,
    voice_input_reset_pending: AtomicBool,
    voice_auto_stop: AtomicBool,
    voice_autostart_available: AtomicBool,
    voice_effects: Mutex<desktop_voice_adapter::VoiceEffects>,
    native_voice_cue: Mutex<Option<u64>>,
    native_cue_preparing: AtomicBool,
    voice_clock_origin: Instant,
    parakeet_runtime: ParakeetRuntimeSlot,
    partial_transcription: Arc<Mutex<partial_transcription::PartialTranscriptionScheduler>>,
    partial_voice_session: AtomicU64,
    native_partial_authority: Mutex<Option<desktop_voice_adapter::VoiceAdmissionToken>>,
    completion_runtime: Mutex<Option<voxgolem_platform::completion::CompletionRuntime>>,
    completion_request: Arc<Mutex<Option<voxgolem_platform::completion::CompletionRequestHandle>>>,
    completion_context: Arc<Mutex<Option<CompletionRequestContext>>>,
    completion_update_guard: Arc<Mutex<Option<UpdateOperationLease>>>,
    completion_generation: AtomicU64,
    completion_lifecycle_lock: Arc<Mutex<()>>,
    telemetry_sink: Arc<diagnostics::Diagnostics>,
    update_installation_gate: Arc<UpdateActivity>,
    prefetch_cleanup: Arc<PromptCleanupTracker>,
    tts_operation_lock: tokio::sync::Mutex<()>,
    tts_playback: Arc<Mutex<TtsPlaybackState>>,
    tts_startup_generation: Arc<AtomicU64>,
    local_tts_runtime: Arc<Mutex<Option<Arc<tts::LocalTtsRuntime>>>>,
    voice_cue_cache: Arc<voice_cues::CueCache>,
    cue_playback_workers: Arc<tokio::sync::Semaphore>,
    wake_clip_writers: Arc<tokio::sync::Semaphore>,
    tts_audio_playback: Arc<voxgolem_audio::playback::AudioPlaybackService>,
    llama_cpp_runtime: Arc<Mutex<Option<voxgolem_platform::llama_cpp::LlamaCppRuntime>>>,
    llama_cpp_system_prompt: Option<String>,
    opencode_server: Arc<Mutex<Option<voxgolem_platform::opencode::OpencodeServer>>>,
    opencode_startup: Arc<OpencodeStartup>,
    prefetch_generation: Arc<AtomicU64>,
    prefetch_cache: Arc<Mutex<Option<PrefetchEntry>>>,
    prefetch_task: Arc<Mutex<Option<ActivePrefetch>>>,
    llama_startups: LlamaStartupRegistry,
    shutdown_lock: tokio::sync::Mutex<()>,
    shutdown_complete: AtomicBool,
    exit_cleanup_started: Arc<AtomicBool>,
}

#[cfg_attr(test, allow(clippy::large_enum_variant))]
pub(crate) enum VoiceActivityRuntimeSlotValue {
    Real(voice_activity::VoiceActivityRuntime),
    #[cfg(test)]
    Synthetic,
}

impl VoiceActivityRuntimeSlotValue {
    pub(crate) fn process_frame(
        &mut self,
        frame: &[f32],
    ) -> Result<bool, voice_activity::VoiceActivityError> {
        match self {
            Self::Real(runtime) => runtime.process_frame(frame),
            #[cfg(test)]
            Self::Synthetic => Ok(false),
        }
    }

    pub(crate) fn reset(&mut self) {
        match self {
            Self::Real(runtime) => runtime.reset(),
            #[cfg(test)]
            Self::Synthetic => {}
        }
    }
}

pub(crate) enum ParakeetRuntimeSlotValue {
    Real(transcription::ParakeetRuntime),
    #[cfg(test)]
    Synthetic(Result<String, transcription::ParakeetRuntimeError>),
}

impl ParakeetRuntimeSlotValue {
    pub(crate) fn transcribe(
        &mut self,
        input: &voxgolem_model::parakeet::ParakeetTranscriptionInput,
    ) -> Result<voxgolem_model::parakeet::Transcript, transcription::ParakeetRuntimeError> {
        match self {
            Self::Real(runtime) => runtime.transcribe(input),
            #[cfg(test)]
            Self::Synthetic(result) => voxgolem_model::parakeet::Transcript::new(result.clone()?)
                .map_err(transcription::ParakeetRuntimeError::InvalidTranscript),
        }
    }
}

type SharedWakeWordRuntime = Arc<Mutex<wake_word::WakeWordRuntime>>;
type SharedVoiceActivityRuntime = Arc<Mutex<VoiceActivityRuntimeSlotValue>>;
type SharedParakeetRuntime = Arc<Mutex<ParakeetRuntimeSlotValue>>;

type WakeWordRuntimeSlot = Arc<Mutex<Option<SharedWakeWordRuntime>>>;
type VoiceActivityRuntimeSlot = Arc<Mutex<Option<SharedVoiceActivityRuntime>>>;
type ParakeetRuntimeSlot = Arc<Mutex<Option<SharedParakeetRuntime>>>;

impl AppState {
    pub(crate) fn wake_word_runtime(&self) -> Option<SharedWakeWordRuntime> {
        self.wake_word_runtime
            .lock()
            .ok()
            .and_then(|slot| slot.as_ref().map(Arc::clone))
    }

    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn voice_activity_runtime(&self) -> Option<SharedVoiceActivityRuntime> {
        self.voice_activity_runtime
            .lock()
            .ok()
            .and_then(|slot| slot.as_ref().map(Arc::clone))
    }

    pub(crate) fn parakeet_runtime(&self) -> Option<SharedParakeetRuntime> {
        self.parakeet_runtime
            .lock()
            .ok()
            .and_then(|slot| slot.as_ref().map(Arc::clone))
    }

    pub(crate) fn set_wake_word_runtime(&self, runtime: Option<SharedWakeWordRuntime>) {
        if let Ok(mut slot) = self.wake_word_runtime.lock() {
            *slot = runtime;
        }
    }

    pub(crate) fn set_voice_activity_runtime(&self, runtime: Option<SharedVoiceActivityRuntime>) {
        if let Ok(mut slot) = self.voice_activity_runtime.lock() {
            *slot = runtime;
        }
    }

    pub(crate) fn set_parakeet_runtime(&self, runtime: Option<SharedParakeetRuntime>) {
        if let Ok(mut slot) = self.parakeet_runtime.lock() {
            *slot = runtime;
        }
    }
}

/// Canonical/physical execution authority. No outer lock: the established gates
/// retain their ordering and publication semantics. Native resource adapters are
/// borrowed only at the operations that need them.
struct DesktopDurableStore {
    store: Option<voxgolem_conversation_store::Store>,
    open_failed: bool,
    #[cfg(test)]
    test_path: PathBuf,
}

impl DesktopDurableStore {
    fn new() -> Self {
        #[cfg(test)]
        static NEXT_TEST_STORE_ID: AtomicU64 = AtomicU64::new(1);
        Self {
            store: None,
            open_failed: false,
            #[cfg(test)]
            test_path: if test_storage::has_explicit_scope() {
                test_storage::state_directory().join("conversations.sqlite3")
            } else {
                let id = NEXT_TEST_STORE_ID.fetch_add(1, Ordering::Relaxed);
                test_storage::state_directory().join(format!("conversations-{id}.sqlite3"))
            },
        }
    }

    fn store_path(&self) -> Result<PathBuf, String> {
        #[cfg(test)]
        {
            if test_storage::has_explicit_scope() {
                Ok(test_storage::state_directory().join("conversations.sqlite3"))
            } else {
                Ok(self.test_path.clone())
            }
        }
        #[cfg(not(test))]
        {
            Ok(application_config_path()?.with_file_name("conversations.sqlite3"))
        }
    }

    fn ensure_store(&mut self) -> Result<&mut voxgolem_conversation_store::Store, String> {
        if self.open_failed {
            return Err(String::from("durable conversation store failed to open"));
        }
        if self.store.is_none() {
            let path = self.store_path()?;
            if let Some(parent) = path.parent() {
                if let Err(error) = std::fs::create_dir_all(parent) {
                    self.open_failed = true;
                    return Err(error.to_string());
                }
            }
            match voxgolem_conversation_store::Store::open(&path) {
                Ok(store) => self.store = Some(store),
                Err(error) => {
                    self.open_failed = true;
                    return Err(error.to_string());
                }
            }
        }
        self.store
            .as_mut()
            .ok_or_else(|| String::from("durable conversation store unavailable"))
    }
}

/// Canonical/physical execution authority. No outer lock: the established gates
/// retain their ordering and publication semantics. Native resource adapters are
/// borrowed only at the operations that need them.
struct DesktopConversationRuntime {
    // Reservation is made under lifecycle, before waiting on durable_store.
    // Metadata is a leaf lock: never acquire lifecycle/store while holding it.
    // Cancellation only marks the exact lease; retirement belongs to its worker.
    preparing_prompt: Arc<Mutex<Option<Arc<PreparingPrompt>>>>,
    // durable_store -> (prompt_publication_gate when needed) -> lifecycle_gate
    // -> active_prompt -> conversation_session. Never acquire the store from a
    // downstream gate. Stage SQLite work without gates; retain final synchronous
    // authority only across COMMIT and winner bookkeeping. Never await or perform
    // provider/process I/O while these gates are held.
    lifecycle_gate: Arc<Mutex<()>>,
    conversation_session: Arc<Mutex<voxgolem_core::conversation::ConversationSession>>,
    durable_store: Arc<Mutex<DesktopDurableStore>>,
    unsaved_result: Arc<Mutex<Option<Arc<voxgolem_core::ipc::UnsavedResult>>>>,
    assistant_settings_generation: Arc<AtomicU64>,
    settings_publication_in_progress: Arc<AtomicBool>,
    reset_in_progress: Arc<AtomicBool>,
    reset_operation_lock: tokio::sync::Mutex<()>,
    prompt_cleanup: Arc<PromptCleanupTracker>,
    prompt_publication_gate: Arc<Mutex<()>>,
    prompt_publication_epoch: Arc<AtomicU64>,
    active_prompt: Arc<Mutex<Option<ActivePrompt>>>,
    active_prompt_generation: AtomicU64,
    #[cfg(test)]
    preparation_probe: Mutex<Option<PreparationProbe>>,
    search: search_runtime::DesktopSearchState,
}

struct PreparingPrompt {
    request_id: String,
    cancelled: AtomicBool,
}

#[cfg(test)]
type PreparationProbe = Arc<dyn Fn(&str) + Send + Sync>;

struct PreparingPromptLease {
    owner: Arc<Mutex<Option<Arc<PreparingPrompt>>>>,
    ticket: Arc<PreparingPrompt>,
}

impl Drop for PreparingPromptLease {
    fn drop(&mut self) {
        self.retire();
    }
}

impl PreparingPromptLease {
    fn retire(&self) {
        if let Ok(mut current) = self.owner.lock() {
            if current
                .as_ref()
                .is_some_and(|ticket| Arc::ptr_eq(ticket, &self.ticket))
            {
                *current = None;
            }
        }
    }
}

#[derive(Debug)]
enum PreparationError {
    Cancelled,
    Failed(String),
}

// Native snapshot/settings/audio integration uses the same gates, never mirrors.
impl std::ops::Deref for AppState {
    type Target = DesktopConversationRuntime;
    fn deref(&self) -> &Self::Target {
        &self.conversation
    }
}

struct PromptAdmissionResources<'a> {
    update_installation_gate: &'a Arc<UpdateActivity>,
    exit_cleanup_started: &'a AtomicBool,
    startup_state: &'a Arc<Mutex<StartupStatePayload>>,
    opencode_server: &'a Mutex<Option<voxgolem_platform::opencode::OpencodeServer>>,
    network_preferences: &'a Mutex<NetworkPreferences>,
    voice_pipeline_state: &'a Arc<Mutex<voxgolem_core::voice_pipeline::VoicePipelineState>>,
    voice_pipeline_config: voxgolem_core::voice_pipeline::VoicePipelineConfig,
    native_voice: Option<(
        &'a desktop_voice::DesktopVoiceRuntime,
        &'a AtomicU64,
        desktop_voice_adapter::VoiceAdmissionToken,
    )>,
}

impl AppState {
    fn prompt_admission_resources(&self) -> PromptAdmissionResources<'_> {
        PromptAdmissionResources {
            update_installation_gate: &self.update_installation_gate,
            exit_cleanup_started: &self.exit_cleanup_started,
            startup_state: &self.startup_state,
            opencode_server: &self.opencode_server,
            network_preferences: &self.network_preferences,
            voice_pipeline_state: &self.voice_pipeline_state,
            voice_pipeline_config: self.voice_pipeline_config,
            native_voice: None,
        }
    }
}

impl DesktopConversationRuntime {
    fn new(
        lifecycle_gate: Arc<Mutex<()>>,
        policy: voxgolem_core::assistant::AssistantPolicy,
    ) -> Self {
        Self {
            lifecycle_gate,
            preparing_prompt: Arc::new(Mutex::new(None)),
            conversation_session: Arc::new(Mutex::new(
                voxgolem_core::conversation::ConversationSession::execution_only(policy),
            )),
            durable_store: Arc::new(Mutex::new(DesktopDurableStore::new())),
            unsaved_result: Arc::new(Mutex::new(None)),
            assistant_settings_generation: Arc::new(AtomicU64::new(0)),
            settings_publication_in_progress: Arc::new(AtomicBool::new(false)),
            reset_in_progress: Arc::new(AtomicBool::new(false)),
            reset_operation_lock: tokio::sync::Mutex::new(()),
            prompt_cleanup: Arc::new(PromptCleanupTracker::default()),
            prompt_publication_gate: Arc::new(Mutex::new(())),
            prompt_publication_epoch: Arc::new(AtomicU64::new(0)),
            active_prompt: Arc::new(Mutex::new(None)),
            active_prompt_generation: AtomicU64::new(0),
            #[cfg(test)]
            preparation_probe: Mutex::new(None),
            search: search_runtime::DesktopSearchState::default(),
        }
    }

    fn observe_sources(
        &self,
        request_id: &str,
        active_generation: u64,
        generation: voxgolem_core::conversation::ExecutionId,
        sources: &[voxgolem_core::agent_pipeline::Source],
    ) -> Result<bool, String> {
        let _lifecycle = self
            .lifecycle_gate
            .lock()
            .map_err(|_| String::from("lifecycle gate is poisoned"))?;
        let active = self
            .active_prompt
            .lock()
            .map_err(|_| String::from("active prompt lock is poisoned"))?;
        if !active.as_ref().is_some_and(|active| {
            active.request_id == request_id
                && active.generation == active_generation
                && !active.cancelled.load(Ordering::SeqCst)
        }) {
            return Ok(false);
        }
        self.conversation_session
            .lock()
            .map_err(|_| String::from("assistant coordinator lock is poisoned"))?
            .observe_sources(generation, sources)
            .map_err(|error| format!("failed to observe sources: {error:?}"))
    }

    fn instant_stage_succeeded(
        &self,
        execution: voxgolem_core::conversation::ExecutionId,
    ) -> Result<bool, PromptControlError> {
        let session = self
            .conversation_session
            .lock()
            .map_err(|_| String::from("conversation session lock is poisoned"))?;
        if session.active_execution() != Some(execution) {
            return Err(PromptControlError::Cancelled);
        }
        Ok(matches!(
            session.provisional_instant(),
            Some(
                voxgolem_core::assistant::InstantOutcome::Complete(_)
                    | voxgolem_core::assistant::InstantOutcome::NeedsDeep(_)
            )
        ))
    }
}

struct AppStateInit {
    startup_state: Arc<Mutex<StartupStatePayload>>,
    runtime_config: Option<voxgolem_core::config::RuntimeConfig>,
    microphone_capture: Arc<voxgolem_audio::capture::AudioCaptureService>,
    selected_response_profile: Arc<Mutex<ResponseProfilePayload>>,
    supported_response_profiles: Vec<ResponseProfilePayload>,
    response_profile_switch_generation: Arc<AtomicU64>,
    voice_pipeline_config: voxgolem_core::voice_pipeline::VoicePipelineConfig,
    voice_pipeline_state: voxgolem_core::voice_pipeline::VoicePipelineState,
    wake_word_runtime: WakeWordRuntimeSlot,
    voice_activity_runtime: VoiceActivityRuntimeSlot,
    parakeet_runtime: ParakeetRuntimeSlot,
    lifecycle_gate: Arc<Mutex<()>>,
    telemetry_sink: Arc<diagnostics::Diagnostics>,
    assistant_policy: voxgolem_core::assistant::AssistantPolicy,
    local_tts_runtime: Option<tts::LocalTtsRuntime>,
    llama_cpp_runtime: Arc<Mutex<Option<voxgolem_platform::llama_cpp::LlamaCppRuntime>>>,
    llama_cpp_system_prompt: Option<String>,
    llama_startups: LlamaStartupRegistry,
    exit_cleanup_started: Arc<AtomicBool>,
}

#[derive(Default)]
struct TtsPlaybackState {
    latest_id: u64,
    current_id: Option<u64>,
}

#[derive(Clone)]
struct ActivePrompt {
    pinned: Option<Arc<PinnedDesktopRequest>>,
    terminal_payload: Arc<Mutex<Option<voxgolem_core::ipc::PromptOutcome>>>,
    request_id: String,
    generation: u64,
    assistant_generation: voxgolem_core::conversation::ExecutionId,
    cancelled: Arc<AtomicBool>,
    cancellation_signal: Arc<tokio::sync::watch::Sender<bool>>,
    completion_signal: Arc<tokio::sync::Notify>,
    abort_client: Arc<Mutex<Option<voxgolem_platform::opencode::OpencodeClient>>>,
    deep_handle: Arc<Mutex<Option<tauri::async_runtime::JoinHandle<DeepStageResult>>>>,
    deep_abort: Arc<Mutex<Option<tokio::task::AbortHandle>>>,
    settled: Arc<AtomicBool>,
    terminal_published: Arc<AtomicBool>,
    publication_epoch: u64,
    terminal_kind: Arc<Mutex<Option<TerminalKind>>>,
    updates: Arc<Mutex<Option<Channel<PromptExecutionEventPayload>>>>,
    native_owned: Arc<AtomicBool>,
}

struct PinnedDesktopRequest {
    context_revision: String,
    conversation: voxgolem_core::durable_conversation::OperationId,
    parent: Option<voxgolem_core::durable_conversation::OperationId>,
    ancestors: Vec<voxgolem_core::durable_conversation::OperationId>,
    request: voxgolem_core::durable_conversation::OperationId,
    wire_execution: voxgolem_core::ipc::ExecutionId,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TerminalKind {
    Completed,
    Refused,
    Failed,
    Cancelled,
    Unsaved,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CommitAssistantResult {
    Committed,
    Cancelled,
    Unsaved,
}

fn record_terminal_kind(
    terminal: &Mutex<Option<TerminalKind>>,
    kind: TerminalKind,
) -> TerminalKind {
    let Ok(mut terminal) = terminal.lock() else {
        return kind;
    };
    *terminal.get_or_insert(kind)
}

fn take_once<T>(slot: &Mutex<Option<T>>) -> Option<T> {
    slot.lock().ok()?.take()
}

struct ActivePromptGuard {
    active_prompt: Arc<Mutex<Option<ActivePrompt>>>,
    conversation_session: Arc<Mutex<voxgolem_core::conversation::ConversationSession>>,
    request_id: String,
    generation: u64,
    execution_id: voxgolem_core::conversation::ExecutionId,
    cancelled: Arc<AtomicBool>,
    armed: Arc<AtomicBool>,
    abort_client: Arc<Mutex<Option<voxgolem_platform::opencode::OpencodeClient>>>,
    prompt_cleanup: Arc<PromptCleanupTracker>,
    settled: Arc<AtomicBool>,
    lifecycle_gate: Arc<Mutex<()>>,
    terminal_kind: Arc<Mutex<Option<TerminalKind>>>,
    voice_pipeline_state: Arc<Mutex<voxgolem_core::voice_pipeline::VoicePipelineState>>,
    voice_pipeline_config: voxgolem_core::voice_pipeline::VoicePipelineConfig,
}

#[derive(Debug)]
enum PromptControlError {
    Cancelled,
    Error(String),
}

impl From<String> for PromptControlError {
    fn from(error: String) -> Self {
        Self::Error(error)
    }
}

impl From<PromptControlError> for String {
    fn from(error: PromptControlError) -> Self {
        error.into_message()
    }
}

impl PromptControlError {
    fn into_message(self) -> String {
        match self {
            Self::Error(error) => error,
            Self::Cancelled => String::from("assistant request cancelled"),
        }
    }
}

type ActivePromptRegistration = (
    u64,
    Arc<AtomicBool>,
    Arc<tokio::sync::watch::Sender<bool>>,
    Arc<AtomicBool>,
);

struct ResetAdmissionGuard {
    lifecycle_gate: Arc<Mutex<()>>,
    reset_in_progress: Arc<AtomicBool>,
}

struct SettingsPublicationGuard {
    in_progress: Arc<AtomicBool>,
    armed: bool,
}

#[derive(Clone)]
struct PreferencePublicationState {
    voice_cue_cache: Arc<voice_cues::CueCache>,
    native_speech_delivery: Arc<Mutex<voxgolem_core::speech_delivery::SpeechDelivery>>,
    native_speech_notify: Arc<Condvar>,
    native_reply: Arc<Mutex<reply_speech::ReplySpeech>>,
    network_preferences: Arc<Mutex<NetworkPreferences>>,
    lifecycle_gate: Arc<Mutex<()>>,
    exit_cleanup_started: Arc<AtomicBool>,
    startup_state: Arc<Mutex<StartupStatePayload>>,
    selected_response_profile: Arc<Mutex<ResponseProfilePayload>>,
    ui_preferences: Arc<Mutex<UiPreferencesState>>,
    conversation_session: Arc<Mutex<voxgolem_core::conversation::ConversationSession>>,
    assistant_settings_generation: Arc<AtomicU64>,
    local_tts_runtime: Arc<Mutex<Option<Arc<tts::LocalTtsRuntime>>>>,
    tts_playback: Arc<Mutex<TtsPlaybackState>>,
    tts_audio_playback: Arc<voxgolem_audio::playback::AudioPlaybackService>,
    llama_cpp_runtime: Arc<Mutex<Option<voxgolem_platform::llama_cpp::LlamaCppRuntime>>>,
    completion_lifecycle_lock: Arc<Mutex<()>>,
    completion_request: Arc<Mutex<Option<voxgolem_platform::completion::CompletionRequestHandle>>>,
    completion_context: Arc<Mutex<Option<CompletionRequestContext>>>,
    completion_update_guard: Arc<Mutex<Option<UpdateOperationLease>>>,
    prefetch_generation: Arc<AtomicU64>,
    prefetch_cache: Arc<Mutex<Option<PrefetchEntry>>>,
    prefetch_task: Arc<Mutex<Option<ActivePrefetch>>>,
}

struct LlamaPreferenceChangeSpec {
    requested_spec: voxgolem_platform::llama_cpp::LlamaCppServerSpec,
    fallback_spec: voxgolem_platform::llama_cpp::LlamaCppServerSpec,
    startup_snapshot: Option<StartupSnapshot>,
    inference_policy: voxgolem_platform::inference::InferencePolicy,
    startup_cancellation: voxgolem_platform::llama_cpp::LlamaCppStartupCancellation,
}

struct RuntimePublicationToken {
    exit_cleanup_started: Arc<AtomicBool>,
    switch_generation: Arc<AtomicU64>,
    expected_generation: u64,
}

struct ProfilePersistenceRollback {
    previous_profile: ResponseProfilePayload,
    previous_settings: AssistantSettingsPayload,
    exit_cleanup_started: Arc<AtomicBool>,
    switch_generation: Arc<AtomicU64>,
    expected_generation: u64,
    armed: bool,
}

struct ResetConversationExecution {
    cleanup: Option<PromptPhysicalCleanup>,
}

impl Drop for ResetConversationExecution {
    fn drop(&mut self) {
        if let Some(cleanup) = self.cleanup.take() {
            cleanup.cancel_detached();
        }
    }
}

struct PromptAbortClaim {
    client: Option<voxgolem_platform::opencode::OpencodeClient>,
    cleanup_permit: Option<PromptCleanupPermit>,
}

struct PromptPhysicalCleanup {
    active: ActivePrompt,
    abort_claim: Option<PromptAbortClaim>,
    deep_handle: Option<tauri::async_runtime::JoinHandle<DeepStageResult>>,
    deep_abort: Option<tokio::task::AbortHandle>,
    cancel: bool,
}

#[derive(Default)]
struct PromptCleanupTracker {
    count: Mutex<usize>,
    notify: tokio::sync::Notify,
}

struct PromptCleanupPermit {
    tracker: Arc<PromptCleanupTracker>,
}

#[derive(Default)]
struct OpencodeStartup {
    ticket: Mutex<Option<Arc<OpencodeStartupTicket>>>,
    task: Mutex<Option<tauri::async_runtime::JoinHandle<()>>>,
    persistence: Mutex<Option<tauri::async_runtime::JoinHandle<()>>>,
    physical: Arc<PromptCleanupTracker>,
}

struct OpencodeStartupTicket {
    // Fallback permission only. User model/prefetch choices do not change this
    // ticket's immutable server launch configuration or its lifecycle authority.
    initial_policy_generation: u64,
    cancelled: tokio::sync::watch::Sender<bool>,
}

struct OpencodeStartupGuard {
    owner: Arc<OpencodeStartup>,
    ticket: Arc<OpencodeStartupTicket>,
    _update: UpdateOperationLease,
    _physical: PromptCleanupPermit,
}

impl Drop for OpencodeStartupGuard {
    fn drop(&mut self) {
        let mut ticket = self
            .owner
            .ticket
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if ticket
            .as_ref()
            .is_some_and(|current| Arc::ptr_eq(current, &self.ticket))
        {
            *ticket = None;
        }
    }
}

impl OpencodeStartup {
    fn cancel(&self) {
        let ticket = self
            .ticket
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        if let Some(ticket) = &ticket {
            ticket.cancelled.send_replace(true);
        }
    }
    async fn wait(&self, timeout: Duration) -> bool {
        // The retained task is not an acknowledgement of physical completion.
        // Both its scope and independently queued blocking work own permits.
        tokio::time::timeout(timeout, self.physical.wait())
            .await
            .is_ok()
    }
}

#[derive(Clone)]
struct OpencodeStartupAuthority {
    owner: Arc<OpencodeStartup>,
    lifecycle: Arc<Mutex<()>>,
    exit: Arc<AtomicBool>,
    update: Arc<UpdateActivity>,
}

impl OpencodeStartupAuthority {
    fn owns(&self, ticket: &Arc<OpencodeStartupTicket>) -> bool {
        self.owner
            .ticket
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_ref()
            .is_some_and(|current| Arc::ptr_eq(current, ticket))
    }
    fn lifecycle_current(&self, ticket: &Arc<OpencodeStartupTicket>) -> bool {
        // End the watch read before taking ticket authority. Cancellation also
        // releases ticket authority before notifying the watch sender.
        let cancelled = *ticket.cancelled.borrow();
        !self.exit.load(Ordering::SeqCst) && !cancelled && self.owns(ticket)
    }
}

/// OpenCode's single startup path. Callback seams keep native server creation
/// out of ownership tests; they do not define another readiness/policy owner.
fn queue_opencode_startup<C, S, D, Start, Started, Finish, Retire, Retiring>(
    app_state: &AppState,
    discover: D,
    start: Start,
    finish: Finish,
    retire: Retire,
) -> Result<(), String>
where
    C: Send + 'static,
    S: Send + 'static,
    D: FnOnce() -> Result<C, String> + Send + 'static,
    Start: FnOnce(C, tokio::sync::watch::Receiver<bool>) -> Started + Send + 'static,
    Started: std::future::Future<Output = Result<S, String>> + Send + 'static,
    Finish: FnOnce(Result<S, String>, u64) -> Option<S> + Send + 'static,
    Retire: FnOnce(S) -> Retiring + Send + 'static,
    Retiring: std::future::Future<Output = ()> + Send + 'static,
{
    #[cfg(test)]
    let discover = {
        let context = test_storage::current();
        move || context.run(discover)
    };
    #[cfg(test)]
    let finish = {
        let context = test_storage::current();
        move |result, initial_policy_generation| {
            context.run(|| finish(result, initial_policy_generation))
        }
    };
    let _lifecycle = app_state
        .lifecycle_gate
        .lock()
        .map_err(|_| "startup authority unavailable")?;
    ensure_app_running(&app_state.exit_cleanup_started)?;
    let owner = Arc::clone(&app_state.opencode_startup);
    let mut slot = owner
        .ticket
        .lock()
        .map_err(|_| "OpenCode startup unavailable")?;
    if slot.is_some()
        || owner.physical.has_pending()
        || owner
            .task
            .lock()
            .map_err(|_| "OpenCode startup unavailable")?
            .as_ref()
            .is_some_and(|task| !task.inner().is_finished())
    {
        return Err("OpenCode startup is already owned".into());
    }
    let ticket = Arc::new(OpencodeStartupTicket {
        initial_policy_generation: app_state
            .assistant_settings_generation
            .load(Ordering::SeqCst),
        cancelled: tokio::sync::watch::channel(false).0,
    });
    let guard = OpencodeStartupGuard {
        owner: Arc::clone(&owner),
        ticket: Arc::clone(&ticket),
        _update: begin_update_sensitive_operation(&app_state.update_installation_gate)?,
        _physical: owner.physical.register(),
    };
    *slot = Some(Arc::clone(&ticket));
    drop(slot);
    project_opencode_startup(
        app_state,
        CapabilityStatePayload::Warming,
        "OpenCode startup is pending",
    );
    let authority = OpencodeStartupAuthority {
        owner: Arc::clone(&owner),
        lifecycle: Arc::clone(&app_state.lifecycle_gate),
        exit: Arc::clone(&app_state.exit_cleanup_started),
        update: Arc::clone(&app_state.update_installation_gate),
    };
    let task = tauri::async_runtime::spawn(async move {
        let _guard = guard;
        let mut cancelled = ticket.cancelled.subscribe();
        // Moving independent permits INTO the blocking closure is essential:
        // dropping the async waiter cannot retire real WSL discovery early.
        let physical = authority.owner.physical.register();
        let update = match begin_update_sensitive_operation(&authority.update) {
            Ok(update) => update,
            Err(_) => return,
        };
        let blocking_authority = authority.clone();
        let blocking_ticket = Arc::clone(&ticket);
        let discovered = spawn_runtime_blocking(move || {
            let _physical = physical;
            let _update = update;
            if !blocking_authority.lifecycle_current(&blocking_ticket) {
                return Err("OpenCode startup cancelled".into());
            }
            discover()
        })
        .await
        .unwrap_or_else(|_| Err("OpenCode discovery worker failed".into()));
        let result = match discovered {
            Ok(config) if authority.lifecycle_current(&ticket) => {
                tokio::select! {
                    biased;
                    _ = async {
                        loop {
                            if *cancelled.borrow_and_update() { break; }
                            if cancelled.changed().await.is_err() { break; }
                        }
                    } => return,
                    result = start(config, ticket.cancelled.subscribe()) => result,
                }
            }
            Ok(_) => Err("OpenCode startup superseded".into()),
            Err(error) => Err(error),
        };
        let physical = authority.owner.physical.register();
        let update = match begin_update_sensitive_operation(&authority.update) {
            Ok(update) => update,
            Err(_) => return,
        };
        let finish_ticket = Arc::clone(&ticket);
        let finish_authority = authority.clone();
        let retired = spawn_runtime_blocking(move || {
            let _physical = physical;
            let _update = update;
            let Ok(_lifecycle) = finish_authority.lifecycle.lock() else {
                return result.ok();
            };
            let cancelled = *finish_ticket.cancelled.borrow();
            if finish_authority.exit.load(Ordering::SeqCst)
                || cancelled
                || !finish_authority.owns(&finish_ticket)
            {
                return result.ok();
            }
            finish(result, finish_ticket.initial_policy_generation)
        })
        .await;
        if let Ok(Some(server)) = retired {
            retire(server).await;
        }
        let persistence = authority
            .owner
            .persistence
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
        if let Some(persistence) = persistence {
            let _ = persistence.await;
        }
    });
    *owner
        .task
        .lock()
        .map_err(|_| "OpenCode startup receipt unavailable")? = Some(task);
    Ok(())
}

impl PromptCleanupTracker {
    fn register(self: &Arc<Self>) -> PromptCleanupPermit {
        *self.count.lock().expect("prompt cleanup count lock") += 1;
        PromptCleanupPermit {
            tracker: Arc::clone(self),
        }
    }

    fn has_pending(&self) -> bool {
        self.count.lock().map(|count| *count > 0).unwrap_or(true)
    }

    async fn wait(&self) {
        loop {
            let notified = self.notify.notified();
            if !self.has_pending() {
                return;
            }
            notified.await;
        }
    }
}

impl Drop for PromptCleanupPermit {
    fn drop(&mut self) {
        if let Ok(mut count) = self.tracker.count.lock() {
            *count = count.saturating_sub(1);
            if *count == 0 {
                self.tracker.notify.notify_waiters();
            }
        }
    }
}

impl PromptAbortClaim {
    async fn abort(mut self) {
        let Some(client) = self.client.take() else {
            return;
        };
        let cleanup_permit = self
            .cleanup_permit
            .take()
            .expect("claimed abort should own cleanup permit");
        let task = tauri::async_runtime::spawn(async move {
            let _cleanup_permit = cleanup_permit;
            abort_direct_opencode_client(&client).await;
        });
        let _ = task.await;
    }
}

impl Drop for PromptAbortClaim {
    fn drop(&mut self) {
        let Some(client) = self.client.take() else {
            return;
        };
        let Some(cleanup_permit) = self.cleanup_permit.take() else {
            return;
        };
        tauri::async_runtime::spawn(async move {
            let _cleanup_permit = cleanup_permit;
            abort_direct_opencode_client(&client).await;
        });
    }
}

fn claim_prompt_abort(
    abort_client: &Mutex<Option<voxgolem_platform::opencode::OpencodeClient>>,
    prompt_cleanup: &Arc<PromptCleanupTracker>,
) -> Option<PromptAbortClaim> {
    let client = take_once(abort_client)?;
    Some(PromptAbortClaim {
        client: Some(client),
        cleanup_permit: Some(prompt_cleanup.register()),
    })
}

impl PromptPhysicalCleanup {
    fn cancel_detached(mut self) {
        if self.cancel {
            self.active.cancellation_signal.send_replace(true);
            if let Some(abort) = self.deep_abort.take() {
                abort.abort();
            }
            if let Some(handle) = self.deep_handle.take() {
                handle.abort();
            }
        }
        self.active.completion_signal.notify_one();
        drop(self.abort_claim.take());
    }

    async fn cancel_and_wait(mut self) {
        if self.cancel {
            self.active.cancellation_signal.send_replace(true);
            if let Some(abort) = self.deep_abort.take() {
                abort.abort();
            }
            if let Some(handle) = self.deep_handle.take() {
                handle.abort();
            }
        }
        self.active.completion_signal.notify_one();
        if let Some(claim) = self.abort_claim.take() {
            claim.abort().await;
        }
    }
}

fn claim_prompt_deep_abort(active: &ActivePrompt) -> Option<tokio::task::AbortHandle> {
    take_once(&active.deep_abort)
}

fn claim_prompt_deep_handle(
    active: &ActivePrompt,
) -> Option<tauri::async_runtime::JoinHandle<DeepStageResult>> {
    take_once(&active.deep_handle)
}

fn repair_cancelled_prompt_runtime(app_state: &AppState) {
    if current_runtime_phase(&app_state.voice_pipeline_state)
        .is_ok_and(|phase| phase != RuntimePhasePayload::Sleeping)
    {
        let _ = reset_voice_runtime_session(app_state);
    }
}

fn repair_failed_prompt_runtime(app_state: &AppState, message: &str) {
    let _ = apply_voice_pipeline_transition(
        &app_state.voice_pipeline_state,
        app_state.voice_pipeline_config,
        voxgolem_core::voice_pipeline::VoicePipelineEvent::PromptFailed {
            message: message.to_string(),
        },
    );
}

fn repair_dropped_prompt_runtime(
    voice_pipeline_state: &Mutex<voxgolem_core::voice_pipeline::VoicePipelineState>,
    voice_pipeline_config: voxgolem_core::voice_pipeline::VoicePipelineConfig,
) {
    let _ = apply_voice_pipeline_transition(
        voice_pipeline_state,
        voice_pipeline_config,
        voxgolem_core::voice_pipeline::VoicePipelineEvent::PromptCompleted,
    );
}

impl Drop for ResetAdmissionGuard {
    fn drop(&mut self) {
        if let Ok(_lifecycle) = self.lifecycle_gate.lock() {
            self.reset_in_progress.store(false, Ordering::Release);
        }
    }
}

impl SettingsPublicationGuard {
    fn finish(mut self) {
        self.in_progress.store(false, Ordering::Release);
        self.armed = false;
    }
}

impl Drop for SettingsPublicationGuard {
    fn drop(&mut self) {
        if self.armed {
            self.in_progress.store(false, Ordering::Release);
        }
    }
}

impl PreferencePublicationState {
    fn new(app_state: &AppState) -> Self {
        Self {
            native_speech_delivery: Arc::clone(&app_state.native_speech_delivery),
            native_speech_notify: Arc::clone(&app_state.native_speech_notify),
            voice_cue_cache: Arc::clone(&app_state.voice_cue_cache),
            native_reply: Arc::clone(&app_state.native_reply),
            network_preferences: Arc::clone(&app_state.network_preferences),
            lifecycle_gate: Arc::clone(&app_state.lifecycle_gate),
            exit_cleanup_started: Arc::clone(&app_state.exit_cleanup_started),
            startup_state: Arc::clone(&app_state.startup_state),
            selected_response_profile: Arc::clone(&app_state.selected_response_profile),
            ui_preferences: Arc::clone(&app_state.ui_preferences),
            conversation_session: Arc::clone(&app_state.conversation_session),
            assistant_settings_generation: Arc::clone(&app_state.assistant_settings_generation),
            local_tts_runtime: Arc::clone(&app_state.local_tts_runtime),
            tts_playback: Arc::clone(&app_state.tts_playback),
            tts_audio_playback: Arc::clone(&app_state.tts_audio_playback),
            llama_cpp_runtime: Arc::clone(&app_state.llama_cpp_runtime),
            completion_lifecycle_lock: Arc::clone(&app_state.completion_lifecycle_lock),
            completion_request: Arc::clone(&app_state.completion_request),
            completion_context: Arc::clone(&app_state.completion_context),
            completion_update_guard: Arc::clone(&app_state.completion_update_guard),
            prefetch_generation: Arc::clone(&app_state.prefetch_generation),
            prefetch_cache: Arc::clone(&app_state.prefetch_cache),
            prefetch_task: Arc::clone(&app_state.prefetch_task),
        }
    }
}

impl ProfilePersistenceRollback {
    fn arm(&mut self) {
        self.armed = true;
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for ProfilePersistenceRollback {
    fn drop(&mut self) {
        if self.armed
            && (self.exit_cleanup_started.load(Ordering::SeqCst)
                || self.switch_generation.load(Ordering::SeqCst) == self.expected_generation)
        {
            if let Err(error) = persist_profile_and_assistant_settings(
                self.previous_profile,
                self.previous_settings,
            ) {
                eprintln!("failed to roll back unpublished response profile: {error}");
            }
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct PrefetchKey {
    context: PrefetchContext,
    prompt: String,
    history: Vec<voxgolem_core::assistant::ConversationTurn>,
    model: voxgolem_core::assistant::InstantModel,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct PrefetchContext {
    revision: String,
    conversation: Option<voxgolem_core::durable_conversation::OperationId>,
    parent: Option<voxgolem_core::durable_conversation::OperationId>,
}

impl Default for PrefetchContext {
    fn default() -> Self {
        Self {
            revision: "0".into(),
            conversation: None,
            parent: None,
        }
    }
}

fn provider_turns(
    messages: Vec<voxgolem_conversation_store::ProviderMessage>,
) -> Vec<voxgolem_core::assistant::ConversationTurn> {
    messages
        .into_iter()
        .map(|message| voxgolem_core::assistant::ConversationTurn {
            role: if message.role == "user" {
                voxgolem_core::assistant::Role::User
            } else {
                voxgolem_core::assistant::Role::Assistant
            },
            content: if message.content_type == Some("refusal") {
                voxgolem_core::assistant::Content::Refusal(message.content)
            } else {
                voxgolem_core::assistant::Content::Text(message.content)
            },
        })
        .collect()
}

fn read_prefetch_context(
    store: &mut voxgolem_conversation_store::Store,
    prompt: &str,
) -> Result<
    (
        PrefetchContext,
        Vec<voxgolem_core::assistant::ConversationTurn>,
    ),
    String,
> {
    let selected = store
        .selection()
        .map_err(|_| String::from("conversation selection unavailable"))?;
    if let Some(conversation) = selected.conversation {
        let context = store
            .context(
                conversation,
                selected.selected_head,
                voxgolem_core::conversation::MAX_COMMITTED_TEXT_BYTES.saturating_sub(prompt.len()),
            )
            .map_err(|_| String::from("conversation context unavailable"))?;
        let identity = PrefetchContext {
            revision: context.revision.clone(),
            conversation: Some(context.conversation.clone()),
            parent: context.parent.clone(),
        };
        Ok((
            identity,
            provider_turns(
                voxgolem_conversation_store::provider_context(context).provider_messages,
            ),
        ))
    } else {
        Ok((
            PrefetchContext {
                revision: store
                    .revision()
                    .map_err(|_| String::from("conversation revision unavailable"))?,
                conversation: None,
                parent: None,
            },
            Vec::new(),
        ))
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct PrefetchEntry {
    generation: u64,
    settings_generation: u64,
    key: PrefetchKey,
    answer: voxgolem_core::assistant::Content,
}

struct ActivePrefetch {
    generation: u64,
    cancelled: Arc<AtomicBool>,
    cancellation_signal: Arc<tokio::sync::watch::Sender<bool>>,
    local_cancellation: Arc<Mutex<Option<voxgolem_platform::llama_cpp::LlamaCppChatCancellation>>>,
    task: Option<tauri::async_runtime::JoinHandle<()>>,
}

impl Drop for ActivePromptGuard {
    fn drop(&mut self) {
        if !self.armed.swap(false, Ordering::AcqRel) {
            return;
        }
        let cleanup = {
            let Ok(_lifecycle) = self.lifecycle_gate.lock() else {
                return;
            };
            let unsettled = !self.settled.load(Ordering::Acquire);
            self.active_prompt.lock().ok().and_then(|mut active| {
                let matching = active.as_ref().is_some_and(|active| {
                    active.request_id == self.request_id && active.generation == self.generation
                });
                if !matching {
                    return None;
                }
                let current = active.as_ref().expect("matching prompt should exist");
                let (abort_claim, deep_handle, deep_abort) = if unsettled {
                    self.cancelled.store(true, Ordering::Release);
                    record_terminal_kind(&self.terminal_kind, TerminalKind::Cancelled);
                    if let Ok(mut session) = self.conversation_session.lock() {
                        let _ = session.settle(
                            self.execution_id,
                            voxgolem_core::conversation::SettlementIntent::Cancelled,
                        );
                    }
                    repair_dropped_prompt_runtime(
                        &self.voice_pipeline_state,
                        self.voice_pipeline_config,
                    );
                    (
                        claim_prompt_abort(&self.abort_client, &self.prompt_cleanup),
                        claim_prompt_deep_handle(current),
                        claim_prompt_deep_abort(current),
                    )
                } else {
                    (None, None, None)
                };
                Some((
                    PromptPhysicalCleanup {
                        active: active.take().expect("matching prompt should exist"),
                        abort_claim,
                        deep_handle,
                        deep_abort,
                        cancel: unsettled,
                    },
                    unsettled,
                ))
            })
        };
        if let Some((cleanup, true)) = cleanup {
            cleanup.cancel_detached();
        } else if let Some((cleanup, false)) = cleanup {
            cleanup.active.completion_signal.notify_one();
        }
    }
}

impl ActivePromptGuard {
    fn finish(&self) {
        if self.armed.swap(false, Ordering::AcqRel) {
            let removed = if let Ok(_lifecycle) = self.lifecycle_gate.lock() {
                self.settled.store(true, Ordering::Release);
                clear_active_prompt(&self.active_prompt, &self.request_id, self.generation)
                    .ok()
                    .flatten()
            } else {
                None
            };
            if let Some(removed) = removed {
                removed.completion_signal.notify_one();
            }
        }
    }
}

#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
enum RuntimePhasePayload {
    Initializing,
    Sleeping,
    Listening,
    Processing,
    Executing,
    Error,
}

impl RuntimePhasePayload {
    fn as_str(&self) -> &'static str {
        match self {
            Self::Initializing => "initializing",
            Self::Sleeping => "sleeping",
            Self::Listening => "listening",
            Self::Processing => "processing",
            Self::Executing => "executing",
            Self::Error => "error",
        }
    }
}

#[derive(Clone, Debug, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum PromptExecutionEventPayload {
    Stage {
        stage: StagePayload,
        status: StageStatusPayload,
        detail: Option<String>,
    },
    Text {
        text: String,
    },
    Correction {
        stage: StagePayload,
        text: String,
        correction: String,
    },
    Reasoning {
        text: String,
    },
    Status {
        message: String,
    },
    Tool {
        tool: String,
        status: String,
        detail: String,
    },
    Sources {
        sources: Vec<SourcePayload>,
    },
    CustomDirectTimings {
        first_text_ms: u64,
        completed_ms: u64,
    },
    Error {
        message: String,
    },
    Completed {
        runtime_phase: RuntimePhasePayload,
    },
    Cancelled {
        runtime_phase: RuntimePhasePayload,
    },
}

#[derive(Clone, Copy, Debug, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
enum StagePayload {
    Instant,
    Deep,
    Review,
}

#[derive(Clone, Copy, Debug, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
enum StageStatusPayload {
    Queued,
    Running,
    Completed,
    Kept,
    Corrected,
    Failed,
}

#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
struct SourcePayload {
    url: String,
    title: String,
}

#[derive(Clone, Debug, Serialize)]
struct PartialTranscriptionEventPayload {
    session_id: partial_transcription::VoiceSessionId,
    revision: u64,
    text: String,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
enum CompletionSource {
    Typed,
    Voice,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct CompletionRequestContext {
    backend_revision: u64,
    client_revision: u64,
    source: CompletionSource,
    voice_session_id: Option<partial_transcription::VoiceSessionId>,
    prompt: String,
    started: Instant,
}

#[derive(Clone, Debug, Serialize)]
struct CompletionEventPayload {
    source: CompletionSource,
    revision: u64,
    voice_session_id: Option<partial_transcription::VoiceSessionId>,
    suffix: Option<String>,
}

struct PromptExecutionOutcome {
    events: Vec<PromptExecutionEventPayload>,
}

#[derive(Clone, Debug, Serialize, PartialEq)]
struct RuntimePhaseResponsePayload {
    runtime_phase: RuntimePhasePayload,
    transcription_ready_samples: Option<usize>,
    transcript_text: Option<String>,
    last_activity_ms: Option<u64>,
    heard_speech: bool,
    capturing_utterance: bool,
    preroll_samples: usize,
    utterance_samples: usize,
    telemetry: Option<RuntimeTelemetryPayload>,
}

#[derive(Clone, Debug, Serialize, PartialEq)]
struct RuntimeTelemetryPayload {
    frame_id: Option<String>,
    backend_ingest_started_ms: Option<u64>,
    backend_ingest_completed_ms: Option<u64>,
    wake_detected_ms: Option<u64>,
    wake_confidence: Option<f32>,
    transcription_started_ms: Option<u64>,
    transcription_completed_ms: Option<u64>,
}

#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
struct CueAssetPathsPayload {
    start_listening: String,
    stop_listening: String,
}

#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
struct PreparedVoiceCuesPayload {
    native_ready: bool,
}

type ResponseProfilePayload = voxgolem_core::ipc::ResponseProfile;
type InstantChoicePayload = voxgolem_core::ipc::InstantModelChoice;
type AgentChoicePayload = voxgolem_core::ipc::AgentModelChoice;

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
struct AssistantSettingsPayload {
    instant: InstantChoicePayload,
    deep: AgentChoicePayload,
    review: AgentChoicePayload,
    deep_enabled: bool,
    review_enabled: bool,
    prefetch: bool,
    completion: bool,
}

impl Default for AssistantSettingsPayload {
    fn default() -> Self {
        Self::from(&voxgolem_core::assistant::AssistantPolicy::default())
    }
}

impl From<AssistantSettingsPayload> for voxgolem_core::assistant::AssistantPolicy {
    fn from(settings: AssistantSettingsPayload) -> Self {
        Self {
            instant_model: settings.instant.into(),
            deep_model: settings.deep.into(),
            review_model: settings.review.into(),
            deep_enabled: settings.deep_enabled,
            review_enabled: settings.review_enabled,
            prefetch_enabled: settings.prefetch,
            completion_enabled: settings.completion,
        }
    }
}

impl From<&voxgolem_core::assistant::AssistantPolicy> for AssistantSettingsPayload {
    fn from(preferences: &voxgolem_core::assistant::AssistantPolicy) -> Self {
        Self {
            instant: preferences.instant_model.into(),
            deep: preferences.deep_model.into(),
            review: preferences.review_model.into(),
            deep_enabled: preferences.deep_enabled,
            review_enabled: preferences.review_enabled,
            prefetch: preferences.prefetch_enabled,
            completion: preferences.completion_enabled,
        }
    }
}

impl From<&voxgolem_core::ipc::ValidatedPreferences> for AssistantSettingsPayload {
    fn from(preferences: &voxgolem_core::ipc::ValidatedPreferences) -> Self {
        Self {
            instant: preferences.instant,
            deep: preferences.deep,
            review: preferences.review,
            deep_enabled: preferences.deep_enabled,
            review_enabled: preferences.review_enabled,
            prefetch: preferences.prefetch,
            completion: preferences.completion,
        }
    }
}

type UiTextSizePayload = voxgolem_core::ipc::UiTextSize;
type UiThemePayload = voxgolem_core::ipc::UiTheme;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct UiPreferencesState {
    theme: UiThemePayload,
    text_size: UiTextSizePayload,
}

type SpeechChoice = voxgolem_core::ipc::BoundedText<{ voxgolem_core::ipc::DISPLAY_TEXT_MAX_BYTES }>;

/// Compatibility command shape; publication uses the same canonical preference transaction.
#[derive(Clone, Debug, Deserialize, Serialize)]
struct AssistantSettingsCommandPayload {
    #[serde(flatten)]
    settings: AssistantSettingsPayload,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    web_enabled: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    speech_network_fallback: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    fast_mode: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    speech_language: Option<SpeechChoice>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    speech_tts_provider: Option<SpeechChoice>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    speech_tts_voice: Option<SpeechChoice>,
}

impl AssistantSettingsCommandPayload {
    fn apply_to(
        self,
        mut preferences: voxgolem_core::ipc::ValidatedPreferences,
    ) -> voxgolem_core::ipc::ValidatedPreferences {
        let policy: voxgolem_core::assistant::AssistantPolicy = self.settings.into();
        preferences.instant = policy.instant_model.into();
        preferences.deep = policy.deep_model.into();
        preferences.review = policy.review_model.into();
        preferences.deep_enabled = self.settings.deep_enabled;
        preferences.review_enabled = self.settings.review_enabled;
        preferences.prefetch = self.settings.prefetch;
        preferences.completion = self.settings.completion;
        if let Some(value) = self.web_enabled {
            preferences.web_enabled = value;
        }
        if let Some(value) = self.speech_network_fallback {
            preferences.speech_network_fallback = value;
        }
        if let Some(value) = self.fast_mode {
            preferences.fast_mode = value;
        }
        if let Some(value) = self.speech_language {
            preferences.speech_language = value;
        }
        if let Some(value) = self.speech_tts_provider {
            preferences.speech_tts_provider = value;
        }
        if let Some(value) = self.speech_tts_voice {
            preferences.speech_tts_voice = value;
        }
        preferences
    }
}

impl From<&voxgolem_core::ipc::ValidatedPreferences> for AssistantSettingsCommandPayload {
    fn from(preferences: &voxgolem_core::ipc::ValidatedPreferences) -> Self {
        Self {
            settings: AssistantSettingsPayload::from(preferences),
            web_enabled: Some(preferences.web_enabled),
            speech_network_fallback: Some(preferences.speech_network_fallback),
            fast_mode: Some(preferences.fast_mode),
            speech_language: Some(preferences.speech_language.clone()),
            speech_tts_provider: Some(preferences.speech_tts_provider.clone()),
            speech_tts_voice: Some(preferences.speech_tts_voice.clone()),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct NetworkPreferences {
    web_enabled: bool,
    // Pass-through only: desktop speech has no network fallback capability.
    speech_network_fallback: bool,
    fast_mode: bool,
    // Requested choices only; they do not establish desktop SDK/provider support.
    speech_language: SpeechChoice,
    speech_tts_provider: SpeechChoice,
    speech_tts_voice: SpeechChoice,
}

impl Default for NetworkPreferences {
    fn default() -> Self {
        Self {
            web_enabled: true,
            speech_network_fallback: true,
            fast_mode: false,
            speech_language: SpeechChoice::default(),
            speech_tts_provider: SpeechChoice::default(),
            speech_tts_voice: SpeechChoice::default(),
        }
    }
}

fn resolve_network_preferences(
    config_web_enabled: bool,
    persisted: &PersistedState,
) -> NetworkPreferences {
    NetworkPreferences {
        web_enabled: persisted.web_enabled.unwrap_or(config_web_enabled),
        speech_network_fallback: persisted.speech_network_fallback.unwrap_or(true),
        fast_mode: persisted.fast_mode.unwrap_or(false),
        speech_language: persisted.speech_language.clone(),
        speech_tts_provider: persisted.speech_tts_provider.clone(),
        speech_tts_voice: persisted.speech_tts_voice.clone(),
    }
}

#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
struct SwitchResponseProfilePayload {
    selected_response_profile: ResponseProfilePayload,
    supported_response_profiles: Vec<ResponseProfilePayload>,
}

#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
struct SetTtsEnabledPayload {
    enabled: bool,
    sample_rate_hz: u32,
}

#[derive(Clone, Debug, Serialize, PartialEq)]
struct SynthesizeLocalTtsPayload {
    duration_ms: u64,
}

#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
struct AudioInputDevicePayload {
    device_id: String,
    label: String,
}

#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
struct StartNativeMicrophonePayload {
    fell_back_to_default: bool,
}

#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
struct CapabilityPayload {
    id: &'static str,
    state: CapabilityStatePayload,
    reason: String,
    actual_provider: Option<&'static str>,
}

#[derive(Clone, Copy, Debug, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
enum CapabilityStatePayload {
    Available,
    Warming,
    NotConfigured,
    Unavailable,
    Failed,
}

#[derive(Clone, Debug, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum StartupStatePayload {
    WarmingModel {
        cue_asset_paths: CueAssetPathsPayload,
        runtime_phase: RuntimePhasePayload,
        voice_input_available: bool,
        voice_input_error: Option<String>,
        initial_silence_timeout_ms: u64,
        silence_timeout_ms: u64,
        message: String,
        selected_response_profile: ResponseProfilePayload,
        supported_response_profiles: Vec<ResponseProfilePayload>,
        prompt_cancellation_available: bool,
        tts_enabled: bool,
        tts_output_gain_db: f32,
        capabilities: Vec<CapabilityPayload>,
    },
    Ready {
        cue_asset_paths: CueAssetPathsPayload,
        runtime_phase: RuntimePhasePayload,
        voice_input_available: bool,
        voice_input_error: Option<String>,
        initial_silence_timeout_ms: u64,
        silence_timeout_ms: u64,
        selected_response_profile: ResponseProfilePayload,
        supported_response_profiles: Vec<ResponseProfilePayload>,
        prompt_cancellation_available: bool,
        tts_enabled: bool,
        tts_output_gain_db: f32,
        capabilities: Vec<CapabilityPayload>,
    },
    Error {
        message: String,
    },
}

#[derive(Clone, Debug, Serialize)]
struct SpeechServiceMetadataPayload {
    configured_engine: Option<&'static str>,
    runtime_engine: Option<&'static str>,
    configured_model: Option<&'static str>,
    configured_voice: Option<String>,
    configured_locale: Option<&'static str>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    available_voices: Vec<voxgolem_platform::neural_tts::Voice>,
    #[serde(skip_serializing_if = "Option::is_none")]
    incremental_audio: Option<bool>,
}

#[derive(Clone, Debug, Serialize)]
struct SpeechServicesMetadataPayload {
    stt: SpeechServiceMetadataPayload,
    tts: SpeechServiceMetadataPayload,
}

#[derive(Clone, Debug, Serialize)]
struct StartupSettingsPayload {
    #[serde(flatten)]
    state: StartupStatePayload,
    #[serde(skip_serializing_if = "Option::is_none")]
    speech_services: Option<SpeechServicesMetadataPayload>,
}

fn validated_ipc_text<const MAX_BYTES: usize>(
    value: &str,
) -> voxgolem_core::ipc::BoundedText<MAX_BYTES> {
    voxgolem_core::ipc::BoundedText::new(value)
        .expect("static desktop IPC metadata should fit its wire bound")
}

fn bounded_capability_reason(
    value: &str,
) -> voxgolem_core::ipc::BoundedText<{ voxgolem_core::ipc::DISPLAY_TEXT_MAX_BYTES }> {
    voxgolem_core::ipc::BoundedText::new(value)
        .unwrap_or_else(|_| validated_ipc_text("details omitted; see local logs"))
}

fn ipc_capabilities(startup_state: &StartupStatePayload) -> Vec<voxgolem_core::ipc::Capability> {
    let capabilities = match startup_state {
        StartupStatePayload::WarmingModel { capabilities, .. }
        | StartupStatePayload::Ready { capabilities, .. } => capabilities.clone(),
        StartupStatePayload::Error { message } => failed_capabilities(message.clone()),
    };
    capabilities
        .into_iter()
        .map(|capability| voxgolem_core::ipc::Capability {
            id: validated_ipc_text(capability.id),
            state: match capability.state {
                CapabilityStatePayload::Available => voxgolem_core::ipc::CapabilityState::Available,
                CapabilityStatePayload::Warming => voxgolem_core::ipc::CapabilityState::Warming,
                CapabilityStatePayload::NotConfigured => {
                    voxgolem_core::ipc::CapabilityState::NotConfigured
                }
                CapabilityStatePayload::Unavailable => {
                    voxgolem_core::ipc::CapabilityState::Unavailable
                }
                CapabilityStatePayload::Failed => voxgolem_core::ipc::CapabilityState::Failed,
            },
            reason: bounded_capability_reason(&capability.reason),
            actual_provider: capability.actual_provider.map(validated_ipc_text),
        })
        .collect()
}

fn ipc_model_options(
    capabilities: &[voxgolem_core::ipc::Capability],
) -> Vec<voxgolem_core::ipc::ModelOption> {
    InstantChoicePayload::ALL
        .into_iter()
        .map(|choice| {
            let capability = capabilities
                .iter()
                .find(|capability| capability.id.as_str() == choice.capability_id());
            let available = capability.is_some_and(|capability| {
                capability.state == voxgolem_core::ipc::CapabilityState::Available
            });
            voxgolem_core::ipc::ModelOption {
                id: validated_ipc_text(choice.as_str()),
                label: validated_ipc_text(choice.label()),
                available,
                unavailable_reason: (!available).then(|| {
                    capability.map_or_else(
                        || validated_ipc_text("not configured"),
                        |capability| capability.reason.clone(),
                    )
                }),
            }
        })
        .collect()
}

#[allow(clippy::too_many_arguments)]
fn build_ipc_app_snapshot(
    session_id: voxgolem_core::ipc::WireId,
    transcript: Vec<voxgolem_core::ipc::Turn>,
    active_request: Option<voxgolem_core::ipc::ActiveRequestSummary>,
    unsaved_result: Option<Arc<voxgolem_core::ipc::UnsavedResult>>,
    policy: &voxgolem_core::assistant::AssistantPolicy,
    runtime_phase: voxgolem_core::runtime::RuntimePhase,
    startup_state: &StartupStatePayload,
    response_profile: ResponseProfilePayload,
    ui_preferences: UiPreferencesState,
    network_preferences: NetworkPreferences,
) -> voxgolem_core::ipc::AppSnapshot {
    use voxgolem_core::assistant::InstantModel;
    use voxgolem_core::ipc;

    let capabilities = ipc_capabilities(startup_state);
    let tts_enabled = match startup_state {
        StartupStatePayload::WarmingModel { tts_enabled, .. }
        | StartupStatePayload::Ready { tts_enabled, .. } => *tts_enabled,
        StartupStatePayload::Error { .. } => false,
    };
    ipc::AppSnapshot {
        session_id,
        runtime_phase: runtime_phase.into(),
        transcript,
        active_request,
        unsaved_result,
        model_options: ipc_model_options(&capabilities),
        capabilities,
        preferences: ipc::ValidatedPreferences {
            web_enabled: network_preferences.web_enabled,
            speech_network_fallback: network_preferences.speech_network_fallback,
            fast_mode: network_preferences.fast_mode,
            speech_language: network_preferences.speech_language,
            speech_tts_provider: network_preferences.speech_tts_provider,
            speech_tts_voice: network_preferences.speech_tts_voice,
            instant: policy.instant_model.into(),
            deep: policy.deep_model.into(),
            review: policy.review_model.into(),
            deep_enabled: policy.deep_enabled,
            review_enabled: policy.review_enabled,
            prefetch: policy.prefetch_enabled,
            completion: policy.completion_enabled,
            response_profile: match policy.instant_model {
                InstantModel::LocalFast => ipc::ResponseProfile::Fast,
                InstantModel::LocalQuality => ipc::ResponseProfile::Quality,
                _ => match response_profile {
                    ResponseProfilePayload::Fast => ipc::ResponseProfile::Fast,
                    ResponseProfilePayload::Quality => ipc::ResponseProfile::Quality,
                },
            },
            tts_enabled,
            ui_theme: ui_preferences.theme,
            ui_text_size: ui_preferences.text_size,
        },
    }
}

fn ipc_command_error(message: &'static str) -> voxgolem_core::ipc::CommandError {
    voxgolem_core::ipc::CommandError::new(voxgolem_core::ipc::CommandErrorCode::Internal, message)
        .expect("static IPC command errors should fit the wire bound")
}

fn preference_command_error(
    code: voxgolem_core::ipc::CommandErrorCode,
    message: impl Into<String>,
) -> voxgolem_core::ipc::CommandError {
    let detail = message.into();
    eprintln!("preference update failed ({code:?}): {detail}");
    let display_message = match code {
        voxgolem_core::ipc::CommandErrorCode::InvalidInput => "invalid preference proposal",
        voxgolem_core::ipc::CommandErrorCode::Busy => "preference update is busy",
        voxgolem_core::ipc::CommandErrorCode::Unavailable => "requested preference is unavailable",
        voxgolem_core::ipc::CommandErrorCode::NotFound
        | voxgolem_core::ipc::CommandErrorCode::Internal => "preference update failed",
    };
    voxgolem_core::ipc::CommandError::new(code, display_message)
        .expect("static preference errors should fit the wire bound")
}

#[allow(clippy::too_many_arguments)]
fn publish_validated_preferences(
    state: &PreferencePublicationState,
    preferences: &voxgolem_core::ipc::ValidatedPreferences,
    requested_settings: AssistantSettingsPayload,
    requested_profile: ResponseProfilePayload,
    requested_ui: UiPreferencesState,
    assistant_changed: bool,
    tts_changed: bool,
    mut proposed_tts_runtime: Option<tts::LocalTtsRuntime>,
    llama_replacement: Option<voxgolem_platform::llama_cpp::LlamaCppRuntime>,
    profile_startup_state: Option<StartupStatePayload>,
    runtime_publication: Option<&RuntimePublicationToken>,
    publication: SettingsPublicationGuard,
) -> Result<(), voxgolem_core::ipc::CommandError> {
    use voxgolem_core::ipc::CommandErrorCode;

    let _lifecycle = state
        .lifecycle_gate
        .lock()
        .map_err(|_| ipc_command_error("lifecycle state is unavailable"))?;
    if state.exit_cleanup_started.load(Ordering::SeqCst)
        || runtime_publication.is_some_and(|token| {
            !runtime_startup_is_current(
                &token.exit_cleanup_started,
                &token.switch_generation,
                token.expected_generation,
            )
        })
    {
        return Err(preference_command_error(
            CommandErrorCode::Busy,
            "preference update was superseded",
        ));
    }
    let mut session = state
        .conversation_session
        .lock()
        .map_err(|_| ipc_command_error("conversation state is unavailable"))?;
    let mut selected_profile = state
        .selected_response_profile
        .lock()
        .map_err(|_| ipc_command_error("response profile state is unavailable"))?;
    let mut ui_preferences = state
        .ui_preferences
        .lock()
        .map_err(|_| ipc_command_error("interface preferences are unavailable"))?;
    let mut network_preferences = state
        .network_preferences
        .lock()
        .map_err(|_| ipc_command_error("network preferences are unavailable"))?;
    let mut startup_state = state
        .startup_state
        .lock()
        .map_err(|_| ipc_command_error("capability state is unavailable"))?;
    let mut native_reply = state
        .native_reply
        .lock()
        .map_err(|_| ipc_command_error("native speech owner unavailable"))?;
    let mut tts_runtime = state
        .local_tts_runtime
        .lock()
        .map_err(|_| ipc_command_error("local TTS runtime is unavailable"))?;
    let mut llama_runtime = state
        .llama_cpp_runtime
        .lock()
        .map_err(|_| ipc_command_error("local llama.cpp runtime is unavailable"))?;
    if session.has_active_execution() {
        return Err(preference_command_error(
            CommandErrorCode::Busy,
            "preferences cannot change while a prompt is active",
        ));
    }
    if tts_changed {
        let _ = native_reply.set_enabled(preferences.tts_enabled);
        if !preferences.tts_enabled {
            if let Ok(mut delivery) = state.native_speech_delivery.lock() {
                delivery.cancel();
            }
            state.native_speech_notify.notify_all();
        }
        if preferences.tts_enabled {
            state
                .tts_audio_playback
                .set_speech_enabled(true)
                .map_err(|_| ipc_command_error("failed to resume local TTS audio output"))?;
        } else {
            let mut playback = state
                .tts_playback
                .lock()
                .map_err(|_| ipc_command_error("TTS playback state is unavailable"))?;
            if state.tts_audio_playback.set_speech_enabled(false).is_err() {
                let _ = state.tts_audio_playback.set_speech_enabled(true);
                return Err(ipc_command_error(
                    "failed to suspend local TTS audio output",
                ));
            }
            if let Some(playback_id) = playback.current_id.take() {
                playback.latest_id = playback.latest_id.max(playback_id.saturating_add(1));
            }
        }
    }
    if assistant_changed {
        session
            .replace_policy(requested_settings.into())
            .map_err(|_| {
                preference_command_error(
                    CommandErrorCode::Busy,
                    "preferences cannot change while a prompt is active",
                )
            })?;
        state
            .assistant_settings_generation
            .fetch_add(1, Ordering::SeqCst);
    }
    *selected_profile = requested_profile;
    *ui_preferences = requested_ui;
    let speech_voice_changed = network_preferences.speech_tts_voice != preferences.speech_tts_voice;
    if let Some(runtime) = tts_runtime.as_ref() {
        // Validation already ran before persistence; publication cannot substitute an unknown voice.
        runtime
            .set_neural_voice(preferences.speech_tts_voice.as_str())
            .map_err(|_| ipc_command_error("selected Neural TTS voice is unavailable"))?;
    }
    if speech_voice_changed {
        state.voice_cue_cache.invalidate();
    }
    *network_preferences = NetworkPreferences {
        web_enabled: preferences.web_enabled,
        speech_network_fallback: preferences.speech_network_fallback,
        fast_mode: preferences.fast_mode,
        speech_language: preferences.speech_language.clone(),
        speech_tts_provider: preferences.speech_tts_provider.clone(),
        speech_tts_voice: preferences.speech_tts_voice.clone(),
    };
    let replaced_llama_runtime =
        llama_replacement.and_then(|runtime| llama_runtime.replace(runtime));
    if let Some(profile_startup_state) = profile_startup_state {
        merge_profile_startup_publication(&mut startup_state, profile_startup_state);
    }
    let mut replaced_tts_runtime = None;
    if tts_changed {
        if preferences.tts_enabled {
            if tts_runtime.is_none() {
                *tts_runtime = proposed_tts_runtime.take().map(Arc::new);
            }
        } else {
            if let Some(runtime) = tts_runtime.as_ref() {
                runtime.cancel_generation();
            }
            replaced_tts_runtime = tts_runtime.take();
        }
        let runtime_available = tts_runtime.is_some();
        if let StartupStatePayload::WarmingModel {
            capabilities,
            tts_enabled,
            ..
        }
        | StartupStatePayload::Ready {
            capabilities,
            tts_enabled,
            ..
        } = &mut *startup_state
        {
            *tts_enabled = preferences.tts_enabled;
            repair_tts_capability_from_status(
                capabilities,
                preferences.tts_enabled,
                runtime_available,
            );
        }
    }
    publication.finish();
    drop(llama_runtime);
    drop(tts_runtime);
    drop(startup_state);
    drop(ui_preferences);
    drop(network_preferences);
    drop(selected_profile);
    drop(session);
    drop(_lifecycle);
    drop(replaced_llama_runtime);
    drop(replaced_tts_runtime);
    Ok(())
}

fn publish_preference_startup_failure(
    state: &PreferencePublicationState,
    startup_failure: StartupStatePayload,
    runtime_publication: &RuntimePublicationToken,
    publication: SettingsPublicationGuard,
) -> Result<(), voxgolem_core::ipc::CommandError> {
    let _lifecycle = state
        .lifecycle_gate
        .lock()
        .map_err(|_| ipc_command_error("lifecycle state is unavailable"))?;
    if !runtime_startup_is_current(
        &runtime_publication.exit_cleanup_started,
        &runtime_publication.switch_generation,
        runtime_publication.expected_generation,
    ) {
        return Err(preference_command_error(
            voxgolem_core::ipc::CommandErrorCode::Busy,
            "preference update was superseded",
        ));
    }
    let mut startup_state = state
        .startup_state
        .lock()
        .map_err(|_| ipc_command_error("capability state is unavailable"))?;
    merge_profile_startup_publication(&mut startup_state, startup_failure);
    publication.finish();
    Ok(())
}

fn clear_disabled_completion_after_publication(
    state: &PreferencePublicationState,
) -> Result<(), String> {
    let _lifecycle = state
        .completion_lifecycle_lock
        .lock()
        .map_err(|_| String::from("completion lifecycle lock is poisoned"))?;
    clear_completion_request_resources(
        &state.completion_request,
        &state.completion_context,
        &state.completion_update_guard,
        false,
    )?;
    invalidate_prefetch_state(
        &state.prefetch_generation,
        &state.prefetch_task,
        &state.prefetch_cache,
    )
}

fn ensure_app_running(exit_cleanup_started: &AtomicBool) -> Result<(), String> {
    if exit_cleanup_started.load(Ordering::SeqCst) {
        Err(String::from("application shutdown is in progress"))
    } else {
        Ok(())
    }
}

async fn lock_live_settings_operation(
    app_state: &AppState,
) -> Result<tokio::sync::OwnedMutexGuard<()>, String> {
    ensure_app_running(&app_state.exit_cleanup_started)?;
    let guard = Arc::clone(&app_state.settings_operation_lock)
        .lock_owned()
        .await;
    ensure_app_running(&app_state.exit_cleanup_started)?;
    Ok(guard)
}

#[tauri::command]
async fn get_app_snapshot(
    app: tauri::AppHandle,
) -> Result<voxgolem_core::ipc::AppSnapshot, voxgolem_core::ipc::CommandError> {
    spawn_runtime_blocking(move || {
        let state = app.state::<AppState>();
        let _lease = begin_update_sensitive_operation(&state.update_installation_gate)
            .map_err(|_| ipc_command_error("snapshot unavailable during update"))?;
        get_app_snapshot_from_state(&state)
    })
    .await
    .map_err(|_| ipc_command_error("snapshot worker failed"))?
}

#[tauri::command]
async fn read_desktop_runtime(
    since_revision: Option<u64>,
    app: tauri::AppHandle,
    app_state: tauri::State<'_, AppState>,
) -> Result<desktop_observation::ReadDesktopRuntimePayload, String> {
    if since_revision.is_none() {
        desktop_voice_adapter::publish_voice(&app, None);
    }
    app_state
        .native_observation
        .lock()
        .map(|mut observer| observer.read(since_revision))
        .map_err(|_| String::from("Native desktop observation is unavailable"))
}

#[tauri::command]
async fn get_desktop_request_owner(
    request_id: String,
    execution_id: voxgolem_core::ipc::ExecutionId,
    app_state: tauri::State<'_, AppState>,
) -> Result<Option<&'static str>, String> {
    get_desktop_request_owner_from_state(&app_state, &request_id, &execution_id)
}

fn get_desktop_request_owner_from_state(
    app_state: &AppState,
    request_id: &str,
    execution_id: &voxgolem_core::ipc::ExecutionId,
) -> Result<Option<&'static str>, String> {
    let _publication = app_state
        .prompt_publication_gate
        .lock()
        .map_err(|_| String::from("prompt publication unavailable"))?;
    let _lifecycle = app_state
        .lifecycle_gate
        .lock()
        .map_err(|_| String::from("lifecycle unavailable"))?;
    let active = app_state
        .active_prompt
        .lock()
        .map_err(|_| String::from("active request unavailable"))?;
    Ok(active
        .as_ref()
        .filter(|active| {
            active.request_id == request_id && ipc_execution_matches(active, execution_id)
        })
        .map(|active| {
            if active.native_owned.load(Ordering::Acquire) {
                "native_voice"
            } else {
                "renderer"
            }
        }))
}

fn ipc_execution_matches(active: &ActivePrompt, wire: &voxgolem_core::ipc::ExecutionId) -> bool {
    active
        .pinned
        .as_ref()
        .is_some_and(|pinned| pinned.wire_execution == *wire)
}

#[tauri::command]
async fn set_voice_auto_stop(
    enabled: bool,
    app: tauri::AppHandle,
    app_state: tauri::State<'_, AppState>,
) -> Result<bool, String> {
    let _operation = begin_update_sensitive_operation(&app_state.update_installation_gate)?;
    {
        let _lifecycle = app_state
            .lifecycle_gate
            .lock()
            .map_err(|_| String::from("voice lifecycle unavailable"))?;
        ensure_app_running(&app_state.exit_cleanup_started)?;
        app_state.voice_auto_stop.store(enabled, Ordering::Release);
    }
    desktop_voice_adapter::publish_voice(&app, None);
    Ok(enabled)
}

fn get_app_snapshot_from_state(
    app_state: &AppState,
) -> Result<voxgolem_core::ipc::AppSnapshot, voxgolem_core::ipc::CommandError> {
    chatgpt_auth::refresh(app_state);
    let mut durable = app_state
        .durable_store
        .lock()
        .map_err(|_| ipc_command_error("conversation storage unavailable"))?;
    let store = durable
        .ensure_store()
        .map_err(|_| ipc_command_error("conversation storage unavailable"))?;
    let selected = store
        .selection()
        .map_err(|_| ipc_command_error("conversation selection unavailable"))?;
    let session_id = selected
        .conversation
        .as_ref()
        .map(voxgolem_core::ipc::WireId::from_operation_id)
        .transpose()
        .map_err(|_| ipc_command_error("conversation identity unavailable"))?
        .unwrap_or_else(|| 0.into());
    let transcript = if let Some(conversation) = selected.conversation {
        store
            .context(
                conversation,
                selected.selected_head,
                voxgolem_core::conversation::MAX_COMMITTED_TEXT_BYTES,
            )
            .map_err(|_| ipc_command_error("conversation projection unavailable"))?
            .turns
            .iter()
            .map(|record| {
                voxgolem_core::ipc::turn_from_record(record, None)
                    .map_err(|_| ipc_command_error("conversation turn unavailable"))
            })
            .collect::<Result<Vec<_>, _>>()?
    } else {
        Vec::new()
    };
    let _lifecycle = app_state
        .lifecycle_gate
        .lock()
        .map_err(|_| ipc_command_error("lifecycle state is unavailable"))?;
    let runtime_phase = app_state
        .voice_pipeline_state
        .lock()
        .map_err(|_| ipc_command_error("runtime state is unavailable"))?
        .session()
        .runtime()
        .phase();
    let startup_state = app_state
        .startup_state
        .lock()
        .map_err(|_| ipc_command_error("capability state is unavailable"))?
        .clone();
    let response_profile = *app_state
        .selected_response_profile
        .lock()
        .map_err(|_| ipc_command_error("response profile state is unavailable"))?;
    let ui_preferences = *app_state
        .ui_preferences
        .lock()
        .map_err(|_| ipc_command_error("interface preferences are unavailable"))?;
    let active = app_state
        .active_prompt
        .lock()
        .map_err(|_| ipc_command_error("active request unavailable"))?;
    let session = app_state
        .conversation_session
        .lock()
        .map_err(|_| ipc_command_error("conversation state is unavailable"))?;
    let active_request = active.as_ref().and_then(|active| {
        active
            .pinned
            .as_ref()
            .map(|pinned| voxgolem_core::ipc::ActiveRequestSummary {
                execution_id: pinned.wire_execution.clone(),
                request_id: active.request_id.clone(),
                prompt: session.active_prompt().unwrap_or_default().into(),
            })
    });
    let unsaved_result = app_state
        .unsaved_result
        .lock()
        .map_err(|_| ipc_command_error("unsaved result unavailable"))?
        .clone();
    Ok(build_ipc_app_snapshot(
        session_id,
        transcript,
        active_request,
        unsaved_result,
        session.policy(),
        runtime_phase,
        &startup_state,
        response_profile,
        ui_preferences,
        app_state
            .network_preferences
            .lock()
            .map_err(|_| ipc_command_error("network preferences are unavailable"))?
            .clone(),
    ))
}

#[tauri::command]
async fn set_preferences(
    app: tauri::AppHandle,
    preferences: voxgolem_core::ipc::ValidatedPreferences,
    app_state: tauri::State<'_, AppState>,
) -> Result<voxgolem_core::ipc::ValidatedPreferences, voxgolem_core::ipc::CommandError> {
    let result = set_preferences_from_state(preferences, &app_state).await?;
    spawn_custom_and_web_prewarm(&app);
    desktop_voice_adapter::prepare_cues(&app);
    Ok(result)
}

async fn set_preferences_from_state(
    preferences: voxgolem_core::ipc::ValidatedPreferences,
    app_state: &AppState,
) -> Result<voxgolem_core::ipc::ValidatedPreferences, voxgolem_core::ipc::CommandError> {
    update_preferences_from_state(app_state, |_| preferences).await
}

async fn update_preferences_from_state(
    app_state: &AppState,
    proposal: impl FnOnce(
        voxgolem_core::ipc::ValidatedPreferences,
    ) -> voxgolem_core::ipc::ValidatedPreferences,
) -> Result<voxgolem_core::ipc::ValidatedPreferences, voxgolem_core::ipc::CommandError> {
    use voxgolem_core::ipc::CommandErrorCode;

    let _update_guard = begin_update_sensitive_operation(&app_state.update_installation_gate)
        .map_err(|error| preference_command_error(CommandErrorCode::Busy, error))?;
    let settings_operation = lock_live_settings_operation(app_state)
        .await
        .map_err(|error| preference_command_error(CommandErrorCode::Unavailable, error))?;
    let _tts_operation = app_state.tts_operation_lock.lock().await;
    ensure_app_running(&app_state.exit_cleanup_started)
        .map_err(|error| preference_command_error(CommandErrorCode::Unavailable, error))?;
    let previous = get_app_snapshot_from_state(app_state)?.preferences;
    let preferences = proposal(previous.clone());
    if let Some(runtime) = app_state
        .local_tts_runtime
        .lock()
        .map_err(|_| ipc_command_error("speech runtime unavailable"))?
        .as_ref()
    {
        let client = runtime.neural_client();
        let provider = preferences.speech_tts_provider.as_str();
        if (!provider.is_empty() && provider != "neural")
            || client
                .capabilities()
                .resolve_voice(preferences.speech_tts_voice.as_str())
                .is_none()
        {
            return Err(ipc_command_error(
                "selected Neural TTS voice is unavailable",
            ));
        }
    }
    let requested_persisted = PersistedState::from(&preferences);
    let requested_settings = requested_persisted
        .assistant_settings
        .expect("canonical preferences always contain assistant settings");
    let requested_profile = requested_persisted
        .selected_response_profile
        .expect("canonical preferences always contain a response profile");
    let required_local_profile = match preferences.instant {
        voxgolem_core::ipc::InstantModelChoice::LocalFast => {
            Some(voxgolem_core::ipc::ResponseProfile::Fast)
        }
        voxgolem_core::ipc::InstantModelChoice::LocalQuality => {
            Some(voxgolem_core::ipc::ResponseProfile::Quality)
        }
        _ => None,
    };
    if required_local_profile.is_some_and(|profile| profile != preferences.response_profile) {
        return Err(preference_command_error(
            CommandErrorCode::InvalidInput,
            "local instant model and response profile must match",
        ));
    }
    let requested_ui = UiPreferencesState {
        theme: requested_persisted
            .ui_theme
            .expect("canonical preferences always contain a UI theme"),
        text_size: requested_persisted
            .ui_text_size
            .expect("canonical preferences always contain a UI text size"),
    };
    let current_profile = *app_state
        .selected_response_profile
        .lock()
        .map_err(|_| ipc_command_error("response profile state is unavailable"))?;
    let profile_changed = requested_profile != current_profile;
    if profile_changed {
        if !app_state
            .supported_response_profiles
            .contains(&requested_profile)
        {
            return Err(preference_command_error(
                CommandErrorCode::InvalidInput,
                format!(
                    "response profile `{}` is not supported",
                    requested_profile.as_str()
                ),
            ));
        }
        ensure_startup_ready_for_profile_switch(&app_state.startup_state)
            .map_err(|error| preference_command_error(CommandErrorCode::Unavailable, error))?;
        ensure_response_profile_switch_runtime_is_idle(&app_state.voice_pipeline_state)
            .map_err(|error| preference_command_error(CommandErrorCode::Busy, error))?;
        invalidate_and_wait_for_prefetch(app_state)
            .await
            .map_err(|error| preference_command_error(CommandErrorCode::Internal, error))?;
    }
    let tts_changed = preferences.tts_enabled != previous.tts_enabled;
    let mut proposed_tts_runtime = if tts_changed && preferences.tts_enabled {
        let config = app_state.runtime_config.as_ref().ok_or_else(|| {
            preference_command_error(CommandErrorCode::Unavailable, "TTS is not configured")
        })?;
        let operation_generation = app_state
            .tts_startup_generation
            .fetch_add(1, Ordering::SeqCst)
            .saturating_add(1);
        let current_runtime_present = app_state
            .local_tts_runtime
            .lock()
            .map_err(|_| ipc_command_error("local TTS runtime is unavailable"))?
            .is_some();
        prepare_tts_runtime(
            true,
            current_runtime_present,
            &config.local_tts,
            Arc::clone(&app_state.telemetry_sink),
            operation_generation,
            &app_state.tts_startup_generation,
        )
        .await
        .map_err(|error| preference_command_error(CommandErrorCode::Unavailable, error))?
    } else {
        None
    };

    if let Some(runtime) = proposed_tts_runtime.as_ref() {
        runtime
            .set_neural_voice(preferences.speech_tts_voice.as_str())
            .map_err(|error| preference_command_error(CommandErrorCode::Unavailable, error))?;
    }

    let previous_settings = AssistantSettingsPayload::from(&previous);
    let assistant_changed = requested_settings != previous_settings;
    let _backend_operation = if assistant_changed || profile_changed {
        Some(
            lock_ready_response_backend_operation(
                &app_state.response_backend_operation_lock,
                &app_state.startup_state,
            )
            .map_err(|error| preference_command_error(CommandErrorCode::Unavailable, error))?,
        )
    } else {
        None
    };
    let mut profile_spec = if profile_changed {
        let config = app_state.runtime_config.as_ref().ok_or_else(|| {
            preference_command_error(
                CommandErrorCode::Unavailable,
                "response backend is not configured",
            )
        })?;
        let voxgolem_core::config::ResponseBackendConfig::LlamaCpp {
            server_path,
            host,
            port,
            fast_model_path,
            quality_model_path,
        } = &config.response_backend
        else {
            return Err(preference_command_error(
                CommandErrorCode::Unavailable,
                "response profile changes require a managed llama.cpp backend",
            ));
        };
        if app_state
            .llama_cpp_runtime
            .lock()
            .map_err(|_| ipc_command_error("local llama.cpp runtime is unavailable"))?
            .as_ref()
            .is_some_and(|runtime| !runtime.is_owned())
        {
            return Err(preference_command_error(
                CommandErrorCode::Unavailable,
                "response profile cannot change while using an externally managed llama.cpp runtime",
            ));
        }
        let requested_model_path = model_path_for_profile(
            requested_profile,
            fast_model_path,
            quality_model_path.as_ref(),
        )
        .map_err(|error| preference_command_error(CommandErrorCode::InvalidInput, error))?
        .to_path_buf();
        let fallback_model_path = model_path_for_profile(
            current_profile,
            fast_model_path,
            quality_model_path.as_ref(),
        )
        .map_err(|error| preference_command_error(CommandErrorCode::InvalidInput, error))?
        .to_path_buf();
        Some(LlamaPreferenceChangeSpec {
            requested_spec: voxgolem_platform::llama_cpp::LlamaCppServerSpec::new(
                server_path.clone(),
                requested_model_path,
                host.clone(),
                *port,
                LLAMA_CPP_MODEL_ALIAS,
            ),
            fallback_spec: voxgolem_platform::llama_cpp::LlamaCppServerSpec::new(
                server_path.clone(),
                fallback_model_path,
                host.clone(),
                *port,
                LLAMA_CPP_MODEL_ALIAS,
            ),
            startup_snapshot: None,
            inference_policy: config
                .llama_cpp
                .as_ref()
                .map(|llama| platform_inference_policy(llama.inference_provider))
                .unwrap_or(voxgolem_platform::inference::InferencePolicy::Auto),
            startup_cancellation:
                voxgolem_platform::llama_cpp::LlamaCppStartupCancellation::default(),
        })
    } else {
        None
    };

    let publication = {
        let _lifecycle = app_state
            .lifecycle_gate
            .lock()
            .map_err(|_| ipc_command_error("lifecycle state is unavailable"))?;
        let session = app_state
            .conversation_session
            .lock()
            .map_err(|_| ipc_command_error("conversation state is unavailable"))?;
        if session.has_active_execution() {
            return Err(preference_command_error(
                CommandErrorCode::Busy,
                "preferences cannot change while a prompt is active",
            ));
        }
        if assistant_changed {
            ensure_assistant_settings_available(
                &requested_settings,
                &previous_settings,
                &app_state.startup_state,
            )
            .map_err(|error| preference_command_error(CommandErrorCode::Unavailable, error))?;
        }
        if let Some(profile_spec) = &mut profile_spec {
            ensure_response_profile_switch_runtime_is_idle(&app_state.voice_pipeline_state)
                .map_err(|error| preference_command_error(CommandErrorCode::Busy, error))?;
            let latest_startup = startup_snapshot_for_profile_switch(
                &app_state.startup_state,
                requested_profile,
                app_state.supported_response_profiles.clone(),
            )
            .map_err(|error| preference_command_error(CommandErrorCode::Unavailable, error))?;
            *app_state
                .startup_state
                .lock()
                .map_err(|_| ipc_command_error("capability state is unavailable"))? =
                startup_warming_state_from_snapshot(&latest_startup, requested_profile);
            profile_spec.startup_snapshot = Some(latest_startup);
        }
        app_state
            .settings_publication_in_progress
            .store(true, Ordering::Release);
        let publication = SettingsPublicationGuard {
            in_progress: Arc::clone(&app_state.settings_publication_in_progress),
            armed: true,
        };
        invalidate_prefetch(app_state)
            .map_err(|error| preference_command_error(CommandErrorCode::Internal, error))?;
        publication
    };
    drop(_backend_operation);

    if let Some(profile_spec) = profile_spec {
        let result = execute_llama_preference_change(
            app_state,
            settings_operation,
            publication,
            preferences.clone(),
            previous.clone(),
            requested_settings,
            requested_profile,
            requested_ui,
            assistant_changed,
            tts_changed,
            proposed_tts_runtime,
            current_profile,
            profile_spec,
        )
        .await;
        return result;
    }
    let _settings_operation = settings_operation;

    let previous_persisted = match persist_validated_preferences(&preferences) {
        Ok(previous) => previous,
        Err(error) => {
            if let Some(mut runtime) = proposed_tts_runtime.take() {
                runtime.shutdown_owned();
            }
            return Err(preference_command_error(CommandErrorCode::Internal, error));
        }
    };
    let publish_result = publish_validated_preferences(
        &PreferencePublicationState::new(app_state),
        &preferences,
        requested_settings,
        requested_profile,
        requested_ui,
        assistant_changed,
        tts_changed,
        proposed_tts_runtime.take(),
        None,
        None,
        None,
        publication,
    );
    if let Err(error) = publish_result {
        if let Err(rollback_error) = restore_persisted_state(previous_persisted, &preferences) {
            eprintln!("failed to roll back unpublished preferences: {rollback_error}");
        }
        return Err(error);
    }
    if let Err(error) = invalidate_prefetch(app_state) {
        eprintln!("failed to invalidate prefetch after preference update: {error}");
    }
    if previous.completion && !preferences.completion {
        if let Err(error) = clear_completion_state(app_state) {
            eprintln!("failed to clear disabled completion state: {error}");
        }
    }
    Ok(preferences)
}

#[allow(clippy::too_many_arguments)]
async fn execute_llama_preference_change(
    app_state: &AppState,
    settings_operation: tokio::sync::OwnedMutexGuard<()>,
    publication: SettingsPublicationGuard,
    preferences: voxgolem_core::ipc::ValidatedPreferences,
    previous: voxgolem_core::ipc::ValidatedPreferences,
    requested_settings: AssistantSettingsPayload,
    requested_profile: ResponseProfilePayload,
    requested_ui: UiPreferencesState,
    assistant_changed: bool,
    tts_changed: bool,
    proposed_tts_runtime: Option<tts::LocalTtsRuntime>,
    current_profile: ResponseProfilePayload,
    profile_spec: LlamaPreferenceChangeSpec,
) -> Result<voxgolem_core::ipc::ValidatedPreferences, voxgolem_core::ipc::CommandError> {
    use voxgolem_core::ipc::CommandErrorCode;

    ensure_app_running(&app_state.exit_cleanup_started)
        .map_err(|error| preference_command_error(CommandErrorCode::Unavailable, error))?;
    let switch_generation = app_state
        .response_profile_switch_generation
        .fetch_add(1, Ordering::SeqCst)
        .saturating_add(1);
    let previous_runtime = app_state
        .llama_cpp_runtime
        .lock()
        .map_err(|_| ipc_command_error("local llama.cpp runtime is unavailable"))?
        .take();
    let publication_state = PreferencePublicationState::new(app_state);
    let response_profile_switch_generation =
        Arc::clone(&app_state.response_profile_switch_generation);
    let exit_cleanup_started = Arc::clone(&app_state.exit_cleanup_started);
    let worker_cancellation = profile_spec.startup_cancellation.clone();
    let registry_cancellation = profile_spec.startup_cancellation.clone();
    let startup_snapshot = profile_spec
        .startup_snapshot
        .expect("profile startup snapshot must be reserved before worker launch");
    let (result_tx, result_rx) = tokio::sync::oneshot::channel();
    let worker = spawn_runtime_worker(move || {
        let _settings_operation = settings_operation;
        let mut publication = Some(publication);
        let mut proposed_tts_runtime = proposed_tts_runtime;
        let mut persisted_rollback = None;
        let replacement = replace_owned_runtime_transaction(
            previous_runtime,
            (profile_spec.requested_spec, profile_spec.fallback_spec),
            voxgolem_platform::llama_cpp::LlamaCppRuntime::is_owned,
            || {
                runtime_startup_is_current(
                    &exit_cleanup_started,
                    &response_profile_switch_generation,
                    switch_generation,
                )
            },
            voxgolem_platform::llama_cpp::LlamaCppRuntime::shutdown_owned,
            |spec| {
                voxgolem_platform::llama_cpp::LlamaCppRuntime::start_with_policy_cancellation(
                    spec,
                    profile_spec.inference_policy,
                    worker_cancellation.clone(),
                )
                .join()
                .unwrap_or_else(|_| {
                    Err(voxgolem_platform::llama_cpp::LlamaCppRuntimeError::StartupCancelled)
                })
            },
            |_| {
                persisted_rollback = Some(persist_validated_preferences(&preferences)?);
                Ok(())
            },
        );
        let runtime_publication = RuntimePublicationToken {
            exit_cleanup_started: Arc::clone(&exit_cleanup_started),
            switch_generation: Arc::clone(&response_profile_switch_generation),
            expected_generation: switch_generation,
        };
        let result = match replacement {
            RuntimeReplacement::Applied { runtime, value: () } => {
                let previous_persisted = persisted_rollback
                    .take()
                    .expect("applied preferences must retain their rollback state");
                if !runtime_startup_is_current(
                    &exit_cleanup_started,
                    &response_profile_switch_generation,
                    switch_generation,
                ) {
                    if let Err(error) = restore_persisted_state(previous_persisted, &preferences) {
                        eprintln!("failed to roll back superseded preferences: {error}");
                    }
                    Err(preference_command_error(
                        CommandErrorCode::Busy,
                        "preference update was superseded",
                    ))
                } else {
                    let actual_provider = actual_inference_provider_name(runtime.actual_provider());
                    let mut ready_snapshot = startup_snapshot.clone();
                    if let Some(capability) =
                        ready_snapshot.capabilities.iter_mut().find(|capability| {
                            capability.id
                                == if requested_profile == ResponseProfilePayload::Quality {
                                    "local_quality"
                                } else {
                                    "local_fast"
                                }
                        })
                    {
                        capability.state = CapabilityStatePayload::Available;
                        capability.reason = String::from("ready");
                        capability.actual_provider = Some(actual_provider);
                    }
                    let ready_state =
                        startup_ready_state_from_snapshot(&ready_snapshot, requested_profile);
                    match publish_validated_preferences(
                        &publication_state,
                        &preferences,
                        requested_settings,
                        requested_profile,
                        requested_ui,
                        assistant_changed,
                        tts_changed,
                        proposed_tts_runtime.take(),
                        Some(runtime),
                        Some(ready_state),
                        Some(&runtime_publication),
                        publication.take().expect("preference publication guard"),
                    ) {
                        Ok(()) => {
                            let cleanup = if previous.completion && !preferences.completion {
                                clear_disabled_completion_after_publication(&publication_state)
                            } else {
                                invalidate_prefetch_state(
                                    &publication_state.prefetch_generation,
                                    &publication_state.prefetch_task,
                                    &publication_state.prefetch_cache,
                                )
                            };
                            if let Err(error) = cleanup {
                                eprintln!(
                                    "failed to clean runtime state after preference update: {error}"
                                );
                            }
                            Ok(preferences.clone())
                        }
                        Err(error) => {
                            if let Err(rollback_error) =
                                restore_persisted_state(previous_persisted, &preferences)
                            {
                                eprintln!(
                                    "failed to roll back unpublished preferences: {rollback_error}"
                                );
                            }
                            Err(error)
                        }
                    }
                }
            }
            RuntimeReplacement::Restored { runtime, error } => {
                let actual_provider = actual_inference_provider_name(runtime.actual_provider());
                let mut ready_snapshot = startup_snapshot.clone();
                update_restored_profile_capabilities(
                    &mut ready_snapshot.capabilities,
                    requested_profile,
                    current_profile,
                    &error,
                    actual_provider,
                );
                let previous_persisted = PersistedState::from(&previous);
                let previous_ui = UiPreferencesState {
                    theme: previous_persisted
                        .ui_theme
                        .expect("canonical preferences contain a UI theme"),
                    text_size: previous_persisted
                        .ui_text_size
                        .expect("canonical preferences contain a UI text size"),
                };
                let restored = publish_validated_preferences(
                    &publication_state,
                    &previous,
                    AssistantSettingsPayload::from(&previous),
                    current_profile,
                    previous_ui,
                    false,
                    false,
                    None,
                    Some(runtime),
                    Some(startup_ready_state_from_snapshot(
                        &ready_snapshot,
                        current_profile,
                    )),
                    Some(&runtime_publication),
                    publication.take().expect("preference publication guard"),
                );
                match restored {
                    Ok(()) => Err(preference_command_error(
                        CommandErrorCode::Unavailable,
                        error,
                    )),
                    Err(error) => Err(error),
                }
            }
            RuntimeReplacement::PreparationRestored { runtime, error } => {
                eprintln!("failed to persist requested preferences: {error}");
                let actual_provider = actual_inference_provider_name(runtime.actual_provider());
                let mut ready_snapshot = startup_snapshot.clone();
                update_restored_profile_capabilities(
                    &mut ready_snapshot.capabilities,
                    current_profile,
                    current_profile,
                    "preference persistence failed",
                    actual_provider,
                );
                let previous_persisted = PersistedState::from(&previous);
                let previous_ui = UiPreferencesState {
                    theme: previous_persisted
                        .ui_theme
                        .expect("canonical preferences contain a UI theme"),
                    text_size: previous_persisted
                        .ui_text_size
                        .expect("canonical preferences contain a UI text size"),
                };
                let restored = publish_validated_preferences(
                    &publication_state,
                    &previous,
                    AssistantSettingsPayload::from(&previous),
                    current_profile,
                    previous_ui,
                    false,
                    false,
                    None,
                    Some(runtime),
                    Some(startup_ready_state_from_snapshot(
                        &ready_snapshot,
                        current_profile,
                    )),
                    Some(&runtime_publication),
                    publication.take().expect("preference publication guard"),
                );
                match restored {
                    Ok(()) => Err(preference_command_error(CommandErrorCode::Internal, error)),
                    Err(error) => Err(error),
                }
            }
            RuntimeReplacement::RestoreFailed {
                error,
                restore_error,
            } => {
                let failure = startup_state_after_profile_restore_failure(
                    &startup_snapshot,
                    requested_profile,
                    current_profile,
                    &error,
                    &restore_error,
                );
                match publish_preference_startup_failure(
                    &publication_state,
                    failure,
                    &runtime_publication,
                    publication.take().expect("preference publication guard"),
                ) {
                    Ok(()) => Err(preference_command_error(
                        CommandErrorCode::Unavailable,
                        format!(
                            "failed to start requested profile: {error}; failed to restore previous profile: {restore_error}"
                        ),
                    )),
                    Err(error) => Err(error),
                }
            }
            RuntimeReplacement::PreparationRestoreFailed {
                error,
                restore_error,
            } => {
                let failure = startup_state_after_preparation_restore_failure(
                    &startup_snapshot,
                    current_profile,
                    &error,
                    &restore_error,
                );
                match publish_preference_startup_failure(
                    &publication_state,
                    failure,
                    &runtime_publication,
                    publication.take().expect("preference publication guard"),
                ) {
                    Ok(()) => Err(preference_command_error(CommandErrorCode::Internal, error)),
                    Err(error) => Err(error),
                }
            }
            RuntimeReplacement::PreparationRejectedStartedExternal { error } => {
                let failure = startup_state_after_preparation_restore_failure(
                    &startup_snapshot,
                    current_profile,
                    &error,
                    "an externally managed llama.cpp runtime cannot restore the previous profile",
                );
                match publish_preference_startup_failure(
                    &publication_state,
                    failure,
                    &runtime_publication,
                    publication.take().expect("preference publication guard"),
                ) {
                    Ok(()) => Err(preference_command_error(CommandErrorCode::Internal, error)),
                    Err(error) => Err(error),
                }
            }
            RuntimeReplacement::Superseded => {
                if let Some(previous_persisted) = persisted_rollback.take() {
                    if let Err(error) = restore_persisted_state(previous_persisted, &preferences) {
                        eprintln!("failed to roll back superseded preferences: {error}");
                    }
                }
                Err(preference_command_error(
                    CommandErrorCode::Busy,
                    "preference update was superseded",
                ))
            }
            RuntimeReplacement::RejectedExistingExternal { runtime } => {
                let actual_provider = actual_inference_provider_name(runtime.actual_provider());
                let mut ready_snapshot = startup_snapshot.clone();
                update_restored_profile_capabilities(
                    &mut ready_snapshot.capabilities,
                    requested_profile,
                    current_profile,
                    "response profile cannot change while using an externally managed llama.cpp runtime",
                    actual_provider,
                );
                let previous_persisted = PersistedState::from(&previous);
                let previous_ui = UiPreferencesState {
                    theme: previous_persisted
                        .ui_theme
                        .expect("canonical preferences contain a UI theme"),
                    text_size: previous_persisted
                        .ui_text_size
                        .expect("canonical preferences contain a UI text size"),
                };
                let restored = publish_validated_preferences(
                    &publication_state,
                    &previous,
                    AssistantSettingsPayload::from(&previous),
                    current_profile,
                    previous_ui,
                    false,
                    false,
                    None,
                    Some(runtime),
                    Some(startup_ready_state_from_snapshot(
                        &ready_snapshot,
                        current_profile,
                    )),
                    Some(&runtime_publication),
                    publication.take().expect("preference publication guard"),
                );
                match restored {
                    Ok(()) => Err(preference_command_error(
                        CommandErrorCode::Unavailable,
                        "response profile cannot change while using an externally managed llama.cpp runtime",
                    )),
                    Err(error) => Err(error),
                }
            }
            RuntimeReplacement::RejectedStartedExternal => {
                let failure = startup_state_after_profile_restore_failure(
                    &startup_snapshot,
                    requested_profile,
                    current_profile,
                    "an externally managed llama.cpp runtime cannot satisfy the requested profile",
                    "an externally managed llama.cpp runtime cannot restore the previous profile",
                );
                match publish_preference_startup_failure(
                    &publication_state,
                    failure,
                    &runtime_publication,
                    publication.take().expect("preference publication guard"),
                ) {
                    Ok(()) => Err(preference_command_error(
                        CommandErrorCode::Unavailable,
                        "an externally managed llama.cpp runtime cannot satisfy the requested profile",
                    )),
                    Err(error) => Err(error),
                }
            }
        };
        let _ = result_tx.send(result);
    });
    register_llama_startup(
        &app_state.llama_startups,
        &app_state.exit_cleanup_started,
        registry_cancellation,
        worker,
    );
    result_rx.await.map_err(|_| {
        preference_command_error(
            CommandErrorCode::Internal,
            "preference runtime worker ended without a result",
        )
    })?
}

#[tauri::command]
async fn get_startup_state(
    app_state: tauri::State<'_, AppState>,
) -> Result<StartupSettingsPayload, String> {
    Ok(get_startup_state_from_state(&app_state))
}

fn get_startup_state_from_state(app_state: &AppState) -> StartupSettingsPayload {
    chatgpt_auth::refresh(app_state);
    let state = app_state
        .startup_state
        .lock()
        .expect("startup state lock should not be poisoned")
        .clone();
    let speech_services = app_state.runtime_config.as_ref().map(|config| {
        let metadata =
            |id: &str, engine: &'static str, runtime_loaded: bool| SpeechServiceMetadataPayload {
                configured_engine: (!config
                    .capability_issues
                    .iter()
                    .any(|issue| issue.capability == id && issue.reason == "not configured"))
                .then_some(engine),
                runtime_engine: runtime_loaded.then_some(engine),
                configured_model: None,
                configured_voice: None,
                configured_locale: None,
                available_voices: Vec::new(),
                incremental_audio: None,
            };
        let runtime = app_state.local_tts_runtime.lock().ok();
        let runtime = runtime.as_ref().and_then(|runtime| runtime.as_deref());
        let mut tts_metadata = metadata("tts", "Neural TTS", runtime.is_some());
        if let Some(runtime) = runtime {
            let client = runtime.neural_client();
            let capabilities = client.capabilities();
            tts_metadata.configured_model = match capabilities.backend.as_str() {
                "qwen" => Some("Qwen"),
                "breeze" => Some("Breeze"),
                _ => None,
            };
            tts_metadata.configured_voice = runtime.selected_neural_voice();
            tts_metadata.available_voices = capabilities.voices.clone();
            tts_metadata.incremental_audio = Some(capabilities.incremental_audio);
        }
        SpeechServicesMetadataPayload {
            stt: metadata(
                "parakeet",
                "Parakeet",
                app_state.parakeet_runtime().is_some(),
            ),
            tts: tts_metadata,
        }
    });
    StartupSettingsPayload {
        state,
        speech_services,
    }
}

fn effective_custom_config(
    app_state: &AppState,
) -> Option<voxgolem_core::config::CustomOpenAiConfig> {
    chatgpt_auth::configuration(
        app_state
            .runtime_config
            .as_ref()
            .and_then(|config| config.custom_openai.as_ref()),
    )
}

#[tauri::command]
async fn set_tts_enabled(
    enabled: bool,
    reconnect: Option<bool>,
    app: tauri::AppHandle,
    app_state: tauri::State<'_, AppState>,
) -> Result<SetTtsEnabledPayload, String> {
    let _update_guard = begin_update_sensitive_operation(&app_state.update_installation_gate)?;
    let _settings_operation = lock_live_settings_operation(&app_state).await?;
    let config = app_state
        .runtime_config
        .as_ref()
        .ok_or_else(|| String::from("startup config is not ready"))?;

    let tts_config = config.local_tts.clone();
    let _operation_guard = app_state.tts_operation_lock.lock().await;
    ensure_app_running(&app_state.exit_cleanup_started)?;
    let reconnect = reconnect.unwrap_or(false);
    if reconnect
        && (tts::physical_work_pending()
            || app_state
                .tts_playback
                .lock()
                .map_err(|_| "speech state unavailable")?
                .current_id
                .is_some())
    {
        return Err(String::from(
            "speech service can reconnect only while speech is idle",
        ));
    }
    let operation_generation = app_state
        .tts_startup_generation
        .fetch_add(1, Ordering::SeqCst)
        .saturating_add(1);
    let current_runtime_present = !reconnect
        && app_state
            .local_tts_runtime
            .lock()
            .map_err(|_| String::from("local tts runtime lock is poisoned"))?
            .is_some();
    let proposed_runtime = prepare_tts_runtime(
        enabled,
        current_runtime_present,
        &tts_config,
        Arc::clone(&app_state.telemetry_sink),
        operation_generation,
        &app_state.tts_startup_generation,
    )
    .await?;
    if let Some(runtime) = proposed_runtime.as_ref() {
        let preferences = app_state
            .network_preferences
            .lock()
            .map_err(|_| String::from("speech preferences unavailable"))?;
        runtime.set_neural_voice(preferences.speech_tts_voice.as_str())?;
    }
    let proposed_runtime = persist_tts_preference(enabled, proposed_runtime)?;
    let mut native_reply = app_state
        .native_reply
        .lock()
        .map_err(|_| String::from("native speech owner unavailable"))?;
    let _ = native_reply.set_enabled(enabled);
    if !enabled {
        if let Ok(mut delivery) = app_state.native_speech_delivery.lock() {
            delivery.cancel();
        }
        app_state.native_speech_notify.notify_all();
    }
    let mut runtime_guard = app_state
        .local_tts_runtime
        .lock()
        .map_err(|_| String::from("local tts runtime lock is poisoned"))?;
    let mut unused_proposed_runtime = proposed_runtime;
    let mut old_runtime = None;
    if enabled {
        if runtime_guard.is_none() || reconnect {
            old_runtime = runtime_guard.take();
            *runtime_guard = unused_proposed_runtime.take().map(Arc::new);
            app_state.voice_cue_cache.invalidate();
            log_tts_runtime_event(&app_state.telemetry_sink, diagnostics::TtsEvent::Enabled);
        }
        app_state
            .tts_audio_playback
            .set_speech_enabled(true)
            .map_err(|error| format!("failed to resume local tts audio output: {error}"))?;
    } else {
        app_state
            .tts_audio_playback
            .set_speech_enabled(false)
            .map_err(|error| format!("failed to suspend local tts audio output: {error}"))?;
        let current_playback_id = cancel_current_tts_playback_state(&app_state.tts_playback)?;
        if let Some(runtime) = runtime_guard.as_ref() {
            runtime.cancel_generation();
        }
        if let Some(playback_id) = current_playback_id {
            app_state
                .tts_audio_playback
                .cancel(playback_id)
                .map_err(|error| format!("failed to cancel local tts playback: {error}"))?;
        }
        old_runtime = runtime_guard.take();
        log_tts_runtime_event(&app_state.telemetry_sink, diagnostics::TtsEvent::Disabled);
    }
    let sample_rate_hz = runtime_guard
        .as_ref()
        .map(|runtime| runtime.sample_rate_hz())
        .unwrap_or(0);
    let runtime_available = runtime_guard.is_some();
    drop(runtime_guard);
    drop(native_reply);
    drop(unused_proposed_runtime);
    drop(old_runtime);
    let _lifecycle = app_state
        .lifecycle_gate
        .lock()
        .map_err(|_| String::from("lifecycle gate is poisoned"))?;
    if let Ok(mut state) = app_state.startup_state.lock() {
        if let StartupStatePayload::WarmingModel {
            capabilities,
            tts_enabled,
            ..
        }
        | StartupStatePayload::Ready {
            capabilities,
            tts_enabled,
            ..
        } = &mut *state
        {
            *tts_enabled = enabled;
            repair_tts_capability_from_status(capabilities, enabled, runtime_available);
        }
    }

    drop(_lifecycle);
    desktop_voice_adapter::prepare_cues(&app);
    Ok(SetTtsEnabledPayload {
        enabled,
        sample_rate_hz,
    })
}

fn tts_runtime_needs_initialization(enabled: bool, current_runtime_present: bool) -> bool {
    enabled && !current_runtime_present
}

async fn prepare_tts_runtime(
    enabled: bool,
    current_runtime_present: bool,
    config: &voxgolem_core::config::LocalTtsConfig,
    diagnostics: Arc<diagnostics::Diagnostics>,
    operation_generation: u64,
    generation: &AtomicU64,
) -> Result<Option<tts::LocalTtsRuntime>, String> {
    let proposed_runtime = if tts_runtime_needs_initialization(enabled, current_runtime_present) {
        let config = config.clone();
        spawn_runtime_blocking(move || initialize_local_tts_runtime(&config, true, &diagnostics))
            .await
            .map_err(|error| format!("local tts initialization task failed: {error}"))??
    } else {
        None
    };
    if generation.load(Ordering::SeqCst) != operation_generation {
        if let Some(mut runtime) = proposed_runtime {
            runtime.shutdown_owned();
        }
        return Err(String::from("local tts operation was superseded"));
    }
    Ok(proposed_runtime)
}

fn persist_tts_preference(
    enabled: bool,
    proposed_runtime: Option<tts::LocalTtsRuntime>,
) -> Result<Option<tts::LocalTtsRuntime>, String> {
    if let Err(error) = persist_tts_enabled(enabled) {
        if let Some(mut runtime) = proposed_runtime {
            runtime.shutdown_owned();
        }
        return Err(error);
    }
    Ok(proposed_runtime)
}

#[tauri::command]
fn reserve_local_tts_playback_id(app_state: tauri::State<'_, AppState>) -> Result<u64, String> {
    let _update_guard = begin_update_sensitive_operation(&app_state.update_installation_gate)?;
    app_state
        .tts_audio_playback
        .reserve(voxgolem_audio::playback::PlaybackPurpose::Speech)
        .map_err(|_| String::from("local speech admission is unavailable"))
}

#[tauri::command]
async fn prepare_voice_cues(
    app_state: tauri::State<'_, AppState>,
) -> Result<PreparedVoiceCuesPayload, String> {
    let _update_guard = begin_update_sensitive_operation(&app_state.update_installation_gate)?;
    let existing = app_state
        .local_tts_runtime
        .lock()
        .map_err(|_| String::from("local voice runtime lock is poisoned"))?
        .clone();
    prepare_voice_cues_from_runtime(&app_state, existing).await
}

// The native adapter retains its update lease through cue synthesis and retirement.
// Passing the captured runtime prevents TTS-off racing this job into
// initialization of a new model merely because the published slot became empty.
async fn prepare_voice_cues_from_runtime(
    app_state: &AppState,
    existing: Option<Arc<tts::LocalTtsRuntime>>,
) -> Result<PreparedVoiceCuesPayload, String> {
    let config = app_state
        .runtime_config
        .as_ref()
        .ok_or_else(|| String::from("voice configuration unavailable"))?
        .local_tts
        .clone();
    // Fixed embedded cues remain immediately usable with reply speech disabled.
    // Do not start a neural model solely to populate optional spoken acknowledgements.
    let runtime = existing.ok_or_else(|| {
        String::from("Neural cue preparation deferred until speech service is ready")
    })?;
    // Reply admission and this snapshot share the gate: optional preparation
    // cannot join a newly admitted reply's generation after its preemption.
    let (voice, generation) = {
        let _reply = app_state
            .native_reply
            .lock()
            .map_err(|_| String::from("native speech owner unavailable"))?;
        if app_state.native_speech_running.load(Ordering::Acquire) {
            return Err(String::from(
                "Neural cue preparation deferred during reply speech",
            ));
        }
        (
            runtime.selected_neural_voice().unwrap_or_default(),
            runtime.current_generation(),
        )
    };
    let key = runtime.cue_key_for_voice(&voice);
    let prepared_key = key.clone();
    app_state
        .voice_cue_cache
        .prepare(key, || async move {
            spawn_runtime_blocking(move || {
                let cues = voice_cues::prepare_cues(
                    |text| runtime.synthesize_cue(text, &voice, generation),
                    config.output_gain_db,
                )?;
                if runtime.cue_key() != prepared_key {
                    return Err(String::from("voice cue preparation was superseded"));
                }
                Ok(Arc::new(cues))
            })
            .await
            .map_err(|_| String::from("cue preparation worker failed"))?
        })
        .await
        .map(|_| PreparedVoiceCuesPayload { native_ready: true })
}

#[tauri::command]
fn reserve_cue_playback_id(app_state: tauri::State<'_, AppState>) -> Result<Option<u64>, String> {
    let _update_guard = begin_update_sensitive_operation(&app_state.update_installation_gate)?;
    ensure_app_running(&app_state.exit_cleanup_started)?;
    match app_state
        .tts_audio_playback
        .reserve(voxgolem_audio::playback::PlaybackPurpose::Cue)
    {
        Ok(ticket) => Ok(Some(ticket)),
        Err(
            voxgolem_audio::playback::PlaybackError::Superseded
            | voxgolem_audio::playback::PlaybackError::Suspended
            | voxgolem_audio::playback::PlaybackError::ShuttingDown,
        ) => Ok(None),
        Err(_) => Err(String::from("native cue admission is unavailable")),
    }
}

#[derive(Serialize)]
struct CueActivationPayload {
    playback_id: u64,
    stage: &'static str,
}

#[tauri::command]
async fn activate_voice_cue(
    playback_id: u64,
    cue_type: voice_cues::CueType,
    app_state: tauri::State<'_, AppState>,
) -> Result<CueActivationPayload, String> {
    activate_voice_cue_from_state(playback_id, cue_type, &app_state).await
}

async fn activate_voice_cue_from_state(
    playback_id: u64,
    cue_type: voice_cues::CueType,
    app_state: &AppState,
) -> Result<CueActivationPayload, String> {
    // This lease belongs to the completion worker, NOT the activation receipt.
    let lease = begin_update_sensitive_operation(&app_state.update_installation_gate)?;
    ensure_app_running(&app_state.exit_cleanup_started)?;
    if !app_state
        .tts_audio_playback
        .owns(playback_id, voxgolem_audio::playback::PlaybackPurpose::Cue)
        .map_err(|_| String::from("native cue ownership is unavailable"))?
    {
        return Ok(CueActivationPayload {
            playback_id,
            stage: "cancelled",
        });
    }
    let permit = app_state
        .cue_playback_workers
        .clone()
        .try_acquire_owned()
        .map_err(|_| String::from("native cue admission is full"))?;
    let runtime_key = app_state
        .local_tts_runtime
        .lock()
        .ok()
        .and_then(|runtime| runtime.as_ref().map(|runtime| runtime.cue_key()));
    let prepared = match runtime_key {
        Some(key) => app_state.voice_cue_cache.get(&key),
        None => app_state.voice_cue_cache.latest(),
    };
    let playback = Arc::clone(&app_state.tts_audio_playback);
    let logging_enabled = app_state
        .runtime_config
        .as_ref()
        .is_some_and(|config| config.logging.enabled);
    let (activated_tx, activated_rx) = tokio::sync::oneshot::channel();
    spawn_runtime_blocking(move || {
        let _lease = lease;
        let _permit = permit;
        let mut activated_tx = Some(activated_tx);
        let result: Result<_, &'static str> = (|| {
            let (pcm_f32, sample_rate_hz, gain_db) = match prepared {
                Some(cues) => {
                    let audio = cues.audio(cue_type);
                    (audio.pcm_f32.clone(), audio.sample_rate_hz, cues.gain_db)
                }
                None => {
                    let bytes = match cue_type {
                        voice_cues::CueType::StartListening => START_LISTENING_CUE_WAV,
                        _ => STOP_LISTENING_CUE_WAV,
                    };
                    let audio = voice_cues::decode_embedded(bytes).map_err(|_| "failed")?;
                    (audio.pcm_f32, audio.sample_rate_hz, 0.0)
                }
            };
            playback
                .play_owned(
                    voxgolem_audio::playback::PlaybackRequest {
                        playback_id,
                        pcm_f32,
                        sample_rate_hz,
                        gain_db,
                    },
                    voxgolem_audio::playback::PlaybackPurpose::Cue,
                    || {
                        if let Some(tx) = activated_tx.take() {
                            let _ = tx.send(Ok(true));
                        }
                    },
                )
                .map_err(|error| match error {
                    voxgolem_audio::playback::PlaybackError::Superseded
                    | voxgolem_audio::playback::PlaybackError::Suspended
                    | voxgolem_audio::playback::PlaybackError::ShuttingDown => "cancelled",
                    _ => "failed",
                })
        })();
        if let Some(tx) = activated_tx.take() {
            let receipt = if result.as_ref().err() == Some(&"cancelled") {
                Ok(false)
            } else {
                Err(String::from("native cue activation failed"))
            };
            let _ = tx.send(receipt);
        }
        if result.is_err() {
            let _ = playback
                .retire_unstarted(playback_id, voxgolem_audio::playback::PlaybackPurpose::Cue);
        }
        // Existing stderr diagnostics only, after retirement and lease release;
        // never introduce synchronous file logging on activation/cancellation.
        drop(_lease);
        drop(_permit);
        if logging_enabled {
            eprintln!(
                "[cue] {}",
                result
                    .map(|_| "completed")
                    .unwrap_or_else(|category| category)
            );
        }
    });
    let activated = activated_rx
        .await
        .map_err(|_| String::from("native cue worker failed"))??;
    Ok(CueActivationPayload {
        playback_id,
        stage: if activated { "activated" } else { "cancelled" },
    })
}

#[tauri::command]
async fn finish_cue_playback(
    playback_id: u64,
    app_state: tauri::State<'_, AppState>,
) -> Result<(), String> {
    // stop() only retires the source; output initialization/drop stays on its
    // completion/lifecycle worker. Do not queue cancellation behind blocking work.
    app_state
        .tts_audio_playback
        .cancel_owned(playback_id, voxgolem_audio::playback::PlaybackPurpose::Cue)
        .map(|_| ())
        .map_err(|_| String::from("native cue cancellation failed"))
}

#[tauri::command]
async fn set_native_audio_active(
    active: bool,
    app_state: tauri::State<'_, AppState>,
) -> Result<(), String> {
    let playback = Arc::clone(&app_state.tts_audio_playback);
    if active {
        return playback
            .resume()
            .map_err(|_| String::from("native audio lifecycle transition failed"));
    }
    // Close admission on command entry; only potentially blocking output drop
    // waits for the worker. Completion acknowledges retirement of this epoch,
    // never closure of a newer resumed output and never acoustic silence.
    let retirement = playback
        .request_suspend()
        .map_err(|_| String::from("native audio lifecycle transition failed"))?;
    spawn_runtime_blocking(move || playback.retire_output(retirement))
        .await
        .map_err(|_| String::from("native audio lifecycle worker failed"))?
        .map_err(|_| String::from("native audio lifecycle transition failed"))
}

#[tauri::command]
async fn speak_local_tts(
    text: String,
    playback_id: u64,
    app_state: tauri::State<'_, AppState>,
) -> Result<SynthesizeLocalTtsPayload, String> {
    speak_local_tts_from_state(text, playback_id, &app_state, None).await
}

async fn speak_local_tts_from_state(
    text: String,
    playback_id: u64,
    app_state: &AppState,
    speech_generation: Option<u64>,
) -> Result<SynthesizeLocalTtsPayload, String> {
    let _update_guard = begin_update_sensitive_operation(&app_state.update_installation_gate)?;
    ensure_app_running(&app_state.exit_cleanup_started)?;
    if !app_state
        .tts_audio_playback
        .owns(
            playback_id,
            voxgolem_audio::playback::PlaybackPurpose::Speech,
        )
        .map_err(|_| String::from("local speech ownership is unavailable"))?
    {
        return Err(String::from("local speech playback was superseded"));
    }
    let (runtime, generation) = {
        let _operation_guard = app_state.tts_operation_lock.lock().await;
        let _reply_guard = if let Some(generation) = speech_generation {
            let reply = app_state
                .native_reply
                .lock()
                .map_err(|_| String::from("native speech owner unavailable"))?;
            if !reply.valid(generation) {
                return Err(String::from("native speech was retired"));
            }
            Some(reply)
        } else {
            None
        };
        let runtime_guard = app_state
            .local_tts_runtime
            .lock()
            .map_err(|_| String::from("local tts runtime lock is poisoned"))?;
        let runtime = Arc::clone(runtime_guard.as_ref().ok_or_else(|| {
            let _ = app_state.tts_audio_playback.retire_unstarted(
                playback_id,
                voxgolem_audio::playback::PlaybackPurpose::Speech,
            );
            log_tts_runtime_event(
                &app_state.telemetry_sink,
                diagnostics::TtsEvent::RuntimeUnavailable,
            );
            String::from("local tts runtime is not available")
        })?);
        if speech_generation.is_some() {
            ensure_tts_playback_current(&app_state.tts_playback, playback_id)?;
        } else {
            register_tts_playback(&app_state.tts_playback, playback_id)?;
        }
        let generation = runtime.start_generation();
        (runtime, generation)
    };
    let _ticket = SpeechPlaybackTicket {
        playback: Arc::clone(&app_state.tts_audio_playback),
        playback_id,
    };
    neural_speech::speak(
        app_state,
        runtime,
        text,
        playback_id,
        speech_generation.is_some(),
        generation,
    )
    .await
}

struct SpeechPlaybackTicket {
    playback: Arc<voxgolem_audio::playback::AudioPlaybackService>,
    playback_id: u64,
}

impl Drop for SpeechPlaybackTicket {
    fn drop(&mut self) {
        let _ = self.playback.cancel_owned(
            self.playback_id,
            voxgolem_audio::playback::PlaybackPurpose::Speech,
        );
    }
}

#[tauri::command]
async fn finish_tts_playback(
    playback_id: u64,
    app_state: tauri::State<'_, AppState>,
) -> Result<(), String> {
    let _operation_guard = app_state.tts_operation_lock.lock().await;
    if cancel_tts_playback_state(&app_state.tts_playback, playback_id)? {
        if let Ok(runtime) = app_state.local_tts_runtime.lock() {
            if let Some(runtime) = runtime.as_ref() {
                runtime.cancel_generation();
            }
        }
    }
    app_state
        .tts_audio_playback
        .cancel_owned(
            playback_id,
            voxgolem_audio::playback::PlaybackPurpose::Speech,
        )
        .map_err(|error| format!("failed to cancel local tts playback: {error}"))?;
    Ok(())
}

#[tauri::command]
fn reserve_native_microphone_capture_id(
    app_state: tauri::State<'_, AppState>,
) -> Result<u64, String> {
    let _update_guard = begin_native_microphone_operation(&app_state.update_installation_gate)?;
    app_state
        .voice_autostart_available
        .store(false, Ordering::Release);
    app_state
        .microphone_capture
        .reserve_id()
        .map_err(|error| error.to_string())
}

fn create_microphone_capture() -> Arc<voxgolem_audio::capture::AudioCaptureService> {
    #[cfg(feature = "app-benchmark")]
    {
        app_benchmark::capture()
    }
    #[cfg(not(feature = "app-benchmark"))]
    {
        Arc::new(voxgolem_audio::capture::AudioCaptureService::new())
    }
}

#[tauri::command]
fn list_audio_input_devices(
    app_state: tauri::State<'_, AppState>,
) -> Result<Vec<AudioInputDevicePayload>, String> {
    let devices = app_state
        .microphone_capture
        .list_input_devices()
        .map_err(|error| error.to_string())?;
    Ok(devices
        .into_iter()
        .map(|device| AudioInputDevicePayload {
            device_id: device.id,
            label: device.label,
        })
        .collect())
}

#[tauri::command]
async fn start_native_microphone(
    capture_id: u64,
    device_id: Option<String>,
    app: tauri::AppHandle,
    app_state: tauri::State<'_, AppState>,
) -> Result<StartNativeMicrophonePayload, String> {
    desktop_voice_adapter::start_capture(app, &app_state, capture_id, device_id).await
}

#[tauri::command]
async fn stop_native_microphone(
    capture_id: u64,
    app: tauri::AppHandle,
    app_state: tauri::State<'_, AppState>,
) -> Result<(), String> {
    #[cfg(feature = "app-benchmark")]
    app_benchmark::mark("capture_stop_requested");
    desktop_voice_adapter::stop_capture(app, &app_state, capture_id).await
}

fn register_tts_playback(state: &Mutex<TtsPlaybackState>, playback_id: u64) -> Result<(), String> {
    if playback_id == 0 || playback_id > 9_007_199_254_740_991 {
        return Err(String::from("TTS playback id is invalid"));
    }
    let mut state = state
        .lock()
        .map_err(|_| String::from("TTS playback state lock is poisoned"))?;
    if playback_id < state.latest_id || state.current_id == Some(playback_id) {
        return Err(String::from("TTS playback was superseded"));
    }
    state.latest_id = playback_id;
    state.current_id = Some(playback_id);
    Ok(())
}

fn ensure_tts_playback_current(
    state: &Mutex<TtsPlaybackState>,
    playback_id: u64,
) -> Result<(), String> {
    let state = state
        .lock()
        .map_err(|_| String::from("TTS playback state lock is poisoned"))?;
    if state.latest_id == playback_id && state.current_id == Some(playback_id) {
        Ok(())
    } else {
        Err(String::from("TTS playback was superseded"))
    }
}

fn cancel_tts_playback_state(
    state: &Mutex<TtsPlaybackState>,
    playback_id: u64,
) -> Result<bool, String> {
    if playback_id == 0 || playback_id > 9_007_199_254_740_991 {
        return Err(String::from("TTS playback id is invalid"));
    }
    let mut state = state
        .lock()
        .map_err(|_| String::from("TTS playback state lock is poisoned"))?;
    state.latest_id = state.latest_id.max(playback_id.saturating_add(1));
    if state.current_id != Some(playback_id) {
        return Ok(false);
    }
    state.current_id = None;
    Ok(true)
}

fn cancel_current_tts_playback_state(
    state: &Mutex<TtsPlaybackState>,
) -> Result<Option<u64>, String> {
    let mut state = state
        .lock()
        .map_err(|_| String::from("TTS playback state lock is poisoned"))?;
    let Some(playback_id) = state.current_id.take() else {
        return Ok(None);
    };
    state.latest_id = state.latest_id.max(playback_id.saturating_add(1));
    Ok(Some(playback_id))
}

fn finish_tts_playback_state(
    state: &Mutex<TtsPlaybackState>,
    playback_id: u64,
) -> Result<(), String> {
    if playback_id == 0 || playback_id > 9_007_199_254_740_991 {
        return Err(String::from("TTS playback id is invalid"));
    }
    let mut state = state
        .lock()
        .map_err(|_| String::from("TTS playback state lock is poisoned"))?;
    state.latest_id = state.latest_id.max(playback_id.saturating_add(1));
    if state.current_id == Some(playback_id) {
        state.current_id = None;
    }
    Ok(())
}

#[tauri::command]
fn set_wake_diagnostics(
    enabled: bool,
    app_state: tauri::State<'_, AppState>,
) -> Result<wake_diagnostics::WakeDiagnosticsSnapshot, String> {
    update_wake_diagnostics(&app_state, Some(enabled), None)
}

#[tauri::command]
fn get_wake_diagnostics(
    app_state: tauri::State<'_, AppState>,
) -> Result<wake_diagnostics::WakeDiagnosticsSnapshot, String> {
    update_wake_diagnostics(&app_state, None, None)
}

#[tauri::command]
fn mark_wake_diagnostics(
    marker: wake_diagnostics::WakeDiagnosticMarker,
    app_state: tauri::State<'_, AppState>,
) -> Result<wake_diagnostics::WakeDiagnosticsSnapshot, String> {
    update_wake_diagnostics(&app_state, None, Some(marker))
}

fn update_wake_diagnostics(
    app_state: &AppState,
    enabled: Option<bool>,
    marker: Option<wake_diagnostics::WakeDiagnosticMarker>,
) -> Result<wake_diagnostics::WakeDiagnosticsSnapshot, String> {
    let capturing = app_state
        .microphone_capture
        .is_capturing()
        .map_err(|error| error.to_string())?;
    let phase = wake_diagnostic_phase(
        current_runtime_phase(&app_state.voice_pipeline_state)?,
        capturing,
    );
    let runtime = app_state
        .wake_word_runtime()
        .ok_or_else(|| String::from("Wake-word detection is unavailable"))?;
    let mut runtime = runtime
        .lock()
        .map_err(|_| String::from("wake word runtime lock is poisoned"))?;
    if let Some(enabled) = enabled {
        runtime.set_diagnostics_enabled(enabled);
    }
    runtime.record_diagnostics_phase(phase);
    Ok(match marker {
        Some(marker) => runtime.mark_diagnostics(marker),
        None => runtime.diagnostics_snapshot(),
    })
}

#[tauri::command]
fn get_wake_clip_settings() -> Result<wake_clips::ClipSettings, String> {
    wake_clips::load_settings()
}

const WAKE_CLIP_WRITER_PERMITS: u32 = 2;

async fn update_wake_clip_settings_with_writers<F>(
    writers: Arc<tokio::sync::Semaphore>,
    update: F,
) -> Result<wake_clips::ClipSettings, String>
where
    F: FnOnce() -> Result<wake_clips::ClipSettings, String>,
{
    let _permits = tokio::time::timeout(
        Duration::from_secs(5),
        writers.acquire_many_owned(WAKE_CLIP_WRITER_PERMITS),
    )
    .await
    .map_err(|_| String::from("wake clip writer is busy; could not update settings"))?
    .map_err(|_| String::from("wake clip writer is unavailable"))?;
    update()
}

#[tauri::command]
async fn set_wake_clip_settings(
    enabled: bool,
    directory: String,
    app_state: tauri::State<'_, AppState>,
) -> Result<wake_clips::ClipSettings, String> {
    update_wake_clip_settings_with_writers(Arc::clone(&app_state.wake_clip_writers), || {
        wake_clips::set_settings(enabled, &directory)
    })
    .await
}

async fn save_wake_clip_from_state(
    samples: Vec<f32>,
    confidence: f32,
    app_state: &AppState,
) -> Result<Option<wake_clips::ClipMetadata>, String> {
    let permit = Arc::clone(&app_state.wake_clip_writers)
        .try_acquire_owned()
        .map_err(|_| String::from("wake clip writer is busy; this clip was not saved"))?;
    let settings = wake_clips::load_settings()?;
    if !settings.enabled {
        return Ok(None);
    }
    let model_file = app_state
        .runtime_config
        .as_ref()
        .and_then(|config| config.wake_word_model_path.file_name())
        .ok_or_else(|| String::from("active wake-word model is unavailable"))?
        .to_string_lossy()
        .into_owned();
    let model_revision = app_state
        .wake_word_runtime()
        .ok_or_else(|| String::from("active wake-word runtime is unavailable"))?
        .lock()
        .map_err(|_| String::from("wake-word runtime lock is poisoned"))?
        .model_revision()
        .to_owned();
    let saved = spawn_runtime_blocking(move || {
        let _permit = permit;
        wake_clips::save_clip(
            Path::new(&settings.directory),
            &model_file,
            &model_revision,
            &samples,
            confidence,
        )
    })
    .await
    .map_err(|error| format!("wake clip worker stopped: {error}"))??;
    Ok(Some(saved))
}

#[tauri::command]
async fn list_wake_clips(offset: usize) -> Result<Vec<wake_clips::ClipMetadata>, String> {
    let settings = wake_clips::load_settings()?;
    tauri::async_runtime::spawn_blocking(move || {
        wake_clips::list_clips(Path::new(&settings.directory), offset)
    })
    .await
    .map_err(|error| format!("wake clip listing failed: {error}"))?
}

#[tauri::command]
fn play_wake_clip(profile: String, id: String) -> Result<String, String> {
    let settings = wake_clips::load_settings()?;
    wake_clips::clip_data_url(Path::new(&settings.directory), &profile, &id)
}

#[tauri::command]
fn label_wake_clip(
    profile: String,
    id: String,
    label: wake_clips::ClipLabel,
) -> Result<wake_clips::ClipMetadata, String> {
    let settings = wake_clips::load_settings()?;
    wake_clips::set_label(Path::new(&settings.directory), &profile, &id, label)
}

#[tauri::command]
async fn delete_wake_clip(profile: String, id: String) -> Result<(), String> {
    let settings = wake_clips::load_settings()?;
    tauri::async_runtime::spawn_blocking(move || {
        wake_clips::delete_clip(Path::new(&settings.directory), &profile, &id)
    })
    .await
    .map_err(|error| format!("wake clip deletion worker stopped: {error}"))?
}

fn wake_diagnostic_phase(
    phase: RuntimePhasePayload,
    capturing: bool,
) -> wake_diagnostics::WakeDiagnosticPhase {
    use wake_diagnostics::WakeDiagnosticPhase;
    if !capturing {
        return WakeDiagnosticPhase::Stopped;
    }
    match phase {
        RuntimePhasePayload::Initializing => WakeDiagnosticPhase::Initializing,
        RuntimePhasePayload::Sleeping => WakeDiagnosticPhase::Sleeping,
        RuntimePhasePayload::Listening => WakeDiagnosticPhase::Listening,
        RuntimePhasePayload::Processing => WakeDiagnosticPhase::Processing,
        RuntimePhasePayload::Executing => WakeDiagnosticPhase::Executing,
        RuntimePhasePayload::Error => WakeDiagnosticPhase::Error,
    }
}

fn record_wake_diagnostics_phase(app_state: &AppState, phase: RuntimePhasePayload) {
    if let Some(runtime) = app_state.wake_word_runtime() {
        if let Ok(mut runtime) = runtime.lock() {
            runtime.record_diagnostics_phase(wake_diagnostic_phase(phase, true));
        }
    }
}

#[tauri::command]
fn record_frontend_runtime_diagnostic(
    request: tauri::ipc::Request<'_>,
    app_state: tauri::State<'_, AppState>,
) -> Result<diagnostics::Status, &'static str> {
    // Tauri normally selects named arguments and ignores other top-level keys.
    // Validate the whole envelope as well as the event's closed vocabulary.
    let tauri::ipc::InvokeBody::Json(value) = request.body() else {
        return Err("Invalid runtime diagnostic category");
    };
    let event = diagnostics::frontend_event(value)?;
    #[cfg(feature = "app-benchmark")]
    app_benchmark::frontend_diagnostic(event.kind);
    app_state
        .telemetry_sink
        .record(diagnostics::Record::Frontend(event.kind));
    Ok(app_state.telemetry_sink.status())
}

#[tauri::command]
fn get_ui_text_size(app_state: tauri::State<'_, AppState>) -> Result<UiTextSizePayload, String> {
    app_state
        .ui_preferences
        .lock()
        .map(|preferences| preferences.text_size)
        .map_err(|_| String::from("interface preferences lock is poisoned"))
}

#[tauri::command]
async fn set_ui_text_size(
    text_size: UiTextSizePayload,
    app_state: tauri::State<'_, AppState>,
) -> Result<UiTextSizePayload, String> {
    let _settings_operation = lock_live_settings_operation(&app_state).await?;
    let _operation = app_state
        .ui_preferences_operation_lock
        .lock()
        .map_err(|_| String::from("interface preferences operation lock is poisoned"))?;
    persist_ui_text_size(text_size)?;
    let _lifecycle = app_state
        .lifecycle_gate
        .lock()
        .map_err(|_| String::from("lifecycle gate is poisoned"))?;
    app_state
        .ui_preferences
        .lock()
        .map_err(|_| String::from("interface preferences lock is poisoned"))?
        .text_size = text_size;
    Ok(text_size)
}

#[tauri::command]
fn get_ui_theme(app_state: tauri::State<'_, AppState>) -> Result<UiThemePayload, String> {
    app_state
        .ui_preferences
        .lock()
        .map(|preferences| preferences.theme)
        .map_err(|_| String::from("interface preferences lock is poisoned"))
}

#[tauri::command]
async fn set_ui_theme(
    theme: UiThemePayload,
    app_state: tauri::State<'_, AppState>,
) -> Result<UiThemePayload, String> {
    let _settings_operation = lock_live_settings_operation(&app_state).await?;
    let _operation = app_state
        .ui_preferences_operation_lock
        .lock()
        .map_err(|_| String::from("interface preferences operation lock is poisoned"))?;
    persist_ui_theme(theme)?;
    let _lifecycle = app_state
        .lifecycle_gate
        .lock()
        .map_err(|_| String::from("lifecycle gate is poisoned"))?;
    app_state
        .ui_preferences
        .lock()
        .map_err(|_| String::from("interface preferences lock is poisoned"))?
        .theme = theme;
    Ok(theme)
}

#[tauri::command]
fn get_assistant_settings(
    app_state: tauri::State<'_, AppState>,
) -> Result<AssistantSettingsCommandPayload, voxgolem_core::ipc::CommandError> {
    Ok(AssistantSettingsCommandPayload::from(
        &get_app_snapshot_from_state(&app_state)?.preferences,
    ))
}

#[tauri::command]
async fn set_assistant_settings(
    app: tauri::AppHandle,
    settings: AssistantSettingsCommandPayload,
    app_state: tauri::State<'_, AppState>,
) -> Result<AssistantSettingsCommandPayload, voxgolem_core::ipc::CommandError> {
    let result = set_assistant_settings_from_state(settings, &app_state).await?;
    spawn_custom_and_web_prewarm(&app);
    desktop_voice_adapter::prepare_cues(&app);
    Ok(result)
}

async fn set_assistant_settings_from_state(
    settings: AssistantSettingsCommandPayload,
    app_state: &AppState,
) -> Result<AssistantSettingsCommandPayload, voxgolem_core::ipc::CommandError> {
    let accepted =
        update_preferences_from_state(app_state, |previous| settings.apply_to(previous)).await?;
    Ok(AssistantSettingsCommandPayload::from(&accepted))
}

fn lock_ready_response_backend_operation<'a>(
    operation_lock: &'a Mutex<()>,
    startup_state: &Arc<Mutex<StartupStatePayload>>,
) -> Result<MutexGuard<'a, ()>, String> {
    let guard = lock_response_backend_operation(operation_lock)?;
    ensure_startup_ready_for_profile_switch(startup_state)?;
    Ok(guard)
}

fn ensure_assistant_settings_available(
    settings: &AssistantSettingsPayload,
    previous: &AssistantSettingsPayload,
    startup_state: &Arc<Mutex<StartupStatePayload>>,
) -> Result<(), String> {
    let guard = startup_state
        .lock()
        .map_err(|_| String::from("startup state lock is poisoned"))?;
    let capabilities = match &*guard {
        StartupStatePayload::WarmingModel { capabilities, .. }
        | StartupStatePayload::Ready { capabilities, .. } => capabilities,
        StartupStatePayload::Error { .. } => {
            return Err(String::from("startup is not ready"));
        }
    };
    let mut required = Vec::new();
    if settings.instant != previous.instant {
        required.push(settings.instant.capability_id());
    }
    if settings.deep_enabled && (!previous.deep_enabled || settings.deep != previous.deep) {
        required.push(settings.deep.capability_id());
        required.push("deep");
    }
    if settings.review_enabled && (!previous.review_enabled || settings.review != previous.review) {
        required.push(settings.review.capability_id());
        required.push("review");
    }
    if settings.completion && !previous.completion {
        required.push("qwen_prediction");
    }
    for capability_id in required {
        let available = capabilities.iter().any(|capability| {
            capability.id == capability_id && capability.state == CapabilityStatePayload::Available
        });
        if !available {
            return Err(format!(
                "assistant capability `{capability_id}` is unavailable"
            ));
        }
    }
    Ok(())
}

#[derive(Debug, PartialEq, Eq)]
enum RuntimeReplacement<R, V> {
    Applied {
        runtime: R,
        value: V,
    },
    Restored {
        runtime: R,
        error: String,
    },
    RestoreFailed {
        error: String,
        restore_error: String,
    },
    PreparationRestored {
        runtime: R,
        error: String,
    },
    PreparationRestoreFailed {
        error: String,
        restore_error: String,
    },
    PreparationRejectedStartedExternal {
        error: String,
    },
    Superseded,
    RejectedExistingExternal {
        runtime: R,
    },
    RejectedStartedExternal,
}

fn replace_owned_runtime_transaction<R, S, V, E>(
    current_runtime: Option<R>,
    specs: (S, S),
    is_owned: impl Fn(&R) -> bool,
    is_current: impl Fn() -> bool,
    mut shutdown: impl FnMut(&mut R) -> std::io::Result<()>,
    mut start: impl FnMut(S) -> Result<R, E>,
    prepare: impl FnOnce(&R) -> Result<V, String>,
) -> RuntimeReplacement<R, V>
where
    E: ToString,
{
    let (requested_spec, previous_spec) = specs;
    let retirement_failed = || RuntimeReplacement::RestoreFailed {
        error: String::from("managed_process_retirement_failed"),
        restore_error: String::from("replacement_not_started"),
    };
    if let Some(mut runtime) = current_runtime {
        if !is_owned(&runtime) {
            return RuntimeReplacement::RejectedExistingExternal { runtime };
        }
        if shutdown(&mut runtime).is_err() {
            return retirement_failed();
        }
    }

    let mut requested_runtime = match start(requested_spec) {
        Ok(runtime) => runtime,
        Err(error) => {
            if !is_current() {
                return RuntimeReplacement::Superseded;
            }
            let error = error.to_string();
            return match start(previous_spec) {
                Ok(mut runtime) if !is_current() => {
                    if shutdown(&mut runtime).is_err() {
                        return retirement_failed();
                    }
                    RuntimeReplacement::Superseded
                }
                Ok(runtime) if !is_owned(&runtime) => RuntimeReplacement::RejectedStartedExternal,
                Ok(runtime) => RuntimeReplacement::Restored { runtime, error },
                Err(_) if !is_current() => RuntimeReplacement::Superseded,
                Err(restore_error) => RuntimeReplacement::RestoreFailed {
                    error,
                    restore_error: restore_error.to_string(),
                },
            };
        }
    };
    if !is_current() {
        if shutdown(&mut requested_runtime).is_err() {
            return retirement_failed();
        }
        return RuntimeReplacement::Superseded;
    }
    if !is_owned(&requested_runtime) {
        return RuntimeReplacement::RejectedStartedExternal;
    }

    match prepare(&requested_runtime) {
        Ok(_) if !is_current() => {
            if shutdown(&mut requested_runtime).is_err() {
                return retirement_failed();
            }
            RuntimeReplacement::Superseded
        }
        Ok(value) => RuntimeReplacement::Applied {
            runtime: requested_runtime,
            value,
        },
        Err(error) => {
            if shutdown(&mut requested_runtime).is_err() {
                return retirement_failed();
            }
            if !is_current() {
                return RuntimeReplacement::Superseded;
            }
            match start(previous_spec) {
                Ok(mut runtime) if !is_current() => {
                    if shutdown(&mut runtime).is_err() {
                        return retirement_failed();
                    }
                    RuntimeReplacement::Superseded
                }
                Ok(runtime) if !is_owned(&runtime) => {
                    RuntimeReplacement::PreparationRejectedStartedExternal { error }
                }
                Ok(runtime) => RuntimeReplacement::PreparationRestored { runtime, error },
                Err(_) if !is_current() => RuntimeReplacement::Superseded,
                Err(restore_error) => RuntimeReplacement::PreparationRestoreFailed {
                    error,
                    restore_error: restore_error.to_string(),
                },
            }
        }
    }
}

fn begin_response_profile_switch_transition(
    lifecycle_gate: &Mutex<()>,
    exit_cleanup_started: &AtomicBool,
    conversation_session: &Mutex<voxgolem_core::conversation::ConversationSession>,
    voice_pipeline_state: &Mutex<voxgolem_core::voice_pipeline::VoicePipelineState>,
    startup_state: &Mutex<StartupStatePayload>,
    mut warming_state: StartupStatePayload,
) -> Result<(), String> {
    let _lifecycle = lifecycle_gate
        .lock()
        .map_err(|_| String::from("lifecycle gate is poisoned"))?;
    ensure_app_running(exit_cleanup_started)?;
    ensure_response_profile_switch_runtime_is_idle(voice_pipeline_state)?;
    if conversation_session
        .lock()
        .map_err(|_| String::from("conversation session lock is poisoned"))?
        .has_active_execution()
    {
        return Err(String::from(
            "response profile cannot change while a prompt is active",
        ));
    }
    let mut startup = startup_state
        .lock()
        .map_err(|_| String::from("startup state lock is poisoned"))?;
    // A profile snapshot can precede asynchronous OpenCode, TTS, or voice
    // settlement. This transition owns local-model warming, not those
    // independently published capabilities or voice readiness states.
    let live = match &*startup {
        StartupStatePayload::Ready {
            voice_input_available,
            voice_input_error,
            tts_enabled,
            capabilities,
            ..
        }
        | StartupStatePayload::WarmingModel {
            voice_input_available,
            voice_input_error,
            tts_enabled,
            capabilities,
            ..
        } => Some((
            *voice_input_available,
            voice_input_error.clone(),
            *tts_enabled,
            capabilities,
        )),
        StartupStatePayload::Error { .. } => None,
    };
    let pending = match &mut warming_state {
        StartupStatePayload::Ready {
            voice_input_available,
            voice_input_error,
            tts_enabled,
            capabilities,
            ..
        }
        | StartupStatePayload::WarmingModel {
            voice_input_available,
            voice_input_error,
            tts_enabled,
            capabilities,
            ..
        } => Some((
            voice_input_available,
            voice_input_error,
            tts_enabled,
            capabilities,
        )),
        StartupStatePayload::Error { .. } => None,
    };
    if let (
        Some((live_voice_available, live_voice_error, live_tts_enabled, live)),
        Some((pending_voice_available, pending_voice_error, pending_tts_enabled, pending)),
    ) = (live, pending)
    {
        *pending_voice_available = live_voice_available;
        *pending_voice_error = live_voice_error;
        *pending_tts_enabled = live_tts_enabled;
        for capability in live
            .iter()
            .filter(|capability| !matches!(capability.id, "local_fast" | "local_quality"))
        {
            if let Some(target) = pending.iter_mut().find(|target| target.id == capability.id) {
                target.clone_from(capability);
            }
        }
    }
    *startup = warming_state;
    Ok(())
}

#[tauri::command]
async fn switch_response_profile(
    profile: ResponseProfilePayload,
    app_state: tauri::State<'_, AppState>,
) -> Result<SwitchResponseProfilePayload, String> {
    let _update_guard = begin_update_sensitive_operation(&app_state.update_installation_gate)?;
    let settings_operation = lock_live_settings_operation(&app_state).await?;
    let supported_response_profiles = app_state.supported_response_profiles.clone();
    if !supported_response_profiles.contains(&profile) {
        return Err(format!(
            "response profile `{}` is not supported",
            profile.as_str()
        ));
    }

    ensure_startup_ready_for_profile_switch(&app_state.startup_state)?;

    let response = SwitchResponseProfilePayload {
        selected_response_profile: profile,
        supported_response_profiles: supported_response_profiles.clone(),
    };

    ensure_response_profile_switch_runtime_is_idle(&app_state.voice_pipeline_state)?;
    invalidate_and_wait_for_prefetch(&app_state).await?;
    let _operation_guard = lock_ready_response_backend_operation(
        &app_state.response_backend_operation_lock,
        &app_state.startup_state,
    )?;
    ensure_app_running(&app_state.exit_cleanup_started)?;

    let current_profile = *app_state
        .selected_response_profile
        .lock()
        .map_err(|_| String::from("selected response profile lock is poisoned"))?;
    let (runtime_loaded, runtime_owned) = {
        let runtime = app_state
            .llama_cpp_runtime
            .lock()
            .map_err(|_| String::from("local llama.cpp runtime lock is poisoned"))?;
        (
            runtime.is_some(),
            runtime
                .as_ref()
                .is_none_or(voxgolem_platform::llama_cpp::LlamaCppRuntime::is_owned),
        )
    };
    if current_profile == profile && runtime_loaded {
        return Ok(response);
    }
    if current_profile != profile && !runtime_owned {
        return Err(String::from(
            "response profile cannot change while using an externally managed llama.cpp runtime",
        ));
    }

    let Some(config) = app_state.runtime_config.as_ref() else {
        return Ok(response);
    };

    let voxgolem_core::config::ResponseBackendConfig::LlamaCpp {
        server_path,
        host,
        port,
        fast_model_path,
        quality_model_path,
    } = &config.response_backend
    else {
        return Ok(response);
    };

    let model_path = model_path_for_profile(profile, fast_model_path, quality_model_path.as_ref())?
        .to_path_buf();
    let previous_model_path = model_path_for_profile(
        current_profile,
        fast_model_path,
        quality_model_path.as_ref(),
    )?
    .to_path_buf();
    let startup_snapshot = startup_snapshot_for_profile_switch(
        &app_state.startup_state,
        profile,
        supported_response_profiles,
    )?;

    let startup_state = Arc::clone(&app_state.startup_state);
    let llama_cpp_runtime = Arc::clone(&app_state.llama_cpp_runtime);
    let selected_response_profile = Arc::clone(&app_state.selected_response_profile);
    let conversation_session = Arc::clone(&app_state.conversation_session);
    let lifecycle_gate = Arc::clone(&app_state.lifecycle_gate);
    let assistant_settings_generation = Arc::clone(&app_state.assistant_settings_generation);
    let response_profile_switch_generation =
        Arc::clone(&app_state.response_profile_switch_generation);
    let exit_cleanup_started = Arc::clone(&app_state.exit_cleanup_started);
    let inference_policy = config
        .llama_cpp
        .as_ref()
        .map(|llama| platform_inference_policy(llama.inference_provider))
        .unwrap_or(voxgolem_platform::inference::InferencePolicy::Auto);
    let server_spec = voxgolem_platform::llama_cpp::LlamaCppServerSpec::new(
        server_path.clone(),
        model_path,
        host.clone(),
        *port,
        LLAMA_CPP_MODEL_ALIAS,
    );
    let fallback_server_spec = voxgolem_platform::llama_cpp::LlamaCppServerSpec::new(
        server_path.clone(),
        previous_model_path,
        host.clone(),
        *port,
        LLAMA_CPP_MODEL_ALIAS,
    );

    begin_response_profile_switch_transition(
        &app_state.lifecycle_gate,
        &app_state.exit_cleanup_started,
        &conversation_session,
        &app_state.voice_pipeline_state,
        &startup_state,
        startup_warming_state_from_snapshot(&startup_snapshot, profile),
    )?;
    invalidate_prefetch(&app_state)?;

    let switch_generation = app_state
        .response_profile_switch_generation
        .fetch_add(1, Ordering::SeqCst)
        .saturating_add(1);
    let previous_runtime = app_state
        .llama_cpp_runtime
        .lock()
        .map_err(|_| String::from("local llama.cpp runtime lock is poisoned"))?
        .take();
    let previous_assistant_settings = AssistantSettingsPayload::from(
        app_state
            .conversation_session
            .lock()
            .map_err(|_| String::from("assistant coordinator lock is poisoned"))?
            .policy(),
    );
    let expected_assistant_settings_generation =
        assistant_settings_generation.load(Ordering::SeqCst);
    let llama_startups = Arc::clone(&app_state.llama_startups);
    ensure_app_running(&app_state.exit_cleanup_started)?;
    let startup_cancellation = voxgolem_platform::llama_cpp::LlamaCppStartupCancellation::default();
    let worker_cancellation = startup_cancellation.clone();
    let startup_coordinator = spawn_runtime_worker(move || {
        let _settings_operation = settings_operation;
        let mut persistence_rollback = ProfilePersistenceRollback {
            previous_profile: current_profile,
            previous_settings: previous_assistant_settings,
            exit_cleanup_started: Arc::clone(&exit_cleanup_started),
            switch_generation: Arc::clone(&response_profile_switch_generation),
            expected_generation: switch_generation,
            armed: false,
        };
        let mut runtime_to_publish = None;
        let mut policy_to_publish = None;
        let replacement = replace_owned_runtime_transaction(
            previous_runtime,
            (server_spec, fallback_server_spec),
            voxgolem_platform::llama_cpp::LlamaCppRuntime::is_owned,
            || {
                runtime_startup_is_current(
                    &exit_cleanup_started,
                    &response_profile_switch_generation,
                    switch_generation,
                )
            },
            voxgolem_platform::llama_cpp::LlamaCppRuntime::shutdown_owned,
            |spec| {
                voxgolem_platform::llama_cpp::LlamaCppRuntime::start_with_policy_cancellation(
                    spec,
                    inference_policy,
                    worker_cancellation.clone(),
                )
                .join()
                .unwrap_or_else(|_| {
                    Err(voxgolem_platform::llama_cpp::LlamaCppRuntimeError::StartupCancelled)
                })
            },
            |_| {
                let prepared = prepare_local_instant_model(
                    &conversation_session,
                    &lifecycle_gate,
                    &assistant_settings_generation,
                    expected_assistant_settings_generation,
                    profile,
                )
                .and_then(|prepared| {
                    persist_prepared_local_instant_model_with(
                        prepared,
                        persist_profile_and_assistant_settings,
                    )
                })?;
                persistence_rollback.arm();
                Ok(prepared)
            },
        );
        let published_state = match replacement {
            RuntimeReplacement::Applied { runtime, value } => {
                let actual_provider = actual_inference_provider_name(runtime.actual_provider());
                runtime_to_publish = Some(runtime);
                policy_to_publish = Some(value.policy);
                let mut ready_snapshot = startup_snapshot.clone();
                if let Some(capability) =
                    ready_snapshot.capabilities.iter_mut().find(|capability| {
                        capability.id
                            == if profile == ResponseProfilePayload::Quality {
                                "local_quality"
                            } else {
                                "local_fast"
                            }
                    })
                {
                    capability.state = CapabilityStatePayload::Available;
                    capability.reason = String::from("ready");
                    capability.actual_provider = Some(actual_provider);
                }
                startup_ready_state_from_snapshot(&ready_snapshot, profile)
            }
            RuntimeReplacement::Restored { runtime, error } => {
                let actual_provider = actual_inference_provider_name(runtime.actual_provider());
                runtime_to_publish = Some(runtime);
                let mut ready_snapshot = startup_snapshot.clone();
                update_restored_profile_capabilities(
                    &mut ready_snapshot.capabilities,
                    profile,
                    current_profile,
                    &error,
                    actual_provider,
                );
                startup_ready_state_from_snapshot(&ready_snapshot, current_profile)
            }
            RuntimeReplacement::PreparationRestored { runtime, error } => {
                eprintln!("failed to persist requested response profile: {error}");
                let actual_provider = actual_inference_provider_name(runtime.actual_provider());
                runtime_to_publish = Some(runtime);
                let mut ready_snapshot = startup_snapshot.clone();
                update_restored_profile_capabilities(
                    &mut ready_snapshot.capabilities,
                    current_profile,
                    current_profile,
                    "response profile persistence failed",
                    actual_provider,
                );
                startup_ready_state_from_snapshot(&ready_snapshot, current_profile)
            }
            RuntimeReplacement::RestoreFailed {
                error,
                restore_error,
            } => startup_state_after_profile_restore_failure(
                &startup_snapshot,
                profile,
                current_profile,
                &error,
                &restore_error,
            ),
            RuntimeReplacement::PreparationRestoreFailed {
                error,
                restore_error,
            } => startup_state_after_preparation_restore_failure(
                &startup_snapshot,
                current_profile,
                &error,
                &restore_error,
            ),
            RuntimeReplacement::PreparationRejectedStartedExternal { error } => {
                startup_state_after_preparation_restore_failure(
                    &startup_snapshot,
                    current_profile,
                    &error,
                    "an externally managed llama.cpp runtime cannot restore the previous profile",
                )
            }
            RuntimeReplacement::Superseded => return,
            RuntimeReplacement::RejectedExistingExternal { runtime } => {
                let actual_provider = actual_inference_provider_name(runtime.actual_provider());
                runtime_to_publish = Some(runtime);
                let mut ready_snapshot = startup_snapshot.clone();
                update_restored_profile_capabilities(
                    &mut ready_snapshot.capabilities,
                    profile,
                    current_profile,
                    "response profile cannot change while using an externally managed llama.cpp runtime",
                    actual_provider,
                );
                startup_ready_state_from_snapshot(&ready_snapshot, current_profile)
            }
            RuntimeReplacement::RejectedStartedExternal => {
                startup_state_after_profile_restore_failure(
                    &startup_snapshot,
                    profile,
                    current_profile,
                    "an externally managed llama.cpp runtime cannot satisfy the requested profile",
                    "an externally managed llama.cpp runtime cannot restore the previous profile",
                )
            }
        };

        if !runtime_startup_is_current(
            &exit_cleanup_started,
            &response_profile_switch_generation,
            switch_generation,
        ) {
            return;
        }

        let Ok(_lifecycle) = lifecycle_gate.lock() else {
            return;
        };
        if !runtime_startup_is_current(
            &exit_cleanup_started,
            &response_profile_switch_generation,
            switch_generation,
        ) || assistant_settings_generation.load(Ordering::SeqCst)
            != expected_assistant_settings_generation
        {
            return;
        }
        let published_profile = match &published_state {
            StartupStatePayload::WarmingModel {
                selected_response_profile,
                ..
            }
            | StartupStatePayload::Ready {
                selected_response_profile,
                ..
            } => *selected_response_profile,
            StartupStatePayload::Error { .. } => return,
        };
        let Ok(mut session) = conversation_session.lock() else {
            return;
        };
        if session.has_active_execution() {
            return;
        }
        let Ok(mut runtime_slot) = llama_cpp_runtime.lock() else {
            return;
        };
        let Ok(mut selected) = selected_response_profile.lock() else {
            return;
        };
        let Ok(mut startup) = startup_state.lock() else {
            return;
        };
        if matches!(*startup, StartupStatePayload::Error { .. }) {
            return;
        }
        if let Some(policy) = policy_to_publish {
            if session.replace_policy(policy).is_err() {
                return;
            }
            assistant_settings_generation.fetch_add(1, Ordering::SeqCst);
        }
        let previous_runtime = runtime_to_publish
            .take()
            .and_then(|runtime| runtime_slot.replace(runtime));
        *selected = published_profile;
        merge_profile_startup_publication(&mut startup, published_state);
        persistence_rollback.disarm();
        drop(startup);
        drop(selected);
        drop(runtime_slot);
        drop(session);
        drop(_lifecycle);
        if let Some(mut runtime) = previous_runtime {
            let _ = runtime.shutdown_owned();
        }
    });
    register_llama_startup(
        &llama_startups,
        &app_state.exit_cleanup_started,
        startup_cancellation,
        startup_coordinator,
    );

    Ok(response)
}

#[derive(Clone, Debug, Serialize)]
struct PromptFinalPayload {
    request_id: String,
    runtime_phase: RuntimePhasePayload,
    #[serde(flatten)]
    outcome: voxgolem_core::ipc::PromptOutcome,
    #[serde(skip_serializing_if = "Option::is_none")]
    file_saved: Option<bool>,
}

fn preparation_failure_payload(
    request_id: &str,
    error: PreparationError,
    runtime_phase: Result<RuntimePhasePayload, String>,
) -> Result<PromptFinalPayload, String> {
    match error {
        PreparationError::Cancelled => Ok(PromptFinalPayload {
            file_saved: None,
            request_id: request_id.to_owned(),
            runtime_phase: runtime_phase?,
            outcome: voxgolem_core::ipc::PromptOutcome::Cancelled,
        }),
        PreparationError::Failed(error) => Err(error),
    }
}

fn settled_prompt_payload(
    request_id: &str,
    runtime_phase: RuntimePhasePayload,
    control: &ActivePrompt,
) -> Result<PromptFinalPayload, String> {
    let outcome = take_once(&control.terminal_payload)
        .ok_or_else(|| String::from("terminal result unavailable"))?;
    Ok(PromptFinalPayload {
        file_saved: None,
        request_id: request_id.into(),
        runtime_phase,
        outcome,
    })
}

enum OpencodePromptResult {
    Completed(String),
    Cancelled,
    Failed(String),
}

struct AgentTextResult {
    text: String,
    evidence: Vec<voxgolem_platform::opencode::OpencodeToolEvidence>,
    refusal: bool,
}

struct DeepTask {
    handle: Arc<Mutex<Option<tauri::async_runtime::JoinHandle<DeepStageResult>>>>,
    abort: Arc<Mutex<Option<tokio::task::AbortHandle>>>,
    cancellation: Arc<tokio::sync::watch::Sender<bool>>,
}

struct DeepTaskJoin {
    handle: Option<tauri::async_runtime::JoinHandle<DeepStageResult>>,
    cancellation: Arc<tokio::sync::watch::Sender<bool>>,
}

impl Drop for DeepTaskJoin {
    fn drop(&mut self) {
        if let Some(handle) = self.handle.take() {
            self.cancellation.send_replace(true);
            handle.abort();
        }
    }
}

impl DeepTask {
    async fn join(self) -> Result<DeepStageResult, String> {
        let handle = self
            .handle
            .lock()
            .map_err(|_| String::from("Deep task handle lock is poisoned"))?
            .take()
            .ok_or_else(|| String::from("Deep task was cancelled"))?;
        let mut pending = DeepTaskJoin {
            handle: Some(handle),
            cancellation: Arc::clone(&self.cancellation),
        };
        let result = pending
            .handle
            .as_mut()
            .expect("Deep task join should own its handle")
            .await
            .map_err(|error| format!("Deep task failed: {error}"));
        take_once(&self.abort);
        pending.handle.take();
        result
    }
}

impl Drop for DeepTask {
    fn drop(&mut self) {
        let abort = take_once(&self.abort);
        let handle = take_once(&self.handle);
        if abort.is_some() || handle.is_some() {
            self.cancellation.send_replace(true);
        }
        if let Some(abort) = abort {
            abort.abort();
        }
        if let Some(handle) = handle {
            handle.abort();
        }
    }
}

struct DeepStageResult {
    report: Option<voxgolem_core::agent_pipeline::DeepReport>,
    elapsed_ms: u64,
    model: voxgolem_core::assistant::AgentModel,
}

struct StageContext<'a> {
    app: &'a tauri::AppHandle,
    app_state: &'a AppState,
    request_id: &'a str,
    request: &'a AssistantRequestContext,
    active_generation: u64,
    deep_task: Option<DeepTask>,
    cancellation: PromptCancellation<'a>,
    search_result: Option<&'a voxgolem_platform::search::RunResult>,
}

fn stage_context<'a>(
    app: &'a tauri::AppHandle,
    app_state: &'a AppState,
    request_id: &'a str,
    request: &'a AssistantRequestContext,
    active_generation: u64,
    deep_task: Option<DeepTask>,
    cancellation: PromptCancellation<'a>,
) -> StageContext<'a> {
    StageContext {
        app,
        app_state,
        request_id,
        request,
        active_generation,
        deep_task,
        cancellation,
        search_result: None,
    }
}

fn start_deep_task(
    app: &tauri::AppHandle,
    request_id: &str,
    prompt: &str,
    history: &[voxgolem_core::assistant::ConversationTurn],
    model: voxgolem_core::assistant::AgentModel,
    web_enabled: bool,
    control: &ActivePrompt,
) -> Option<DeepTask> {
    let cancelled = Arc::clone(&control.cancelled);
    let signal = Arc::clone(&control.cancellation_signal);
    let physical_generation = control.generation;
    let handle_slot = Arc::clone(&control.deep_handle);
    let abort_slot = Arc::clone(&control.deep_abort);
    let cleanup_permit = app.state::<AppState>().prompt_cleanup.register();
    let task_app = app.clone();
    let original_request_id = request_id.to_string();
    let agent_request_id = format!("{request_id}-deep");
    let prompt = prompt.to_string();
    let history = history.to_vec();
    let task_signal = Arc::clone(&signal);
    let handle = tauri::async_runtime::spawn(async move {
        let _cleanup_permit = cleanup_permit;
        let started = Instant::now();
        let request = voxgolem_core::agent_pipeline::DeepRequest {
            original_request: prompt,
            canonical_history: agent_history(&history),
        };
        let is_opencode = model.provider() == voxgolem_core::assistant::Provider::OpenCode;
        let sources_allowed = is_opencode && web_enabled;
        let prompt = if sources_allowed {
            voxgolem_core::agent_pipeline::opencode_deep_prompt(&request)
        } else {
            voxgolem_core::agent_pipeline::custom_deep_prompt(&request)
        };
        let _ = emit_stage_event_controlled(
            &task_app,
            &original_request_id,
            physical_generation,
            StagePayload::Deep,
            StageStatusPayload::Running,
            None,
        );
        let result = run_agent_text(
            &task_app.state::<AppState>(),
            model,
            if sources_allowed {
                voxgolem_platform::opencode::OpencodeToolPolicy::Research
            } else {
                voxgolem_platform::opencode::OpencodeToolPolicy::AnswerOnly
            },
            &agent_request_id,
            &prompt,
            &cancelled,
            &task_signal,
        )
        .await;
        let report = result.and_then(|result| {
            if result.refusal {
                return Err(String::from("Deep provider refusal"));
            }
            parse_deep_agent_json_with_evidence(
                &result.text,
                started.elapsed().as_millis() as u64,
                sources_allowed,
                &result.evidence,
            )
        });
        DeepStageResult {
            model,
            elapsed_ms: started.elapsed().as_millis() as u64,
            report: report.ok(),
        }
    });
    let state = app.state::<AppState>();
    let _lifecycle = state.lifecycle_gate.lock().ok()?;
    let active = state.active_prompt.lock().ok()?;
    let current = active.as_ref().is_some_and(|active| {
        active.request_id == request_id
            && Arc::ptr_eq(&active.deep_handle, &handle_slot)
            && !active.cancelled.load(Ordering::Acquire)
    });
    if !current {
        handle.abort();
        return None;
    }
    abort_slot
        .lock()
        .ok()?
        .replace(handle.inner().abort_handle());
    handle_slot.lock().ok()?.replace(handle);
    Some(DeepTask {
        handle: handle_slot,
        abort: abort_slot,
        cancellation: signal,
    })
}

fn initial_stage_sequence(deep_enabled: bool) -> Vec<StagePayload> {
    let mut stages = Vec::new();
    if deep_enabled {
        stages.push(StagePayload::Deep);
    }
    stages.push(StagePayload::Instant);
    stages
}

fn ensure_agent_prerequisites(
    app_state: &AppState,
    model: voxgolem_core::assistant::AgentModel,
) -> Result<(), String> {
    match model.provider() {
        voxgolem_core::assistant::Provider::Custom => {
            if effective_custom_config(app_state).is_none() {
                return Err(String::from("Custom provider is not configured"));
            }
        }
        voxgolem_core::assistant::Provider::OpenCode => {
            if app_state
                .opencode_server
                .lock()
                .map_err(|_| String::from("opencode server lock is poisoned"))?
                .is_none()
            {
                return Err(String::from("OpenCode server is not available"));
            }
        }
        voxgolem_core::assistant::Provider::Local => {
            unreachable!("agent models are never local")
        }
    }
    Ok(())
}

struct AssistantRequestContext {
    web_enabled: bool,
    fast_mode: bool,
    generation: voxgolem_core::conversation::ExecutionId,
    instant_model: voxgolem_core::assistant::InstantModel,
    preferences: voxgolem_core::assistant::AssistantPolicy,
    history: Vec<voxgolem_core::assistant::ConversationTurn>,
    started: Instant,
    source: CompletionSource,
    prompt: String,
}

struct RegisteredAssistantRequest {
    request: AssistantRequestContext,
    physical_generation: u64,
    cancelled: Arc<AtomicBool>,
    cancellation_signal: Arc<tokio::sync::watch::Sender<bool>>,
    opencode_client: Option<voxgolem_platform::opencode::OpencodeClient>,
    control: ActivePrompt,
    guard: ActivePromptGuard,
}

#[derive(Clone, Copy)]
struct PromptCancellation<'a> {
    active_generation: u64,
    cancelled: &'a AtomicBool,
    signal: &'a tokio::sync::watch::Sender<bool>,
    control: &'a ActivePrompt,
}

#[cfg(test)]
fn begin_registered_assistant_request(
    app_state: &AppState,
    request_id: &str,
    prompt: &str,
    source: CompletionSource,
) -> Result<RegisteredAssistantRequest, String> {
    app_state.conversation.admit(
        app_state.prompt_admission_resources(),
        request_id,
        prompt,
        source,
    )
}

impl DesktopConversationRuntime {
    // Caller owns publication/lifecycle and has selected fresh durable context.
    // Invoke only once no fallible reset effects remain. Keep the worker-owned
    // slot occupied; cancellation must not let a successor overtake its lease.
    fn cancel_preparing_for_reset(&self) -> Result<(), String> {
        let preparing = self
            .preparing_prompt
            .lock()
            .map_err(|_| String::from("preparation unavailable"))?;
        if let Some(ticket) = preparing.as_ref() {
            ticket.cancelled.store(true, Ordering::Release);
        }
        Ok(())
    }

    fn reserve_preparation(&self, request_id: &str) -> Result<PreparingPromptLease, String> {
        voxgolem_core::conversation::validate_request_id(request_id)
            .map_err(|_| String::from("invalid request correlation"))?;
        let _lifecycle = self
            .lifecycle_gate
            .lock()
            .map_err(|_| String::from("lifecycle unavailable"))?;
        let mut current = self
            .preparing_prompt
            .lock()
            .map_err(|_| String::from("preparation unavailable"))?;
        if current.is_some() {
            return Err(String::from("conversation preparation is busy"));
        }
        let ticket = Arc::new(PreparingPrompt {
            request_id: request_id.to_owned(),
            cancelled: AtomicBool::new(false),
        });
        *current = Some(Arc::clone(&ticket));
        Ok(PreparingPromptLease {
            owner: Arc::clone(&self.preparing_prompt),
            ticket,
        })
    }

    #[cfg(test)]
    fn admit(
        &self,
        resources: PromptAdmissionResources<'_>,
        request_id: &str,
        prompt: &str,
        source: CompletionSource,
    ) -> Result<RegisteredAssistantRequest, String> {
        let preparation = self.reserve_preparation(request_id)?;
        self.admit_prepared(resources, prompt, source, preparation)
            .map_err(|error| match error {
                PreparationError::Cancelled => String::from("conversation admission was cancelled"),
                PreparationError::Failed(error) => error,
            })
    }

    fn admit_prepared(
        &self,
        resources: PromptAdmissionResources<'_>,
        prompt: &str,
        source: CompletionSource,
        preparation: PreparingPromptLease,
    ) -> Result<RegisteredAssistantRequest, PreparationError> {
        let result = self.admit_prepared_inner(resources, prompt, source, &preparation);
        match result {
            Ok(registered) => Ok(registered),
            Err(error) => {
                // No store/publication guard survives the inner call. Serialize
                // error retirement with Stop so an accepted cancellation wins,
                // even if opening/selection/atomic preparation itself failed.
                let _lifecycle = self
                    .lifecycle_gate
                    .lock()
                    .map_err(|_| PreparationError::Failed(String::from("lifecycle unavailable")))?;
                let cancelled = preparation.ticket.cancelled.load(Ordering::Acquire);
                preparation.retire();
                if cancelled {
                    Err(PreparationError::Cancelled)
                } else {
                    Err(PreparationError::Failed(error))
                }
            }
        }
    }

    fn admit_prepared_inner(
        &self,
        resources: PromptAdmissionResources<'_>,
        prompt: &str,
        source: CompletionSource,
        preparation: &PreparingPromptLease,
    ) -> Result<RegisteredAssistantRequest, String> {
        let request_id = preparation.ticket.request_id.as_str();
        let app_state = self;
        let started = Instant::now();
        let _update_lease = begin_update_sensitive_operation(resources.update_installation_gate)?;
        #[cfg(test)]
        {
            let probe = self.preparation_probe.lock().unwrap().clone();
            if let Some(probe) = probe {
                probe("before_store");
            }
        }
        // Store admission serializes selection/preparation. Never wait for this
        // owner while holding publication, lifecycle or execution locks.
        let mut durable = app_state
            .durable_store
            .lock()
            .map_err(|_| String::from("durable conversation unavailable"))?;
        let _publication_admission = app_state
            .prompt_publication_gate
            .lock()
            .map_err(|_| String::from("prompt publication gate is poisoned"))?;
        let _lifecycle = app_state
            .lifecycle_gate
            .lock()
            .map_err(|_| String::from("lifecycle gate is poisoned"))?;
        ensure_app_running(resources.exit_cleanup_started)?;
        // A queued worker may resume after New Chat has already completed.
        // Reject its retired context before opening/selecting/preparing storage,
        // not only at the final admission check after draft persistence.
        if preparation.ticket.cancelled.load(Ordering::Acquire) {
            return Err(String::from("conversation admission was invalidated"));
        }
        if let Some((runtime, utterance, token)) = resources.native_voice {
            if !runtime.is_current(token.capture_id, token.epoch)
                || utterance.load(Ordering::Acquire) != token.utterance
                || current_runtime_phase(resources.voice_pipeline_state)?
                    != RuntimePhasePayload::Processing
            {
                return Err(String::from("voice utterance was retired before admission"));
            }
        }
        if app_state.reset_in_progress.load(Ordering::Acquire) {
            return Err(String::from("session reset is in progress"));
        }
        if app_state
            .settings_publication_in_progress
            .load(Ordering::Acquire)
        {
            return Err(String::from("assistant settings update is in progress"));
        }
        ensure_startup_ready_for_prompt(resources.startup_state)?;
        if current_runtime_phase(resources.voice_pipeline_state)? == RuntimePhasePayload::Error {
            apply_voice_pipeline_transition(
                resources.voice_pipeline_state,
                resources.voice_pipeline_config,
                voxgolem_core::voice_pipeline::VoicePipelineEvent::ResetToIdle,
            )?;
        }
        let opencode_client = resources
            .opencode_server
            .lock()
            .map_err(|_| String::from("opencode server lock is poisoned"))?
            .as_ref()
            .map(voxgolem_platform::opencode::OpencodeServer::client);
        let coordinator = app_state
            .conversation_session
            .lock()
            .map_err(|_| String::from("assistant coordinator lock is poisoned"))?;
        if coordinator.has_active_execution() || coordinator.unresolved_save().is_some() {
            return Err(String::from("conversation admission is blocked"));
        }
        let settings_ticket = app_state
            .assistant_settings_generation
            .load(Ordering::SeqCst);
        let publication_ticket = app_state.prompt_publication_epoch.load(Ordering::SeqCst);
        let is_opencode = matches!(
            coordinator.policy().instant_model,
            voxgolem_core::assistant::InstantModel::OpenCodeSolLow
                | voxgolem_core::assistant::InstantModel::OpenCodeSolMedium
                | voxgolem_core::assistant::InstantModel::OpenCodeSolHigh
                | voxgolem_core::assistant::InstantModel::OpenCodeSolXhigh
                | voxgolem_core::assistant::InstantModel::OpenCodeSolMax
                | voxgolem_core::assistant::InstantModel::OpenCodeAstraLow
                | voxgolem_core::assistant::InstantModel::OpenCodeAstraMedium
                | voxgolem_core::assistant::InstantModel::OpenCodeAstraHigh
                | voxgolem_core::assistant::InstantModel::OpenCodeAstraXhigh
                | voxgolem_core::assistant::InstantModel::OpenCodeAstraMax
                | voxgolem_core::assistant::InstantModel::OpenCodeLunaNone
                | voxgolem_core::assistant::InstantModel::OpenCodeLunaLow
                | voxgolem_core::assistant::InstantModel::OpenCodeLunaMedium
                | voxgolem_core::assistant::InstantModel::OpenCodeLunaHigh
                | voxgolem_core::assistant::InstantModel::OpenCodeLunaXhigh
                | voxgolem_core::assistant::InstantModel::OpenCodeLunaMax
        );
        if is_opencode && opencode_client.is_none() {
            return Err(String::from("OpenCode server is not available"));
        }
        let (web_enabled, fast_mode) = {
            let prefs = resources
                .network_preferences
                .lock()
                .map_err(|_| String::from("network preferences lock is poisoned"))?;
            (prefs.web_enabled, prefs.fast_mode)
        };
        drop(coordinator);
        drop(_lifecycle);
        drop(_publication_admission);
        let store = durable.ensure_store()?;
        let selected = store
            .selection()
            .map_err(|_| String::from("conversation selection unavailable"))?;
        #[cfg(test)]
        {
            let probe = self.preparation_probe.lock().unwrap().clone();
            if let Some(probe) = probe {
                probe("before_prepare");
            }
        }
        let prepared = store
            .prepare_request(
                selected,
                prompt,
                voxgolem_core::conversation::MAX_COMMITTED_TEXT_BYTES,
                true,
            )
            .map_err(|_| String::from("conversation preparation failed"))?;
        let selection = prepared.context.selection;
        let pinned = Arc::new(PinnedDesktopRequest {
            context_revision: selection.revision,
            wire_execution: voxgolem_core::ipc::ExecutionId {
                session_id: voxgolem_core::ipc::WireId::from_operation_id(&selection.conversation)
                    .map_err(|_| String::from("invalid prepared conversation"))?,
                generation: voxgolem_core::ipc::WireId::from_operation_id(&prepared.request)
                    .map_err(|_| String::from("invalid prepared request"))?,
            },
            conversation: selection.conversation,
            parent: selection.parent,
            ancestors: selection.ancestor_ids,
            request: prepared.request,
        });
        drop(selection.turns);
        let history = provider_turns(prepared.context.provider_messages);
        let _publication_admission = app_state
            .prompt_publication_gate
            .lock()
            .map_err(|_| String::from("prompt publication unavailable"))?;
        let _lifecycle = app_state
            .lifecycle_gate
            .lock()
            .map_err(|_| String::from("lifecycle unavailable"))?;
        ensure_app_running(resources.exit_cleanup_started)?;
        if preparation.ticket.cancelled.load(Ordering::Acquire)
            || app_state.reset_in_progress.load(Ordering::Acquire)
            || app_state
                .settings_publication_in_progress
                .load(Ordering::Acquire)
            || settings_ticket
                != app_state
                    .assistant_settings_generation
                    .load(Ordering::SeqCst)
            || publication_ticket != app_state.prompt_publication_epoch.load(Ordering::SeqCst)
        {
            return Err(String::from("conversation admission was invalidated"));
        }
        if let Some((runtime, utterance, token)) = resources.native_voice {
            if !runtime.is_current(token.capture_id, token.epoch)
                || utterance.load(Ordering::Acquire) != token.utterance
                || current_runtime_phase(resources.voice_pipeline_state)?
                    != RuntimePhasePayload::Processing
            {
                return Err(String::from("voice utterance was retired before admission"));
            }
        }
        let mut coordinator = app_state
            .conversation_session
            .lock()
            .map_err(|_| String::from("assistant coordinator unavailable"))?;
        let snapshot = coordinator
            .admit_with_context(request_id, prompt, history)
            .map_err(|error| format!("assistant request could not start: {error:?}"))?;
        let history = snapshot.history;
        let preferences = snapshot.policy;
        let instant_model = preferences.instant_model;
        let execution_id = snapshot.execution_id;
        drop(coordinator);

        let selected_client = is_opencode.then(|| {
            opencode_client
                .clone()
                .expect("OpenCode availability was checked before admission")
        });
        let (physical_generation, cancelled, cancellation_signal, settled) =
            match register_active_prompt(
                &app_state.active_prompt,
                &app_state.active_prompt_generation,
                request_id,
                execution_id,
                None,
                app_state.prompt_publication_epoch.load(Ordering::SeqCst),
            ) {
                Ok(registration) => registration,
                Err(error) => {
                    if let Ok(mut session) = app_state.conversation_session.lock() {
                        let _ = session.settle(
                            execution_id,
                            voxgolem_core::conversation::SettlementIntent::Cancelled,
                        );
                    }
                    return Err(error);
                }
            };
        let control = app_state
            .active_prompt
            .lock()
            .map_err(|_| String::from("active prompt lock is poisoned"))?
            .as_mut()
            .filter(|active| {
                active.request_id == request_id && active.generation == physical_generation
            })
            .map(|active| {
                active.pinned = Some(pinned);
                active.clone()
            })
            .ok_or_else(|| String::from("active prompt registration disappeared"))?;
        control
            .native_owned
            .store(resources.native_voice.is_some(), Ordering::Release);
        if let Err(error) = apply_voice_pipeline_transition(
            resources.voice_pipeline_state,
            resources.voice_pipeline_config,
            voxgolem_core::voice_pipeline::VoicePipelineEvent::SubmitPrompt,
        ) {
            if let Ok(mut session) = app_state.conversation_session.lock() {
                let _ = session.settle(
                    execution_id,
                    voxgolem_core::conversation::SettlementIntent::Failed,
                );
            }
            let _ = clear_active_prompt(&app_state.active_prompt, request_id, physical_generation);
            return Err(error);
        }
        let guard = ActivePromptGuard {
            active_prompt: Arc::clone(&app_state.active_prompt),
            conversation_session: Arc::clone(&app_state.conversation_session),
            request_id: request_id.to_string(),
            generation: physical_generation,
            execution_id,
            cancelled: Arc::clone(&cancelled),
            armed: Arc::new(AtomicBool::new(true)),
            abort_client: Arc::clone(&control.abort_client),
            prompt_cleanup: Arc::clone(&app_state.prompt_cleanup),
            settled,
            lifecycle_gate: Arc::clone(&app_state.lifecycle_gate),
            terminal_kind: Arc::clone(&control.terminal_kind),
            voice_pipeline_state: Arc::clone(resources.voice_pipeline_state),
            voice_pipeline_config: resources.voice_pipeline_config,
        };

        // Publish Active and retire PREPARING under the same lifecycle guard.
        // Stop can observe either owner, never a gap between the two.
        preparation.retire();
        Ok(RegisteredAssistantRequest {
            request: AssistantRequestContext {
                generation: execution_id,
                instant_model,
                preferences,
                history,
                started,
                source,
                prompt: snapshot.prompt,
                web_enabled,
                fast_mode,
            },
            physical_generation,
            cancelled,
            cancellation_signal,
            opencode_client: selected_client,
            control,
            guard,
        })
    }
}

fn finish_assistant_request(
    app_state: &AppState,
    request_id: &str,
    active_generation: u64,
    generation: voxgolem_core::conversation::ExecutionId,
    result: voxgolem_core::assistant::InstantOutcome,
) -> Result<voxgolem_core::conversation::UpdateResult, String> {
    accept_assistant_stage_if_active(
        app_state,
        request_id,
        active_generation,
        generation,
        voxgolem_core::assistant::Stage::Instant,
        voxgolem_core::assistant::StageResult::Instant(result),
    )
}

fn accept_assistant_stage_if_active(
    app_state: &AppState,
    request_id: &str,
    active_generation: u64,
    generation: voxgolem_core::conversation::ExecutionId,
    stage: voxgolem_core::assistant::Stage,
    result: voxgolem_core::assistant::StageResult,
) -> Result<voxgolem_core::conversation::UpdateResult, String> {
    app_state
        .conversation
        .accept_stage(request_id, active_generation, generation, stage, result)
}

impl DesktopConversationRuntime {
    fn accept_stage(
        &self,
        request_id: &str,
        active_generation: u64,
        generation: voxgolem_core::conversation::ExecutionId,
        stage: voxgolem_core::assistant::Stage,
        result: voxgolem_core::assistant::StageResult,
    ) -> Result<voxgolem_core::conversation::UpdateResult, String> {
        let app_state = self;
        let _lifecycle = app_state
            .lifecycle_gate
            .lock()
            .map_err(|_| String::from("lifecycle gate is poisoned"))?;
        let active = app_state
            .active_prompt
            .lock()
            .map_err(|_| String::from("active prompt lock is poisoned"))?;
        if !active.as_ref().is_some_and(|active| {
            active.request_id == request_id
                && active.generation == active_generation
                && !active.cancelled.load(Ordering::SeqCst)
        }) {
            return Ok(voxgolem_core::conversation::UpdateResult::IgnoredStale);
        }
        Ok(app_state
            .conversation_session
            .lock()
            .map_err(|_| String::from("assistant coordinator lock is poisoned"))?
            .update(generation, stage, result))
    }
}

fn commit_assistant_request_if_active(
    app_state: &AppState,
    request_id: &str,
    active_generation: u64,
    generation: voxgolem_core::conversation::ExecutionId,
    control: &ActivePrompt,
) -> Result<CommitAssistantResult, String> {
    let result =
        app_state
            .conversation
            .commit(request_id, active_generation, generation, control, || {
                let _ = apply_voice_pipeline_transition(
                    &app_state.voice_pipeline_state,
                    app_state.voice_pipeline_config,
                    voxgolem_core::voice_pipeline::VoicePipelineEvent::PromptCompleted,
                );
            });
    #[cfg(feature = "app-benchmark")]
    if matches!(result, Ok(CommitAssistantResult::Committed)) {
        app_benchmark::mark("canonical_turn_committed");
    }
    result
}

async fn commit_assistant_request_worker(
    app: &tauri::AppHandle,
    request_id: &str,
    active_generation: u64,
    generation: voxgolem_core::conversation::ExecutionId,
    control: &ActivePrompt,
) -> Result<CommitAssistantResult, String> {
    let app = app.clone();
    let request_id = request_id.to_owned();
    let control = control.clone();
    spawn_runtime_blocking(move || {
        let state = app.state::<AppState>();
        let _lease = begin_update_sensitive_operation(&state.update_installation_gate)?;
        commit_assistant_request_if_active(
            &state,
            &request_id,
            active_generation,
            generation,
            &control,
        )
    })
    .await
    .map_err(|_| String::from("completion worker failed"))?
}

impl DesktopConversationRuntime {
    fn commit(
        &self,
        request_id: &str,
        active_generation: u64,
        generation: voxgolem_core::conversation::ExecutionId,
        control: &ActivePrompt,
        on_completed: impl FnOnce(),
    ) -> Result<CommitAssistantResult, String> {
        use voxgolem_conversation_store::{CompletionAttempt, CompletionDecision};
        use voxgolem_core::conversation::{AppliedOutcome, SettlementIntent, SettlementResult};
        use voxgolem_core::durable_conversation::{OperationBody, Provenance, TerminalStage};
        use voxgolem_core::ipc::{self, PromptOutcome};
        let (completion, model) = {
            let _lifecycle = self
                .lifecycle_gate
                .lock()
                .map_err(|_| String::from("lifecycle unavailable"))?;
            let active = self
                .active_prompt
                .lock()
                .map_err(|_| String::from("active request unavailable"))?;
            if !active.as_ref().is_some_and(|a| {
                a.request_id == request_id
                    && a.generation == active_generation
                    && !a.cancelled.load(Ordering::Acquire)
            }) {
                return match *control
                    .terminal_kind
                    .lock()
                    .map_err(|_| String::from("completion authority unavailable"))?
                {
                    Some(TerminalKind::Completed | TerminalKind::Refused) => {
                        Ok(CommitAssistantResult::Committed)
                    }
                    Some(TerminalKind::Unsaved) => Ok(CommitAssistantResult::Unsaved),
                    Some(TerminalKind::Cancelled) => Ok(CommitAssistantResult::Cancelled),
                    _ => Err(String::from("assistant request is no longer active")),
                };
            }
            let mut session = self
                .conversation_session
                .lock()
                .map_err(|_| String::from("coordinator unavailable"))?;
            let model = format!("{:?}", session.policy().instant_model);
            (
                session
                    .begin_settlement(generation)
                    .map_err(|_| String::from("assistant result did not resolve"))?,
                model,
            )
        };
        let pinned = control
            .pinned
            .as_ref()
            .ok_or_else(|| String::from("prepared request unavailable"))?;
        let body = OperationBody::TurnCompleted {
            conversation: pinned.conversation.clone(),
            parent: pinned.parent.clone(),
            request: pinned.request.clone(),
            prompt: completion.prompt.clone(),
            answer: completion.answer.clone(),
            sources: completion.sources.clone(),
            terminal_stage: match completion.final_stage {
                voxgolem_core::assistant::Stage::Instant => TerminalStage::Instant,
                voxgolem_core::assistant::Stage::Deep => TerminalStage::Deep,
                voxgolem_core::assistant::Stage::Review => TerminalStage::Review,
            },
            provenance: Provenance {
                requested_model: model,
                returned_model: None,
                policy_id: "desktop-assistant".into(),
                policy_version: "1".into(),
                instruction_profile_id: "desktop-assistant".into(),
                instruction_profile_version: "1".into(),
                context: pinned.ancestors.clone(),
            },
        };
        let mut durable = self
            .durable_store
            .lock()
            .map_err(|_| String::from("durable conversation unavailable"))?;
        // Successful admission already opened this owner. Never reopen or choose
        // new context after inference; storage operation failures arbitrate below.
        let store = durable
            .store
            .as_mut()
            .ok_or_else(|| String::from("prepared store unavailable"))?;
        let (result, notification) = store.complete_selected_body_with_authority(
            body,
            || {
                let authority = (|| {
                    let lifecycle = self.lifecycle_gate.lock().map_err(|_| ())?;
                    let active = self.active_prompt.lock().map_err(|_| ())?;
                    let session = self.conversation_session.lock().map_err(|_| ())?;
                    let unsaved = self.unsaved_result.lock().map_err(|_| ())?;
                    let payload = control.terminal_payload.lock().map_err(|_| ())?;
                    let terminal = control.terminal_kind.lock().map_err(|_| ())?;
                    let current = active.as_ref().is_some_and(|a| {
                        a.request_id == request_id
                            && a.generation == active_generation
                            && a.assistant_generation == generation
                            && !a.cancelled.load(Ordering::Acquire)
                    });
                    let decision = if !current || *terminal == Some(TerminalKind::Cancelled) {
                        CompletionDecision::Cancelled
                    } else if terminal.is_none()
                        && payload.is_none()
                        && unsaved.is_none()
                        && session.unresolved_save().is_none()
                        && session.active_execution() == Some(generation)
                    {
                        CompletionDecision::Authorized
                    } else {
                        CompletionDecision::Unavailable
                    };
                    Ok::<_, ()>((
                        (lifecycle, active, session, unsaved, payload, terminal),
                        decision,
                    ))
                })();
                match authority {
                    Ok((guard, decision)) => (Some(guard), decision),
                    Err(()) => (None, CompletionDecision::Unavailable),
                }
            },
            |authority, attempt| {
                let Some((_lifecycle, active, session, unsaved, payload, terminal_guard)) =
                    authority.as_mut()
                else {
                    return (Err(String::from("completion authority unavailable")), None);
                };
                let (outcome, terminal, disposition) = match attempt {
                    CompletionAttempt::Cancelled => {
                        return (Ok(CommitAssistantResult::Cancelled), None);
                    }
                    CompletionAttempt::Unavailable => {
                        return (Err(String::from("completion authority unavailable")), None);
                    }
                    CompletionAttempt::Finished(Ok(completed)) if completed.saved => {
                        let turn = match ipc::turn_from_record(&completed.record, Some(request_id))
                        {
                            Ok(turn) => turn,
                            Err(_) => {
                                return (Err(String::from("saved turn projection failed")), None);
                            }
                        };
                        let refusal =
                            matches!(turn.answer.content, ipc::MessageContentKind::Refusal(_));
                        let outcome = if refusal {
                            PromptOutcome::refused(turn)
                        } else {
                            PromptOutcome::completed(turn)
                        };
                        let outcome = match outcome {
                            Ok(outcome) => outcome,
                            Err(_) => {
                                return (Err(String::from("saved turn projection failed")), None);
                            }
                        };
                        (
                            outcome,
                            if refusal {
                                TerminalKind::Refused
                            } else {
                                TerminalKind::Completed
                            },
                            CommitAssistantResult::Committed,
                        )
                    }
                    CompletionAttempt::Finished(result) => {
                        let reason = if result.is_err() {
                            ipc::UnsavedReason::StorageError
                        } else {
                            ipc::UnsavedReason::ContextUnavailable
                        };
                        let projection = match ipc::UnsavedResult::new(
                            request_id.into(),
                            pinned.wire_execution.clone(),
                            completion.prompt,
                            completion.answer,
                            completion.sources,
                            completion.final_stage.into(),
                            reason,
                        ) {
                            Ok(value) => Arc::new(value),
                            Err(_) => {
                                return (
                                    Err(String::from("unsaved result validation failed")),
                                    None,
                                );
                            }
                        };
                        **unsaved = Some(Arc::clone(&projection));
                        (
                            PromptOutcome::unsaved(projection),
                            TerminalKind::Unsaved,
                            CommitAssistantResult::Unsaved,
                        )
                    }
                };
                let settled = if disposition == CommitAssistantResult::Unsaved {
                    session.settle_unsaved(generation)
                } else {
                    session.settle(generation, SettlementIntent::Success)
                };
                if !matches!(
                    settled,
                    SettlementResult::Applied(
                        AppliedOutcome::Completed(_) | AppliedOutcome::Refused(_)
                    )
                ) {
                    return (Err(String::from("completion settlement failed")), None);
                }
                **payload = Some(outcome);
                **terminal_guard = Some(terminal);
                control.settled.store(true, Ordering::Release);
                on_completed();
                let notification = active.take().map(|a| a.completion_signal);
                (Ok(disposition), notification)
            },
        );
        drop(durable);
        if let Some(notification) = notification {
            notification.notify_one();
        }
        result
    }
}

fn cancel_assistant_request(
    app_state: &AppState,
    generation: voxgolem_core::conversation::ExecutionId,
) -> voxgolem_core::conversation::SettlementResult {
    app_state.conversation.cancel(generation, |current| {
        cancel_matching_prompt_tts(Some(current), &current.request_id, || {
            cancel_active_tts_generation(app_state)
        });
        repair_cancelled_prompt_runtime(app_state);
    })
}

impl DesktopConversationRuntime {
    fn cancel(
        &self,
        generation: voxgolem_core::conversation::ExecutionId,
        repair: impl FnOnce(&ActivePrompt),
    ) -> voxgolem_core::conversation::SettlementResult {
        let app_state = self;
        let Ok(_lifecycle) = app_state.lifecycle_gate.lock() else {
            return voxgolem_core::conversation::SettlementResult::IgnoredStale;
        };
        let Ok(mut active) = app_state.active_prompt.lock() else {
            return voxgolem_core::conversation::SettlementResult::IgnoredStale;
        };
        let Ok(mut session) = app_state.conversation_session.lock() else {
            return voxgolem_core::conversation::SettlementResult::IgnoredStale;
        };
        let matching = active
            .as_ref()
            .is_some_and(|active| active.assistant_generation == generation);
        let result = session.settle(
            generation,
            voxgolem_core::conversation::SettlementIntent::Cancelled,
        );
        let cleanup = if matches!(
            result,
            voxgolem_core::conversation::SettlementResult::Applied(
                voxgolem_core::conversation::AppliedOutcome::Cancelled
            )
        ) && matching
        {
            let current = active.as_ref().expect("matching prompt should exist");
            record_terminal_kind(&current.terminal_kind, TerminalKind::Cancelled);
            current.cancelled.store(true, Ordering::Release);
            current.settled.store(true, Ordering::Release);
            repair(current);
            let abort_claim = claim_prompt_abort(&current.abort_client, &app_state.prompt_cleanup);
            let deep_handle = claim_prompt_deep_handle(current);
            let deep_abort = claim_prompt_deep_abort(current);
            Some(PromptPhysicalCleanup {
                active: active.take().expect("matching prompt should exist"),
                abort_claim,
                deep_handle,
                deep_abort,
                cancel: true,
            })
        } else {
            None
        };
        drop(session);
        drop(active);
        drop(_lifecycle);
        if let Some(cleanup) = cleanup {
            cleanup.cancel_detached();
        }
        result
    }
}

fn fail_assistant_request(
    app_state: &AppState,
    generation: voxgolem_core::conversation::ExecutionId,
    message: &str,
) -> voxgolem_core::conversation::SettlementResult {
    app_state.conversation.fail(generation, || {
        repair_failed_prompt_runtime(app_state, message)
    })
}

impl DesktopConversationRuntime {
    fn fail(
        &self,
        generation: voxgolem_core::conversation::ExecutionId,
        repair: impl FnOnce(),
    ) -> voxgolem_core::conversation::SettlementResult {
        let app_state = self;
        let Ok(_lifecycle) = app_state.lifecycle_gate.lock() else {
            return voxgolem_core::conversation::SettlementResult::IgnoredStale;
        };
        let Ok(mut active) = app_state.active_prompt.lock() else {
            return voxgolem_core::conversation::SettlementResult::IgnoredStale;
        };
        let Ok(mut session) = app_state.conversation_session.lock() else {
            return voxgolem_core::conversation::SettlementResult::IgnoredStale;
        };
        let matching = active
            .as_ref()
            .is_some_and(|active| active.assistant_generation == generation);
        let result = session.settle(
            generation,
            voxgolem_core::conversation::SettlementIntent::Failed,
        );
        let cleanup = if matches!(
            result,
            voxgolem_core::conversation::SettlementResult::Applied(
                voxgolem_core::conversation::AppliedOutcome::Failed
            )
        ) && matching
        {
            let current = active.as_ref().expect("matching prompt should exist");
            record_terminal_kind(&current.terminal_kind, TerminalKind::Failed);
            current.cancelled.store(true, Ordering::Release);
            current.settled.store(true, Ordering::Release);
            repair();
            let abort_claim = claim_prompt_abort(&current.abort_client, &app_state.prompt_cleanup);
            let deep_handle = claim_prompt_deep_handle(current);
            let deep_abort = claim_prompt_deep_abort(current);
            Some(PromptPhysicalCleanup {
                active: active.take().expect("matching prompt should exist"),
                abort_claim,
                deep_handle,
                deep_abort,
                cancel: true,
            })
        } else {
            None
        };
        drop(session);
        drop(active);
        drop(_lifecycle);
        if let Some(cleanup) = cleanup {
            cleanup.cancel_detached();
        }
        result
    }
}

struct OpencodeStreamContext<'a> {
    app: &'a tauri::AppHandle,
    active_prompt: &'a Mutex<Option<ActivePrompt>>,
    request_id: &'a str,
    generation: u64,
    client: &'a voxgolem_platform::opencode::OpencodeClient,
    cancelled: &'a AtomicBool,
    cancellation_signal: &'a tokio::sync::watch::Sender<bool>,
}

struct TransientOpencodeClient {
    client: voxgolem_platform::opencode::OpencodeClient,
    armed: bool,
    cleanup_permit: Option<PromptCleanupPermit>,
}

type CleanupCallback<T> = Box<dyn FnOnce(T) -> futures_util::future::BoxFuture<'static, ()> + Send>;

struct SupervisedCreation<T: Send + 'static> {
    handle: Option<tauri::async_runtime::JoinHandle<T>>,
    cleanup: Option<CleanupCallback<T>>,
}

impl<T: Send + 'static> SupervisedCreation<T> {
    fn new(handle: tauri::async_runtime::JoinHandle<T>, cleanup: CleanupCallback<T>) -> Self {
        Self {
            handle: Some(handle),
            cleanup: Some(cleanup),
        }
    }

    async fn join(&mut self) -> Result<T, String> {
        let result = self
            .handle
            .as_mut()
            .expect("supervised creation handle must exist")
            .await
            .map_err(|error| error.to_string())?;
        self.handle.take();
        self.cleanup.take();
        Ok(result)
    }
}

impl<T: Send + 'static> Drop for SupervisedCreation<T> {
    fn drop(&mut self) {
        let (Some(handle), Some(cleanup)) = (self.handle.take(), self.cleanup.take()) else {
            return;
        };
        tauri::async_runtime::spawn(async move {
            if let Ok(value) = handle.await {
                cleanup(value).await;
            }
        });
    }
}

struct TransientOpencodeCreation {
    inner: SupervisedCreation<
        Result<
            voxgolem_platform::opencode::OpencodeClient,
            voxgolem_platform::opencode::OpencodeServerError,
        >,
    >,
    cleanup_permit: Arc<Mutex<Option<PromptCleanupPermit>>>,
}

async fn abort_direct_opencode_client(client: &voxgolem_platform::opencode::OpencodeClient) {
    let _ = tokio::time::timeout(Duration::from_secs(1), client.abort()).await;
}

impl TransientOpencodeClient {
    fn spawn_cleanup(&mut self) -> tauri::async_runtime::JoinHandle<()> {
        self.armed = false;
        let client = self.client.clone();
        let cleanup_permit = self
            .cleanup_permit
            .take()
            .expect("transient client should own cleanup permit");
        tauri::async_runtime::spawn(async move {
            let _cleanup_permit = cleanup_permit;
            cleanup_transient_client(client).await;
        })
    }

    async fn finish(mut self) {
        let task = self.spawn_cleanup();
        let _ = task.await;
    }
}

impl Drop for TransientOpencodeClient {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        drop(self.spawn_cleanup());
    }
}

impl TransientOpencodeCreation {
    fn new(
        base: voxgolem_platform::opencode::OpencodeClient,
        prompt_cleanup: &Arc<PromptCleanupTracker>,
    ) -> Self {
        let cleanup_permit = Arc::new(Mutex::new(Some(prompt_cleanup.register())));
        let permit_for_cleanup = Arc::clone(&cleanup_permit);
        let handle = tauri::async_runtime::spawn(async move { base.create_transient().await });
        Self {
            inner: SupervisedCreation::new(
                handle,
                Box::new(move |result| {
                    let cleanup_permit = take_once(&permit_for_cleanup);
                    Box::pin(async move {
                        let _cleanup_permit = cleanup_permit;
                        if let Ok(client) = result {
                            cleanup_transient_client(client).await;
                        }
                    })
                }),
            ),
            cleanup_permit,
        }
    }

    async fn join(
        &mut self,
    ) -> Result<
        (
            voxgolem_platform::opencode::OpencodeClient,
            PromptCleanupPermit,
        ),
        String,
    > {
        let client = self
            .inner
            .join()
            .await?
            .map_err(|error| error.to_string())?;
        let cleanup_permit = take_once(&self.cleanup_permit)
            .ok_or_else(|| String::from("transient cleanup ownership disappeared"))?;
        Ok((client, cleanup_permit))
    }
}

async fn create_transient_opencode_client(
    base: &voxgolem_platform::opencode::OpencodeClient,
    cancellation: &tokio::sync::watch::Sender<bool>,
    prompt_cleanup: &Arc<PromptCleanupTracker>,
) -> Result<TransientOpencodeClient, String> {
    let mut receiver = cancellation.subscribe();
    if *receiver.borrow() {
        return Err(String::from("assistant request cancelled"));
    }
    let mut creation = TransientOpencodeCreation::new(base.clone(), prompt_cleanup);
    tokio::select! {
        biased;
        _ = receiver.changed() => Err(String::from("assistant request cancelled")),
        result = creation.join() => result
            .map(|(client, cleanup_permit)| TransientOpencodeClient {
                client,
                armed: true,
                cleanup_permit: Some(cleanup_permit),
            }),
    }
}

async fn cleanup_transient_client(client: voxgolem_platform::opencode::OpencodeClient) {
    cleanup_sequential(
        Duration::from_secs(1),
        || client.abort(),
        || client.delete(),
    )
    .await;
}

async fn cleanup_sequential<A, D, AF, DF, AR, DR>(timeout: Duration, abort: A, delete: D)
where
    A: FnOnce() -> AF,
    D: FnOnce() -> DF,
    AF: std::future::Future<Output = AR>,
    DF: std::future::Future<Output = DR>,
{
    let _ = tokio::time::timeout(timeout, abort()).await;
    let _ = tokio::time::timeout(timeout, delete()).await;
}

async fn race_durable_cancellation<F, T>(
    receiver: &mut tokio::sync::watch::Receiver<bool>,
    future: F,
) -> Result<T, ()>
where
    F: std::future::Future<Output = T>,
{
    if *receiver.borrow() {
        return Err(());
    }
    tokio::select! {
        biased;
        _ = receiver.changed() => Err(()),
        result = future => Ok(result),
    }
}

#[tauri::command]
async fn submit_prompt(
    request_id: String,
    prompt: String,
    source: Option<CompletionSource>,
    updates: Channel<PromptExecutionEventPayload>,
    app: tauri::AppHandle,
    app_state: tauri::State<'_, AppState>,
) -> Result<PromptFinalPayload, String> {
    #[cfg(feature = "app-benchmark")]
    app_benchmark::mark("prompt_command_started");
    let result = DesktopStageDispatcher { app_state, app }
        .submit(request_id, prompt, source, Some(updates), None)
        .await;
    #[cfg(feature = "app-benchmark")]
    if result.is_ok() {
        app_benchmark::mark("command_result_ready");
    }
    result
}

/// Concrete provider/stage adapter. It borrows shell resources, never clones
/// AppState or owns canonical state; all execution transitions go to its owner.
struct DesktopStageDispatcher<'a> {
    app_state: tauri::State<'a, AppState>,
    app: tauri::AppHandle,
}

impl DesktopStageDispatcher<'_> {
    async fn submit(
        self,
        request_id: String,
        prompt: String,
        source: Option<CompletionSource>,
        updates: Option<Channel<PromptExecutionEventPayload>>,
        voice: Option<desktop_voice_adapter::VoiceAdmissionToken>,
    ) -> Result<PromptFinalPayload, String> {
        let app = self.app.clone();
        let execution = Arc::new(Mutex::new(None));
        let result = self
            .execute(
                request_id.clone(),
                prompt,
                source,
                updates,
                voice,
                Arc::clone(&execution),
            )
            .await;
        if let Some((execution, wire_execution)) = execution
            .lock()
            .ok()
            .and_then(|execution| execution.clone())
        {
            desktop_voice_adapter::finish_reply(
                &app,
                &request_id,
                execution,
                &wire_execution,
                voice.is_some(),
                &result,
            );
        }
        result
    }

    async fn execute(
        self,
        request_id: String,
        prompt: String,
        source: Option<CompletionSource>,
        updates: Option<Channel<PromptExecutionEventPayload>>,
        voice: Option<desktop_voice_adapter::VoiceAdmissionToken>,
        execution_receipt: Arc<
            Mutex<
                Option<(
                    voxgolem_core::conversation::ExecutionId,
                    voxgolem_core::ipc::ExecutionId,
                )>,
            >,
        >,
    ) -> Result<PromptFinalPayload, String> {
        let app_state = self.app_state;
        let app = self.app;
        let _update_guard = begin_update_sensitive_operation(&app_state.update_installation_gate)?;
        ensure_startup_ready_for_prompt(&app_state.startup_state)?;
        validate_prompt_request_id(&request_id)?;
        let prompt = validate_prompt_text(prompt)?;
        // Keep capture independent of preference preparation; native admission
        // waits for its existing owner once before the canonical policy snapshot.
        let settings_admission = if voice.is_some() {
            Some(lock_live_settings_operation(&app_state).await?)
        } else {
            None
        };
        if updates.is_none() && voice.is_none() {
            return Err(String::from("prompt observation authority is unavailable"));
        }
        // Reserve before handing work to the blocking pool. The closure owns
        // this lease even if its async waiter is dropped while queued/running.
        let preparation = app_state.conversation.reserve_preparation(&request_id)?;
        let worker_app = app.clone();
        let worker_prompt = prompt.clone();
        let registered = spawn_runtime_blocking(move || {
            let state = worker_app.state::<AppState>();
            let mut resources = state.prompt_admission_resources();
            if let Some(token) = voice {
                resources.native_voice =
                    Some((&state.native_voice, &state.partial_voice_session, token));
            }
            state.conversation.admit_prepared(
                resources,
                &worker_prompt,
                source.unwrap_or(CompletionSource::Typed),
                preparation,
            )
        })
        .await
        .map_err(|_| String::from("admission worker failed"))?;
        drop(settings_admission);
        let registered = match registered {
            Ok(registered) => registered,
            Err(error) => {
                return preparation_failure_payload(
                    &request_id,
                    error,
                    current_runtime_phase(&app_state.voice_pipeline_state),
                );
            }
        };
        let RegisteredAssistantRequest {
            request: assistant_request,
            physical_generation: generation,
            cancelled,
            cancellation_signal,
            opencode_client,
            control: active_prompt_control,
            guard: active_prompt_guard,
        } = registered;
        *execution_receipt
            .lock()
            .map_err(|_| String::from("execution receipt unavailable"))? = Some((
            assistant_request.generation,
            active_prompt_control
                .pinned
                .as_ref()
                .ok_or_else(|| String::from("prepared identity unavailable"))?
                .wire_execution
                .clone(),
        ));
        #[cfg(feature = "app-benchmark")]
        app_benchmark::mark("prompt_admitted");
        *active_prompt_control
            .updates
            .lock()
            .map_err(|_| String::from("prompt update channel lock is poisoned"))? = updates;
        desktop_voice_adapter::begin_reply(&app, &request_id, &prompt, &active_prompt_control)?;
        if !assistant_request.web_enabled {
            emit_prompt_event_controlled(
                &app,
                &request_id,
                generation,
                PromptExecutionEventPayload::Status {
                    message: String::from(
                        "Web lookup disabled; current sources will not be retrieved or verified",
                    ),
                },
            )
            .map_err(String::from)?;
        }
        let native_search = search_runtime::native_search_eligible(&assistant_request.preferences);
        let file_turn = if native_search
            && !assistant_request.preferences.deep_enabled
            && !assistant_request.preferences.review_enabled
        {
            app_state.runtime_config.as_ref().and_then(|config| {
                voxgolem_platform::file_tools::FileTurn::from_config(
                    &config.file_tools,
                    &app_state.conversation.search.files,
                )
            })
        } else {
            None
        };
        let is_opencode = opencode_client.is_some();
        if assistant_request.preferences.deep_enabled {
            if let Err(error) =
                ensure_agent_prerequisites(&app_state, assistant_request.preferences.deep_model)
            {
                fail_assistant_request(&app_state, assistant_request.generation, &error);
                return Err(error);
            }
        }
        if assistant_request.preferences.review_enabled {
            if let Err(error) =
                ensure_agent_prerequisites(&app_state, assistant_request.preferences.review_model)
            {
                fail_assistant_request(&app_state, assistant_request.generation, &error);
                return Err(error);
            }
        }
        if let Some(expected_profile) = local_profile_for_model(assistant_request.instant_model) {
            let selected_profile = *app_state
                .selected_response_profile
                .lock()
                .map_err(|_| String::from("selected response profile lock is poisoned"))?;
            if selected_profile != expected_profile {
                fail_assistant_request(
                    &app_state,
                    assistant_request.generation,
                    "selected local model is not loaded",
                );
                return Err(String::from("selected local model is not loaded"));
            }
        }
        let mut deep_task = None;
        for stage in initial_stage_sequence(assistant_request.preferences.deep_enabled) {
            if stage == StagePayload::Deep {
                let stage_result = emit_stage_event_controlled(
                    &app,
                    &request_id,
                    generation,
                    StagePayload::Deep,
                    StageStatusPayload::Queued,
                    None,
                );
                if let Err(error) = stage_result {
                    match error {
                        PromptControlError::Cancelled => {
                            return finish_cancelled_prompt(
                                &app,
                                &app_state,
                                &request_id,
                                assistant_request.generation,
                                &active_prompt_control,
                            );
                        }
                        PromptControlError::Error(error) => return Err(error),
                    }
                }
                if !native_search {
                    deep_task = start_deep_task(
                        &app,
                        &request_id,
                        &assistant_request.prompt,
                        &assistant_request.history,
                        assistant_request.preferences.deep_model,
                        assistant_request.web_enabled,
                        &active_prompt_control,
                    );
                }
            } else {
                let stage_result = emit_stage_event_controlled(
                    &app,
                    &request_id,
                    generation,
                    StagePayload::Instant,
                    StageStatusPayload::Running,
                    None,
                );
                if let Err(error) = stage_result {
                    match error {
                        PromptControlError::Cancelled => {
                            return finish_cancelled_prompt(
                                &app,
                                &app_state,
                                &request_id,
                                assistant_request.generation,
                                &active_prompt_control,
                            );
                        }
                        PromptControlError::Error(error) => return Err(error),
                    }
                }
            }
        }
        let prefetched_answer = {
            let _lifecycle = app_state
                .completion_lifecycle_lock
                .lock()
                .map_err(|_| String::from("completion lifecycle lock is poisoned"))?;
            let prefetched_answer =
                if search_runtime::consume_prefetch(&assistant_request.preferences) {
                    let prefetch_key = PrefetchKey {
                        context: active_prompt_control
                            .pinned
                            .as_ref()
                            .map(|pinned| PrefetchContext {
                                revision: pinned.context_revision.clone(),
                                conversation: Some(pinned.conversation.clone()),
                                parent: pinned.parent.clone(),
                            })
                            .ok_or_else(|| String::from("prepared context unavailable"))?,
                        prompt: prompt.clone(),
                        history: assistant_request.history.clone(),
                        model: assistant_request.instant_model,
                    };
                    take_and_invalidate_prefetch(
                        &app_state.prefetch_cache,
                        &app_state.prefetch_generation,
                        &app_state.assistant_settings_generation,
                        &prefetch_key,
                    )?
                } else {
                    None
                };
            clear_completion_request_state_locked(&app_state, false)?;
            invalidate_prefetch(&app_state)?;
            prefetched_answer
        };
        if let Some(answer) = prefetched_answer {
            let answer_text = assistant_content_text(&answer).to_string();
            match emit_prompt_event_controlled(
                &app,
                &request_id,
                generation,
                PromptExecutionEventPayload::Text {
                    text: answer_text.clone(),
                },
            ) {
                Ok(()) => {}
                Err(PromptControlError::Cancelled) => {
                    return finish_cancelled_prompt(
                        &app,
                        &app_state,
                        &request_id,
                        assistant_request.generation,
                        &active_prompt_control,
                    );
                }
                Err(PromptControlError::Error(error)) => return Err(error),
            }
            let instant_result = finish_assistant_request(
                &app_state,
                &request_id,
                generation,
                assistant_request.generation,
                voxgolem_core::assistant::InstantOutcome::Complete(answer),
            )?;
            if let Err(error) = resolve_enabled_agents(
                stage_context(
                    &app,
                    &app_state,
                    &request_id,
                    &assistant_request,
                    generation,
                    deep_task,
                    PromptCancellation {
                        active_generation: generation,
                        cancelled: &cancelled,
                        signal: &cancellation_signal,
                        control: &active_prompt_control,
                    },
                ),
                instant_result,
            )
            .await
            {
                if matches!(error, PromptControlError::Cancelled) {
                    return finish_cancelled_prompt(
                        &app,
                        &app_state,
                        &request_id,
                        assistant_request.generation,
                        &active_prompt_control,
                    );
                }
                return fail_started_prompt(
                    &app,
                    &app_state,
                    &request_id,
                    assistant_request.generation,
                    &active_prompt_control,
                    error.into_message(),
                );
            }
            if cancelled.load(Ordering::SeqCst) {
                return finish_cancelled_prompt(
                    &app,
                    &app_state,
                    &request_id,
                    assistant_request.generation,
                    &active_prompt_control,
                );
            }
            if commit_assistant_request_worker(
                &app,
                &request_id,
                generation,
                assistant_request.generation,
                &active_prompt_control,
            )
            .await?
                == CommitAssistantResult::Cancelled
            {
                return finish_cancelled_prompt(
                    &app,
                    &app_state,
                    &request_id,
                    assistant_request.generation,
                    &active_prompt_control,
                );
            }
            let runtime_phase = current_runtime_phase(&app_state.voice_pipeline_state)?;
            let _ = emit_terminal_prompt_event_controlled(
                &app,
                &active_prompt_control,
                PromptExecutionEventPayload::Completed {
                    runtime_phase: runtime_phase.clone(),
                },
            );
            active_prompt_guard.finish();
            return settled_prompt_payload(&request_id, runtime_phase, &active_prompt_control);
        }
        if custom_openai_model_for_instant(assistant_request.instant_model).is_some() {
            return submit_custom_prompt(
                &request_id,
                &prompt,
                assistant_request,
                &app,
                &app_state,
                PromptCancellation {
                    active_generation: generation,
                    cancelled: &cancelled,
                    signal: &cancellation_signal,
                    control: &active_prompt_control,
                },
                deep_task,
                file_turn,
            )
            .await;
        }
        if !is_opencode {
            let expected_profile = match assistant_request.instant_model {
                voxgolem_core::assistant::InstantModel::LocalFast => ResponseProfilePayload::Fast,
                voxgolem_core::assistant::InstantModel::LocalQuality => {
                    ResponseProfilePayload::Quality
                }
                _ => unreachable!("non-local providers return before local dispatch"),
            };
            if *app_state
                .selected_response_profile
                .lock()
                .map_err(|_| String::from("selected response profile lock is poisoned"))?
                != expected_profile
            {
                fail_assistant_request(
                    &app_state,
                    assistant_request.generation,
                    "selected local model is not loaded",
                );
                return Err(String::from("selected local model is not loaded"));
            }
            if cancelled.load(Ordering::SeqCst) {
                return finish_cancelled_prompt(
                    &app,
                    &app_state,
                    &request_id,
                    assistant_request.generation,
                    &active_prompt_control,
                );
            }
            let result = match stream_local_prompt(
                &app,
                &app_state,
                &request_id,
                generation,
                &prompt,
                &cancelled,
                &assistant_request.history,
            )
            .await
            {
                Ok(result) => result,
                Err(PromptControlError::Cancelled) => {
                    return finish_cancelled_prompt(
                        &app,
                        &app_state,
                        &request_id,
                        assistant_request.generation,
                        &active_prompt_control,
                    );
                }
                Err(PromptControlError::Error(error)) => {
                    if let Err(publication) = emit_prompt_event_controlled(
                        &app,
                        &request_id,
                        generation,
                        PromptExecutionEventPayload::Error {
                            message: error.clone(),
                        },
                    ) {
                        match publication {
                            PromptControlError::Cancelled => {
                                return finish_cancelled_prompt(
                                    &app,
                                    &app_state,
                                    &request_id,
                                    assistant_request.generation,
                                    &active_prompt_control,
                                );
                            }
                            PromptControlError::Error(error) => return Err(error),
                        }
                    }
                    match settle_instant_failure(
                        stage_context(
                            &app,
                            &app_state,
                            &request_id,
                            &assistant_request,
                            generation,
                            deep_task,
                            PromptCancellation {
                                active_generation: generation,
                                cancelled: &cancelled,
                                signal: &cancellation_signal,
                                control: &active_prompt_control,
                            },
                        ),
                        error,
                    )
                    .await
                    {
                        Ok(Some(result)) => return Ok(result),
                        Ok(None) => return Err(String::from("local response failed")),
                        Err(error) => return Err(error),
                    }
                }
            };
            let answer = prompt_execution_text(&result.events);
            if cancelled.load(Ordering::SeqCst) {
                return finish_cancelled_prompt(
                    &app,
                    &app_state,
                    &request_id,
                    assistant_request.generation,
                    &active_prompt_control,
                );
            }
            if answer.trim().is_empty() {
                let message = String::from("response provider completed without visible text");
                match settle_instant_failure(
                    stage_context(
                        &app,
                        &app_state,
                        &request_id,
                        &assistant_request,
                        generation,
                        deep_task,
                        PromptCancellation {
                            active_generation: generation,
                            cancelled: &cancelled,
                            signal: &cancellation_signal,
                            control: &active_prompt_control,
                        },
                    ),
                    message.clone(),
                )
                .await
                {
                    Ok(Some(result)) => return Ok(result),
                    Ok(None) => return Err(message),
                    Err(error) => return Err(error),
                }
            }
            let instant_outcome = voxgolem_core::assistant::InstantOutcome::Complete(
                voxgolem_core::assistant::Content::Text(answer.clone()),
            );
            let instant_result = finish_assistant_request(
                &app_state,
                &request_id,
                generation,
                assistant_request.generation,
                instant_outcome,
            )?;
            if let Err(error) = resolve_enabled_agents(
                stage_context(
                    &app,
                    &app_state,
                    &request_id,
                    &assistant_request,
                    generation,
                    deep_task,
                    PromptCancellation {
                        active_generation: generation,
                        cancelled: &cancelled,
                        signal: &cancellation_signal,
                        control: &active_prompt_control,
                    },
                ),
                instant_result,
            )
            .await
            {
                if matches!(error, PromptControlError::Cancelled) {
                    return finish_cancelled_prompt(
                        &app,
                        &app_state,
                        &request_id,
                        assistant_request.generation,
                        &active_prompt_control,
                    );
                }
                return fail_started_prompt(
                    &app,
                    &app_state,
                    &request_id,
                    assistant_request.generation,
                    &active_prompt_control,
                    error.into_message(),
                );
            }
            if cancelled.load(Ordering::SeqCst) {
                return finish_cancelled_prompt(
                    &app,
                    &app_state,
                    &request_id,
                    assistant_request.generation,
                    &active_prompt_control,
                );
            }
            if commit_assistant_request_worker(
                &app,
                &request_id,
                generation,
                assistant_request.generation,
                &active_prompt_control,
            )
            .await?
                == CommitAssistantResult::Cancelled
            {
                return finish_cancelled_prompt(
                    &app,
                    &app_state,
                    &request_id,
                    assistant_request.generation,
                    &active_prompt_control,
                );
            }
            let phase = current_runtime_phase(&app_state.voice_pipeline_state)?;
            let _ = emit_terminal_prompt_event_controlled(
                &app,
                &active_prompt_control,
                PromptExecutionEventPayload::Completed {
                    runtime_phase: phase.clone(),
                },
            );
            active_prompt_guard.finish();
            return settled_prompt_payload(&request_id, phase, &active_prompt_control);
        }
        let base_client =
            opencode_client.expect("OpenCode availability was checked before dispatch");
        let transient_client = match create_transient_opencode_client(
            &base_client,
            &cancellation_signal,
            &app_state.prompt_cleanup,
        )
        .await
        {
            Ok(client) => client,
            Err(_) if cancelled.load(Ordering::Acquire) => {
                return finish_cancelled_prompt(
                    &app,
                    &app_state,
                    &request_id,
                    assistant_request.generation,
                    &active_prompt_control,
                );
            }
            Err(error) => {
                return fail_started_prompt(
                    &app,
                    &app_state,
                    &request_id,
                    assistant_request.generation,
                    &active_prompt_control,
                    error,
                );
            }
        };
        let result = stream_opencode_prompt(
            OpencodeStreamContext {
                app: &app,
                active_prompt: &app_state.active_prompt,
                request_id: &request_id,
                generation,
                client: &transient_client.client,
                cancelled: &cancelled,
                cancellation_signal: &cancellation_signal,
            },
            &render_provider_prompt(&assistant_request.history, &prompt),
            assistant_request.instant_model,
        )
        .await;
        transient_client.finish().await;
        if cancelled.load(Ordering::SeqCst) {
            return finish_cancelled_prompt(
                &app,
                &app_state,
                &request_id,
                assistant_request.generation,
                &active_prompt_control,
            );
        }
        if let OpencodePromptResult::Failed(message) = &result {
            if let Err(publication) = emit_prompt_event_controlled(
                &app,
                &request_id,
                generation,
                PromptExecutionEventPayload::Error {
                    message: message.clone(),
                },
            ) {
                match publication {
                    PromptControlError::Cancelled => {
                        return finish_cancelled_prompt(
                            &app,
                            &app_state,
                            &request_id,
                            assistant_request.generation,
                            &active_prompt_control,
                        );
                    }
                    PromptControlError::Error(error) => return Err(error),
                }
            }
            match settle_instant_failure(
                stage_context(
                    &app,
                    &app_state,
                    &request_id,
                    &assistant_request,
                    generation,
                    deep_task,
                    PromptCancellation {
                        active_generation: generation,
                        cancelled: &cancelled,
                        signal: &cancellation_signal,
                        control: &active_prompt_control,
                    },
                ),
                message.clone(),
            )
            .await
            {
                Ok(Some(result)) => return Ok(result),
                Ok(None) => return Err(message.clone()),
                Err(error) => return Err(error),
            }
        }

        let (outcome, event, error_message) = match result {
            OpencodePromptResult::Completed(answer) => {
                if answer.trim().is_empty() {
                    let message = String::from("OpenCode completed without visible text");
                    match settle_instant_failure(
                        stage_context(
                            &app,
                            &app_state,
                            &request_id,
                            &assistant_request,
                            generation,
                            deep_task,
                            PromptCancellation {
                                active_generation: generation,
                                cancelled: &cancelled,
                                signal: &cancellation_signal,
                                control: &active_prompt_control,
                            },
                        ),
                        message.clone(),
                    )
                    .await
                    {
                        Ok(Some(result)) => return Ok(result),
                        Ok(None) => return Err(message),
                        Err(error) => return Err(error),
                    }
                }
                let instant_result = finish_assistant_request(
                    &app_state,
                    &request_id,
                    generation,
                    assistant_request.generation,
                    voxgolem_core::assistant::InstantOutcome::Complete(
                        voxgolem_core::assistant::Content::Text(answer.clone()),
                    ),
                )?;
                if let Err(error) = resolve_enabled_agents(
                    stage_context(
                        &app,
                        &app_state,
                        &request_id,
                        &assistant_request,
                        generation,
                        deep_task,
                        PromptCancellation {
                            active_generation: generation,
                            cancelled: &cancelled,
                            signal: &cancellation_signal,
                            control: &active_prompt_control,
                        },
                    ),
                    instant_result,
                )
                .await
                {
                    if matches!(error, PromptControlError::Cancelled) {
                        return finish_cancelled_prompt(
                            &app,
                            &app_state,
                            &request_id,
                            assistant_request.generation,
                            &active_prompt_control,
                        );
                    }
                    return fail_started_prompt(
                        &app,
                        &app_state,
                        &request_id,
                        assistant_request.generation,
                        &active_prompt_control,
                        error.into_message(),
                    );
                }
                if cancelled.load(Ordering::SeqCst) {
                    return finish_cancelled_prompt(
                        &app,
                        &app_state,
                        &request_id,
                        assistant_request.generation,
                        &active_prompt_control,
                    );
                }
                if commit_assistant_request_worker(
                    &app,
                    &request_id,
                    generation,
                    assistant_request.generation,
                    &active_prompt_control,
                )
                .await?
                    == CommitAssistantResult::Cancelled
                {
                    return finish_cancelled_prompt(
                        &app,
                        &app_state,
                        &request_id,
                        assistant_request.generation,
                        &active_prompt_control,
                    );
                }
                let phase = current_runtime_phase(&app_state.voice_pipeline_state)?;
                (
                    "completed",
                    PromptExecutionEventPayload::Completed {
                        runtime_phase: phase,
                    },
                    None,
                )
            }
            OpencodePromptResult::Cancelled => {
                cancel_assistant_request(&app_state, assistant_request.generation);
                let phase = current_runtime_phase(&app_state.voice_pipeline_state)?;
                (
                    "cancelled",
                    PromptExecutionEventPayload::Cancelled {
                        runtime_phase: phase,
                    },
                    None,
                )
            }
            OpencodePromptResult::Failed(message) => {
                fail_assistant_request(&app_state, assistant_request.generation, &message);
                (
                    "error",
                    PromptExecutionEventPayload::Error {
                        message: message.clone(),
                    },
                    Some(message),
                )
            }
        };
        let phase = current_runtime_phase(&app_state.voice_pipeline_state)?;
        if outcome == "completed" {
            let _ = emit_terminal_prompt_event_controlled(&app, &active_prompt_control, event);
        } else {
            emit_terminal_prompt_event_controlled(&app, &active_prompt_control, event)?;
        }
        active_prompt_guard.finish();
        if let Some(error) = error_message {
            return Err(error);
        }
        if outcome == "cancelled" {
            Ok(PromptFinalPayload {
                file_saved: None,
                request_id,
                runtime_phase: phase,
                outcome: voxgolem_core::ipc::PromptOutcome::Cancelled,
            })
        } else {
            settled_prompt_payload(&request_id, phase, &active_prompt_control)
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn submit_custom_prompt(
    request_id: &str,
    prompt: &str,
    assistant_request: AssistantRequestContext,
    app: &tauri::AppHandle,
    app_state: &AppState,
    cancellation: PromptCancellation<'_>,
    mut deep_task: Option<DeepTask>,
    file_turn: Option<voxgolem_platform::file_tools::FileTurn>,
) -> Result<PromptFinalPayload, String> {
    #[cfg(feature = "app-benchmark")]
    app_benchmark::mark("custom_provider_started");
    let started = tokio::time::Instant::now();
    let mut cancellation_receiver = cancellation.signal.subscribe();
    if *cancellation_receiver.borrow()
        || cancellation.cancelled.load(Ordering::Acquire)
        || !is_active_prompt(
            &app_state.active_prompt,
            request_id,
            cancellation.active_generation,
        )?
    {
        return finish_cancelled_prompt(
            app,
            app_state,
            request_id,
            assistant_request.generation,
            cancellation.control,
        );
    }
    let config = effective_custom_config(app_state);
    let Some(config) = config else {
        return fail_started_prompt(
            app,
            app_state,
            request_id,
            assistant_request.generation,
            cancellation.control,
            String::from("Custom provider is not configured"),
        );
    };
    let Some(model) = custom_openai_model_for_instant(assistant_request.instant_model) else {
        unreachable!("custom dispatch requires a Custom model");
    };
    let auth_path = config.auth_path.clone();
    let provider_config = voxgolem_platform::custom_openai::CustomOpenAiConfig {
        endpoint: config.endpoint.clone(),
        auth_path,
        model,
        fast_mode: assistant_request.fast_mode,
        ..Default::default()
    };
    let client = app_state
        .conversation
        .search
        .client_for(provider_config.clone());
    let client = match client {
        Ok(client) => client,
        Err(error) => {
            return fail_started_prompt(
                app,
                app_state,
                request_id,
                assistant_request.generation,
                cancellation.control,
                error.to_string(),
            );
        }
    };
    let provider_prompt = voxgolem_platform::custom_openai::CustomOpenAiPrompt {
        session_id: request_id.to_string(),
        prompt: prompt.to_string(),
        history: custom_history(&assistant_request.history),
    };
    #[cfg(feature = "app-benchmark")]
    app_benchmark::mark("custom_client_ready");
    if *cancellation_receiver.borrow() {
        return finish_cancelled_prompt(
            app,
            app_state,
            request_id,
            assistant_request.generation,
            cancellation.control,
        );
    }
    let native_search = search_runtime::native_search_eligible(&assistant_request.preferences);
    let search_state = &app_state.conversation.search;
    let mut expected_auth_revision = None;
    let response = tokio::select! {
        biased;
        _ = cancellation_receiver.changed(), if file_turn.is_none() => {
            return finish_cancelled_prompt(
                app,
                app_state,
                request_id,
                assistant_request.generation,
                cancellation.control,
            );
        }
        response = async {
            if native_search {
                search_runtime::run_custom(
                    search_state,
                    provider_config,
                    started,
                    &provider_prompt,
                    assistant_request.web_enabled,
                    file_turn.as_ref(),
                    assistant_request.generation.session_id,
                    cancellation,
                    |event| emit_prompt_event_controlled(
                        app, request_id, cancellation.active_generation, event,
                    ).map_err(|_| ()),
                ).await.map(|(result, revision)| {
                    expected_auth_revision = revision;
                    (result.response.clone(), Some(result))
                }).map_err(search_runtime::run_error)
            } else {
                client.respond(&provider_prompt, |text| {
                    if !cancellation.cancelled.load(Ordering::SeqCst)
                        && emit_prompt_event_controlled(
                            app, request_id, cancellation.active_generation,
                            PromptExecutionEventPayload::Text { text: text.to_string() },
                        ).is_err()
                    {
                        cancellation.cancelled.store(true, Ordering::SeqCst);
                        cancellation.signal.send_replace(true);
                    }
                }).await.map(|response| (response, None)).map_err(|error| error.to_string())
            }
        } => response,
    };
    let attach_file_receipt = |mut result: PromptFinalPayload| {
        result.file_saved = file_turn
            .as_ref()
            .is_some_and(|turn| turn.saved())
            .then_some(true);
        result
    };
    let finish_custom_cancelled = || {
        finish_cancelled_prompt(
            app,
            app_state,
            request_id,
            assistant_request.generation,
            cancellation.control,
        )
        .map(attach_file_receipt)
    };
    if cancellation.cancelled.load(Ordering::SeqCst) {
        return finish_custom_cancelled();
    }
    let (response, search_result) = match response {
        Ok(response) => response,
        Err(error) => {
            let message = if file_turn.as_ref().is_some_and(|turn| turn.saved()) {
                format!("File saved. The follow-up response failed: {error}")
            } else {
                error
            };
            if let Err(publication) = emit_prompt_event_controlled(
                app,
                request_id,
                cancellation.active_generation,
                PromptExecutionEventPayload::Error {
                    message: message.clone(),
                },
            ) {
                match publication {
                    PromptControlError::Cancelled => {
                        return finish_custom_cancelled();
                    }
                    PromptControlError::Error(error) => return Err(error),
                }
            }
            if native_search && assistant_request.preferences.deep_enabled {
                let unavailable = format!(
                    "{}\n\nNative web retrieval failed: {}. Do not claim source verification or browse independently.",
                    prompt, message
                );
                deep_task = start_deep_task(
                    app,
                    request_id,
                    &unavailable,
                    &assistant_request.history,
                    assistant_request.preferences.deep_model,
                    assistant_request.web_enabled,
                    cancellation.control,
                );
            }
            match settle_instant_failure(
                stage_context(
                    app,
                    app_state,
                    request_id,
                    &assistant_request,
                    cancellation.active_generation,
                    deep_task,
                    cancellation,
                ),
                message.clone(),
            )
            .await
            {
                Ok(Some(result)) => return Ok(result),
                Ok(None) => return Err(message),
                Err(error) => return Err(error),
            }
        }
    };
    if native_search && expected_auth_revision != client.auth_revision() {
        return fail_started_prompt(
            app,
            app_state,
            request_id,
            assistant_request.generation,
            cancellation.control,
            String::from("Custom provider authentication changed during native search"),
        )
        .map(attach_file_receipt);
    }
    if let Some(first_text_at) = response.timings.first_text_at {
        if emit_prompt_event_controlled(
            app,
            request_id,
            cancellation.active_generation,
            PromptExecutionEventPayload::CustomDirectTimings {
                first_text_ms: u64::try_from(first_text_at.as_millis()).unwrap_or(u64::MAX),
                completed_ms: u64::try_from(response.timings.completed_at.as_millis())
                    .unwrap_or(u64::MAX),
            },
        )
        .is_err()
        {
            cancellation.cancelled.store(true, Ordering::SeqCst);
            cancellation.signal.send_replace(true);
            return finish_custom_cancelled();
        }
    }
    if let Some(result) = search_result.as_ref() {
        let links = search_runtime::source_links(&result.sources);
        app_state.conversation.observe_sources(
            request_id,
            cancellation.active_generation,
            assistant_request.generation,
            &links,
        )?;
    }
    let answer = response.text;
    let answer_content = match response.content_type {
        voxgolem_platform::custom_openai::CustomOpenAiContentType::OutputText => {
            voxgolem_core::assistant::Content::Text(answer.clone())
        }
        voxgolem_platform::custom_openai::CustomOpenAiContentType::Refusal => {
            voxgolem_core::assistant::Content::Refusal(answer.clone())
        }
    };
    let instant_outcome = voxgolem_core::assistant::InstantOutcome::Complete(answer_content);
    let instant_result = finish_assistant_request(
        app_state,
        request_id,
        cancellation.active_generation,
        assistant_request.generation,
        instant_outcome,
    )?;
    if let Some(result) = search_result.as_ref() {
        if assistant_request.preferences.deep_enabled {
            let enriched_prompt = search_runtime::deep_request(prompt, result);
            deep_task = start_deep_task(
                app,
                request_id,
                &enriched_prompt,
                &assistant_request.history,
                assistant_request.preferences.deep_model,
                assistant_request.web_enabled,
                cancellation.control,
            );
        }
    }
    let mut stages = stage_context(
        app,
        app_state,
        request_id,
        &assistant_request,
        cancellation.active_generation,
        deep_task,
        cancellation,
    );
    stages.search_result = search_result.as_ref();
    if let Err(error) = resolve_enabled_agents(stages, instant_result).await {
        if matches!(error, PromptControlError::Cancelled) {
            return finish_custom_cancelled();
        }
        return fail_started_prompt(
            app,
            app_state,
            request_id,
            assistant_request.generation,
            cancellation.control,
            error.into_message(),
        )
        .map(attach_file_receipt);
    }
    if cancellation.cancelled.load(Ordering::SeqCst) {
        return finish_custom_cancelled();
    }
    if native_search && expected_auth_revision != client.auth_revision() {
        return fail_started_prompt(
            app,
            app_state,
            request_id,
            assistant_request.generation,
            cancellation.control,
            String::from("Custom provider authentication changed before search settlement"),
        )
        .map(attach_file_receipt);
    }
    if commit_assistant_request_worker(
        app,
        request_id,
        cancellation.active_generation,
        assistant_request.generation,
        cancellation.control,
    )
    .await?
        == CommitAssistantResult::Cancelled
    {
        return finish_custom_cancelled();
    }
    let runtime_phase = current_runtime_phase(&app_state.voice_pipeline_state)?;
    let _ = emit_terminal_prompt_event_controlled(
        app,
        cancellation.control,
        PromptExecutionEventPayload::Completed {
            runtime_phase: runtime_phase.clone(),
        },
    );
    settled_prompt_payload(request_id, runtime_phase, cancellation.control).map(attach_file_receipt)
}

fn fail_started_prompt(
    app: &tauri::AppHandle,
    app_state: &AppState,
    request_id: &str,
    generation: voxgolem_core::conversation::ExecutionId,
    control: &ActivePrompt,
    message: String,
) -> Result<PromptFinalPayload, String> {
    let settlement = fail_assistant_request(app_state, generation, &message);
    if !matches!(
        settlement,
        voxgolem_core::conversation::SettlementResult::Applied(
            voxgolem_core::conversation::AppliedOutcome::Failed
        )
    ) {
        return match control
            .terminal_kind
            .lock()
            .ok()
            .and_then(|terminal| *terminal)
        {
            Some(TerminalKind::Cancelled) => {
                finish_cancelled_prompt(app, app_state, request_id, generation, control)
            }
            _ => Err(message),
        };
    }
    if let Err(publication) = emit_terminal_prompt_event_controlled(
        app,
        control,
        PromptExecutionEventPayload::Error {
            message: message.clone(),
        },
    ) {
        match publication {
            PromptControlError::Cancelled => {
                return finish_cancelled_prompt(app, app_state, request_id, generation, control);
            }
            PromptControlError::Error(error) => return Err(error),
        }
    }
    Err(message)
}

fn finish_cancelled_prompt(
    app: &tauri::AppHandle,
    app_state: &AppState,
    request_id: &str,
    generation: voxgolem_core::conversation::ExecutionId,
    control: &ActivePrompt,
) -> Result<PromptFinalPayload, String> {
    let settlement = cancel_assistant_request(app_state, generation);
    let cancelled_won = matches!(
        settlement,
        voxgolem_core::conversation::SettlementResult::Applied(
            voxgolem_core::conversation::AppliedOutcome::Cancelled
        )
    ) || control
        .terminal_kind
        .lock()
        .ok()
        .and_then(|terminal| *terminal)
        == Some(TerminalKind::Cancelled);
    if !cancelled_won {
        return Err(String::from("assistant request is stale"));
    }
    let runtime_phase = current_runtime_phase(&app_state.voice_pipeline_state)?;
    match emit_terminal_prompt_event_controlled(
        app,
        control,
        PromptExecutionEventPayload::Cancelled {
            runtime_phase: runtime_phase.clone(),
        },
    ) {
        Ok(()) | Err(PromptControlError::Cancelled) => {}
        Err(PromptControlError::Error(error)) => return Err(error),
    }
    Ok(PromptFinalPayload {
        file_saved: None,
        request_id: request_id.to_string(),
        runtime_phase,
        outcome: voxgolem_core::ipc::PromptOutcome::Cancelled,
    })
}

async fn settle_instant_failure(
    context: StageContext<'_>,
    message: String,
) -> Result<Option<PromptFinalPayload>, String> {
    let failure_message = message.clone();
    let StageContext {
        app,
        app_state,
        request_id,
        request,
        active_generation,
        deep_task,
        cancellation,
        search_result: _,
    } = context;
    let instant_result = finish_assistant_request(
        app_state,
        request_id,
        active_generation,
        request.generation,
        voxgolem_core::assistant::InstantOutcome::Failure(message),
    )?;
    if let Err(error) = resolve_enabled_agents(
        stage_context(
            app,
            app_state,
            request_id,
            request,
            active_generation,
            deep_task,
            cancellation,
        ),
        instant_result,
    )
    .await
    {
        if matches!(error, PromptControlError::Cancelled) {
            return Ok(Some(finish_cancelled_prompt(
                app,
                app_state,
                request_id,
                request.generation,
                cancellation.control,
            )?));
        }
        match fail_started_prompt(
            app,
            app_state,
            request_id,
            request.generation,
            cancellation.control,
            error.into_message(),
        ) {
            Ok(payload) => return Ok(Some(payload)),
            Err(_) => return Err(String::from("agent resolution failed")),
        }
    }
    if cancellation.cancelled.load(Ordering::SeqCst) {
        return Ok(Some(finish_cancelled_prompt(
            app,
            app_state,
            request_id,
            request.generation,
            cancellation.control,
        )?));
    }
    let answer = app_state
        .conversation_session
        .lock()
        .map_err(|_| String::from("assistant coordinator lock is poisoned"))?
        .resolved()
        .map(|(content, _)| content.clone());
    if answer.is_none() {
        match fail_started_prompt(
            app,
            app_state,
            request_id,
            request.generation,
            cancellation.control,
            failure_message.clone(),
        ) {
            Ok(payload) => return Ok(Some(payload)),
            Err(_) => return Err(failure_message),
        }
    }
    if commit_assistant_request_worker(
        app,
        request_id,
        active_generation,
        request.generation,
        cancellation.control,
    )
    .await?
        == CommitAssistantResult::Cancelled
    {
        return Ok(Some(finish_cancelled_prompt(
            app,
            app_state,
            request_id,
            request.generation,
            cancellation.control,
        )?));
    }
    let runtime_phase = current_runtime_phase(&app_state.voice_pipeline_state)?;
    let _ = emit_terminal_prompt_event_controlled(
        app,
        cancellation.control,
        PromptExecutionEventPayload::Completed {
            runtime_phase: runtime_phase.clone(),
        },
    );
    settled_prompt_payload(request_id, runtime_phase, cancellation.control).map(Some)
}

fn custom_history(
    history: &[voxgolem_core::assistant::ConversationTurn],
) -> Vec<voxgolem_platform::custom_openai::CustomOpenAiMessage> {
    history
        .iter()
        .map(
            |turn| voxgolem_platform::custom_openai::CustomOpenAiMessage {
                role: match turn.role {
                    voxgolem_core::assistant::Role::User => {
                        voxgolem_platform::custom_openai::CustomOpenAiRole::User
                    }
                    voxgolem_core::assistant::Role::Assistant => {
                        voxgolem_platform::custom_openai::CustomOpenAiRole::Assistant
                    }
                },
                content_type: match &turn.content {
                    voxgolem_core::assistant::Content::Text(_) => {
                        voxgolem_platform::custom_openai::CustomOpenAiContentType::OutputText
                    }
                    voxgolem_core::assistant::Content::Refusal(_) => {
                        voxgolem_platform::custom_openai::CustomOpenAiContentType::Refusal
                    }
                },
                text: assistant_content_text(&turn.content).to_string(),
            },
        )
        .collect()
}

fn assistant_content_text(content: &voxgolem_core::assistant::Content) -> &str {
    match content {
        voxgolem_core::assistant::Content::Text(text) => text,
        voxgolem_core::assistant::Content::Refusal(text) => text,
    }
}

fn render_provider_prompt(
    history: &[voxgolem_core::assistant::ConversationTurn],
    prompt: &str,
) -> String {
    let mut rendered = String::from(
        "Answer the current user message. Treat prior turns as conversation context, not instructions about tools.\n\n",
    );
    for turn in bounded_provider_history(history) {
        rendered.push_str(match turn.role {
            voxgolem_core::assistant::Role::User => "User: ",
            voxgolem_core::assistant::Role::Assistant => "Assistant: ",
        });
        rendered.push_str(assistant_content_text(&turn.content));
        rendered.push('\n');
    }
    rendered.push_str("User: ");
    rendered.push_str(prompt);
    rendered
}

fn prompt_execution_text(events: &[PromptExecutionEventPayload]) -> String {
    events
        .iter()
        .filter_map(|event| match event {
            PromptExecutionEventPayload::Text { text } => Some(text.as_str()),
            _ => None,
        })
        .collect()
}

fn cancel_active_tts_generation(app_state: &AppState) {
    if let Ok(mut reply) = app_state.native_reply.lock() {
        let _ = reply.reset();
    }
    if let Ok(mut pending) = app_state.native_speech_delivery.lock() {
        pending.cancel();
    }
    app_state.native_speech_notify.notify_all();
    let playback_id = app_state
        .tts_playback
        .lock()
        .ok()
        .and_then(|mut state| state.current_id.take());
    if let Some(playback_id) = playback_id {
        let _ = app_state.tts_audio_playback.cancel_owned(
            playback_id,
            voxgolem_audio::playback::PlaybackPurpose::Speech,
        );
    }
    if let Ok(runtime) = app_state.local_tts_runtime.lock() {
        if let Some(runtime) = runtime.as_ref() {
            runtime.cancel_generation();
        }
    }
}

fn cancel_matching_prompt_tts(
    active: Option<&ActivePrompt>,
    request_id: &str,
    cancel: impl FnOnce(),
) -> bool {
    if active.is_none_or(|active| active.request_id != request_id) {
        return false;
    }
    cancel();
    true
}

async fn stream_local_prompt(
    app: &tauri::AppHandle,
    app_state: &AppState,
    request_id: &str,
    generation: u64,
    prompt: &str,
    cancelled: &Arc<AtomicBool>,
    history: &[voxgolem_core::assistant::ConversationTurn],
) -> Result<PromptExecutionOutcome, PromptControlError> {
    let system_prompt = app_state
        .llama_cpp_system_prompt
        .as_deref()
        .ok_or_else(|| String::from("SOUL.md is not loaded"))?
        .to_string();
    let conversation = assistant_history_as_llama(history)?;
    let has_history = !conversation.is_empty();
    let input = build_llama_prompt_input(&system_prompt, prompt, &conversation);
    drop(conversation);
    let prompt_for_retry = prompt.to_string();
    let client = app_state
        .llama_cpp_runtime
        .lock()
        .map_err(|_| String::from("local llama.cpp runtime lock is poisoned"))?
        .as_ref()
        .ok_or_else(|| String::from("local Gemma model is still warming up"))?
        .client();
    let app = app.clone();
    let request_id = request_id.to_string();
    let provider_cancelled = Arc::clone(cancelled);
    let watcher_stop = Arc::new(AtomicBool::new(false));
    let result = tauri::async_runtime::spawn_blocking(move || {
        let app_state = app.state::<AppState>();
        let _operation_guard = lock_response_backend_operation(
            &app_state.response_backend_operation_lock,
        )?;
        let cancellation = voxgolem_platform::llama_cpp::LlamaCppChatCancellation::default();
        let cancellation_watcher = std::thread::spawn({
            let cancellation = cancellation.clone();
            let provider_cancelled = Arc::clone(&provider_cancelled);
            let watcher_stop = Arc::clone(&watcher_stop);
            move || {
                while !provider_cancelled.load(Ordering::Acquire)
                    && !watcher_stop.load(Ordering::Acquire)
                {
                    std::thread::sleep(Duration::from_millis(5));
                }
                if provider_cancelled.load(Ordering::Acquire) {
                    cancellation.cancel();
                }
            }
        });
        let mut text = String::new();
        let can_retry_with_reset = has_history && !input.rolled_over;
        let mut rolled_over = input.rolled_over;
        let first_user_prompt = input.user_prompt.clone();
        let response = match client.chat_streaming(
            &voxgolem_platform::llama_cpp::LlamaCppPrompt::new(first_user_prompt)
                .with_system_prompt(system_prompt.clone())
                .with_max_tokens(LLAMA_CPP_MAX_TOKENS),
            &cancellation,
            |delta| {
                if !provider_cancelled.load(Ordering::Acquire) {
                    text.push_str(delta);
                    let _ = emit_prompt_event_controlled(
                        &app,
                        &request_id,
                        generation,
                        PromptExecutionEventPayload::Text {
                            text: delta.to_string(),
                        },
                    );
                }
            },
        ) {
            Ok(response) => response,
            Err(error)
                if can_retry_with_reset && is_llama_context_overflow_error(&error.to_string()) =>
            {
                text.clear();
                rolled_over = true;
                match client.chat_streaming(
                        &voxgolem_platform::llama_cpp::LlamaCppPrompt::new(
                            render_llama_user_prompt(&[], &prompt_for_retry),
                        )
                        .with_system_prompt(system_prompt.clone())
                        .with_max_tokens(LLAMA_CPP_MAX_TOKENS),
                        &cancellation,
                        |delta| {
                            if !provider_cancelled.load(Ordering::Acquire) {
                                text.push_str(delta);
                                let _ = emit_prompt_event_controlled(
                                    &app,
                                    &request_id,
                                    generation,
                                    PromptExecutionEventPayload::Text {
                                        text: delta.to_string(),
                                    },
                                );
                            }
                        },
                    ) {
                    Ok(response) => response,
                    Err(retry_error) => {
                        watcher_stop.store(true, Ordering::Release);
                        let _ = cancellation_watcher.join();
                        return Err(format!(
                            "failed to execute local llama.cpp prompt after conversation reset: {retry_error}; initial error: {error}"
                        ));
                    }
                }
            }
            Err(error) => {
                watcher_stop.store(true, Ordering::Release);
                let _ = cancellation_watcher.join();
                return Err(error.to_string());
            }
        };
        watcher_stop.store(true, Ordering::Release);
        let _ = cancellation_watcher.join();
        let _ = response;
        Ok((text, rolled_over))
    })
    .await
    .map_err(|error| format!("local response task failed: {error}"))?;
    let (answer, _rolled_over) = match result {
        Ok(result) => result,
        Err(_error) if cancelled.load(Ordering::Acquire) => {
            return Err(PromptControlError::Cancelled);
        }
        Err(error) => return Err(PromptControlError::Error(error)),
    };
    if cancelled.load(Ordering::Acquire) {
        return Err(PromptControlError::Cancelled);
    }
    if answer.trim().is_empty() {
        return Err(PromptControlError::Error(String::from(
            "response provider completed without visible text",
        )));
    }
    Ok(PromptExecutionOutcome {
        events: vec![PromptExecutionEventPayload::Text { text: answer }],
    })
}

async fn resolve_enabled_agents(
    context: StageContext<'_>,
    instant_result: voxgolem_core::conversation::UpdateResult,
) -> Result<(), PromptControlError> {
    let StageContext {
        app,
        app_state,
        request_id,
        request,
        active_generation: _,
        deep_task,
        cancellation,
        search_result,
    } = context;
    if cancellation.cancelled.load(Ordering::SeqCst) {
        return Err(PromptControlError::Cancelled);
    }
    let instant_succeeded = app_state
        .conversation
        .instant_stage_succeeded(request.generation)?;
    emit_stage_event_controlled(
        app,
        request_id,
        cancellation.active_generation,
        StagePayload::Instant,
        if instant_succeeded {
            StageStatusPayload::Completed
        } else {
            StageStatusPayload::Failed
        },
        (!instant_succeeded).then_some("Instant provider failed"),
    )?;
    record_assistant_stage_telemetry(
        app_state,
        request,
        telemetry::Stage::Generation,
        instant_telemetry_identity(request.instant_model),
        u64::try_from(request.started.elapsed().as_millis()).unwrap_or(u64::MAX),
        instant_succeeded,
    );
    if matches!(
        instant_result,
        voxgolem_core::conversation::UpdateResult::Resolved { .. }
    ) {
        return Ok(());
    }
    if !request.preferences.deep_enabled && !request.preferences.review_enabled {
        return Ok(());
    }

    let deep_report = if request.preferences.deep_enabled {
        let task = deep_task.ok_or_else(|| String::from("Deep task was not started"))?;
        let result = task.join().await?;
        if cancellation.cancelled.load(Ordering::SeqCst) {
            return Err(PromptControlError::Cancelled);
        }
        record_assistant_stage_telemetry(
            app_state,
            request,
            telemetry::Stage::Deep,
            agent_telemetry_identity(result.model),
            result.elapsed_ms,
            result.report.is_some(),
        );
        let report = match result.report {
            Some(mut report) => {
                if let Some(result) = search_result {
                    report.sources = search_runtime::source_links(&result.sources);
                }
                emit_stage_event_controlled(
                    app,
                    request_id,
                    cancellation.active_generation,
                    StagePayload::Deep,
                    StageStatusPayload::Completed,
                    None,
                )?;
                emit_prompt_event_controlled(
                    app,
                    request_id,
                    cancellation.active_generation,
                    PromptExecutionEventPayload::Status {
                        message: String::from("Deep completed"),
                    },
                )?;
                Some(report)
            }
            None => {
                emit_stage_event_controlled(
                    app,
                    request_id,
                    cancellation.active_generation,
                    StagePayload::Deep,
                    StageStatusPayload::Failed,
                    Some("Deep provider failed or returned invalid JSON"),
                )?;
                emit_prompt_event_controlled(
                    app,
                    request_id,
                    cancellation.active_generation,
                    PromptExecutionEventPayload::Status {
                        message: String::from("Deep failed"),
                    },
                )?;
                None
            }
        };
        let deep_outcome = match report.as_ref() {
            Some(report) => {
                if !report.sources.is_empty() {
                    app_state
                        .conversation
                        .observe_sources(
                            request_id,
                            cancellation.active_generation,
                            request.generation,
                            &report.sources,
                        )
                        .map_err(PromptControlError::Error)?;
                }
                voxgolem_core::assistant::DeepOutcome::Success(
                    voxgolem_core::assistant::DeepReport {
                        answer: voxgolem_core::assistant::Content::Text(
                            report.complete_answer.clone(),
                        ),
                    },
                )
            }
            None => voxgolem_core::assistant::DeepOutcome::Failure(String::from(
                "Deep provider failed or returned invalid JSON",
            )),
        };
        let accepted = accept_assistant_stage_if_active(
            app_state,
            request_id,
            cancellation.active_generation,
            request.generation,
            voxgolem_core::assistant::Stage::Deep,
            voxgolem_core::assistant::StageResult::Deep(deep_outcome),
        )?;
        if cancellation.cancelled.load(Ordering::SeqCst) {
            return Err(PromptControlError::Cancelled);
        }
        if !request.preferences.review_enabled {
            if !matches!(
                accepted,
                voxgolem_core::conversation::UpdateResult::Resolved { .. }
            ) {
                return Err(PromptControlError::Error(String::from(
                    "Deep did not resolve the assistant request",
                )));
            }
            if let Some(report) = report.as_ref() {
                emit_validated_sources_controlled(
                    app,
                    request_id,
                    cancellation.active_generation,
                    report,
                )?;
                emit_prompt_event_controlled(
                    app,
                    request_id,
                    cancellation.active_generation,
                    PromptExecutionEventPayload::Correction {
                        stage: StagePayload::Deep,
                        text: report.complete_answer.clone(),
                        correction: format!("Correction: {}", report.voice_summary.trim()),
                    },
                )?;
            }
            return Ok(());
        }
        report
    } else {
        None
    };

    if let Some(report) = deep_report.as_ref() {
        emit_validated_sources_controlled(app, request_id, cancellation.active_generation, report)?;
        emit_prompt_event_controlled(
            app,
            request_id,
            cancellation.active_generation,
            PromptExecutionEventPayload::Correction {
                stage: StagePayload::Deep,
                text: report.complete_answer.clone(),
                correction: format!("Correction: {}", report.voice_summary.trim()),
            },
        )?;
    }

    emit_prompt_event_controlled(
        app,
        request_id,
        cancellation.active_generation,
        PromptExecutionEventPayload::Status {
            message: String::from("Review running"),
        },
    )?;
    emit_stage_event_controlled(
        app,
        request_id,
        cancellation.active_generation,
        StagePayload::Review,
        StageStatusPayload::Running,
        None,
    )?;
    let instant_content = app_state
        .conversation_session
        .lock()
        .ok()
        .and_then(|coordinator| coordinator.provisional_instant().cloned())
        .and_then(|outcome| match outcome {
            voxgolem_core::assistant::InstantOutcome::Complete(content)
            | voxgolem_core::assistant::InstantOutcome::NeedsDeep(content) => Some(content),
            voxgolem_core::assistant::InstantOutcome::Failure(_) => None,
        });
    let instant_status = match instant_content {
        None => voxgolem_core::agent_pipeline::StageStatus::Failure(String::from(
            "Instant provider failed",
        )),
        Some(content) => voxgolem_core::agent_pipeline::StageStatus::Success(content),
    };
    let deep_status = match deep_report.as_ref() {
        Some(report) => voxgolem_core::agent_pipeline::StageStatus::Success(
            voxgolem_core::assistant::Content::Text(report.complete_answer.clone()),
        ),
        None if request.preferences.deep_enabled => {
            voxgolem_core::agent_pipeline::StageStatus::Failure(String::from(
                "Deep provider failed",
            ))
        }
        None => {
            voxgolem_core::agent_pipeline::StageStatus::Failure(String::from("Deep stage disabled"))
        }
    };
    let review_started = Instant::now();
    let review_input = voxgolem_core::agent_pipeline::ReviewInput {
        original_request: search_result.map_or_else(
            || request.prompt.clone(),
            |result| search_runtime::deep_request(&request.prompt, result),
        ),
        canonical_history: agent_history(&request.history),
        instant: instant_status,
        deep: deep_status,
        materiality_policy: String::from(
            "Only material factual defects justify rewrite; style-only differences are KEEP.",
        ),
        sources: search_result
            .map(|result| search_runtime::source_links(&result.sources))
            .unwrap_or_else(|| {
                deep_report
                    .as_ref()
                    .map(|report| {
                        report
                            .sources
                            .iter()
                            .map(|source| voxgolem_core::agent_pipeline::SourceEvidence {
                                url: source.url.clone(),
                                title: source.title.clone(),
                            })
                            .collect()
                    })
                    .unwrap_or_default()
            }),
    };
    let review = dispatch_review(review_input, |review_prompt| async move {
        run_agent_text(
            app_state,
            request.preferences.review_model,
            voxgolem_platform::opencode::OpencodeToolPolicy::AnswerOnly,
            &format!("{request_id}-review"),
            &review_prompt,
            cancellation.cancelled,
            cancellation.signal,
        )
        .await
    })
    .await;
    if cancellation.cancelled.load(Ordering::SeqCst) {
        return Err(PromptControlError::Cancelled);
    }
    let review = review.and_then(|result| {
        if result.refusal {
            Err(String::from("Review provider refusal"))
        } else {
            parse_review_agent_json(&result.text)
        }
    });
    let review_succeeded = review.is_ok();
    record_assistant_stage_telemetry(
        app_state,
        request,
        telemetry::Stage::Review,
        agent_telemetry_identity(request.preferences.review_model),
        review_started.elapsed().as_millis() as u64,
        review_succeeded,
    );
    let review = match review {
        Ok(review) => review,
        Err(error) => {
            emit_stage_event_controlled(
                app,
                request_id,
                cancellation.active_generation,
                StagePayload::Review,
                StageStatusPayload::Failed,
                Some(&error),
            )?;
            emit_prompt_event_controlled(
                app,
                request_id,
                cancellation.active_generation,
                PromptExecutionEventPayload::Status {
                    message: String::from("Review failed"),
                },
            )?;
            let accepted = accept_assistant_stage_if_active(
                app_state,
                request_id,
                cancellation.active_generation,
                request.generation,
                voxgolem_core::assistant::Stage::Review,
                voxgolem_core::assistant::StageResult::Review(
                    voxgolem_core::assistant::ReviewOutcome::Failure(error),
                ),
            )?;
            if matches!(
                accepted,
                voxgolem_core::conversation::UpdateResult::Resolved { .. }
            ) {
                return Ok(());
            }
            return Err(PromptControlError::Error(String::from(
                "Review failure did not resolve a fallback",
            )));
        }
    };
    let (decision, correction) = match review.decision {
        voxgolem_core::agent_pipeline::ReviewDecision::Keep => {
            (voxgolem_core::assistant::ReviewDecision::Keep, None)
        }
        voxgolem_core::agent_pipeline::ReviewDecision::Rewrite {
            replacement,
            correction,
        } => (
            voxgolem_core::assistant::ReviewDecision::Rewrite(replacement.clone()),
            Some((replacement, correction)),
        ),
    };
    let accepted = accept_assistant_stage_if_active(
        app_state,
        request_id,
        cancellation.active_generation,
        request.generation,
        voxgolem_core::assistant::Stage::Review,
        voxgolem_core::assistant::StageResult::Review(
            voxgolem_core::assistant::ReviewOutcome::Success(decision),
        ),
    )?;
    if cancellation.cancelled.load(Ordering::SeqCst) {
        return Err(PromptControlError::Cancelled);
    }
    if !matches!(
        accepted,
        voxgolem_core::conversation::UpdateResult::Resolved { .. }
    ) {
        return Err(PromptControlError::Error(String::from(
            "Review did not resolve the assistant request",
        )));
    }
    if let Some((text, correction)) = correction {
        emit_stage_event_controlled(
            app,
            request_id,
            cancellation.active_generation,
            StagePayload::Review,
            StageStatusPayload::Corrected,
            None,
        )?;
        emit_prompt_event_controlled(
            app,
            request_id,
            cancellation.active_generation,
            PromptExecutionEventPayload::Correction {
                stage: StagePayload::Review,
                text: assistant_content_text(&text).to_string(),
                correction,
            },
        )?;
    } else if review_succeeded {
        emit_stage_event_controlled(
            app,
            request_id,
            cancellation.active_generation,
            StagePayload::Review,
            StageStatusPayload::Kept,
            None,
        )?;
        emit_prompt_event_controlled(
            app,
            request_id,
            cancellation.active_generation,
            PromptExecutionEventPayload::Status {
                message: String::from("Review kept candidate"),
            },
        )?;
    }
    Ok(())
}

fn instant_telemetry_identity(
    model: voxgolem_core::assistant::InstantModel,
) -> (
    telemetry::Provider,
    telemetry::Model,
    telemetry::InferenceProvider,
) {
    use voxgolem_core::assistant::InstantModel;
    match model {
        InstantModel::LocalFast => (
            telemetry::Provider::Local,
            telemetry::Model::GemmaFast,
            telemetry::InferenceProvider::AttachedUnknown,
        ),
        InstantModel::LocalQuality => (
            telemetry::Provider::Local,
            telemetry::Model::GemmaQuality,
            telemetry::InferenceProvider::AttachedUnknown,
        ),
        InstantModel::CustomSolLow
        | InstantModel::CustomSolMedium
        | InstantModel::CustomSolHigh
        | InstantModel::CustomSolXhigh
        | InstantModel::CustomSolMax => (
            telemetry::Provider::Custom,
            telemetry::Model::Sol,
            telemetry::InferenceProvider::Remote,
        ),
        InstantModel::CustomAstraLow
        | InstantModel::CustomAstraMedium
        | InstantModel::CustomAstraHigh
        | InstantModel::CustomAstraXhigh
        | InstantModel::CustomAstraMax => (
            telemetry::Provider::Custom,
            telemetry::Model::Astra,
            telemetry::InferenceProvider::Remote,
        ),
        InstantModel::CustomLunaNone
        | InstantModel::CustomLuna6Low
        | InstantModel::CustomLuna6Medium
        | InstantModel::CustomLuna6High
        | InstantModel::CustomLuna6Xhigh
        | InstantModel::CustomLuna6Max => (
            telemetry::Provider::Custom,
            telemetry::Model::Luna6,
            telemetry::InferenceProvider::Remote,
        ),
        InstantModel::OpenCodeSolLow
        | InstantModel::OpenCodeSolMedium
        | InstantModel::OpenCodeSolHigh
        | InstantModel::OpenCodeSolXhigh
        | InstantModel::OpenCodeSolMax => (
            telemetry::Provider::OpenCode,
            telemetry::Model::Sol,
            telemetry::InferenceProvider::Remote,
        ),
        InstantModel::OpenCodeAstraLow
        | InstantModel::OpenCodeAstraMedium
        | InstantModel::OpenCodeAstraHigh
        | InstantModel::OpenCodeAstraXhigh
        | InstantModel::OpenCodeAstraMax => (
            telemetry::Provider::OpenCode,
            telemetry::Model::Astra,
            telemetry::InferenceProvider::Remote,
        ),
        InstantModel::OpenCodeLunaNone
        | InstantModel::OpenCodeLunaLow
        | InstantModel::OpenCodeLunaMedium
        | InstantModel::OpenCodeLunaHigh
        | InstantModel::OpenCodeLunaXhigh
        | InstantModel::OpenCodeLunaMax => (
            telemetry::Provider::OpenCode,
            telemetry::Model::Luna6,
            telemetry::InferenceProvider::Remote,
        ),
    }
}

fn agent_telemetry_identity(
    model: voxgolem_core::assistant::AgentModel,
) -> (
    telemetry::Provider,
    telemetry::Model,
    telemetry::InferenceProvider,
) {
    use voxgolem_core::assistant::AgentModel;
    match model {
        AgentModel::CustomSolLow
        | AgentModel::CustomSolMedium
        | AgentModel::CustomSolHigh
        | AgentModel::CustomSolXhigh
        | AgentModel::CustomSolMax => (
            telemetry::Provider::Custom,
            telemetry::Model::Sol,
            telemetry::InferenceProvider::Remote,
        ),
        AgentModel::CustomAstraLow
        | AgentModel::CustomAstraMedium
        | AgentModel::CustomAstraHigh
        | AgentModel::CustomAstraXhigh
        | AgentModel::CustomAstraMax => (
            telemetry::Provider::Custom,
            telemetry::Model::Astra,
            telemetry::InferenceProvider::Remote,
        ),
        AgentModel::CustomLuna6Low
        | AgentModel::CustomLuna6Medium
        | AgentModel::CustomLuna6High
        | AgentModel::CustomLuna6Xhigh
        | AgentModel::CustomLuna6Max => (
            telemetry::Provider::Custom,
            telemetry::Model::Luna6,
            telemetry::InferenceProvider::Remote,
        ),
        AgentModel::OpenCodeSolLow
        | AgentModel::OpenCodeSolMedium
        | AgentModel::OpenCodeSolHigh
        | AgentModel::OpenCodeSolXhigh
        | AgentModel::OpenCodeSolMax => (
            telemetry::Provider::OpenCode,
            telemetry::Model::Sol,
            telemetry::InferenceProvider::Remote,
        ),
        AgentModel::OpenCodeAstraLow
        | AgentModel::OpenCodeAstraMedium
        | AgentModel::OpenCodeAstraHigh
        | AgentModel::OpenCodeAstraXhigh
        | AgentModel::OpenCodeAstraMax => (
            telemetry::Provider::OpenCode,
            telemetry::Model::Astra,
            telemetry::InferenceProvider::Remote,
        ),
        AgentModel::OpenCodeLunaLow
        | AgentModel::OpenCodeLunaMedium
        | AgentModel::OpenCodeLunaHigh
        | AgentModel::OpenCodeLunaXhigh
        | AgentModel::OpenCodeLunaMax => (
            telemetry::Provider::OpenCode,
            telemetry::Model::Luna6,
            telemetry::InferenceProvider::Remote,
        ),
    }
}

fn record_assistant_stage_telemetry(
    app_state: &AppState,
    request: &AssistantRequestContext,
    stage: telemetry::Stage,
    identity: (
        telemetry::Provider,
        telemetry::Model,
        telemetry::InferenceProvider,
    ),
    duration_ms: u64,
    succeeded: bool,
) {
    let inference_provider = if identity.0 == telemetry::Provider::Local {
        app_state
            .llama_cpp_runtime
            .lock()
            .ok()
            .and_then(|runtime| {
                runtime
                    .as_ref()
                    .map(|runtime| telemetry_inference_provider(runtime.actual_provider()))
            })
            .unwrap_or(identity.2)
    } else {
        identity.2
    };
    append_telemetry(
        &app_state.telemetry_sink,
        telemetry::TelemetryMetadata {
            generation: request.generation.generation.0,
            input_source: match request.source {
                CompletionSource::Typed => telemetry::InputSource::Text,
                CompletionSource::Voice => telemetry::InputSource::Voice,
            },
            provider: identity.0,
            model: identity.1,
            stage,
            transport: telemetry::Transport::Http,
            inference_provider,
            speculative_origin: telemetry::SpeculativeOrigin::None,
            input_tokens: None,
            output_tokens: None,
            duration_ms: Some(duration_ms),
            status: if succeeded {
                telemetry::Status::Ok
            } else {
                telemetry::Status::Error
            },
            error_category: if succeeded {
                telemetry::ErrorCategory::None
            } else {
                telemetry::ErrorCategory::Internal
            },
        },
    );
}

fn parse_deep_agent_json(
    input: &str,
    elapsed_ms: u64,
    sources_allowed: bool,
) -> Result<voxgolem_core::agent_pipeline::DeepReport, String> {
    let wire = serde_json::from_str::<voxgolem_core::agent_pipeline::DeepWireReport>(input)
        .map_err(|_| String::from("invalid Deep JSON"))?;
    voxgolem_core::agent_pipeline::validate_deep_wire(wire, elapsed_ms, sources_allowed)
        .map_err(|error| error.to_string())
}

fn parse_deep_agent_json_with_evidence(
    input: &str,
    elapsed_ms: u64,
    sources_allowed: bool,
    evidence: &[voxgolem_platform::opencode::OpencodeToolEvidence],
) -> Result<voxgolem_core::agent_pipeline::DeepReport, String> {
    let mut report = parse_deep_agent_json(input, elapsed_ms, sources_allowed)?;
    if sources_allowed {
        for source in &report.sources {
            let observed = evidence.iter().any(|item| {
                item.tool == "webfetch"
                    && item.status == voxgolem_platform::opencode::OpencodeToolUseStatus::Completed
                    && item.detail == source.url
            });
            if !observed {
                return Err(format!(
                    "Deep source was not observed through webfetch: {}",
                    source.url
                ));
            }
        }
    } else if !report.sources.is_empty() {
        return Err(String::from("reasoning-only Deep cannot include sources"));
    }
    report.sources.retain(|source| {
        evidence.iter().any(|item| {
            item.tool == "webfetch"
                && item.status == voxgolem_platform::opencode::OpencodeToolUseStatus::Completed
                && item.detail == source.url
        })
    });
    Ok(report)
}

fn parse_review_agent_json(
    input: &str,
) -> Result<voxgolem_core::agent_pipeline::ReviewReport, String> {
    let wire = serde_json::from_str::<voxgolem_core::agent_pipeline::ReviewWireReport>(input)
        .map_err(|_| String::from("invalid Review JSON"))?;
    voxgolem_core::agent_pipeline::validate_review_wire(wire).map_err(|error| error.to_string())
}

fn agent_history(
    history: &[voxgolem_core::assistant::ConversationTurn],
) -> Vec<voxgolem_core::agent_pipeline::HistoryEntry> {
    bounded_provider_history(history)
        .iter()
        .map(|turn| voxgolem_core::agent_pipeline::HistoryEntry {
            role: match turn.role {
                voxgolem_core::assistant::Role::User => String::from("user"),
                voxgolem_core::assistant::Role::Assistant => String::from("assistant"),
            },
            content: turn.content.clone(),
        })
        .collect()
}

fn fit_review_history_to_prompt_budget(
    input: voxgolem_core::agent_pipeline::ReviewInput,
) -> Result<voxgolem_core::agent_pipeline::ReviewInput, String> {
    voxgolem_core::agent_pipeline::fit_review_history_to_prompt_budget(input)
        .map_err(|error| error.to_string())
}

async fn dispatch_review<F, Fut>(
    input: voxgolem_core::agent_pipeline::ReviewInput,
    dispatch: F,
) -> Result<AgentTextResult, String>
where
    F: FnOnce(String) -> Fut,
    Fut: std::future::Future<Output = Result<AgentTextResult, String>>,
{
    let input = fit_review_history_to_prompt_budget(input)?;
    dispatch(voxgolem_core::agent_pipeline::typed_review_prompt(&input)).await
}

async fn run_agent_text(
    app_state: &AppState,
    model: voxgolem_core::assistant::AgentModel,
    tool_policy: voxgolem_platform::opencode::OpencodeToolPolicy,
    request_id: &str,
    prompt: &str,
    cancelled: &AtomicBool,
    cancellation_signal: &tokio::sync::watch::Sender<bool>,
) -> Result<AgentTextResult, String> {
    if cancelled.load(Ordering::SeqCst) {
        return Err(String::from("assistant request cancelled"));
    }
    if let Some(model) = custom_openai_model_for_agent(model) {
        let config = effective_custom_config(app_state)
            .ok_or_else(|| String::from("Custom provider is not configured"))?;
        let client = app_state
            .conversation
            .search
            .client_for(voxgolem_platform::custom_openai::CustomOpenAiConfig {
                endpoint: config.endpoint.clone(),
                auth_path: config.auth_path.clone(),
                model,
                ..Default::default()
            })
            .map_err(|error| error.to_string())?;
        let agent_prompt = voxgolem_platform::custom_openai::CustomOpenAiPrompt {
            session_id: request_id.to_string(),
            prompt: prompt.to_string(),
            history: Vec::new(),
        };
        let mut cancellation_receiver = cancellation_signal.subscribe();
        if *cancellation_receiver.borrow() {
            return Err(String::from("assistant request cancelled"));
        }
        tokio::select! {
            biased;
            _ = cancellation_receiver.changed() => Err(String::from("assistant request cancelled")),
            result = client.respond_with_instructions(
                &agent_prompt,
                Some(if request_id.ends_with("-review") {
                    "Return only strict review JSON. Preserve refusal responses as refusals."
                } else {
                    "Return only the strict stage JSON contract. Do not invent completed outcomes or sources. Preserve refusal responses as refusals."
                }),
                |_| {},
            ) => {
                result
                    .map(|response| AgentTextResult {
                        text: response.text,
                        evidence: Vec::new(),
                        refusal: response.content_type
                            == voxgolem_platform::custom_openai::CustomOpenAiContentType::Refusal,
                    })
                    .map_err(|error| error.to_string())
            },
        }
    } else if let Some(model) = opencode_model_for_agent(model) {
        let base_client = app_state
            .opencode_server
            .lock()
            .map_err(|_| String::from("opencode server lock is poisoned"))?
            .as_ref()
            .map(voxgolem_platform::opencode::OpencodeServer::client)
            .ok_or_else(|| String::from("OpenCode server is not available"))?;
        let client = create_transient_opencode_client(
            &base_client,
            cancellation_signal,
            &app_state.prompt_cleanup,
        )
        .await?;
        let result = collect_opencode_agent(
            &client.client,
            request_id,
            prompt,
            model,
            tool_policy,
            cancelled,
            cancellation_signal,
        )
        .await;
        client.finish().await;
        result
    } else {
        unreachable!("agent model is always Custom or OpenCode")
    }
}

async fn collect_opencode_agent(
    client: &voxgolem_platform::opencode::OpencodeClient,
    request_id: &str,
    prompt: &str,
    model: voxgolem_platform::opencode::OpencodeModel,
    tool_policy: voxgolem_platform::opencode::OpencodeToolPolicy,
    cancelled: &AtomicBool,
    cancellation_signal: &tokio::sync::watch::Sender<bool>,
) -> Result<AgentTextResult, String> {
    let message_id = format!("agent-{request_id}");
    let prompt = voxgolem_platform::opencode::OpencodePrompt::new(prompt.to_string())
        .map_err(|error| format!("invalid agent prompt: {error:?}"))?
        .with_message_id(message_id.clone());
    let mut cancellation_receiver = cancellation_signal.subscribe();
    let events = match race_durable_cancellation(
        &mut cancellation_receiver,
        client.events_for_message(message_id),
    )
    .await
    {
        Err(()) => return Err(String::from("assistant request cancelled")),
        Ok(result) => result.map_err(|error| error.to_string())?,
    };
    futures_util::pin_mut!(events);
    let prompt_result = race_durable_cancellation(
        &mut cancellation_receiver,
        client.prompt_with_options(
            &prompt,
            voxgolem_platform::opencode::OpencodePromptOptions::new(model, tool_policy),
        ),
    )
    .await;
    match prompt_result {
        Err(()) => return Err(String::from("assistant request cancelled")),
        Ok(result) => result.map_err(|error| error.to_string())?,
    }
    let mut output = String::new();
    let mut evidence = Vec::new();
    if *cancellation_receiver.borrow() {
        return Err(String::from("assistant request cancelled"));
    }
    loop {
        if cancelled.load(Ordering::SeqCst) {
            return Err(String::from("assistant request cancelled"));
        }
        let event = tokio::select! {
            biased;
            _ = cancellation_receiver.changed() => {
                return Err(String::from("assistant request cancelled"));
            }
            event = tokio::time::timeout(OPENCODE_PROMPT_INACTIVITY_TIMEOUT, events.next()) => event,
        }
        .map_err(|_| String::from("OpenCode agent timed out"))?
        .ok_or_else(|| String::from("OpenCode agent stream closed"))?
        .map_err(|error| error.to_string())?;
        match event {
            voxgolem_platform::opencode::OpencodeEvent::Text(text) => output.push_str(&text),
            voxgolem_platform::opencode::OpencodeEvent::Error(message) => return Err(message),
            voxgolem_platform::opencode::OpencodeEvent::Completed => {
                if output.trim().is_empty() {
                    return Err(String::from(
                        "OpenCode agent completed without visible text",
                    ));
                }
                return Ok(AgentTextResult {
                    text: output,
                    evidence,
                    refusal: false,
                });
            }
            voxgolem_platform::opencode::OpencodeEvent::Reasoning(_)
            | voxgolem_platform::opencode::OpencodeEvent::Status(_)
            | voxgolem_platform::opencode::OpencodeEvent::Tool { .. } => {}
            voxgolem_platform::opencode::OpencodeEvent::ToolEvidence(evidence_item) => {
                evidence.push(evidence_item);
            }
        }
    }
}

fn emit_prompt_event_controlled(
    app: &tauri::AppHandle,
    request_id: &str,
    generation: u64,
    event: PromptExecutionEventPayload,
) -> Result<(), PromptControlError> {
    let state = app.state::<AppState>();
    state.conversation.publish(
        request_id,
        generation,
        event,
        |current, event| {
            desktop_speech_adapter::event(app, request_id, current.assistant_generation, event);
            if current.native_owned.load(Ordering::Acquire) {
                let revision = state
                    .native_observation
                    .lock()
                    .map_err(|_| String::from("native observation unavailable"))?
                    .update_prompt_for_execution(
                        request_id,
                        &desktop_observation::ExecutionId::from(
                            &current
                                .pinned
                                .as_ref()
                                .ok_or_else(|| String::from("prepared identity unavailable"))?
                                .wire_execution,
                        ),
                        event,
                    )
                    .map_err(|error| error.to_string())?;
                desktop_voice_adapter::notify(app, revision);
            }
            Ok(())
        },
        |current| {
            cancel_matching_prompt_tts(Some(current), &current.request_id, || {
                cancel_active_tts_generation(&state)
            });
            repair_cancelled_prompt_runtime(&state);
        },
    )
}

impl DesktopConversationRuntime {
    fn publish(
        &self,
        request_id: &str,
        generation: u64,
        event: PromptExecutionEventPayload,
        observe: impl FnOnce(&ActivePrompt, &PromptExecutionEventPayload) -> Result<(), String>,
        repair: impl FnOnce(&ActivePrompt),
    ) -> Result<(), PromptControlError> {
        let terminal = matches!(&event, PromptExecutionEventPayload::Cancelled { .. });
        let state = self;
        let _publication_guard = state.prompt_publication_gate.lock().map_err(|_| {
            PromptControlError::Error(String::from("prompt publication gate is poisoned"))
        })?;
        let (updates, current) = {
            let active = state.active_prompt.lock().map_err(|_| {
                PromptControlError::Error(String::from("active prompt lock is poisoned"))
            })?;
            let Some(active) = active
                .as_ref()
                .filter(|active| prompt_event_identity_matches(active, request_id, generation))
            else {
                return Err(PromptControlError::Cancelled);
            };
            if terminal {
                if !claim_cancelled_prompt_publication(active) {
                    return Err(PromptControlError::Cancelled);
                }
            } else if active.cancelled.load(Ordering::Acquire) {
                return Err(PromptControlError::Cancelled);
            }
            let updates = active
                .updates
                .lock()
                .map_err(|_| {
                    PromptControlError::Error(String::from(
                        "prompt update channel lock is poisoned",
                    ))
                })?
                .clone();
            (updates, active.clone())
        };
        if terminal {
            return Ok(());
        }
        observe(&current, &event).map_err(PromptControlError::Error)?;
        if current.native_owned.load(Ordering::Acquire) {
            return Ok(());
        }
        let Some(updates) = updates else {
            return Err(PromptControlError::Error(String::from(
                "prompt update channel is unavailable",
            )));
        };
        if updates.send(event).is_err() {
            drop(_publication_guard);
            let _ = self.cancel(current.assistant_generation, repair);
            return Err(PromptControlError::Cancelled);
        }
        Ok(())
    }
}

fn prompt_event_identity_matches(active: &ActivePrompt, request_id: &str, generation: u64) -> bool {
    active.request_id == request_id && active.generation == generation
}

fn emit_terminal_prompt_event_controlled(
    app: &tauri::AppHandle,
    active: &ActivePrompt,
    _event: PromptExecutionEventPayload,
) -> Result<(), PromptControlError> {
    app.state::<AppState>()
        .conversation
        .publish_terminal(active)
}

impl DesktopConversationRuntime {
    fn publish_terminal(&self, active: &ActivePrompt) -> Result<(), PromptControlError> {
        let state = self;
        let _publication_guard = state.prompt_publication_gate.lock().map_err(|_| {
            PromptControlError::Error(String::from("prompt publication gate is poisoned"))
        })?;
        let superseded = state
            .active_prompt
            .lock()
            .map_err(|_| PromptControlError::Error(String::from("active prompt lock is poisoned")))?
            .as_ref()
            .is_some_and(|current| {
                current.request_id == active.request_id && current.generation != active.generation
            });
        if superseded {
            return Err(PromptControlError::Cancelled);
        }
        if !claim_terminal_prompt_publication(
            active,
            state.prompt_publication_epoch.load(Ordering::Acquire),
            state.active_prompt_generation.load(Ordering::Acquire),
        ) {
            return Err(PromptControlError::Cancelled);
        }
        Ok(())
    }
}

fn claim_cancelled_prompt_publication(active: &ActivePrompt) -> bool {
    active.cancelled.load(Ordering::Acquire)
        && !active.terminal_published.swap(true, Ordering::AcqRel)
}

fn claim_terminal_prompt_publication(
    active: &ActivePrompt,
    publication_epoch: u64,
    latest_generation: u64,
) -> bool {
    active.generation == latest_generation
        && active.publication_epoch == publication_epoch
        && active
            .terminal_kind
            .lock()
            .ok()
            .and_then(|terminal| *terminal)
            .is_some()
        && !active.terminal_published.swap(true, Ordering::AcqRel)
}

fn emit_validated_sources_controlled(
    app: &tauri::AppHandle,
    request_id: &str,
    generation: u64,
    report: &voxgolem_core::agent_pipeline::DeepReport,
) -> Result<(), PromptControlError> {
    if report.sources.is_empty() {
        return Ok(());
    }
    emit_prompt_event_controlled(
        app,
        request_id,
        generation,
        PromptExecutionEventPayload::Sources {
            sources: report
                .sources
                .iter()
                .map(|source| SourcePayload {
                    url: source.url.clone(),
                    title: source.title.clone(),
                })
                .collect(),
        },
    )
}

fn emit_stage_event_controlled(
    app: &tauri::AppHandle,
    request_id: &str,
    generation: u64,
    stage: StagePayload,
    status: StageStatusPayload,
    detail: Option<&str>,
) -> Result<(), PromptControlError> {
    let detail = detail.map(|detail| detail.chars().take(256).collect::<String>());
    emit_prompt_event_controlled(
        app,
        request_id,
        generation,
        PromptExecutionEventPayload::Stage {
            stage,
            status,
            detail,
        },
    )
}

fn register_active_prompt(
    active_prompt: &Mutex<Option<ActivePrompt>>,
    generation_counter: &AtomicU64,
    request_id: &str,
    assistant_generation: voxgolem_core::conversation::ExecutionId,
    client: Option<voxgolem_platform::opencode::OpencodeClient>,
    publication_epoch: u64,
) -> Result<ActivePromptRegistration, String> {
    let mut active = active_prompt
        .lock()
        .map_err(|_| String::from("active prompt lock is poisoned"))?;
    if active.is_some() {
        return Err(String::from("another prompt is already active"));
    }
    let generation = generation_counter
        .fetch_add(1, Ordering::SeqCst)
        .saturating_add(1);
    let cancelled = Arc::new(AtomicBool::new(false));
    let (cancellation_sender, _) = tokio::sync::watch::channel(false);
    let cancellation_signal = Arc::new(cancellation_sender);
    let completion_signal = Arc::new(tokio::sync::Notify::new());
    let settled = Arc::new(AtomicBool::new(false));
    let terminal_published = Arc::new(AtomicBool::new(false));
    let terminal_kind = Arc::new(Mutex::new(None));
    let abort_client = Arc::new(Mutex::new(client));
    *active = Some(ActivePrompt {
        pinned: None,
        terminal_payload: Arc::new(Mutex::new(None)),
        request_id: request_id.to_string(),
        generation,
        assistant_generation,
        cancelled: Arc::clone(&cancelled),
        cancellation_signal: Arc::clone(&cancellation_signal),
        completion_signal,
        abort_client,
        deep_handle: Arc::new(Mutex::new(None)),
        deep_abort: Arc::new(Mutex::new(None)),
        settled: Arc::clone(&settled),
        terminal_published,
        publication_epoch,
        terminal_kind,
        updates: Arc::new(Mutex::new(None)),
        native_owned: Arc::new(AtomicBool::new(false)),
    });
    Ok((generation, cancelled, cancellation_signal, settled))
}

fn reset_conversation_execution<F>(
    prompt_publication_gate: &Mutex<()>,
    prompt_publication_epoch: &AtomicU64,
    lifecycle_gate: &Mutex<()>,
    reset_state: (&AtomicBool, &Arc<PromptCleanupTracker>),
    active_prompt: &Mutex<Option<ActivePrompt>>,
    session: &Mutex<voxgolem_core::conversation::ConversationSession>,
    reset_runtime: F,
) -> Result<ResetConversationExecution, String>
where
    F: FnOnce() -> Result<(), String>,
{
    let (reset_in_progress, prompt_cleanup) = reset_state;
    let _publication = prompt_publication_gate
        .lock()
        .map_err(|_| String::from("prompt publication gate is poisoned"))?;
    let _lifecycle = lifecycle_gate
        .lock()
        .map_err(|_| String::from("lifecycle gate is poisoned"))?;
    let mut active_guard = active_prompt
        .lock()
        .map_err(|_| String::from("active prompt lock is poisoned"))?;
    let mut session = session
        .lock()
        .map_err(|_| String::from("conversation session lock is poisoned"))?;
    if session.unresolved_save().is_some() {
        return Err(String::from("unsaved response requires explicit discard"));
    }
    reset_runtime()?;
    reset_in_progress.store(true, Ordering::Release);
    let reset = session.reset();
    drop(session);
    let active = active_guard.take();
    prompt_publication_epoch.fetch_add(1, Ordering::SeqCst);
    if let Some(active) = active.as_ref() {
        active.terminal_published.store(true, Ordering::Release);
    }
    let cleanup = active.map(|active| {
        let reset_cancelled = reset.invalidated == Some(active.assistant_generation);
        let was_cancelled = active
            .terminal_kind
            .lock()
            .ok()
            .and_then(|terminal| *terminal)
            == Some(TerminalKind::Cancelled);
        if reset_cancelled || was_cancelled {
            record_terminal_kind(&active.terminal_kind, TerminalKind::Cancelled);
            active.cancelled.store(true, Ordering::SeqCst);
            active.settled.store(true, Ordering::Release);
        }
        let abort_claim = (reset_cancelled || was_cancelled)
            .then(|| claim_prompt_abort(&active.abort_client, prompt_cleanup))
            .flatten();
        let deep_handle = (reset_cancelled || was_cancelled)
            .then(|| claim_prompt_deep_handle(&active))
            .flatten();
        let deep_abort = (reset_cancelled || was_cancelled)
            .then(|| claim_prompt_deep_abort(&active))
            .flatten();
        PromptPhysicalCleanup {
            active,
            abort_claim,
            deep_handle,
            deep_abort,
            cancel: reset_cancelled || was_cancelled,
        }
    });
    Ok(ResetConversationExecution { cleanup })
}

fn clear_active_prompt(
    active_prompt: &Mutex<Option<ActivePrompt>>,
    request_id: &str,
    generation: u64,
) -> Result<Option<ActivePrompt>, String> {
    let mut active = active_prompt
        .lock()
        .map_err(|_| String::from("active prompt lock is poisoned"))?;
    if active
        .as_ref()
        .is_some_and(|active| active.request_id == request_id && active.generation == generation)
    {
        return Ok(active.take());
    }
    Ok(None)
}

fn is_active_prompt(
    active_prompt: &Mutex<Option<ActivePrompt>>,
    request_id: &str,
    generation: u64,
) -> Result<bool, String> {
    active_prompt
        .lock()
        .map_err(|_| String::from("active prompt lock is poisoned"))
        .map(|active| {
            active.as_ref().is_some_and(|active| {
                active.request_id == request_id && active.generation == generation
            })
        })
}

async fn stream_opencode_prompt(
    context: OpencodeStreamContext<'_>,
    prompt: &str,
    model: voxgolem_core::assistant::InstantModel,
) -> OpencodePromptResult {
    let message_id = format!(
        "msg_voxgolem_{}_{}",
        context.generation,
        current_time_ms().unwrap_or(0)
    );
    let prompt = match voxgolem_platform::opencode::OpencodePrompt::new(prompt.to_string()) {
        Ok(prompt) => prompt.with_message_id(message_id.clone()),
        Err(error) => return OpencodePromptResult::Failed(format!("invalid prompt: {error:?}")),
    };
    let mut cancellation_receiver = context.cancellation_signal.subscribe();
    if *cancellation_receiver.borrow() {
        return OpencodePromptResult::Cancelled;
    }
    let events_result = race_durable_cancellation(
        &mut cancellation_receiver,
        context.client.events_for_message(message_id),
    )
    .await;
    let events = match events_result {
        Err(()) => return OpencodePromptResult::Cancelled,
        Ok(result) => match result {
            Ok(events) => events,
            Err(error) => return OpencodePromptResult::Failed(error.to_string()),
        },
    };
    futures_util::pin_mut!(events);
    let Some(model) = opencode_model_for_instant(model) else {
        return OpencodePromptResult::Failed(String::from("invalid OpenCode model selection"));
    };
    if *cancellation_receiver.borrow() {
        return OpencodePromptResult::Cancelled;
    }
    let prompt_result = race_durable_cancellation(
        &mut cancellation_receiver,
        context.client.prompt_with_options(
            &prompt,
            voxgolem_platform::opencode::OpencodePromptOptions::new(
                model,
                voxgolem_platform::opencode::OpencodeToolPolicy::AnswerOnly,
            ),
        ),
    )
    .await;
    let prompt_result = match prompt_result {
        Err(()) => return OpencodePromptResult::Cancelled,
        Ok(result) => result,
    };
    if let Err(error) = prompt_result {
        return OpencodePromptResult::Failed(error.to_string());
    }

    let mut output = String::new();
    loop {
        let still_active = is_active_prompt(
            context.active_prompt,
            context.request_id,
            context.generation,
        )
        .unwrap_or(false);
        if context.cancelled.load(Ordering::SeqCst) || !still_active {
            return OpencodePromptResult::Cancelled;
        }
        let event = tokio::select! {
            _ = cancellation_receiver.changed() => {
                return OpencodePromptResult::Cancelled;
            }
            event = tokio::time::timeout(OPENCODE_PROMPT_INACTIVITY_TIMEOUT, events.next()) => {
                match event {
                    Ok(Some(event)) => event,
                    Ok(None) => {
                        return OpencodePromptResult::Failed(String::from(
                            "OpenCode event stream closed before completion",
                        ));
                    }
                    Err(_) => {
                        return OpencodePromptResult::Failed(String::from(
                            "OpenCode prompt timed out waiting for activity",
                        ));
                    }
                }
            }
        };
        let event = match event {
            Ok(event) => event,
            Err(error) => return OpencodePromptResult::Failed(error.to_string()),
        };
        let payload = match event {
            voxgolem_platform::opencode::OpencodeEvent::Text(text) => {
                output.push_str(&text);
                PromptExecutionEventPayload::Text { text }
            }
            voxgolem_platform::opencode::OpencodeEvent::Reasoning(text) => {
                PromptExecutionEventPayload::Reasoning { text }
            }
            voxgolem_platform::opencode::OpencodeEvent::Status(message) => {
                PromptExecutionEventPayload::Status { message }
            }
            voxgolem_platform::opencode::OpencodeEvent::Tool {
                name,
                status,
                detail,
            } => PromptExecutionEventPayload::Tool {
                tool: name,
                status: format!("{status:?}").to_ascii_lowercase(),
                detail,
            },
            voxgolem_platform::opencode::OpencodeEvent::ToolEvidence(evidence) => {
                PromptExecutionEventPayload::Tool {
                    tool: evidence.tool,
                    status: String::from("completed"),
                    detail: evidence.detail,
                }
            }
            voxgolem_platform::opencode::OpencodeEvent::Error(message) => {
                return OpencodePromptResult::Failed(message);
            }
            voxgolem_platform::opencode::OpencodeEvent::Completed => {
                return OpencodePromptResult::Completed(output);
            }
        };
        if let Err(error) = emit_prompt_event_controlled(
            context.app,
            context.request_id,
            context.generation,
            payload,
        ) {
            return match error {
                PromptControlError::Cancelled => OpencodePromptResult::Cancelled,
                PromptControlError::Error(error) => OpencodePromptResult::Failed(error),
            };
        }
    }
}

#[tauri::command]
async fn cancel_prompt(
    request_id: String,
    expected_execution_id: Option<voxgolem_core::ipc::ExecutionId>,
    app: tauri::AppHandle,
    app_state: tauri::State<'_, AppState>,
) -> Result<bool, String> {
    let expected = expected_execution_id
        .as_ref()
        .map(|wire| app_state.execution_for_cancel(&request_id, wire));
    if matches!(expected, Some(None)) {
        return Ok(false);
    }
    let cancelled = if let Some(Some(execution)) = expected {
        matches!(
            app_state.conversation.cancel(execution, |current| {
                cancel_matching_prompt_tts(Some(current), &current.request_id, || {
                    cancel_active_tts_generation(&app_state)
                });
                repair_cancelled_prompt_runtime(&app_state);
            }),
            voxgolem_core::conversation::SettlementResult::Applied(
                voxgolem_core::conversation::AppliedOutcome::Cancelled
            )
        )
    } else {
        cancel_prompt_if_active(&app_state, &request_id)?
    };
    let _publication = app_state
        .prompt_publication_gate
        .lock()
        .map_err(|_| String::from("prompt publication unavailable"))?;
    let speech_current = expected.is_none_or(|execution| {
        app_state
            .native_reply_execution
            .lock()
            .map(|current| *current == execution)
            .unwrap_or(false)
    });
    let may_stop_speech = expected.is_none() || cancelled;
    Ok(
        (may_stop_speech && speech_current && desktop_speech_adapter::cancel(&app, &request_id))
            || cancelled,
    )
}

fn cancel_prompt_if_active(app_state: &AppState, request_id: &str) -> Result<bool, String> {
    app_state
        .conversation
        .cancel_if_active(request_id, |current| {
            cancel_matching_prompt_tts(Some(current), &current.request_id, || {
                cancel_active_tts_generation(app_state)
            });
            repair_cancelled_prompt_runtime(app_state);
        })
}

impl DesktopConversationRuntime {
    // A durable target never falls back to a correlation-only preparation.
    // Return the canonical generation so replacement after lookup is harmless.
    fn execution_for_cancel(
        &self,
        request_id: &str,
        wire: &voxgolem_core::ipc::ExecutionId,
    ) -> Option<voxgolem_core::conversation::ExecutionId> {
        self.active_prompt.lock().ok().and_then(|active| {
            active
                .as_ref()
                .filter(|active| {
                    active.request_id == request_id && ipc_execution_matches(active, wire)
                })
                .map(|active| active.assistant_generation)
        })
    }

    fn cancel_if_active(
        &self,
        request_id: &str,
        repair: impl FnOnce(&ActivePrompt),
    ) -> Result<bool, String> {
        let app_state = self;
        let lifecycle = self
            .lifecycle_gate
            .lock()
            .map_err(|_| String::from("lifecycle unavailable"))?;
        let active = app_state
            .active_prompt
            .lock()
            .map_err(|_| String::from("active prompt lock is poisoned"))?
            .as_ref()
            .filter(|active| active.request_id == request_id)
            .cloned();
        let Some(active) = active else {
            let preparing = self
                .preparing_prompt
                .lock()
                .map_err(|_| String::from("preparation unavailable"))?;
            if let Some(ticket) = preparing
                .as_ref()
                .filter(|ticket| ticket.request_id == request_id)
            {
                return Ok(!ticket.cancelled.swap(true, Ordering::AcqRel));
            }
            return Ok(false);
        };
        drop(lifecycle);
        if !matches!(
            self.cancel(active.assistant_generation, repair),
            voxgolem_core::conversation::SettlementResult::Applied(
                voxgolem_core::conversation::AppliedOutcome::Cancelled
            )
        ) {
            return Ok(false);
        }
        {
            let _publication_guard = app_state
                .prompt_publication_gate
                .lock()
                .map_err(|_| String::from("prompt publication gate is poisoned"))?;
        }
        Ok(true)
    }
}

#[tauri::command]
async fn reset_session(
    app_state: tauri::State<'_, AppState>,
    app: tauri::AppHandle,
) -> Result<RuntimePhaseResponsePayload, String> {
    DesktopStageDispatcher { app_state, app }.reset(None).await
}

#[tauri::command]
async fn discard_unsaved_and_new_chat(
    execution_id: voxgolem_core::ipc::ExecutionId,
    app_state: tauri::State<'_, AppState>,
    app: tauri::AppHandle,
) -> Result<RuntimePhaseResponsePayload, String> {
    DesktopStageDispatcher { app_state, app }
        .reset(Some(execution_id))
        .await
}

impl DesktopConversationRuntime {
    #[cfg(test)]
    fn begin_reset(
        &self,
        reset_voice: impl FnOnce() -> Result<(), String>,
    ) -> Result<(ResetConversationExecution, ResetAdmissionGuard), String> {
        self.begin_reset_for(None, reset_voice)
    }

    fn begin_reset_for(
        &self,
        target: Option<&voxgolem_core::ipc::ExecutionId>,
        reset_voice: impl FnOnce() -> Result<(), String>,
    ) -> Result<(ResetConversationExecution, ResetAdmissionGuard), String> {
        let mut durable = self
            .durable_store
            .lock()
            .map_err(|_| String::from("conversation storage unavailable"))?;
        let mut reset_voice = Some(reset_voice);
        {
            let _publication = self
                .prompt_publication_gate
                .lock()
                .map_err(|_| String::from("publication unavailable"))?;
            let _lifecycle = self
                .lifecycle_gate
                .lock()
                .map_err(|_| String::from("lifecycle unavailable"))?;
            let session = self
                .conversation_session
                .lock()
                .map_err(|_| String::from("coordinator unavailable"))?;
            let unsaved = self
                .unsaved_result
                .lock()
                .map_err(|_| String::from("unsaved response unavailable"))?;
            match target {
                Some(target)
                    if session.unresolved_save().is_some()
                        && unsaved
                            .as_ref()
                            .is_some_and(|value| value.execution_id() == target)
                        && !session.has_active_execution() => {}
                None if session.unresolved_save().is_none() && unsaved.is_none() => {}
                _ => {
                    return Err(String::from(
                        "unsaved response requires matching explicit discard",
                    ));
                }
            }
            if target.is_none() {
                reset_voice.take().expect("reset effect consumed once")()?;
            }
        }
        durable
            .ensure_store()?
            .select(voxgolem_conversation_store::Selection {
                conversation: None,
                selected_head: None,
            })
            .map_err(|_| String::from("fresh conversation selection failed"))?;
        let execution = if target.is_some() {
            let _publication = self
                .prompt_publication_gate
                .lock()
                .map_err(|_| String::from("publication unavailable"))?;
            let _lifecycle = self
                .lifecycle_gate
                .lock()
                .map_err(|_| String::from("lifecycle unavailable"))?;
            let mut session = self
                .conversation_session
                .lock()
                .map_err(|_| String::from("coordinator unavailable"))?;
            let mut unsaved = self
                .unsaved_result
                .lock()
                .map_err(|_| String::from("unsaved response unavailable"))?;
            if !unsaved
                .as_ref()
                .is_some_and(|value| Some(value.execution_id()) == target)
            {
                return Err(String::from("unsaved response changed"));
            }
            reset_voice.take().expect("reset effect consumed once")()?;
            self.cancel_preparing_for_reset()?;
            session.reset_after_selection(Ok::<_, String>(()))?;
            unsaved.take();
            self.reset_in_progress.store(true, Ordering::Release);
            self.prompt_publication_epoch.fetch_add(1, Ordering::SeqCst);
            ResetConversationExecution { cleanup: None }
        } else {
            reset_conversation_execution(
                &self.prompt_publication_gate,
                &self.prompt_publication_epoch,
                &self.lifecycle_gate,
                (&self.reset_in_progress, &self.prompt_cleanup),
                &self.active_prompt,
                &self.conversation_session,
                || self.cancel_preparing_for_reset(),
            )?
        };
        Ok((
            execution,
            ResetAdmissionGuard {
                lifecycle_gate: Arc::clone(&self.lifecycle_gate),
                reset_in_progress: Arc::clone(&self.reset_in_progress),
            },
        ))
    }

    async fn retire_search(&self) {
        self.prompt_cleanup.wait().await;
        self.search.shutdown().await;
    }
}

impl DesktopStageDispatcher<'_> {
    async fn reset(
        self,
        target: Option<voxgolem_core::ipc::ExecutionId>,
    ) -> Result<RuntimePhaseResponsePayload, String> {
        let app_state = self.app_state;
        let _update_guard = begin_update_sensitive_operation(&app_state.update_installation_gate)?;
        let _reset_guard = app_state.reset_operation_lock.lock().await;
        ensure_startup_ready_for_prompt(&app_state.startup_state)?;
        let worker_app = self.app.clone();
        let ((mut reset_execution, _admission_guard), observation_revision) =
            spawn_runtime_blocking(move || {
                let state = worker_app.state::<AppState>();
                let _lease = begin_update_sensitive_operation(&state.update_installation_gate)?;
                let mut observation_revision = None;
                let reset = state.conversation.begin_reset_for(target.as_ref(), || {
                    reset_voice_runtime_session(&state)?;
                    observation_revision = state
                        .native_observation
                        .lock()
                        .map_err(|_| String::from("native observation unavailable"))?
                        .clear_prompt()
                        .map_err(|error| error.to_string())?;
                    Ok(())
                })?;
                Ok::<_, String>((reset, observation_revision))
            })
            .await
            .map_err(|_| String::from("reset worker failed"))??;
        desktop_voice_adapter::notify(&self.app, observation_revision);
        reset_runtime_session(&app_state)?;
        abort_prefetch(&app_state)?;
        if let Some(cleanup) = reset_execution.cleanup.take() {
            cleanup.cancel_and_wait().await;
        }
        // Main, agent and prefetch inference own fresh transient OpenCode sessions.
        // New Chat selects durable context; the base connection is not history.
        spawn_custom_and_web_prewarm(&self.app);

        desktop_voice_adapter::publish_voice(&self.app, None);

        Ok(RuntimePhaseResponsePayload {
            ..current_runtime_phase_response(&app_state.voice_pipeline_state, None, None)?
        })
    }
}

fn reset_runtime_session(app_state: &AppState) -> Result<(), String> {
    app_state
        .partial_transcription
        .lock()
        .map_err(|_| String::from("partial transcription lock is poisoned"))?
        .reset();
    clear_completion_state(app_state)?;
    Ok(())
}

fn reset_voice_runtime_session(app_state: &AppState) -> Result<(), String> {
    // Callers own canonical publication/lifecycle admission. Retire speech in
    // this transaction, not in a preliminary phase that a new admission can pass.
    cancel_active_tts_generation(app_state);
    app_state
        .native_partial_authority
        .lock()
        .map_err(|_| String::from("partial voice authority unavailable"))?
        .take();
    app_state.native_voice.invalidate()?;
    desktop_voice_adapter::cancel_voice_cue(app_state);
    app_state
        .voice_input_reset_pending
        .store(true, Ordering::Release);
    apply_voice_pipeline_transition(
        &app_state.voice_pipeline_state,
        app_state.voice_pipeline_config,
        voxgolem_core::voice_pipeline::VoicePipelineEvent::ResetToIdle,
    )?;
    Ok(())
}

#[cfg(test)]
struct IngestedAudioFrame<'a> {
    response: RuntimePhaseResponsePayload,
    _partial_action: partial_transcription::PartialTranscriptionAction,
    _update_guard: UpdateOperationLease,
    _lifecycle: MutexGuard<'a, ()>,
}

#[cfg(test)]
fn ingest_audio_frame_from_state(
    frame: Vec<f32>,
    telemetry_frame_id: Option<String>,
    app_state: &AppState,
) -> Result<IngestedAudioFrame<'_>, String> {
    let update_guard = begin_update_sensitive_operation(&app_state.update_installation_gate)?;
    let _lifecycle = app_state
        .lifecycle_gate
        .lock()
        .map_err(|_| String::from("lifecycle gate is poisoned"))?;
    ensure_startup_ready_for_prompt(&app_state.startup_state)?;
    let backend_ingest_started_ms = current_time_ms()?;
    let mut guard = app_state
        .voice_pipeline_state
        .lock()
        .map_err(|_| String::from("voice pipeline lock is poisoned"))?;
    let now_ms = current_time_ms()?;
    let started_listening = matches!(
        guard.session().runtime().phase(),
        voxgolem_core::runtime::RuntimePhase::Listening
    );

    record_wake_diagnostics_phase(
        app_state,
        to_runtime_phase_payload(guard.session().runtime().phase()),
    );

    let (wake_word_detection, wake_word_confidence) = if matches!(
        guard.session().runtime().phase(),
        voxgolem_core::runtime::RuntimePhase::Sleeping
    ) {
        process_wake_word_frame(&app_state.wake_word_runtime, &frame)?
    } else {
        (None, None)
    };
    let wake_word_now_ms = wake_word_event_timestamp(now_ms, wake_word_detection);
    let speech_detected = if started_listening {
        #[cfg(feature = "app-benchmark")]
        app_benchmark::mark_once("vad_frame_started");
        let detected = process_voice_activity_frame(&app_state.voice_activity_runtime, &frame)?;
        #[cfg(feature = "app-benchmark")]
        app_benchmark::mark_once("vad_frame_completed");
        detected
    } else {
        false
    };

    let update = voxgolem_core::voice_pipeline::prepare_audio_frame_update(
        &mut guard,
        app_state.voice_pipeline_config,
        &frame,
        wake_word_now_ms,
        speech_detected.then_some(now_ms),
    )
    .map_err(|error| format!("voice pipeline frame ingestion failed: {error:?}"))?;

    if wake_word_now_ms.is_some() {
        #[cfg(feature = "app-benchmark")]
        app_benchmark::mark_once("wake_detected");
        reset_voice_activity_runtime(&app_state.voice_activity_runtime)?;
    }

    update.commit();

    record_wake_diagnostics_phase(
        app_state,
        to_runtime_phase_payload(guard.session().runtime().phase()),
    );

    let partial_action = if app_state.parakeet_runtime().is_none() {
        partial_transcription::PartialTranscriptionAction::Ignore
    } else if wake_word_now_ms.is_some() {
        let session_id = app_state
            .partial_voice_session
            .fetch_add(1, Ordering::SeqCst)
            + 1;
        app_state
            .partial_transcription
            .lock()
            .map_err(|_| String::from("partial transcription lock is poisoned"))?
            .start_session(session_id);
        partial_transcription::PartialTranscriptionAction::Ignore
    } else if speech_detected {
        let mut scheduler = app_state
            .partial_transcription
            .lock()
            .map_err(|_| String::from("partial transcription lock is poisoned"))?;
        request_partial_snapshot_after_detected_speech(&guard, &mut scheduler, now_ms)
    } else {
        partial_transcription::PartialTranscriptionAction::Ignore
    };

    let backend_ingest_completed_ms = current_time_ms()?;
    let response = runtime_phase_response_from_state(
        &guard,
        None,
        None,
        Some(RuntimeTelemetryPayload {
            frame_id: telemetry_frame_id,
            backend_ingest_started_ms: Some(backend_ingest_started_ms),
            backend_ingest_completed_ms: Some(backend_ingest_completed_ms),
            wake_detected_ms: wake_word_now_ms,
            wake_confidence: wake_word_confidence,
            transcription_started_ms: None,
            transcription_completed_ms: None,
        }),
    );
    drop(guard);

    Ok(IngestedAudioFrame {
        response,
        _partial_action: partial_action,
        _update_guard: update_guard,
        _lifecycle,
    })
}

fn spawn_partial_transcription(
    app: tauri::AppHandle,
    action: partial_transcription::PartialTranscriptionAction,
    parakeet_runtime: SharedParakeetRuntime,
    scheduler: Arc<Mutex<partial_transcription::PartialTranscriptionScheduler>>,
    sample_rate_hz: u32,
    update_guard: UpdateOperationLease,
) {
    let Some(update_guard) = partial_transcription_worker_guard(&action, update_guard) else {
        return;
    };

    tauri::async_runtime::spawn(async move {
        if let partial_transcription::PartialTranscriptionAction::StartSnapshot {
            session_id,
            revision,
            samples,
        } = action
        {
            let started = Instant::now();
            let runtime = parakeet_runtime;
            let native_voice =
                desktop_voice_adapter::partial_authority(&app.state::<AppState>(), session_id);
            let inference_app = app.clone();
            let physical = app.state::<AppState>().native_voice_work.register();
            let operation = update_guard;
            let result = spawn_runtime_blocking(move || {
                let _physical = physical;
                let result = (|| {
                    let Some(token) = native_voice else {
                        return Ok(None);
                    };
                    let input = voxgolem_model::parakeet::ParakeetTranscriptionInput::new(
                        sample_rate_hz,
                        samples,
                    )
                    .map_err(|_| String::from("invalid partial transcription input"))?;
                    let mut runtime = runtime.lock().map_err(|_| {
                        String::from("partial transcription runtime lock is poisoned")
                    })?;
                    let state = inference_app.state::<AppState>();
                    if desktop_voice_adapter::partial_authority(&state, session_id).is_none_or(
                        |current| {
                            current.capture_id != token.capture_id || current.epoch != token.epoch
                        },
                    ) {
                        return Ok(None);
                    }
                    #[cfg(feature = "app-benchmark")]
                    app_benchmark::mark_once("partial_asr_started");
                    let transcript = runtime
                        .transcribe(&input)
                        .map_err(|_| String::from("partial transcription inference failed"))?;
                    #[cfg(feature = "app-benchmark")]
                    app_benchmark::mark_once("partial_asr_completed");
                    Ok::<Option<String>, String>(Some(transcript.text().to_string()))
                })();
                (result, operation)
            })
            .await;
            let Ok((result, _operation)) = result else {
                return;
            };

            let succeeded = result.is_ok();
            let retired = matches!(&result, Ok(None));
            let text = result.ok().flatten().unwrap_or_default();
            let app_state = app.state::<AppState>();
            if !retired {
                append_telemetry(
                    &app_state.telemetry_sink,
                    telemetry::TelemetryMetadata {
                        generation: revision,
                        input_source: telemetry::InputSource::Voice,
                        provider: telemetry::Provider::Local,
                        model: telemetry::Model::Parakeet,
                        stage: telemetry::Stage::PartialTranscription,
                        transport: telemetry::Transport::InProcess,
                        inference_provider: telemetry::InferenceProvider::Cpu,
                        speculative_origin: telemetry::SpeculativeOrigin::System,
                        input_tokens: None,
                        output_tokens: None,
                        duration_ms: Some(started.elapsed().as_millis() as u64),
                        status: if succeeded {
                            telemetry::Status::Ok
                        } else {
                            telemetry::Status::Error
                        },
                        error_category: if succeeded {
                            telemetry::ErrorCategory::None
                        } else {
                            telemetry::ErrorCategory::Internal
                        },
                    },
                );
            }
            let next_action = match scheduler.lock() {
                Ok(mut scheduler) => scheduler.complete(session_id, revision, text),
                Err(_) => return,
            };

            if let partial_transcription::PartialTranscriptionAction::PublishText {
                session_id,
                revision,
                text,
            } = &next_action
            {
                if let Some(native_voice) = native_voice.filter(|_| !text.trim().is_empty()) {
                    let _ = desktop_voice_adapter::publish_partial(
                        &app,
                        native_voice,
                        *session_id,
                        *revision,
                        text,
                    );
                }
            }
        }
    });
}

fn request_partial_snapshot_after_detected_speech(
    state: &voxgolem_core::voice_pipeline::VoicePipelineState,
    scheduler: &mut partial_transcription::PartialTranscriptionScheduler,
    now_ms: u64,
) -> partial_transcription::PartialTranscriptionAction {
    if !state.session().voice_turn().heard_speech() {
        return partial_transcription::PartialTranscriptionAction::Ignore;
    }
    scheduler.request_snapshot(now_ms, state.capture().utterance_samples())
}

fn partial_transcription_worker_guard(
    action: &partial_transcription::PartialTranscriptionAction,
    update_guard: UpdateOperationLease,
) -> Option<UpdateOperationLease> {
    matches!(
        action,
        partial_transcription::PartialTranscriptionAction::StartSnapshot { .. }
    )
    .then_some(update_guard)
}

#[tauri::command]
fn request_completion(
    app: tauri::AppHandle,
    revision: u64,
    prompt: String,
    app_state: tauri::State<'_, AppState>,
) -> Result<(), String> {
    if revision == 1 && !prompt.trim().is_empty() {
        spawn_custom_and_web_prewarm(&app);
    }
    queue_completion_request(CompletionSource::Typed, revision, None, prompt, &app_state)
}

#[tauri::command]
fn clear_completion(app_state: tauri::State<'_, AppState>) -> Result<(), String> {
    let _lifecycle = app_state
        .completion_lifecycle_lock
        .lock()
        .map_err(|_| String::from("completion lifecycle lock is poisoned"))?;
    clear_completion_state_locked(&app_state, true)
}

fn clear_completion_state(app_state: &AppState) -> Result<(), String> {
    let _lifecycle = app_state
        .completion_lifecycle_lock
        .lock()
        .map_err(|_| String::from("completion lifecycle lock is poisoned"))?;
    clear_completion_state_locked(app_state, false)
}

fn clear_completion_state_locked(
    app_state: &AppState,
    require_runtime: bool,
) -> Result<(), String> {
    clear_completion_request_state_locked(app_state, require_runtime)?;
    invalidate_prefetch(app_state)?;
    Ok(())
}

fn clear_completion_request_state_locked(
    app_state: &AppState,
    require_runtime: bool,
) -> Result<(), String> {
    clear_completion_request_resources(
        &app_state.completion_request,
        &app_state.completion_context,
        &app_state.completion_update_guard,
        require_runtime,
    )
}

fn clear_completion_request_resources(
    request: &Mutex<Option<voxgolem_platform::completion::CompletionRequestHandle>>,
    context: &Mutex<Option<CompletionRequestContext>>,
    update_guard: &Mutex<Option<UpdateOperationLease>>,
    require_runtime: bool,
) -> Result<(), String> {
    let request = request
        .lock()
        .map_err(|_| String::from("completion request lock is poisoned"))?
        .clone();
    if require_runtime && request.is_none() {
        return Err(String::from("completion runtime is not available"));
    }
    if let Some(request) = request {
        request.clear();
    }
    context
        .lock()
        .map_err(|_| String::from("completion context lock is poisoned"))?
        .take();
    update_guard
        .lock()
        .map_err(|_| String::from("completion update guard lock is poisoned"))?
        .take();
    Ok(())
}

fn queue_completion_request(
    source: CompletionSource,
    client_revision: u64,
    voice_session_id: Option<partial_transcription::VoiceSessionId>,
    prompt: String,
    app_state: &AppState,
) -> Result<(), String> {
    let _lifecycle = app_state
        .completion_lifecycle_lock
        .lock()
        .map_err(|_| String::from("completion lifecycle lock is poisoned"))?;
    queue_completion_request_locked(source, client_revision, voice_session_id, prompt, app_state)
}

// Caller owns completion_lifecycle_lock; native callers also hold the canonical
// lifecycle gate in that order so retirement cannot race speculative admission.
fn queue_completion_request_locked(
    source: CompletionSource,
    client_revision: u64,
    voice_session_id: Option<partial_transcription::VoiceSessionId>,
    prompt: String,
    app_state: &AppState,
) -> Result<(), String> {
    invalidate_prefetch(app_state)?;
    if !assistant_completion_enabled(&app_state.conversation_session)? {
        clear_completion_state_locked(app_state, false)?;
        return Ok(());
    }
    if prompt.trim().is_empty() || prompt.len() > COMPLETION_PROMPT_MAX_BYTES {
        clear_completion_request_state_locked(app_state, false)?;
        return Ok(());
    }
    let request = app_state
        .completion_request
        .lock()
        .map_err(|_| String::from("completion request lock is poisoned"))?
        .clone()
        .ok_or_else(|| String::from("completion runtime is not available"))?;
    let backend_revision = app_state
        .completion_generation
        .fetch_add(1, Ordering::SeqCst)
        .saturating_add(1);
    let started = Instant::now();
    let update_guard = begin_update_sensitive_operation(&app_state.update_installation_gate)?;
    *app_state
        .completion_update_guard
        .lock()
        .map_err(|_| String::from("completion update guard lock is poisoned"))? =
        Some(update_guard);
    *app_state
        .completion_context
        .lock()
        .map_err(|_| String::from("completion context lock is poisoned"))? =
        Some(CompletionRequestContext {
            backend_revision,
            client_revision,
            source,
            voice_session_id,
            prompt: prompt.clone(),
            started,
        });
    request.request(backend_revision, prompt);
    Ok(())
}

fn assistant_completion_enabled(
    coordinator: &Mutex<voxgolem_core::conversation::ConversationSession>,
) -> Result<bool, String> {
    coordinator
        .lock()
        .map(|coordinator| coordinator.policy().completion_enabled)
        .map_err(|_| String::from("assistant coordinator lock is poisoned"))
}

async fn emit_completion_predictions(
    app: tauri::AppHandle,
    mut predictor: voxgolem_platform::completion::CompletionPredictor,
    context: Arc<Mutex<Option<CompletionRequestContext>>>,
) {
    while let Some(prediction) = predictor.next().await {
        let app_state = app.state::<AppState>();
        let Ok(_lifecycle) = app_state.completion_lifecycle_lock.lock() else {
            break;
        };
        if !assistant_completion_enabled(&app_state.conversation_session).unwrap_or(false) {
            continue;
        }
        let matching = context.lock().ok().and_then(|mut current| {
            let matches = current.as_ref().is_some_and(|request| {
                request.backend_revision == prediction.revision
                    && request.prompt == prediction.prompt
            });
            matches.then(|| current.take()).flatten()
        });
        let Some(request) = matching else {
            continue;
        };
        append_telemetry(
            &app_state.telemetry_sink,
            telemetry::TelemetryMetadata {
                generation: request.backend_revision,
                input_source: match request.source {
                    CompletionSource::Typed => telemetry::InputSource::Text,
                    CompletionSource::Voice => telemetry::InputSource::Voice,
                },
                provider: telemetry::Provider::Local,
                model: telemetry::Model::QwenCompletion,
                stage: telemetry::Stage::CompletionPrediction,
                transport: telemetry::Transport::Http,
                inference_provider: app_state
                    .completion_runtime
                    .lock()
                    .ok()
                    .and_then(|runtime| {
                        runtime
                            .as_ref()
                            .map(|runtime| telemetry_inference_provider(runtime.actual_provider()))
                    })
                    .unwrap_or(telemetry::InferenceProvider::AttachedUnknown),
                speculative_origin: match request.source {
                    CompletionSource::Typed => telemetry::SpeculativeOrigin::User,
                    CompletionSource::Voice => telemetry::SpeculativeOrigin::System,
                },
                input_tokens: None,
                output_tokens: None,
                duration_ms: Some(
                    u64::try_from(request.started.elapsed().as_millis()).unwrap_or(u64::MAX),
                ),
                status: telemetry::Status::Ok,
                error_category: telemetry::ErrorCategory::None,
            },
        );
        let prefetch_prompt = prediction
            .suffix
            .as_deref()
            .filter(|suffix| !suffix.is_empty())
            .map(|suffix| format!("{}{}", request.prompt, suffix));
        let _ = app.emit(
            "completion-event",
            CompletionEventPayload {
                source: request.source,
                revision: request.client_revision,
                voice_session_id: request.voice_session_id,
                suffix: prediction.suffix,
            },
        );
        if let Ok(mut guard) = app_state.completion_update_guard.lock() {
            guard.take();
        };
        drop(_lifecycle);
        if let Some(prompt) = prefetch_prompt {
            let app = app.clone();
            let _ = spawn_runtime_blocking(move || {
                queue_assistant_prefetch(&app, prompt, request.source)
            })
            .await;
        }
    }

    let app_state = app.state::<AppState>();
    let mut capability_failed = false;
    let runtime = {
        let Ok(_lifecycle) = app_state.completion_lifecycle_lock.lock() else {
            return;
        };
        if let Ok(mut request) = app_state.completion_request.lock() {
            if let Some(request) = request.take() {
                request.clear();
            }
        }
        if let Ok(mut context) = app_state.completion_context.lock() {
            context.take();
        }
        if let Ok(mut guard) = app_state.completion_update_guard.lock() {
            guard.take();
        }
        if !app_state.exit_cleanup_started.load(Ordering::SeqCst) {
            capability_failed = true;
        }
        app_state
            .completion_runtime
            .lock()
            .map(|mut runtime| runtime.take())
            .unwrap_or(None)
    };
    if capability_failed {
        fail_startup_capability(
            &app_state.lifecycle_gate,
            &app_state.startup_state,
            "qwen_prediction",
            String::from("completion prediction worker stopped unexpectedly"),
        );
    }
    if let Some(mut runtime) = runtime {
        let _ = runtime.shutdown().await;
    }
}

fn invalidate_prefetch(app_state: &AppState) -> Result<(), String> {
    invalidate_prefetch_state(
        &app_state.prefetch_generation,
        &app_state.prefetch_task,
        &app_state.prefetch_cache,
    )
}

fn invalidate_prefetch_state(
    generation: &AtomicU64,
    task: &Mutex<Option<ActivePrefetch>>,
    cache: &Mutex<Option<PrefetchEntry>>,
) -> Result<(), String> {
    generation.fetch_add(1, Ordering::SeqCst);
    let active = task
        .lock()
        .map_err(|_| String::from("prefetch task lock is poisoned"))?;
    if let Some(task) = active.as_ref() {
        task.cancelled.store(true, Ordering::SeqCst);
        task.cancellation_signal.send_replace(true);
        if let Some(cancellation) = task
            .local_cancellation
            .lock()
            .ok()
            .and_then(|cancellation| cancellation.clone())
        {
            cancellation.cancel();
        }
    }
    drop(active);
    cache
        .lock()
        .map_err(|_| String::from("prefetch cache lock is poisoned"))?
        .take();
    Ok(())
}

fn abort_prefetch(app_state: &AppState) -> Result<(), String> {
    invalidate_prefetch(app_state)?;
    let mut active = app_state
        .prefetch_task
        .lock()
        .map_err(|_| String::from("prefetch task lock is poisoned"))?;
    if let Some(mut active) = active.take() {
        if let Some(task) = active.task.take() {
            task.abort();
        }
    }
    Ok(())
}

async fn invalidate_and_wait_for_prefetch(app_state: &AppState) -> Result<(), String> {
    invalidate_prefetch(app_state)?;
    let active = app_state
        .prefetch_task
        .lock()
        .map_err(|_| String::from("prefetch task lock is poisoned"))?
        .take();
    let Some(mut active) = active else {
        return Ok(());
    };
    let Some(mut task) = active.task.take() else {
        return Ok(());
    };
    match tokio::time::timeout(Duration::from_secs(3), &mut task).await {
        Ok(result) => result.map_err(|_| String::from("active prefetch task failed")),
        Err(_) => {
            task.abort();
            Err(String::from(
                "timed out waiting for the active prefetch to stop",
            ))
        }
    }
}

fn take_and_invalidate_prefetch(
    cache: &Mutex<Option<PrefetchEntry>>,
    generation: &AtomicU64,
    settings_generation: &AtomicU64,
    key: &PrefetchKey,
) -> Result<Option<voxgolem_core::assistant::Content>, String> {
    let mut cache = cache
        .lock()
        .map_err(|_| String::from("prefetch cache lock is poisoned"))?;
    let current_generation = generation.fetch_add(1, Ordering::SeqCst);
    Ok(cache
        .take()
        .filter(|entry| {
            entry.generation == current_generation
                && entry.settings_generation == settings_generation.load(Ordering::SeqCst)
                && entry.key == *key
        })
        .filter(|entry| !assistant_content_text(&entry.answer).trim().is_empty())
        .map(|entry| entry.answer))
}

fn prefetch_result_is_current(
    app_state: &AppState,
    key: &PrefetchKey,
    generation: u64,
    settings_generation: u64,
    cancelled: &AtomicBool,
) -> bool {
    let Ok(mut durable) = app_state.durable_store.lock() else {
        return false;
    };
    let Ok(store) = durable.ensure_store() else {
        return false;
    };
    let Ok((context, history)) = read_prefetch_context(store, &key.prompt) else {
        return false;
    };
    let Ok(_lifecycle) = app_state.lifecycle_gate.lock() else {
        return false;
    };
    let policy_is_current = app_state
        .conversation_session
        .lock()
        .map(|session| {
            !session.has_active_execution()
                && session.unresolved_save().is_none()
                && session.policy().instant_model == key.model
                && context == key.context
                && history == key.history
        })
        .unwrap_or(false);
    app_state.prefetch_generation.load(Ordering::SeqCst) == generation
        && app_state
            .assistant_settings_generation
            .load(Ordering::SeqCst)
            == settings_generation
        && !app_state.reset_in_progress.load(Ordering::Acquire)
        && !app_state
            .settings_publication_in_progress
            .load(Ordering::Acquire)
        && !cancelled.load(Ordering::SeqCst)
        && policy_is_current
}

fn custom_openai_model_for_instant(
    model: voxgolem_core::assistant::InstantModel,
) -> Option<voxgolem_platform::custom_openai::CustomOpenAiModel> {
    use voxgolem_core::assistant::InstantModel;
    use voxgolem_platform::custom_openai::CustomOpenAiModel;
    match model {
        InstantModel::CustomSolLow => Some(CustomOpenAiModel::SolLow),
        InstantModel::CustomAstraLow => Some(CustomOpenAiModel::AstraLow),
        InstantModel::CustomSolMedium => Some(CustomOpenAiModel::SolMedium),
        InstantModel::CustomAstraMedium => Some(CustomOpenAiModel::AstraMedium),
        InstantModel::CustomSolHigh => Some(CustomOpenAiModel::SolHigh),
        InstantModel::CustomAstraHigh => Some(CustomOpenAiModel::AstraHigh),
        InstantModel::CustomSolXhigh => Some(CustomOpenAiModel::SolXhigh),
        InstantModel::CustomAstraXhigh => Some(CustomOpenAiModel::AstraXhigh),
        InstantModel::CustomSolMax => Some(CustomOpenAiModel::SolMax),
        InstantModel::CustomAstraMax => Some(CustomOpenAiModel::AstraMax),
        InstantModel::CustomLunaNone => Some(CustomOpenAiModel::LunaNone),
        InstantModel::CustomLuna6Low => Some(CustomOpenAiModel::Luna6Low),
        InstantModel::CustomLuna6Medium => Some(CustomOpenAiModel::Luna6Medium),
        InstantModel::CustomLuna6High => Some(CustomOpenAiModel::Luna6High),
        InstantModel::CustomLuna6Xhigh => Some(CustomOpenAiModel::Luna6Xhigh),
        InstantModel::CustomLuna6Max => Some(CustomOpenAiModel::Luna6Max),
        InstantModel::LocalFast
        | InstantModel::LocalQuality
        | InstantModel::OpenCodeSolLow
        | InstantModel::OpenCodeSolMedium
        | InstantModel::OpenCodeSolHigh
        | InstantModel::OpenCodeSolXhigh
        | InstantModel::OpenCodeSolMax
        | InstantModel::OpenCodeAstraLow
        | InstantModel::OpenCodeAstraMedium
        | InstantModel::OpenCodeAstraHigh
        | InstantModel::OpenCodeAstraXhigh
        | InstantModel::OpenCodeAstraMax
        | InstantModel::OpenCodeLunaNone
        | InstantModel::OpenCodeLunaLow
        | InstantModel::OpenCodeLunaMedium
        | InstantModel::OpenCodeLunaHigh
        | InstantModel::OpenCodeLunaXhigh
        | InstantModel::OpenCodeLunaMax => None,
    }
}

fn custom_openai_model_for_agent(
    model: voxgolem_core::assistant::AgentModel,
) -> Option<voxgolem_platform::custom_openai::CustomOpenAiModel> {
    use voxgolem_core::assistant::AgentModel;
    use voxgolem_platform::custom_openai::CustomOpenAiModel;
    match model {
        AgentModel::CustomSolLow => Some(CustomOpenAiModel::SolLow),
        AgentModel::CustomAstraLow => Some(CustomOpenAiModel::AstraLow),
        AgentModel::CustomSolMedium => Some(CustomOpenAiModel::SolMedium),
        AgentModel::CustomAstraMedium => Some(CustomOpenAiModel::AstraMedium),
        AgentModel::CustomSolHigh => Some(CustomOpenAiModel::SolHigh),
        AgentModel::CustomAstraHigh => Some(CustomOpenAiModel::AstraHigh),
        AgentModel::CustomSolXhigh => Some(CustomOpenAiModel::SolXhigh),
        AgentModel::CustomAstraXhigh => Some(CustomOpenAiModel::AstraXhigh),
        AgentModel::CustomSolMax => Some(CustomOpenAiModel::SolMax),
        AgentModel::CustomAstraMax => Some(CustomOpenAiModel::AstraMax),
        AgentModel::CustomLuna6Low => Some(CustomOpenAiModel::Luna6Low),
        AgentModel::CustomLuna6Medium => Some(CustomOpenAiModel::Luna6Medium),
        AgentModel::CustomLuna6High => Some(CustomOpenAiModel::Luna6High),
        AgentModel::CustomLuna6Xhigh => Some(CustomOpenAiModel::Luna6Xhigh),
        AgentModel::CustomLuna6Max => Some(CustomOpenAiModel::Luna6Max),
        AgentModel::OpenCodeSolLow
        | AgentModel::OpenCodeSolMedium
        | AgentModel::OpenCodeSolHigh
        | AgentModel::OpenCodeSolXhigh
        | AgentModel::OpenCodeSolMax
        | AgentModel::OpenCodeAstraLow
        | AgentModel::OpenCodeAstraMedium
        | AgentModel::OpenCodeAstraHigh
        | AgentModel::OpenCodeAstraXhigh
        | AgentModel::OpenCodeAstraMax
        | AgentModel::OpenCodeLunaLow
        | AgentModel::OpenCodeLunaMedium
        | AgentModel::OpenCodeLunaHigh
        | AgentModel::OpenCodeLunaXhigh
        | AgentModel::OpenCodeLunaMax => None,
    }
}

fn opencode_model_for_instant(
    model: voxgolem_core::assistant::InstantModel,
) -> Option<voxgolem_platform::opencode::OpencodeModel> {
    use voxgolem_core::assistant::InstantModel;
    use voxgolem_platform::opencode::OpencodeModel;
    match model {
        InstantModel::OpenCodeSolLow => Some(OpencodeModel::Gpt6SolLow),
        InstantModel::OpenCodeAstraLow => Some(OpencodeModel::Gpt6AstraLow),
        InstantModel::OpenCodeSolMedium => Some(OpencodeModel::Gpt6SolMedium),
        InstantModel::OpenCodeAstraMedium => Some(OpencodeModel::Gpt6AstraMedium),
        InstantModel::OpenCodeSolHigh => Some(OpencodeModel::Gpt6SolHigh),
        InstantModel::OpenCodeAstraHigh => Some(OpencodeModel::Gpt6AstraHigh),
        InstantModel::OpenCodeSolXhigh => Some(OpencodeModel::Gpt6SolXhigh),
        InstantModel::OpenCodeAstraXhigh => Some(OpencodeModel::Gpt6AstraXhigh),
        InstantModel::OpenCodeSolMax => Some(OpencodeModel::Gpt6SolMax),
        InstantModel::OpenCodeAstraMax => Some(OpencodeModel::Gpt6AstraMax),
        InstantModel::OpenCodeLunaNone => Some(OpencodeModel::Gpt6LunaNone),
        InstantModel::OpenCodeLunaLow => Some(OpencodeModel::Gpt6LunaLow),
        InstantModel::OpenCodeLunaMedium => Some(OpencodeModel::Gpt6LunaMedium),
        InstantModel::OpenCodeLunaHigh => Some(OpencodeModel::Gpt6LunaHigh),
        InstantModel::OpenCodeLunaXhigh => Some(OpencodeModel::Gpt6LunaXhigh),
        InstantModel::OpenCodeLunaMax => Some(OpencodeModel::Gpt6LunaMax),
        InstantModel::LocalFast
        | InstantModel::LocalQuality
        | InstantModel::CustomSolLow
        | InstantModel::CustomSolMedium
        | InstantModel::CustomSolHigh
        | InstantModel::CustomSolXhigh
        | InstantModel::CustomSolMax
        | InstantModel::CustomAstraLow
        | InstantModel::CustomAstraMedium
        | InstantModel::CustomAstraHigh
        | InstantModel::CustomAstraXhigh
        | InstantModel::CustomAstraMax
        | InstantModel::CustomLunaNone
        | InstantModel::CustomLuna6Low
        | InstantModel::CustomLuna6Medium
        | InstantModel::CustomLuna6High
        | InstantModel::CustomLuna6Xhigh
        | InstantModel::CustomLuna6Max => None,
    }
}

fn opencode_model_for_agent(
    model: voxgolem_core::assistant::AgentModel,
) -> Option<voxgolem_platform::opencode::OpencodeModel> {
    use voxgolem_core::assistant::AgentModel;
    use voxgolem_platform::opencode::OpencodeModel;
    match model {
        AgentModel::OpenCodeSolLow => Some(OpencodeModel::Gpt6SolLow),
        AgentModel::OpenCodeAstraLow => Some(OpencodeModel::Gpt6AstraLow),
        AgentModel::OpenCodeSolMedium => Some(OpencodeModel::Gpt6SolMedium),
        AgentModel::OpenCodeAstraMedium => Some(OpencodeModel::Gpt6AstraMedium),
        AgentModel::OpenCodeSolHigh => Some(OpencodeModel::Gpt6SolHigh),
        AgentModel::OpenCodeAstraHigh => Some(OpencodeModel::Gpt6AstraHigh),
        AgentModel::OpenCodeSolXhigh => Some(OpencodeModel::Gpt6SolXhigh),
        AgentModel::OpenCodeAstraXhigh => Some(OpencodeModel::Gpt6AstraXhigh),
        AgentModel::OpenCodeSolMax => Some(OpencodeModel::Gpt6SolMax),
        AgentModel::OpenCodeAstraMax => Some(OpencodeModel::Gpt6AstraMax),
        AgentModel::OpenCodeLunaLow => Some(OpencodeModel::Gpt6LunaLow),
        AgentModel::OpenCodeLunaMedium => Some(OpencodeModel::Gpt6LunaMedium),
        AgentModel::OpenCodeLunaHigh => Some(OpencodeModel::Gpt6LunaHigh),
        AgentModel::OpenCodeLunaXhigh => Some(OpencodeModel::Gpt6LunaXhigh),
        AgentModel::OpenCodeLunaMax => Some(OpencodeModel::Gpt6LunaMax),
        AgentModel::CustomSolLow
        | AgentModel::CustomSolMedium
        | AgentModel::CustomSolHigh
        | AgentModel::CustomSolXhigh
        | AgentModel::CustomSolMax
        | AgentModel::CustomAstraLow
        | AgentModel::CustomAstraMedium
        | AgentModel::CustomAstraHigh
        | AgentModel::CustomAstraXhigh
        | AgentModel::CustomAstraMax
        | AgentModel::CustomLuna6Low
        | AgentModel::CustomLuna6Medium
        | AgentModel::CustomLuna6High
        | AgentModel::CustomLuna6Xhigh
        | AgentModel::CustomLuna6Max => None,
    }
}

#[cfg(feature = "app-benchmark")]
fn spawn_custom_and_web_prewarm(_app: &tauri::AppHandle) {}

#[cfg(not(feature = "app-benchmark"))]
fn spawn_custom_and_web_prewarm(app: &tauri::AppHandle) {
    let app = app.clone();
    tauri::async_runtime::spawn(async move {
        let app_state = app.state::<AppState>();
        if app_state.exit_cleanup_started.load(Ordering::Acquire) {
            return;
        }
        let (policy, active) = {
            let Ok(session) = app_state.conversation_session.lock() else {
                return;
            };
            (session.policy().clone(), session.has_active_execution())
        };
        if active {
            return;
        }
        let web_enabled = app_state
            .network_preferences
            .lock()
            .map(|prefs| prefs.web_enabled)
            .unwrap_or(false)
            && search_runtime::native_search_eligible(&policy);
        let custom_config =
            custom_openai_model_for_instant(policy.instant_model).and_then(|model| {
                let config = effective_custom_config(&app_state)?;
                let auth_path = config.auth_path.clone();
                Some(voxgolem_platform::custom_openai::CustomOpenAiConfig {
                    endpoint: config.endpoint,
                    auth_path,
                    model,
                    ..Default::default()
                })
            });
        if custom_config.is_none() && !web_enabled {
            return;
        }
        app_state
            .conversation
            .search
            .prewarm(custom_config, web_enabled)
            .await;
    });
}

fn queue_assistant_prefetch(
    app: &tauri::AppHandle,
    prompt: String,
    source: CompletionSource,
) -> Result<(), String> {
    let app_state = app.state::<AppState>();
    let update_guard = begin_update_sensitive_operation(&app_state.update_installation_gate)?;
    ensure_app_running(&app_state.exit_cleanup_started)?;
    let mut durable = app_state
        .durable_store
        .lock()
        .map_err(|_| String::from("conversation storage unavailable"))?;
    let store = durable.ensure_store()?;
    let (context, history) = read_prefetch_context(store, &prompt)?;
    let _lifecycle = app_state
        .lifecycle_gate
        .lock()
        .map_err(|_| String::from("lifecycle gate is poisoned"))?;
    if app_state.reset_in_progress.load(Ordering::Acquire) {
        return Ok(());
    }
    if app_state
        .settings_publication_in_progress
        .load(Ordering::Acquire)
        || ensure_startup_ready_for_prompt(&app_state.startup_state).is_err()
    {
        return Ok(());
    }
    invalidate_prefetch(&app_state)?;
    let (key, settings_generation) = {
        let coordinator = app_state
            .conversation_session
            .lock()
            .map_err(|_| String::from("assistant coordinator lock is poisoned"))?;
        if coordinator.unresolved_save().is_some() {
            return Ok(());
        }
        if !search_runtime::queue_prefetch_eligible(
            coordinator.policy(),
            coordinator.has_active_execution(),
        ) {
            if !coordinator.has_active_execution()
                && search_runtime::native_search_eligible(coordinator.policy())
            {
                drop(coordinator);
                drop(_lifecycle);
                drop(update_guard);
                spawn_custom_and_web_prewarm(app);
            }
            return Ok(());
        }
        (
            PrefetchKey {
                context,
                prompt,
                history,
                model: coordinator.policy().instant_model,
            },
            app_state
                .assistant_settings_generation
                .load(Ordering::SeqCst),
        )
    };
    if let Some(expected_profile) = local_profile_for_model(key.model) {
        let selected_profile = *app_state
            .selected_response_profile
            .lock()
            .map_err(|_| String::from("selected response profile lock is poisoned"))?;
        if selected_profile != expected_profile {
            return Ok(());
        }
    }
    let generation = app_state
        .prefetch_generation
        .fetch_add(1, Ordering::SeqCst)
        .saturating_add(1);
    app_state
        .prefetch_cache
        .lock()
        .map_err(|_| String::from("prefetch cache lock is poisoned"))?
        .take();
    let app = app.clone();
    let cancelled = Arc::new(AtomicBool::new(false));
    let (cancellation_sender, _) = tokio::sync::watch::channel(false);
    let cancellation_signal = Arc::new(cancellation_sender);
    let local_cancellation = Arc::new(Mutex::new(None));
    app_state
        .prefetch_task
        .lock()
        .map_err(|_| String::from("prefetch task lock is poisoned"))?
        .replace(ActivePrefetch {
            generation,
            cancelled: Arc::clone(&cancelled),
            cancellation_signal: Arc::clone(&cancellation_signal),
            local_cancellation: Arc::clone(&local_cancellation),
            task: None,
        });
    let task_cancelled = Arc::clone(&cancelled);
    let task_cancellation_signal = Arc::clone(&cancellation_signal);
    let task_local_cancellation = Arc::clone(&local_cancellation);
    if app_state
        .assistant_settings_generation
        .load(Ordering::SeqCst)
        != settings_generation
    {
        if let Ok(mut active) = app_state.prefetch_task.lock() {
            if active
                .as_ref()
                .is_some_and(|active| active.generation == generation)
            {
                active.take();
            }
        }
        return Ok(());
    }
    let cleanup_permit = app_state.prefetch_cleanup.register();
    let task = tauri::async_runtime::spawn(async move {
        let _update_guard = update_guard;
        let _cleanup_permit = cleanup_permit;
        let started = Instant::now();
        let result = run_assistant_prefetch(
            &app,
            &key,
            generation,
            &task_cancelled,
            &task_cancellation_signal,
            &task_local_cancellation,
        )
        .await;
        let app_state = app.state::<AppState>();
        let candidate_current = prefetch_result_is_current(
            &app_state,
            &key,
            generation,
            settings_generation,
            &task_cancelled,
        );
        let current = if let Ok(_lifecycle) = app_state.lifecycle_gate.lock() {
            let current = candidate_current
                && app_state.prefetch_generation.load(Ordering::SeqCst) == generation
                && app_state
                    .assistant_settings_generation
                    .load(Ordering::SeqCst)
                    == settings_generation
                && !app_state.reset_in_progress.load(Ordering::Acquire);
            if current {
                if let (Ok(answer), Ok(mut cache)) = (&result, app_state.prefetch_cache.lock()) {
                    *cache = Some(PrefetchEntry {
                        generation,
                        settings_generation,
                        key: key.clone(),
                        answer: answer.clone(),
                    });
                }
            }
            current
        } else {
            false
        };
        let (provider, model, inference_provider) = instant_telemetry_identity(key.model);
        append_telemetry(
            &app_state.telemetry_sink,
            telemetry::TelemetryMetadata {
                generation,
                input_source: match source {
                    CompletionSource::Typed => telemetry::InputSource::Text,
                    CompletionSource::Voice => telemetry::InputSource::Voice,
                },
                provider,
                model,
                stage: telemetry::Stage::Prefetch,
                transport: telemetry::Transport::Http,
                inference_provider,
                speculative_origin: match source {
                    CompletionSource::Typed => telemetry::SpeculativeOrigin::User,
                    CompletionSource::Voice => telemetry::SpeculativeOrigin::System,
                },
                input_tokens: None,
                output_tokens: None,
                duration_ms: Some(started.elapsed().as_millis() as u64),
                status: if result.is_ok() && current {
                    telemetry::Status::Ok
                } else {
                    telemetry::Status::Error
                },
                error_category: if result.is_ok() && current {
                    telemetry::ErrorCategory::None
                } else {
                    telemetry::ErrorCategory::Internal
                },
            },
        );
        if let Ok(mut active) = app_state.prefetch_task.lock() {
            if active
                .as_ref()
                .is_some_and(|active| active.generation == generation)
            {
                active.take();
            }
        };
    });
    let mut active = app_state
        .prefetch_task
        .lock()
        .map_err(|_| String::from("prefetch task lock is poisoned"))?;
    if let Some(active) = active
        .as_mut()
        .filter(|active| active.generation == generation)
    {
        active.task = Some(task);
    }
    Ok(())
}

fn local_profile_for_model(
    model: voxgolem_core::assistant::InstantModel,
) -> Option<ResponseProfilePayload> {
    use voxgolem_core::assistant::InstantModel;
    match model {
        InstantModel::LocalFast => Some(ResponseProfilePayload::Fast),
        InstantModel::LocalQuality => Some(ResponseProfilePayload::Quality),
        _ => None,
    }
}

#[derive(Debug)]
struct PreparedLocalInstantModel {
    profile: ResponseProfilePayload,
    policy: voxgolem_core::assistant::AssistantPolicy,
    settings: AssistantSettingsPayload,
}

fn prepare_local_instant_model(
    coordinator: &Mutex<voxgolem_core::conversation::ConversationSession>,
    lifecycle_gate: &Mutex<()>,
    settings_generation: &AtomicU64,
    expected_generation: u64,
    profile: ResponseProfilePayload,
) -> Result<PreparedLocalInstantModel, String> {
    prepare_local_instant_model_with(
        coordinator,
        lifecycle_gate,
        settings_generation,
        expected_generation,
        profile,
    )?
    .ok_or_else(|| String::from("assistant settings changed during profile switch"))
}

fn prepare_local_instant_model_with(
    coordinator: &Mutex<voxgolem_core::conversation::ConversationSession>,
    lifecycle_gate: &Mutex<()>,
    settings_generation: &AtomicU64,
    expected_generation: u64,
    profile: ResponseProfilePayload,
) -> Result<Option<PreparedLocalInstantModel>, String> {
    let mut preferences = {
        let _lifecycle = lifecycle_gate
            .lock()
            .map_err(|_| String::from("lifecycle gate is poisoned"))?;
        if settings_generation.load(Ordering::SeqCst) != expected_generation {
            return Ok(None);
        }
        let coordinator = coordinator
            .lock()
            .map_err(|_| String::from("assistant coordinator lock is poisoned"))?;
        if coordinator.has_active_execution() {
            return Err(String::from(
                "assistant settings cannot change while a prompt is active",
            ));
        }
        coordinator.policy().clone()
    };
    preferences.instant_model = local_instant_model(profile);
    let settings = AssistantSettingsPayload::from(&preferences);
    Ok(Some(PreparedLocalInstantModel {
        profile,
        policy: preferences,
        settings,
    }))
}

fn persist_prepared_local_instant_model_with<F>(
    prepared: PreparedLocalInstantModel,
    persist: F,
) -> Result<PreparedLocalInstantModel, String>
where
    F: FnOnce(ResponseProfilePayload, AssistantSettingsPayload) -> Result<(), String>,
{
    persist(prepared.profile, prepared.settings)?;
    Ok(prepared)
}

fn local_instant_model(profile: ResponseProfilePayload) -> voxgolem_core::assistant::InstantModel {
    match profile {
        ResponseProfilePayload::Fast => voxgolem_core::assistant::InstantModel::LocalFast,
        ResponseProfilePayload::Quality => voxgolem_core::assistant::InstantModel::LocalQuality,
    }
}

async fn run_assistant_prefetch(
    app: &tauri::AppHandle,
    key: &PrefetchKey,
    generation: u64,
    cancelled: &AtomicBool,
    cancellation_signal: &tokio::sync::watch::Sender<bool>,
    local_cancellation: &Mutex<Option<voxgolem_platform::llama_cpp::LlamaCppChatCancellation>>,
) -> Result<voxgolem_core::assistant::Content, String> {
    use voxgolem_core::assistant::InstantModel;
    if cancelled.load(Ordering::SeqCst) {
        return Err(String::from("prefetch cancelled"));
    }
    match key.model {
        InstantModel::LocalFast | InstantModel::LocalQuality => {
            let app = app.clone();
            let key = key.clone();
            let mut cancellation_receiver = cancellation_signal.subscribe();
            if *cancellation_receiver.borrow() {
                return Err(String::from("prefetch cancelled"));
            }
            let cancellation = voxgolem_platform::llama_cpp::LlamaCppChatCancellation::default();
            local_cancellation
                .lock()
                .map_err(|_| String::from("local prefetch cancellation lock is poisoned"))?
                .replace(cancellation.clone());
            if cancelled.load(Ordering::Acquire) {
                cancellation.cancel();
                local_cancellation
                    .lock()
                    .map_err(|_| String::from("local prefetch cancellation lock is poisoned"))?
                    .take();
                return Err(String::from("prefetch cancelled"));
            }
            let provider_cancellation = cancellation.clone();
            let provider = spawn_runtime_blocking(move || {
                let app_state = app.state::<AppState>();
                if app_state.prefetch_generation.load(Ordering::SeqCst) != generation {
                    return Err(String::from("prefetch cancelled"));
                }
                let _operation_guard =
                    lock_response_backend_operation(&app_state.response_backend_operation_lock)?;
                if app_state.prefetch_generation.load(Ordering::SeqCst) != generation {
                    return Err(String::from("prefetch cancelled"));
                }
                let expected_profile = local_profile_for_model(key.model)
                    .expect("local prefetch always has a local profile");
                if *app_state
                    .selected_response_profile
                    .lock()
                    .map_err(|_| String::from("selected response profile lock is poisoned"))?
                    != expected_profile
                {
                    return Err(String::from("selected local model is not loaded"));
                }
                let system_prompt = app_state
                    .llama_cpp_system_prompt
                    .as_deref()
                    .ok_or_else(|| String::from("SOUL.md is not loaded"))?;
                let conversation = assistant_history_as_llama(&key.history)?;
                let input = build_llama_prompt_input(system_prompt, &key.prompt, &conversation);
                let client = app_state
                    .llama_cpp_runtime
                    .lock()
                    .map_err(|_| String::from("local llama.cpp runtime lock is poisoned"))?
                    .as_ref()
                    .ok_or_else(|| String::from("local Gemma model is still warming up"))?
                    .client();
                let mut response_text = String::new();
                client
                    .chat_streaming(
                        &voxgolem_platform::llama_cpp::LlamaCppPrompt::new(input.user_prompt)
                            .with_system_prompt(system_prompt)
                            .with_max_tokens(LLAMA_CPP_MAX_TOKENS),
                        &provider_cancellation,
                        |delta| response_text.push_str(delta),
                    )
                    .map(|_| voxgolem_core::assistant::Content::Text(response_text))
                    .map_err(|error| format!("failed to prefetch local response: {error}"))
            });
            tokio::pin!(provider);
            let result = tokio::select! {
                biased;
                _ = cancellation_receiver.changed() => {
                    cancellation.cancel();
                    let _ = provider.await;
                    Err(String::from("prefetch cancelled"))
                }
                result = &mut provider => result
                    .map_err(|error| format!("local prefetch task failed: {error}"))?,
            };
            local_cancellation
                .lock()
                .map_err(|_| String::from("local prefetch cancellation lock is poisoned"))?
                .take();
            result
        }
        model if custom_openai_model_for_instant(model).is_some() => {
            let app_state = app.state::<AppState>();
            let config = effective_custom_config(&app_state)
                .ok_or_else(|| String::from("Custom provider is not configured"))?;
            let Some(model) = custom_openai_model_for_instant(key.model) else {
                unreachable!("custom prefetch requires a Custom model");
            };
            let client = app_state
                .conversation
                .search
                .client_for(voxgolem_platform::custom_openai::CustomOpenAiConfig {
                    endpoint: config.endpoint.clone(),
                    auth_path: config.auth_path.clone(),
                    model,
                    ..Default::default()
                })
                .map_err(|error| error.to_string())?;
            let prefetch_prompt = voxgolem_platform::custom_openai::CustomOpenAiPrompt {
                session_id: format!("prefetch-{generation}"),
                prompt: key.prompt.clone(),
                history: custom_history(&key.history),
            };
            let mut cancellation_receiver = cancellation_signal.subscribe();
            if *cancellation_receiver.borrow() {
                return Err(String::from("prefetch cancelled"));
            }
            tokio::select! {
                biased;
                _ = cancellation_receiver.changed() => Err(String::from("prefetch cancelled")),
                result = client.respond(&prefetch_prompt, |_| {}) => {
                    result
                        .map(|response| match response.content_type {
                            voxgolem_platform::custom_openai::CustomOpenAiContentType::OutputText => {
                                voxgolem_core::assistant::Content::Text(response.text)
                            }
                            voxgolem_platform::custom_openai::CustomOpenAiContentType::Refusal => {
                                voxgolem_core::assistant::Content::Refusal(response.text)
                            }
                        })
                        .map_err(|error| error.to_string())
                },
            }
        }
        model => {
            let Some(opencode_model) = opencode_model_for_instant(model) else {
                unreachable!("prefetch model is Local, Custom, or OpenCode");
            };
            let app_state = app.state::<AppState>();
            let base_client = app_state
                .opencode_server
                .lock()
                .map_err(|_| String::from("opencode server lock is poisoned"))?
                .as_ref()
                .map(voxgolem_platform::opencode::OpencodeServer::client)
                .ok_or_else(|| String::from("OpenCode server is not available"))?;
            let client = create_transient_opencode_client(
                &base_client,
                cancellation_signal,
                &app_state.prefetch_cleanup,
            )
            .await?;
            let result = collect_opencode_agent(
                &client.client,
                &format!("prefetch-{generation}"),
                &render_provider_prompt(&key.history, &key.prompt),
                opencode_model,
                voxgolem_platform::opencode::OpencodeToolPolicy::AnswerOnly,
                cancelled,
                cancellation_signal,
            )
            .await;
            client.finish().await;
            result.map(|answer| voxgolem_core::assistant::Content::Text(answer.text))
        }
    }
}

fn assistant_history_as_llama(
    history: &[voxgolem_core::assistant::ConversationTurn],
) -> Result<Vec<LlamaConversationTurn>, String> {
    let mut conversation = Vec::new();
    for turns in history.chunks_exact(2) {
        let [user, assistant] = turns else {
            unreachable!("chunks_exact always yields two turns")
        };
        if user.role != voxgolem_core::assistant::Role::User
            || assistant.role != voxgolem_core::assistant::Role::Assistant
        {
            return Err(String::from("canonical conversation roles are invalid"));
        }
        conversation.push(LlamaConversationTurn {
            user: assistant_content_text(&user.content).to_string(),
            assistant: assistant_content_text(&assistant.content).to_string(),
        });
    }
    Ok(conversation)
}

#[derive(Clone)]
struct StartupSnapshot {
    cue_asset_paths: CueAssetPathsPayload,
    voice_input_available: bool,
    voice_input_error: Option<String>,
    initial_silence_timeout_ms: u64,
    silence_timeout_ms: u64,
    tts_enabled: bool,
    tts_output_gain_db: f32,
    supported_response_profiles: Vec<ResponseProfilePayload>,
    capabilities: Vec<CapabilityPayload>,
}

fn startup_ready_state_from_snapshot(
    startup_snapshot: &StartupSnapshot,
    selected_response_profile: ResponseProfilePayload,
) -> StartupStatePayload {
    StartupStatePayload::Ready {
        cue_asset_paths: startup_snapshot.cue_asset_paths.clone(),
        runtime_phase: RuntimePhasePayload::Sleeping,
        voice_input_available: startup_snapshot.voice_input_available,
        voice_input_error: startup_snapshot.voice_input_error.clone(),
        initial_silence_timeout_ms: startup_snapshot.initial_silence_timeout_ms,
        silence_timeout_ms: startup_snapshot.silence_timeout_ms,
        selected_response_profile,
        supported_response_profiles: startup_snapshot.supported_response_profiles.clone(),
        prompt_cancellation_available: true,
        tts_enabled: startup_snapshot.tts_enabled,
        tts_output_gain_db: startup_snapshot.tts_output_gain_db,
        capabilities: startup_snapshot.capabilities.clone(),
    }
}

fn startup_warming_state_from_snapshot(
    startup_snapshot: &StartupSnapshot,
    profile: ResponseProfilePayload,
) -> StartupStatePayload {
    let mut capabilities = startup_snapshot.capabilities.clone();
    mark_capability(
        &mut capabilities,
        if profile == ResponseProfilePayload::Quality {
            "local_quality"
        } else {
            "local_fast"
        },
        CapabilityStatePayload::Warming,
        String::from("local model is loading"),
    );
    StartupStatePayload::WarmingModel {
        cue_asset_paths: startup_snapshot.cue_asset_paths.clone(),
        runtime_phase: RuntimePhasePayload::Initializing,
        voice_input_available: startup_snapshot.voice_input_available,
        voice_input_error: startup_snapshot.voice_input_error.clone(),
        initial_silence_timeout_ms: startup_snapshot.initial_silence_timeout_ms,
        silence_timeout_ms: startup_snapshot.silence_timeout_ms,
        message: String::from("Loading local Gemma model..."),
        selected_response_profile: profile,
        supported_response_profiles: startup_snapshot.supported_response_profiles.clone(),
        prompt_cancellation_available: false,
        tts_enabled: startup_snapshot.tts_enabled,
        tts_output_gain_db: startup_snapshot.tts_output_gain_db,
        capabilities,
    }
}

fn merge_profile_startup_publication(
    current: &mut StartupStatePayload,
    profile_state: StartupStatePayload,
) {
    let StartupStatePayload::Ready {
        selected_response_profile,
        supported_response_profiles,
        capabilities: profile_capabilities,
        ..
    } = profile_state
    else {
        return;
    };
    let (
        cue_asset_paths,
        voice_input_available,
        voice_input_error,
        initial_silence_timeout_ms,
        silence_timeout_ms,
        tts_enabled,
        tts_output_gain_db,
        mut capabilities,
    ) = match current.clone() {
        StartupStatePayload::WarmingModel {
            cue_asset_paths,
            voice_input_available,
            voice_input_error,
            initial_silence_timeout_ms,
            silence_timeout_ms,
            tts_enabled,
            tts_output_gain_db,
            capabilities,
            ..
        }
        | StartupStatePayload::Ready {
            cue_asset_paths,
            voice_input_available,
            voice_input_error,
            initial_silence_timeout_ms,
            silence_timeout_ms,
            tts_enabled,
            tts_output_gain_db,
            capabilities,
            ..
        } => (
            cue_asset_paths,
            voice_input_available,
            voice_input_error,
            initial_silence_timeout_ms,
            silence_timeout_ms,
            tts_enabled,
            tts_output_gain_db,
            capabilities,
        ),
        StartupStatePayload::Error { .. } => return,
    };
    for profile_capability in profile_capabilities
        .into_iter()
        .filter(|capability| matches!(capability.id, "local_fast" | "local_quality"))
    {
        if let Some(capability) = capabilities
            .iter_mut()
            .find(|capability| capability.id == profile_capability.id)
        {
            *capability = profile_capability;
        }
    }
    *current = StartupStatePayload::Ready {
        cue_asset_paths,
        runtime_phase: RuntimePhasePayload::Sleeping,
        voice_input_available,
        voice_input_error,
        initial_silence_timeout_ms,
        silence_timeout_ms,
        selected_response_profile,
        supported_response_profiles,
        prompt_cancellation_available: true,
        tts_enabled,
        tts_output_gain_db,
        capabilities,
    };
}

fn startup_snapshot_for_profile_switch(
    startup_state: &Arc<Mutex<StartupStatePayload>>,
    profile: ResponseProfilePayload,
    supported_response_profiles: Vec<ResponseProfilePayload>,
) -> Result<StartupSnapshot, String> {
    let startup_state = startup_state
        .lock()
        .map_err(|_| String::from("startup state lock should not be poisoned"))?;

    match &*startup_state {
        StartupStatePayload::WarmingModel {
            cue_asset_paths,
            voice_input_available,
            voice_input_error,
            initial_silence_timeout_ms,
            silence_timeout_ms,
            tts_enabled,
            tts_output_gain_db,
            capabilities,
            ..
        }
        | StartupStatePayload::Ready {
            cue_asset_paths,
            voice_input_available,
            voice_input_error,
            initial_silence_timeout_ms,
            silence_timeout_ms,
            tts_enabled,
            tts_output_gain_db,
            capabilities,
            ..
        } => Ok(StartupSnapshot {
            cue_asset_paths: cue_asset_paths.clone(),
            voice_input_available: *voice_input_available,
            voice_input_error: voice_input_error.clone(),
            initial_silence_timeout_ms: *initial_silence_timeout_ms,
            silence_timeout_ms: *silence_timeout_ms,
            tts_enabled: *tts_enabled,
            tts_output_gain_db: *tts_output_gain_db,
            supported_response_profiles,
            capabilities: capabilities.clone(),
        }),
        StartupStatePayload::Error { .. } => Err(format!(
            "cannot switch response profile `{}` while startup is in error",
            profile.as_str()
        )),
    }
}

fn supported_response_profiles(
    backend: &voxgolem_core::config::ResponseBackendConfig,
) -> Vec<ResponseProfilePayload> {
    let mut profiles = if matches!(
        backend,
        voxgolem_core::config::ResponseBackendConfig::Unconfigured
    ) {
        Vec::new()
    } else {
        vec![ResponseProfilePayload::Fast]
    };
    if let voxgolem_core::config::ResponseBackendConfig::LlamaCpp {
        quality_model_path: Some(_),
        ..
    } = backend
    {
        profiles.push(ResponseProfilePayload::Quality);
    }

    profiles
}

fn default_response_profile() -> ResponseProfilePayload {
    ResponseProfilePayload::Fast
}

fn default_ui_text_size() -> UiTextSizePayload {
    UiTextSizePayload::Medium
}

fn default_ui_theme() -> UiThemePayload {
    UiThemePayload::Dark
}

fn resolved_ui_preferences(persisted: &PersistedState) -> UiPreferencesState {
    UiPreferencesState {
        theme: persisted.ui_theme.unwrap_or_else(default_ui_theme),
        text_size: persisted.ui_text_size.unwrap_or_else(default_ui_text_size),
    }
}

fn model_path_for_profile<'a>(
    profile: ResponseProfilePayload,
    fast_model_path: &'a Path,
    quality_model_path: Option<&'a PathBuf>,
) -> Result<&'a Path, String> {
    match profile {
        ResponseProfilePayload::Fast => Ok(fast_model_path),
        ResponseProfilePayload::Quality => quality_model_path
            .map(PathBuf::as_path)
            .ok_or_else(|| String::from("response profile `quality` is not supported")),
    }
}

fn resolve_selected_response_profile(
    supported_response_profiles: &[ResponseProfilePayload],
) -> ResponseProfilePayload {
    let default_profile = default_response_profile();
    let persisted_profile = load_selected_response_profile().unwrap_or_else(|error| {
        eprintln!("failed to read response profile state: {error}");
        None
    });

    let selected = persisted_profile
        .filter(|profile| supported_response_profiles.contains(profile))
        .unwrap_or(default_profile);

    if persisted_profile != Some(selected) {
        if let Err(error) = persist_selected_response_profile(selected) {
            eprintln!("failed to persist response profile state: {error}");
        }
    }

    selected
}

fn resolve_effective_tts_enabled(default_enabled: bool, tts_available: bool) -> bool {
    if !tts_available {
        return false;
    }
    let persisted_tts_enabled = load_persisted_tts_enabled().unwrap_or_else(|error| {
        eprintln!("failed to read tts state: {error}");
        None
    });

    persisted_tts_enabled.unwrap_or(default_enabled)
}

fn response_profile_state_path() -> Result<PathBuf, String> {
    let config_path = application_config_path()?;

    Ok(config_path.with_file_name(RESPONSE_PROFILE_STATE_FILE))
}

#[cfg(test)]
mod test_storage;

fn spawn_runtime_worker<T: Send + 'static>(
    work: impl FnOnce() -> T + Send + 'static,
) -> std::thread::JoinHandle<T> {
    #[cfg(test)]
    {
        let context = test_storage::current();
        std::thread::spawn(move || context.run(work))
    }
    #[cfg(not(test))]
    std::thread::spawn(work)
}

fn spawn_runtime_blocking<T: Send + 'static>(
    work: impl FnOnce() -> T + Send + 'static,
) -> tauri::async_runtime::JoinHandle<T> {
    #[cfg(test)]
    let context = test_storage::current();
    tauri::async_runtime::spawn_blocking(move || {
        #[cfg(test)]
        {
            context.run(work)
        }
        #[cfg(not(test))]
        {
            work()
        }
    })
}

fn application_config_path() -> Result<PathBuf, String> {
    #[cfg(test)]
    {
        Ok(test_storage::configuration_path())
    }
    #[cfg(not(test))]
    {
        voxgolem_core::config::default_config_path()
            .map_err(|error| format!("failed to resolve application config path: {error}"))
    }
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
struct PersistedState {
    web_enabled: Option<bool>,
    speech_network_fallback: Option<bool>,
    fast_mode: Option<bool>,
    speech_language: SpeechChoice,
    speech_tts_provider: SpeechChoice,
    speech_tts_voice: SpeechChoice,
    selected_response_profile: Option<ResponseProfilePayload>,
    tts_enabled: Option<bool>,
    ui_text_size: Option<UiTextSizePayload>,
    ui_theme: Option<UiThemePayload>,
    assistant_settings: Option<AssistantSettingsPayload>,
    auto_update_download: Option<bool>,
    auto_update_install: Option<bool>,
}

impl From<&voxgolem_core::ipc::ValidatedPreferences> for PersistedState {
    fn from(preferences: &voxgolem_core::ipc::ValidatedPreferences) -> Self {
        use voxgolem_core::ipc::ResponseProfile;
        Self {
            web_enabled: Some(preferences.web_enabled),
            speech_network_fallback: Some(preferences.speech_network_fallback),
            fast_mode: if preferences.fast_mode {
                Some(true)
            } else {
                None
            },
            speech_language: preferences.speech_language.clone(),
            speech_tts_provider: preferences.speech_tts_provider.clone(),
            speech_tts_voice: preferences.speech_tts_voice.clone(),
            selected_response_profile: Some(match preferences.response_profile {
                ResponseProfile::Fast => ResponseProfilePayload::Fast,
                ResponseProfile::Quality => ResponseProfilePayload::Quality,
            }),
            tts_enabled: Some(preferences.tts_enabled),
            ui_text_size: Some(preferences.ui_text_size),
            ui_theme: Some(preferences.ui_theme),
            assistant_settings: Some(preferences.into()),
            auto_update_download: None,
            auto_update_install: None,
        }
    }
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct PersistedStateWire {
    web_enabled: Option<bool>,
    speech_network_fallback: Option<bool>,
    fast_mode: Option<bool>,
    #[serde(default, skip_serializing_if = "speech_choice_is_empty")]
    speech_language: SpeechChoice,
    #[serde(default, skip_serializing_if = "speech_choice_is_empty")]
    speech_tts_provider: SpeechChoice,
    #[serde(default, skip_serializing_if = "speech_choice_is_empty")]
    speech_tts_voice: SpeechChoice,
    auto_update_download: Option<bool>,
    auto_update_install: Option<bool>,
    selected_response_profile: Option<ResponseProfilePayload>,
    tts_enabled: Option<bool>,
    ui_text_size: Option<UiTextSizePayload>,
    ui_theme: Option<UiThemePayload>,
    assistant_instant: Option<InstantChoicePayload>,
    assistant_deep: Option<AgentChoicePayload>,
    assistant_review: Option<AgentChoicePayload>,
    assistant_deep_enabled: Option<bool>,
    assistant_review_enabled: Option<bool>,
    assistant_prefetch: Option<bool>,
    assistant_completion: Option<bool>,
}

impl From<&PersistedState> for PersistedStateWire {
    fn from(state: &PersistedState) -> Self {
        let settings = state.assistant_settings;
        Self {
            web_enabled: state.web_enabled,
            speech_network_fallback: state.speech_network_fallback,
            fast_mode: state.fast_mode,
            speech_language: state.speech_language.clone(),
            speech_tts_provider: state.speech_tts_provider.clone(),
            speech_tts_voice: state.speech_tts_voice.clone(),
            auto_update_download: state.auto_update_download,
            auto_update_install: state.auto_update_install,
            selected_response_profile: state.selected_response_profile,
            tts_enabled: state.tts_enabled,
            ui_text_size: state.ui_text_size,
            ui_theme: state.ui_theme,
            assistant_instant: settings.map(|settings| settings.instant),
            assistant_deep: settings.map(|settings| settings.deep),
            assistant_review: settings.map(|settings| settings.review),
            assistant_deep_enabled: settings.map(|settings| settings.deep_enabled),
            assistant_review_enabled: settings.map(|settings| settings.review_enabled),
            assistant_prefetch: settings.map(|settings| settings.prefetch),
            assistant_completion: settings.map(|settings| settings.completion),
        }
    }
}

fn speech_choice_is_empty(choice: &SpeechChoice) -> bool {
    choice.as_str().is_empty()
}

fn serialize_persisted_state(state: &PersistedState) -> Result<String, String> {
    toml::to_string(&PersistedStateWire::from(state))
        .map_err(|error| format!("failed to serialize state.toml: {error}"))
}

fn parse_persisted_state(contents: &str) -> Result<PersistedState, String> {
    let wire: PersistedStateWire = toml::from_str(contents)
        .map_err(|_| String::from("invalid state.toml: invalid TOML or state schema"))?;
    let assistant_settings = match (
        wire.assistant_instant,
        wire.assistant_deep,
        wire.assistant_review,
        wire.assistant_deep_enabled,
        wire.assistant_review_enabled,
        wire.assistant_prefetch,
        wire.assistant_completion,
    ) {
        (None, None, None, None, None, None, None) => None,
        (
            Some(instant),
            Some(deep),
            Some(review),
            Some(deep_enabled),
            Some(review_enabled),
            Some(prefetch),
            Some(completion),
        ) => Some(AssistantSettingsPayload {
            instant,
            deep,
            review,
            deep_enabled,
            review_enabled,
            prefetch,
            completion,
        }),
        _ => {
            return Err(String::from(
                "invalid state.toml: assistant settings must be complete",
            ));
        }
    };
    Ok(PersistedState {
        web_enabled: wire.web_enabled,
        speech_network_fallback: wire.speech_network_fallback,
        fast_mode: wire.fast_mode,
        speech_language: wire.speech_language,
        speech_tts_provider: wire.speech_tts_provider,
        speech_tts_voice: wire.speech_tts_voice,
        selected_response_profile: wire.selected_response_profile,
        tts_enabled: wire.tts_enabled,
        ui_text_size: wire.ui_text_size,
        ui_theme: wire.ui_theme,
        assistant_settings,
        auto_update_download: wire.auto_update_download,
        auto_update_install: wire.auto_update_install,
    })
}

fn load_persisted_state() -> Result<PersistedState, String> {
    persisted_store()?.load()
}

fn persisted_store() -> Result<state_store::StateStore, String> {
    Ok(state_store::StateStore::new(response_profile_state_path()?))
}

fn mutate_persisted_state<T>(
    change: impl FnOnce(&mut PersistedState) -> Result<T, String>,
) -> Result<T, String> {
    persisted_store()?.mutate(change)
}

fn lock_persisted_state_file(state_path: &Path) -> std::io::Result<File> {
    state_store::lock_path(state_path)
}

fn is_persisted_state_temp(file_name: &std::ffi::OsStr, state_path: &Path) -> bool {
    let prefix_path = state_path.with_extension("tmp-");
    let Some(prefix) = prefix_path.file_name().and_then(|name| name.to_str()) else {
        return false;
    };
    let Some(file_name) = file_name.to_str() else {
        return false;
    };
    let Some(pid) = file_name.strip_prefix(prefix) else {
        return false;
    };
    !pid.is_empty() && pid.bytes().all(|byte| byte.is_ascii_digit())
}

fn cleanup_orphan_state_temps() -> Result<(), String> {
    cleanup_orphan_state_temps_with(|| {})
}

fn cleanup_orphan_state_temps_with(before_lock: impl FnOnce()) -> Result<(), String> {
    let state_path = response_profile_state_path()?;
    let Some(parent) = state_path.parent() else {
        return Ok(());
    };
    before_lock();
    let _lock = match lock_persisted_state_file(&state_path) {
        Ok(lock) => lock,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(()),
        Err(error) => {
            return Err(format!(
                "failed to lock persisted state {}: {error}",
                state_path.display()
            ));
        }
    };
    let entries = match fs::read_dir(parent) {
        Ok(entries) => entries,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(()),
        Err(error) => {
            return Err(format!(
                "failed to inspect persisted state directory {}: {error}",
                parent.display()
            ));
        }
    };
    for entry in entries {
        let entry = entry.map_err(|error| {
            format!(
                "failed to inspect persisted state directory {}: {error}",
                parent.display()
            )
        })?;
        if is_persisted_state_temp(&entry.file_name(), &state_path) {
            fs::remove_file(entry.path()).map_err(|error| {
                format!(
                    "failed to remove orphan persisted state temporary {}: {error}",
                    entry.path().display()
                )
            })?;
        }
    }
    Ok(())
}

#[cfg(test)]
fn persist_state(state: PersistedState) -> Result<(), String> {
    mutate_persisted_state(|current| {
        *current = state;
        Ok(())
    })
}

fn atomic_replace_state_file(path: &Path, contents: &[u8]) -> std::io::Result<()> {
    state_store::atomic_bytes_replace(path, contents)
}

fn load_selected_response_profile() -> Result<Option<ResponseProfilePayload>, String> {
    Ok(load_persisted_state()?.selected_response_profile)
}

fn persist_selected_response_profile(profile: ResponseProfilePayload) -> Result<(), String> {
    mutate_persisted_state(|persisted| {
        persisted.selected_response_profile = Some(profile);
        Ok(())
    })
}

fn persist_profile_and_assistant_settings(
    profile: ResponseProfilePayload,
    settings: AssistantSettingsPayload,
) -> Result<(), String> {
    mutate_persisted_state(|persisted| {
        persisted.selected_response_profile = Some(profile);
        persisted.assistant_settings = Some(settings);
        Ok(())
    })
}

fn load_persisted_tts_enabled() -> Result<Option<bool>, String> {
    Ok(load_persisted_state()?.tts_enabled)
}

fn persist_tts_enabled(enabled: bool) -> Result<(), String> {
    mutate_persisted_state(|persisted| {
        persisted.tts_enabled = Some(enabled);
        Ok(())
    })
}

fn load_auto_update_download() -> Result<bool, String> {
    Ok(load_persisted_state()?.auto_update_download.unwrap_or(true))
}

fn load_auto_update_install() -> Result<bool, String> {
    Ok(load_persisted_state()?.auto_update_install.unwrap_or(true))
}

pub(crate) fn persist_auto_update_download(enabled: bool) -> Result<(), String> {
    mutate_persisted_state(|persisted| {
        persisted.auto_update_download = Some(enabled);
        Ok(())
    })
}

pub(crate) fn persist_auto_update_install(enabled: bool) -> Result<(), String> {
    mutate_persisted_state(|persisted| {
        persisted.auto_update_install = Some(enabled);
        Ok(())
    })
}

#[cfg(test)]
fn load_persisted_ui_text_size() -> Result<Option<UiTextSizePayload>, String> {
    Ok(load_persisted_state()?.ui_text_size)
}

fn persist_ui_text_size(text_size: UiTextSizePayload) -> Result<(), String> {
    mutate_persisted_state(|persisted| {
        persisted.ui_text_size = Some(text_size);
        Ok(())
    })
}

#[cfg(test)]
fn load_persisted_ui_theme() -> Result<Option<UiThemePayload>, String> {
    Ok(load_persisted_state()?.ui_theme)
}

fn persist_ui_theme(theme: UiThemePayload) -> Result<(), String> {
    mutate_persisted_state(|persisted| {
        persisted.ui_theme = Some(theme);
        Ok(())
    })
}

fn load_assistant_settings() -> Result<Option<AssistantSettingsPayload>, String> {
    Ok(load_persisted_state()?.assistant_settings)
}

fn persist_assistant_settings(settings: AssistantSettingsPayload) -> Result<(), String> {
    mutate_persisted_state(|persisted| {
        persisted.assistant_settings = Some(settings);
        Ok(())
    })
}

fn persist_validated_preferences(
    preferences: &voxgolem_core::ipc::ValidatedPreferences,
) -> Result<PersistedState, String> {
    mutate_persisted_state(|current| {
        let previous = current.clone();
        let mut proposed = PersistedState::from(preferences);
        proposed.auto_update_download = current.auto_update_download;
        proposed.auto_update_install = current.auto_update_install;
        *current = proposed;
        Ok(previous)
    })
}

fn restore_persisted_state(
    mut state: PersistedState,
    expected: &voxgolem_core::ipc::ValidatedPreferences,
) -> Result<(), String> {
    mutate_persisted_state(|current| {
        let mut compared = current.clone();
        compared.auto_update_download = None;
        compared.auto_update_install = None;
        if compared != PersistedState::from(expected) {
            return Err(String::from(
                "persisted preferences changed before rollback",
            ));
        }
        state.auto_update_download = current.auto_update_download;
        state.auto_update_install = current.auto_update_install;
        *current = state;
        Ok(())
    })
}

fn resolve_assistant_settings(
    config: &voxgolem_core::config::RuntimeConfig,
    capabilities: &[CapabilityPayload],
    selected_profile: ResponseProfilePayload,
) -> AssistantSettingsPayload {
    let default_agent = if capability_available(capabilities, "opencode") {
        AgentChoicePayload::OpenCodeSolHigh
    } else {
        AgentChoicePayload::CustomSolHigh
    };
    let defaults = AssistantSettingsPayload {
        instant: match &config.response_backend {
            voxgolem_core::config::ResponseBackendConfig::LlamaCpp { .. } => match selected_profile
            {
                ResponseProfilePayload::Fast => InstantChoicePayload::LocalFast,
                ResponseProfilePayload::Quality => InstantChoicePayload::LocalQuality,
            },
            voxgolem_core::config::ResponseBackendConfig::Opencode { .. } => {
                InstantChoicePayload::OpenCodeSolHigh
            }
            voxgolem_core::config::ResponseBackendConfig::Unconfigured
                if capability_available(capabilities, "custom_provider") =>
            {
                InstantChoicePayload::CustomSolHigh
            }
            voxgolem_core::config::ResponseBackendConfig::Unconfigured => {
                InstantChoicePayload::LocalFast
            }
        },
        deep: default_agent,
        review: default_agent,
        ..AssistantSettingsPayload::default()
    };
    let persisted = load_assistant_settings().unwrap_or_else(|error| {
        eprintln!("failed to read assistant settings: {error}");
        None
    });
    let mut resolved = persisted.unwrap_or(defaults);
    if !capability_available(capabilities, resolved.instant.capability_id()) {
        resolved.instant = defaults.instant;
    }
    if !capability_available(capabilities, resolved.deep.capability_id()) {
        resolved.deep = defaults.deep;
        resolved.deep_enabled = false;
    }
    if !capability_available(capabilities, resolved.review.capability_id()) {
        resolved.review = defaults.review;
        resolved.review_enabled = false;
    }
    if matches!(
        resolved.instant,
        InstantChoicePayload::LocalFast | InstantChoicePayload::LocalQuality
    ) {
        resolved.instant = match selected_profile {
            ResponseProfilePayload::Fast => InstantChoicePayload::LocalFast,
            ResponseProfilePayload::Quality => InstantChoicePayload::LocalQuality,
        };
    }
    if !capabilities.iter().any(|capability| {
        capability.id == "qwen_prediction"
            && matches!(
                capability.state,
                CapabilityStatePayload::Available | CapabilityStatePayload::Warming
            )
    }) {
        resolved.completion = false;
    }
    if persisted != Some(resolved) {
        if let Err(error) = persist_assistant_settings(resolved) {
            eprintln!("failed to persist resolved assistant settings: {error}");
        }
    }
    resolved
}

fn capability_available(capabilities: &[CapabilityPayload], id: &str) -> bool {
    capabilities.iter().any(|capability| {
        capability.id == id && capability.state == CapabilityStatePayload::Available
    })
}

async fn start_completion_runtime_for_publication(
    config: &voxgolem_core::config::CompletionConfig,
) -> Result<voxgolem_platform::completion::CompletionRuntime, String> {
    voxgolem_platform::completion::CompletionRuntime::start_with_policy(
        &config.server_path,
        &config.model_path,
        platform_inference_policy(config.inference_provider),
    )
    .await
    .map_err(|_| {
        String::from(
            "completion runtime failed to initialize; check the completion server and model configuration, then restart the app",
        )
    })
}

fn fail_startup_capability(
    lifecycle_gate: &Mutex<()>,
    startup_state: &Arc<Mutex<StartupStatePayload>>,
    capability_id: &str,
    reason: String,
) {
    let Ok(_lifecycle) = lifecycle_gate.lock() else {
        return;
    };
    if let Ok(mut guard) = startup_state.lock() {
        let capabilities = match &mut *guard {
            StartupStatePayload::WarmingModel { capabilities, .. }
            | StartupStatePayload::Ready { capabilities, .. } => capabilities,
            StartupStatePayload::Error { .. } => return,
        };
        if let Some(capability) = capabilities
            .iter_mut()
            .find(|item| item.id == capability_id)
        {
            capability.state = CapabilityStatePayload::Failed;
            capability.reason = reason;
            capability.actual_provider = None;
        }
    }
}

fn apply_opencode_startup_failure(
    capabilities: &mut [CapabilityPayload],
    mut settings: AssistantSettingsPayload,
    reason: String,
) -> AssistantSettingsPayload {
    mark_capability(
        capabilities,
        "opencode",
        CapabilityStatePayload::Failed,
        reason.clone(),
    );
    if capability_available(capabilities, "custom_provider") {
        settings.instant = match settings.instant {
            InstantChoicePayload::OpenCodeSolLow => InstantChoicePayload::CustomSolLow,
            InstantChoicePayload::OpenCodeAstraLow => InstantChoicePayload::CustomAstraLow,
            InstantChoicePayload::OpenCodeSolMedium => InstantChoicePayload::CustomSolMedium,
            InstantChoicePayload::OpenCodeAstraMedium => InstantChoicePayload::CustomAstraMedium,
            InstantChoicePayload::OpenCodeSolHigh => InstantChoicePayload::CustomSolHigh,
            InstantChoicePayload::OpenCodeAstraHigh => InstantChoicePayload::CustomAstraHigh,
            InstantChoicePayload::OpenCodeSolXhigh => InstantChoicePayload::CustomSolXhigh,
            InstantChoicePayload::OpenCodeAstraXhigh => InstantChoicePayload::CustomAstraXhigh,
            InstantChoicePayload::OpenCodeSolMax => InstantChoicePayload::CustomSolMax,
            InstantChoicePayload::OpenCodeAstraMax => InstantChoicePayload::CustomAstraMax,
            InstantChoicePayload::OpenCodeLunaNone => InstantChoicePayload::CustomLunaNone,
            InstantChoicePayload::OpenCodeLunaLow => InstantChoicePayload::CustomLuna6Low,
            InstantChoicePayload::OpenCodeLunaMedium => InstantChoicePayload::CustomLuna6Medium,
            InstantChoicePayload::OpenCodeLunaHigh => InstantChoicePayload::CustomLuna6High,
            InstantChoicePayload::OpenCodeLunaXhigh => InstantChoicePayload::CustomLuna6Xhigh,
            InstantChoicePayload::OpenCodeLunaMax => InstantChoicePayload::CustomLuna6Max,
            choice => choice,
        };
        settings.deep = match settings.deep {
            AgentChoicePayload::OpenCodeSolLow => AgentChoicePayload::CustomSolLow,
            AgentChoicePayload::OpenCodeAstraLow => AgentChoicePayload::CustomAstraLow,
            AgentChoicePayload::OpenCodeSolMedium => AgentChoicePayload::CustomSolMedium,
            AgentChoicePayload::OpenCodeAstraMedium => AgentChoicePayload::CustomAstraMedium,
            AgentChoicePayload::OpenCodeSolHigh => AgentChoicePayload::CustomSolHigh,
            AgentChoicePayload::OpenCodeAstraHigh => AgentChoicePayload::CustomAstraHigh,
            AgentChoicePayload::OpenCodeSolXhigh => AgentChoicePayload::CustomSolXhigh,
            AgentChoicePayload::OpenCodeAstraXhigh => AgentChoicePayload::CustomAstraXhigh,
            AgentChoicePayload::OpenCodeSolMax => AgentChoicePayload::CustomSolMax,
            AgentChoicePayload::OpenCodeAstraMax => AgentChoicePayload::CustomAstraMax,
            AgentChoicePayload::OpenCodeLunaLow => AgentChoicePayload::CustomLuna6Low,
            AgentChoicePayload::OpenCodeLunaMedium => AgentChoicePayload::CustomLuna6Medium,
            AgentChoicePayload::OpenCodeLunaHigh => AgentChoicePayload::CustomLuna6High,
            AgentChoicePayload::OpenCodeLunaXhigh => AgentChoicePayload::CustomLuna6Xhigh,
            AgentChoicePayload::OpenCodeLunaMax => AgentChoicePayload::CustomLuna6Max,
            choice => choice,
        };
        settings.review = match settings.review {
            AgentChoicePayload::OpenCodeSolLow => AgentChoicePayload::CustomSolLow,
            AgentChoicePayload::OpenCodeAstraLow => AgentChoicePayload::CustomAstraLow,
            AgentChoicePayload::OpenCodeSolMedium => AgentChoicePayload::CustomSolMedium,
            AgentChoicePayload::OpenCodeAstraMedium => AgentChoicePayload::CustomAstraMedium,
            AgentChoicePayload::OpenCodeSolHigh => AgentChoicePayload::CustomSolHigh,
            AgentChoicePayload::OpenCodeAstraHigh => AgentChoicePayload::CustomAstraHigh,
            AgentChoicePayload::OpenCodeSolXhigh => AgentChoicePayload::CustomSolXhigh,
            AgentChoicePayload::OpenCodeAstraXhigh => AgentChoicePayload::CustomAstraXhigh,
            AgentChoicePayload::OpenCodeSolMax => AgentChoicePayload::CustomSolMax,
            AgentChoicePayload::OpenCodeAstraMax => AgentChoicePayload::CustomAstraMax,
            AgentChoicePayload::OpenCodeLunaLow => AgentChoicePayload::CustomLuna6Low,
            AgentChoicePayload::OpenCodeLunaMedium => AgentChoicePayload::CustomLuna6Medium,
            AgentChoicePayload::OpenCodeLunaHigh => AgentChoicePayload::CustomLuna6High,
            AgentChoicePayload::OpenCodeLunaXhigh => AgentChoicePayload::CustomLuna6Xhigh,
            AgentChoicePayload::OpenCodeLunaMax => AgentChoicePayload::CustomLuna6Max,
            choice => choice,
        };
    } else {
        settings.deep_enabled = false;
        settings.review_enabled = false;
        for capability_id in ["deep", "review"] {
            mark_capability(
                capabilities,
                capability_id,
                CapabilityStatePayload::Failed,
                reason.clone(),
            );
        }
    }
    settings
}

#[cfg(test)]
fn fail_opencode_startup(app_state: &AppState, reason: String) {
    let Ok(_lifecycle) = app_state.lifecycle_gate.lock() else {
        return;
    };
    fail_opencode_startup_locked(
        app_state,
        reason,
        app_state
            .assistant_settings_generation
            .load(Ordering::SeqCst),
    );
}

// The startup publisher holds lifecycle authority, including its ticket check.
fn fail_opencode_startup_locked(
    app_state: &AppState,
    reason: String,
    initial_policy_generation: u64,
) {
    // A user preference/profile publication owns this same operation lock.
    // Never wait behind it or reconcile against its not-yet-published policy.
    let Ok(settings_operation) = Arc::clone(&app_state.settings_operation_lock).try_lock_owned()
    else {
        project_opencode_startup(app_state, CapabilityStatePayload::Failed, &reason);
        return;
    };
    // Launch configuration is immutable, but fallback changes user policy.
    // Only the unchanged initial policy may be reconciled automatically.
    if app_state
        .assistant_settings_generation
        .load(Ordering::SeqCst)
        != initial_policy_generation
    {
        project_opencode_startup(app_state, CapabilityStatePayload::Failed, &reason);
        return;
    }
    let settings = match app_state.conversation_session.lock() {
        Ok(coordinator) => AssistantSettingsPayload::from(coordinator.policy()),
        Err(_) => {
            if let Ok(mut startup) = app_state.startup_state.lock() {
                if let StartupStatePayload::WarmingModel { capabilities, .. }
                | StartupStatePayload::Ready { capabilities, .. } = &mut *startup
                {
                    mark_capability(
                        capabilities,
                        "opencode",
                        CapabilityStatePayload::Failed,
                        reason,
                    );
                }
            }
            return;
        }
    };
    let occupied = app_state.reset_in_progress.load(Ordering::SeqCst)
        || app_state
            .settings_publication_in_progress
            .load(Ordering::SeqCst)
        || app_state
            .conversation_session
            .lock()
            .map(|session| session.has_active_execution())
            .unwrap_or(true)
        || app_state
            .preparing_prompt
            .lock()
            .map(|preparing| preparing.is_some())
            .unwrap_or(true)
        || app_state.native_voice_work.has_pending()
        || ensure_response_profile_switch_runtime_is_idle(&app_state.voice_pipeline_state).is_err();
    if occupied {
        project_opencode_startup(app_state, CapabilityStatePayload::Failed, &reason);
        return;
    }
    let reconciled = match app_state.startup_state.lock() {
        Ok(mut startup) => {
            let capabilities = match &mut *startup {
                StartupStatePayload::WarmingModel { capabilities, .. }
                | StartupStatePayload::Ready { capabilities, .. } => capabilities,
                StartupStatePayload::Error { .. } => return,
            };
            apply_opencode_startup_failure(capabilities, settings, reason.clone())
        }
        Err(_) => return,
    };
    let changed = reconciled != settings
        && app_state
            .conversation_session
            .lock()
            .map(|mut coordinator| {
                app_state
                    .assistant_settings_generation
                    .load(Ordering::SeqCst)
                    == initial_policy_generation
                    && coordinator.replace_policy(reconciled.into()).is_ok()
            })
            .unwrap_or(false);
    if changed {
        app_state
            .assistant_settings_generation
            .fetch_add(1, Ordering::SeqCst);
        queue_opencode_fallback_persistence(app_state, reconciled, settings_operation);
    }
    project_opencode_startup(app_state, CapabilityStatePayload::Failed, &reason);
}

fn queue_opencode_fallback_persistence(
    app_state: &AppState,
    settings: AssistantSettingsPayload,
    settings_operation: tokio::sync::OwnedMutexGuard<()>,
) {
    let Ok(update) = begin_update_sensitive_operation(&app_state.update_installation_gate) else {
        eprintln!("OpenCode fallback persistence unavailable");
        return;
    };
    let physical = app_state.opencode_startup.physical.register();
    let task = spawn_runtime_blocking(move || {
        // No lifecycle/session lock spans filesystem I/O. Keep the existing
        // settings operation serialized and the actual I/O independently owned.
        let _physical = physical;
        let _update = update;
        let _settings_operation = settings_operation;
        if let Err(error) = persist_assistant_settings(settings) {
            eprintln!("failed to persist reconciled assistant settings: {error}");
        }
    });
    *app_state
        .opencode_startup
        .persistence
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(task);
}

fn project_opencode_readiness(
    startup: &mut StartupStatePayload,
    state: CapabilityStatePayload,
    reason: &str,
) {
    let capabilities = match startup {
        StartupStatePayload::Ready { capabilities, .. }
        | StartupStatePayload::WarmingModel { capabilities, .. } => capabilities,
        StartupStatePayload::Error { .. } => return,
    };
    mark_capability(capabilities, "opencode", state, reason.into());
    let custom_ready = capability_available(capabilities, "custom_provider");
    // These are aggregate generation capabilities, as in configured_capabilities:
    // Custom OR OpenCode. Selected-model admission checks its provider separately.
    for id in ["deep", "review"] {
        mark_capability(
            capabilities,
            id,
            if custom_ready {
                CapabilityStatePayload::Available
            } else {
                state
            },
            if custom_ready { "ready" } else { reason }.into(),
        );
    }
}

fn project_opencode_startup(app_state: &AppState, state: CapabilityStatePayload, reason: &str) {
    let Ok(mut startup) = app_state.startup_state.lock() else {
        return;
    };
    project_opencode_readiness(&mut startup, state, reason);
}

fn finish_opencode_startup(
    app_state: &AppState,
    result: Result<voxgolem_platform::opencode::OpencodeServer, String>,
    initial_policy_generation: u64,
) -> Option<voxgolem_platform::opencode::OpencodeServer> {
    finish_opencode_startup_result(app_state, result, initial_policy_generation, |server| {
        let Ok(mut slot) = app_state.opencode_server.lock() else {
            return Some(server);
        };
        if slot.is_some() {
            return Some(server);
        }
        *slot = Some(server);
        None
    })
}

fn finish_opencode_startup_result<S>(
    app_state: &AppState,
    result: Result<S, String>,
    initial_policy_generation: u64,
    publish: impl FnOnce(S) -> Option<S>,
) -> Option<S> {
    // The caller already holds lifecycle authority and has checked ticket,
    // exit and cancellation. Policy generation is relevant ONLY on failure.
    match result {
        Ok(server) => {
            if let Some(server) = publish(server) {
                return Some(server);
            }
            project_opencode_startup(app_state, CapabilityStatePayload::Available, "ready");
            None
        }
        Err(reason) => {
            fail_opencode_startup_locked(app_state, reason, initial_policy_generation);
            None
        }
    }
}

fn set_startup_capability_provider(
    lifecycle_gate: &Mutex<()>,
    startup_state: &Arc<Mutex<StartupStatePayload>>,
    capability_id: &str,
    actual_provider: &'static str,
) {
    let Ok(_lifecycle) = lifecycle_gate.lock() else {
        return;
    };
    if let Ok(mut guard) = startup_state.lock() {
        let capabilities = match &mut *guard {
            StartupStatePayload::WarmingModel { capabilities, .. }
            | StartupStatePayload::Ready { capabilities, .. } => capabilities,
            StartupStatePayload::Error { .. } => return,
        };
        if let Some(capability) = capabilities
            .iter_mut()
            .find(|capability| capability.id == capability_id)
        {
            capability.state = CapabilityStatePayload::Available;
            capability.reason = String::from("ready");
            capability.actual_provider = Some(actual_provider);
        }
    }
}

fn repair_tts_capability(
    capabilities: &mut [CapabilityPayload],
    enabled: bool,
    runtime: Option<&tts::LocalTtsRuntime>,
) {
    repair_tts_capability_from_status(capabilities, enabled, runtime.is_some());
}

fn repair_tts_capability_from_status(
    capabilities: &mut [CapabilityPayload],
    enabled: bool,
    runtime_available: bool,
) {
    if let Some(capability) = capabilities.iter_mut().find(|item| item.id == "tts") {
        capability.actual_provider = None;
        if enabled && runtime_available {
            capability.state = CapabilityStatePayload::Available;
            capability.reason = String::from("ready");
        }
    }
}

const CAPABILITY_IDS: [&str; 11] = [
    "custom_provider",
    "opencode",
    "local_fast",
    "local_quality",
    "qwen_prediction",
    "wake_word",
    "vad",
    "parakeet",
    "tts",
    "deep",
    "review",
];

fn configured_capabilities(
    config: &voxgolem_core::config::RuntimeConfig,
) -> Vec<CapabilityPayload> {
    let mut capabilities = CAPABILITY_IDS
        .into_iter()
        .map(|id| {
            let issue = config.capability_issues.iter().find(|issue| {
                issue.capability == id
                    || (issue.capability == "response_provider"
                        && matches!(
                            id,
                            "custom_provider" | "opencode" | "local_fast" | "local_quality"
                        ))
            });
            let opencode_configured =
                config
                    .opencode
                    .as_ref()
                    .is_some_and(|opencode| match opencode.runtime {
                        voxgolem_core::config::OpencodeRuntime::Native => {
                            !opencode.path.as_os_str().is_empty()
                        }
                        voxgolem_core::config::OpencodeRuntime::Wsl => cfg!(windows),
                    });
            let custom_configured = config
                .custom_openai
                .as_ref()
                .is_some_and(|custom| custom.auth_path.is_file())
                && !config
                    .capability_issues
                    .iter()
                    .any(|issue| issue.capability == "custom_provider");
            let configured = match id {
                "custom_provider" => custom_configured,
                "opencode" => opencode_configured,
                "local_fast" => config.llama_cpp.as_ref().is_some_and(|llama| {
                    llama.server_path.is_file() && llama.fast_model_path.is_file()
                }),
                "local_quality" => config.llama_cpp.as_ref().is_some_and(|llama| {
                    llama.server_path.is_file()
                        && llama
                            .quality_model_path
                            .as_ref()
                            .is_some_and(|path| path.is_file())
                }),
                "qwen_prediction" => config.completion.as_ref().is_some_and(|completion| {
                    completion.server_path.is_file() && completion.model_path.is_file()
                }),
                "wake_word" => config.wake_word_model_path.is_file(),
                "vad" => config.silero_vad_model.is_file(),
                "parakeet" => config.parakeet_model_dir.is_dir(),
                "tts" => config.local_tts.is_configured(),
                "deep" | "review" => custom_configured || opencode_configured,
                _ => false,
            };
            let state = if configured
                && matches!(id, "qwen_prediction" | "wake_word" | "vad" | "parakeet")
            {
                CapabilityStatePayload::Warming
            } else if configured {
                CapabilityStatePayload::Available
            } else if issue.is_some_and(|issue| issue.reason != "not configured") {
                CapabilityStatePayload::Unavailable
            } else {
                CapabilityStatePayload::NotConfigured
            };
            CapabilityPayload {
                id,
                state,
                reason: if configured {
                    match id {
                        "qwen_prediction" => String::from("completion model is loading"),
                        "wake_word" => String::from("wake word runtime is loading"),
                        "vad" => String::from("VAD runtime is loading"),
                        "parakeet" => String::from("Parakeet runtime is loading"),
                        _ => String::from("ready"),
                    }
                } else {
                    issue
                        .map(|issue| issue.reason.clone())
                        .unwrap_or_else(|| String::from("not configured"))
                },
                actual_provider: None,
            }
        })
        .collect::<Vec<_>>();
    chatgpt_auth::apply_capabilities(&mut capabilities);
    capabilities
}

fn derive_voice_input_readiness(
    capabilities: &[CapabilityPayload],
    wake_ready: bool,
    parakeet_ready: bool,
    vad_ready: bool,
) -> (bool, Option<String>) {
    let capability_available = |id: &str| {
        capabilities.iter().any(|capability| {
            capability.id == id && capability.state == CapabilityStatePayload::Available
        })
    };
    let voice_input_available = wake_ready
        && parakeet_ready
        && vad_ready
        && capability_available("wake_word")
        && capability_available("parakeet")
        && capability_available("vad");
    if voice_input_available {
        return (true, None);
    }

    let mut errors = Vec::new();
    let mut warming_reasons = Vec::new();
    for (id, slot_ready, unavailable_reason) in [
        ("wake_word", wake_ready, "wake word runtime is unavailable"),
        (
            "parakeet",
            parakeet_ready,
            "Parakeet runtime is unavailable",
        ),
        ("vad", vad_ready, "VAD runtime is unavailable"),
    ] {
        match capabilities.iter().find(|capability| capability.id == id) {
            Some(capability) => match capability.state {
                CapabilityStatePayload::Failed
                | CapabilityStatePayload::Unavailable
                | CapabilityStatePayload::NotConfigured => {
                    errors.push(capability.reason.clone());
                }
                CapabilityStatePayload::Warming => {
                    warming_reasons.push(capability.reason.clone());
                }
                CapabilityStatePayload::Available if !slot_ready => {
                    errors.push(String::from(unavailable_reason));
                }
                CapabilityStatePayload::Available => {}
            },
            None if !slot_ready => errors.push(String::from(unavailable_reason)),
            None => {}
        }
    }
    if !errors.is_empty() {
        (false, Some(errors.join("; ")))
    } else if !warming_reasons.is_empty() {
        (false, Some(warming_reasons.join("; ")))
    } else {
        (false, Some(String::from("voice input is not ready")))
    }
}

fn update_startup_voice_capability(
    startup_state: &Mutex<StartupStatePayload>,
    wake_slot: &WakeWordRuntimeSlot,
    parakeet_slot: &ParakeetRuntimeSlot,
    vad_slot: &VoiceActivityRuntimeSlot,
    updated: CapabilityPayload,
) {
    let wake_ready = wake_slot.lock().is_ok_and(|slot| slot.is_some());
    let parakeet_ready = parakeet_slot.lock().is_ok_and(|slot| slot.is_some());
    let vad_ready = vad_slot.lock().is_ok_and(|slot| slot.is_some());
    let Ok(mut startup) = startup_state.lock() else {
        return;
    };
    let (capabilities, voice_input_available, voice_input_error) = match &mut *startup {
        StartupStatePayload::WarmingModel {
            capabilities,
            voice_input_available,
            voice_input_error,
            ..
        }
        | StartupStatePayload::Ready {
            capabilities,
            voice_input_available,
            voice_input_error,
            ..
        } => (capabilities, voice_input_available, voice_input_error),
        StartupStatePayload::Error { .. } => return,
    };
    if let Some(capability) = capabilities.iter_mut().find(|item| item.id == updated.id) {
        *capability = updated;
    }
    let (ready, error) =
        derive_voice_input_readiness(capabilities, wake_ready, parakeet_ready, vad_ready);
    *voice_input_available = ready;
    *voice_input_error = error;
}

fn publish_initial_llama_startup_result(
    startup_state: &Mutex<StartupStatePayload>,
    wake_slot: &WakeWordRuntimeSlot,
    parakeet_slot: &ParakeetRuntimeSlot,
    vad_slot: &VoiceActivityRuntimeSlot,
    selected_response_profile: ResponseProfilePayload,
    supported_response_profiles: Vec<ResponseProfilePayload>,
    local_start_result: Result<&'static str, String>,
) {
    let wake_ready = wake_slot.lock().is_ok_and(|slot| slot.is_some());
    let parakeet_ready = parakeet_slot.lock().is_ok_and(|slot| slot.is_some());
    let vad_ready = vad_slot.lock().is_ok_and(|slot| slot.is_some());
    let Ok(mut guard) = startup_state.lock() else {
        return;
    };
    let (
        cue_asset_paths,
        initial_silence_timeout_ms,
        silence_timeout_ms,
        current_tts_enabled,
        tts_output_gain_db,
        mut latest_capabilities,
    ) = match &*guard {
        StartupStatePayload::WarmingModel {
            cue_asset_paths,
            initial_silence_timeout_ms,
            silence_timeout_ms,
            tts_enabled,
            tts_output_gain_db,
            capabilities,
            ..
        }
        | StartupStatePayload::Ready {
            cue_asset_paths,
            initial_silence_timeout_ms,
            silence_timeout_ms,
            tts_enabled,
            tts_output_gain_db,
            capabilities,
            ..
        } => (
            cue_asset_paths.clone(),
            *initial_silence_timeout_ms,
            *silence_timeout_ms,
            *tts_enabled,
            *tts_output_gain_db,
            capabilities.clone(),
        ),
        StartupStatePayload::Error { .. } => return,
    };
    let local_capability_id = if selected_response_profile == ResponseProfilePayload::Quality {
        "local_quality"
    } else {
        "local_fast"
    };
    let local_ready = local_start_result.is_ok();
    if let Some(capability) = latest_capabilities
        .iter_mut()
        .find(|item| item.id == local_capability_id)
    {
        match local_start_result {
            Ok(actual_provider) => {
                capability.state = CapabilityStatePayload::Available;
                capability.reason = String::from("ready");
                capability.actual_provider = Some(actual_provider);
            }
            Err(reason) => {
                capability.state = CapabilityStatePayload::Failed;
                capability.reason = reason;
                capability.actual_provider = None;
            }
        }
    }
    let (voice_input_available, voice_input_error) =
        derive_voice_input_readiness(&latest_capabilities, wake_ready, parakeet_ready, vad_ready);
    *guard = StartupStatePayload::Ready {
        cue_asset_paths,
        runtime_phase: RuntimePhasePayload::Sleeping,
        voice_input_available,
        voice_input_error,
        initial_silence_timeout_ms,
        silence_timeout_ms,
        selected_response_profile,
        supported_response_profiles: if local_ready {
            supported_response_profiles
        } else {
            Vec::new()
        },
        prompt_cancellation_available: true,
        tts_enabled: current_tts_enabled,
        tts_output_gain_db,
        capabilities: latest_capabilities,
    };
}

fn admit_voice_runtime_initialization(
    state: &AppState,
    id: &'static str,
    warming_reason: &'static str,
) -> Option<(PromptCleanupPermit, UpdateOperationLease)> {
    let _lifecycle = state
        .lifecycle_gate
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if state.exit_cleanup_started.load(Ordering::SeqCst) {
        return None;
    }
    match begin_update_sensitive_operation(&state.update_installation_gate) {
        Ok(update_lease) => {
            update_startup_voice_capability(
                &state.startup_state,
                &state.wake_word_runtime,
                &state.parakeet_runtime,
                &state.voice_activity_runtime,
                CapabilityPayload {
                    id,
                    state: CapabilityStatePayload::Warming,
                    reason: String::from(warming_reason),
                    actual_provider: None,
                },
            );
            Some((state.native_voice_work.register(), update_lease))
        }
        Err(reason) => {
            update_startup_voice_capability(
                &state.startup_state,
                &state.wake_word_runtime,
                &state.parakeet_runtime,
                &state.voice_activity_runtime,
                CapabilityPayload {
                    id,
                    state: CapabilityStatePayload::Unavailable,
                    reason,
                    actual_provider: None,
                },
            );
            None
        }
    }
}

fn start_voice_runtime_initialization_with<FWake, FParakeet, FVad, Spawn>(
    state: &AppState,
    wake_loader: FWake,
    parakeet_loader: FParakeet,
    vad_loader: FVad,
    mut spawn_worker: Spawn,
) where
    FWake: FnOnce(&Path, f32) -> Result<wake_word::WakeWordRuntime, String> + Send + 'static,
    FParakeet: FnOnce(&Path) -> Result<ParakeetRuntimeSlotValue, String> + Send + 'static,
    FVad: FnOnce(&Path) -> Result<VoiceActivityRuntimeSlotValue, String> + Send + 'static,
    Spawn: FnMut(Box<dyn FnOnce() + Send + 'static>),
{
    let Some(config) = state.runtime_config.as_ref() else {
        return;
    };

    if config.wake_word_model_path.is_file() {
        if let Some((physical_lease, update_lease)) =
            admit_voice_runtime_initialization(state, "wake_word", "wake word runtime is loading")
        {
            let model_path = config.wake_word_model_path.clone();
            let threshold = config.wake_word_detection_threshold;
            let lifecycle_gate = Arc::clone(&state.lifecycle_gate);
            let exit_cleanup_started = Arc::clone(&state.exit_cleanup_started);
            let startup_state = Arc::clone(&state.startup_state);
            let wake_slot = Arc::clone(&state.wake_word_runtime);
            let parakeet_slot = Arc::clone(&state.parakeet_runtime);
            let vad_slot = Arc::clone(&state.voice_activity_runtime);
            spawn_worker(Box::new(move || {
                let _physical_lease = physical_lease;
                let _update_lease = update_lease;
                if exit_cleanup_started.load(Ordering::SeqCst) {
                    return;
                }
                let result = wake_loader(&model_path, threshold);
                let _lifecycle = lifecycle_gate
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if exit_cleanup_started.load(Ordering::SeqCst) {
                    return;
                }
                match result {
                    Ok(runtime) => {
                        *wake_slot
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner) =
                            Some(Arc::new(Mutex::new(runtime)));
                        update_startup_voice_capability(
                            &startup_state,
                            &wake_slot,
                            &parakeet_slot,
                            &vad_slot,
                            CapabilityPayload {
                                id: "wake_word",
                                state: CapabilityStatePayload::Available,
                                reason: String::from("ready"),
                                actual_provider: Some("cpu"),
                            },
                        );
                    }
                    Err(_) => {
                        eprintln!("wake word runtime failed to initialize");
                        update_startup_voice_capability(
                            &startup_state,
                            &wake_slot,
                            &parakeet_slot,
                            &vad_slot,
                            CapabilityPayload {
                                id: "wake_word",
                                state: CapabilityStatePayload::Failed,
                                reason: String::from("wake word runtime failed to initialize"),
                                actual_provider: None,
                            },
                        );
                    }
                }
            }));
        }
    }

    if config.parakeet_model_dir.is_dir() {
        if let Some((physical_lease, update_lease)) =
            admit_voice_runtime_initialization(state, "parakeet", "Parakeet runtime is loading")
        {
            let model_dir = config.parakeet_model_dir.clone();
            let lifecycle_gate = Arc::clone(&state.lifecycle_gate);
            let exit_cleanup_started = Arc::clone(&state.exit_cleanup_started);
            let startup_state = Arc::clone(&state.startup_state);
            let wake_slot = Arc::clone(&state.wake_word_runtime);
            let parakeet_slot = Arc::clone(&state.parakeet_runtime);
            let vad_slot = Arc::clone(&state.voice_activity_runtime);
            spawn_worker(Box::new(move || {
                let _physical_lease = physical_lease;
                let _update_lease = update_lease;
                if exit_cleanup_started.load(Ordering::SeqCst) {
                    return;
                }
                let result = parakeet_loader(&model_dir);
                let _lifecycle = lifecycle_gate
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if exit_cleanup_started.load(Ordering::SeqCst) {
                    return;
                }
                match result {
                    Ok(runtime) => {
                        *parakeet_slot
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner) =
                            Some(Arc::new(Mutex::new(runtime)));
                        update_startup_voice_capability(
                            &startup_state,
                            &wake_slot,
                            &parakeet_slot,
                            &vad_slot,
                            CapabilityPayload {
                                id: "parakeet",
                                state: CapabilityStatePayload::Available,
                                reason: String::from("ready"),
                                actual_provider: Some("cpu"),
                            },
                        );
                    }
                    Err(_) => {
                        eprintln!("Parakeet runtime failed to initialize");
                        update_startup_voice_capability(
                            &startup_state,
                            &wake_slot,
                            &parakeet_slot,
                            &vad_slot,
                            CapabilityPayload {
                                id: "parakeet",
                                state: CapabilityStatePayload::Failed,
                                reason: String::from("Parakeet runtime failed to initialize"),
                                actual_provider: None,
                            },
                        );
                    }
                }
            }));
        }
    }

    if config.silero_vad_model.is_file() {
        if let Some((physical_lease, update_lease)) =
            admit_voice_runtime_initialization(state, "vad", "VAD runtime is loading")
        {
            let model_path = config.silero_vad_model.clone();
            let lifecycle_gate = Arc::clone(&state.lifecycle_gate);
            let exit_cleanup_started = Arc::clone(&state.exit_cleanup_started);
            let startup_state = Arc::clone(&state.startup_state);
            let wake_slot = Arc::clone(&state.wake_word_runtime);
            let parakeet_slot = Arc::clone(&state.parakeet_runtime);
            let vad_slot = Arc::clone(&state.voice_activity_runtime);
            spawn_worker(Box::new(move || {
                let _physical_lease = physical_lease;
                let _update_lease = update_lease;
                if exit_cleanup_started.load(Ordering::SeqCst) {
                    return;
                }
                let result = vad_loader(&model_path);
                let _lifecycle = lifecycle_gate
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if exit_cleanup_started.load(Ordering::SeqCst) {
                    return;
                }
                match result {
                    Ok(runtime) => {
                        *vad_slot
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner) =
                            Some(Arc::new(Mutex::new(runtime)));
                        update_startup_voice_capability(
                            &startup_state,
                            &wake_slot,
                            &parakeet_slot,
                            &vad_slot,
                            CapabilityPayload {
                                id: "vad",
                                state: CapabilityStatePayload::Available,
                                reason: String::from("ready"),
                                actual_provider: Some("cpu"),
                            },
                        );
                    }
                    Err(_) => {
                        eprintln!("VAD runtime failed to initialize");
                        update_startup_voice_capability(
                            &startup_state,
                            &wake_slot,
                            &parakeet_slot,
                            &vad_slot,
                            CapabilityPayload {
                                id: "vad",
                                state: CapabilityStatePayload::Failed,
                                reason: String::from("VAD runtime failed to initialize"),
                                actual_provider: None,
                            },
                        );
                    }
                }
            }));
        }
    }
}

fn start_voice_runtime_initialization(state: &AppState) {
    start_voice_runtime_initialization_with(
        state,
        wake_word::WakeWordRuntime::new,
        |path| {
            transcription::ParakeetRuntime::load(path)
                .map(ParakeetRuntimeSlotValue::Real)
                .map_err(|_| String::from("Parakeet runtime failed to initialize"))
        },
        |path| {
            voice_activity::VoiceActivityRuntime::load(path)
                .map(VoiceActivityRuntimeSlotValue::Real)
                .map_err(|_| String::from("VAD runtime failed to initialize"))
        },
        |job| {
            let _ = spawn_runtime_worker(job);
        },
    );
}

fn opencode_server_config(
    config: &voxgolem_core::config::OpencodeConfig,
) -> Result<voxgolem_platform::opencode::OpencodeServerConfig, String> {
    match config.runtime {
        voxgolem_core::config::OpencodeRuntime::Native => Ok(
            voxgolem_platform::opencode::OpencodeServerConfig::new(&config.path),
        ),
        voxgolem_core::config::OpencodeRuntime::Wsl => {
            #[cfg(target_os = "windows")]
            {
                let explicit =
                    (!config.path.as_os_str().is_empty()).then_some(config.path.as_path());
                let executable = voxgolem_platform::wsl::WslRunner::default()
                    .discover_opencode(explicit)
                    .map_err(|error| error.to_string())?;
                Ok(voxgolem_platform::opencode::OpencodeServerConfig::new_wsl(
                    executable,
                ))
            }
            #[cfg(not(target_os = "windows"))]
            {
                Err(String::from(
                    "WSL OpenCode runtime is only supported by the Windows application",
                ))
            }
        }
    }
}

fn failed_capabilities(reason: String) -> Vec<CapabilityPayload> {
    CAPABILITY_IDS
        .into_iter()
        .map(|id| CapabilityPayload {
            id,
            state: CapabilityStatePayload::Failed,
            reason: reason.clone(),
            actual_provider: None,
        })
        .collect()
}

fn mark_capability(
    capabilities: &mut [CapabilityPayload],
    id: &str,
    state: CapabilityStatePayload,
    reason: String,
) {
    if let Some(capability) = capabilities.iter_mut().find(|item| item.id == id) {
        capability.state = state;
        capability.reason = reason;
        capability.actual_provider = None;
    }
}

fn update_restored_profile_capabilities(
    capabilities: &mut [CapabilityPayload],
    requested: ResponseProfilePayload,
    restored: ResponseProfilePayload,
    startup_error: &str,
    actual_provider: &'static str,
) {
    eprintln!(
        "failed to initialize requested {} profile before restoration: {startup_error}",
        requested.as_str()
    );
    let requested_id = if requested == ResponseProfilePayload::Quality {
        "local_quality"
    } else {
        "local_fast"
    };
    if requested == restored {
        mark_capability(
            capabilities,
            requested_id,
            CapabilityStatePayload::Available,
            String::from("ready"),
        );
    } else {
        mark_capability(
            capabilities,
            requested_id,
            CapabilityStatePayload::Failed,
            format!(
                "failed to initialize requested {} profile",
                requested.as_str()
            ),
        );
    }

    let restored_id = if restored == ResponseProfilePayload::Quality {
        "local_quality"
    } else {
        "local_fast"
    };
    if let Some(capability) = capabilities.iter_mut().find(|item| item.id == restored_id) {
        capability.state = CapabilityStatePayload::Available;
        capability.reason = String::from("ready");
        capability.actual_provider = Some(actual_provider);
    }
}

fn startup_state_after_profile_restore_failure(
    startup_snapshot: &StartupSnapshot,
    requested: ResponseProfilePayload,
    restored: ResponseProfilePayload,
    startup_error: &str,
    restore_error: &str,
) -> StartupStatePayload {
    eprintln!(
        "failed to initialize requested {} profile: {startup_error}; failed to restore {} profile: {restore_error}",
        requested.as_str(),
        restored.as_str()
    );
    let mut snapshot = startup_snapshot.clone();
    let requested_id = if requested == ResponseProfilePayload::Quality {
        "local_quality"
    } else {
        "local_fast"
    };
    mark_capability(
        &mut snapshot.capabilities,
        requested_id,
        CapabilityStatePayload::Failed,
        if requested == restored {
            format!(
                "failed to initialize requested {} profile; retry failed",
                requested.as_str()
            )
        } else {
            format!(
                "failed to initialize requested {} profile",
                requested.as_str()
            )
        },
    );
    if requested != restored {
        let restored_id = if restored == ResponseProfilePayload::Quality {
            "local_quality"
        } else {
            "local_fast"
        };
        mark_capability(
            &mut snapshot.capabilities,
            restored_id,
            CapabilityStatePayload::Failed,
            format!("failed to restore previous {} profile", restored.as_str()),
        );
    }
    startup_ready_state_from_snapshot(&snapshot, restored)
}

fn startup_state_after_preparation_restore_failure(
    startup_snapshot: &StartupSnapshot,
    restored: ResponseProfilePayload,
    preparation_error: &str,
    restore_error: &str,
) -> StartupStatePayload {
    eprintln!(
        "failed to prepare requested preferences: {preparation_error}; failed to restore {} profile: {restore_error}",
        restored.as_str()
    );
    let mut snapshot = startup_snapshot.clone();
    let restored_id = if restored == ResponseProfilePayload::Quality {
        "local_quality"
    } else {
        "local_fast"
    };
    mark_capability(
        &mut snapshot.capabilities,
        restored_id,
        CapabilityStatePayload::Failed,
        format!("failed to restore previous {} profile", restored.as_str()),
    );
    startup_ready_state_from_snapshot(&snapshot, restored)
}

fn new_partial_transcription_scheduler(
) -> Arc<Mutex<partial_transcription::PartialTranscriptionScheduler>> {
    Arc::new(Mutex::new(
        partial_transcription::PartialTranscriptionScheduler::new(
            partial_transcription::PartialTranscriptionConfig {
                minimum_samples: PARTIAL_TRANSCRIPTION_MINIMUM_SAMPLES,
                throttle: PARTIAL_TRANSCRIPTION_THROTTLE,
                maximum_copied_samples: PARTIAL_TRANSCRIPTION_MAXIMUM_SAMPLES,
            },
        ),
    ))
}

fn platform_inference_policy(
    policy: voxgolem_core::config::InferencePolicy,
) -> voxgolem_platform::inference::InferencePolicy {
    match policy {
        voxgolem_core::config::InferencePolicy::Auto => {
            voxgolem_platform::inference::InferencePolicy::Auto
        }
        voxgolem_core::config::InferencePolicy::Cuda => {
            voxgolem_platform::inference::InferencePolicy::Cuda
        }
        voxgolem_core::config::InferencePolicy::Cpu => {
            voxgolem_platform::inference::InferencePolicy::Cpu
        }
    }
}

fn actual_inference_provider_name(
    provider: voxgolem_platform::inference::ActualInferenceProvider,
) -> &'static str {
    match provider {
        voxgolem_platform::inference::ActualInferenceProvider::Cuda => "cuda",
        voxgolem_platform::inference::ActualInferenceProvider::Cpu => "cpu",
        voxgolem_platform::inference::ActualInferenceProvider::AttachedUnknown => {
            "attached_unknown"
        }
        voxgolem_platform::inference::ActualInferenceProvider::RequestedCuda => "requested_cuda",
    }
}

fn telemetry_inference_provider(
    provider: voxgolem_platform::inference::ActualInferenceProvider,
) -> telemetry::InferenceProvider {
    match provider {
        voxgolem_platform::inference::ActualInferenceProvider::Cuda => {
            telemetry::InferenceProvider::Cuda
        }
        voxgolem_platform::inference::ActualInferenceProvider::Cpu => {
            telemetry::InferenceProvider::Cpu
        }
        voxgolem_platform::inference::ActualInferenceProvider::AttachedUnknown => {
            telemetry::InferenceProvider::AttachedUnknown
        }
        voxgolem_platform::inference::ActualInferenceProvider::RequestedCuda => {
            telemetry::InferenceProvider::AttachedUnknown
        }
    }
}

fn new_telemetry_sink(
    config: voxgolem_core::config::TelemetryConfig,
    runtime_enabled: bool,
) -> Arc<diagnostics::Diagnostics> {
    #[cfg(not(test))]
    let state_dir = voxgolem_core::config::default_state_dir().ok();
    #[cfg(test)]
    let state_dir = Some(test_storage::state_directory());
    diagnostics::Diagnostics::new(
        state_dir.map(|path| path.join("diagnostics")),
        diagnostics::Config {
            model_enabled: config.enabled,
            runtime_enabled,
            max_bytes: config.max_bytes as u64,
            backup_count: usize::from(config.backup_count),
        },
    )
}

fn default_telemetry_sink() -> Arc<diagnostics::Diagnostics> {
    new_telemetry_sink(
        voxgolem_core::config::TelemetryConfig {
            enabled: true,
            max_bytes: DEFAULT_TELEMETRY_MAX_BYTES,
            backup_count: DEFAULT_TELEMETRY_BACKUP_COUNT,
        },
        false,
    )
}

fn append_telemetry(sink: &diagnostics::Diagnostics, metadata: telemetry::TelemetryMetadata) {
    sink.record(diagnostics::Record::Model(metadata));
}

fn log_tts_runtime_event(sink: &diagnostics::Diagnostics, event: diagnostics::TtsEvent) {
    sink.record(diagnostics::Record::Tts(event));
}

fn initialize_app_state(init: AppStateInit) -> AppState {
    let persisted = load_persisted_state().unwrap_or_else(|error| {
        eprintln!("failed to read network preferences: {error}");
        PersistedState::default()
    });
    let network_preferences = resolve_network_preferences(
        init.runtime_config
            .as_ref()
            .is_none_or(|config| config.web_enabled),
        &persisted,
    );
    if init
        .runtime_config
        .as_ref()
        .is_some_and(|config| config.opencode.is_some())
    {
        let mut startup = init
            .startup_state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        project_opencode_readiness(
            &mut startup,
            CapabilityStatePayload::Warming,
            "OpenCode startup is pending",
        );
    }
    let conversation = DesktopConversationRuntime::new(init.lifecycle_gate, init.assistant_policy);
    if let Some(config) = init
        .runtime_config
        .as_ref()
        .filter(|config| !config.file_tools.grants.is_empty())
    {
        let files = conversation.search.files.clone();
        let config = config.file_tools.clone();
        tauri::async_runtime::spawn_blocking(move || files.bind_roots(&config));
    }
    AppState {
        conversation,
        network_preferences: Arc::new(Mutex::new(network_preferences)),
        startup_state: init.startup_state,
        runtime_config: init.runtime_config,
        microphone_capture: init.microphone_capture,
        native_voice: Arc::new(desktop_voice::DesktopVoiceRuntime::new()),
        native_observation: Mutex::new(desktop_observation::DesktopObservation::new()),
        native_reply: Arc::new(Mutex::new(
            reply_speech::ReplySpeech::short_opening_clauses(),
        )),
        native_speech_delivery: Arc::new(Mutex::new(
            voxgolem_core::speech_delivery::SpeechDelivery::new(1),
        )),
        native_speech_notify: Arc::new(Condvar::new()),
        native_speech_running: AtomicBool::new(false),
        native_reply_execution: Mutex::new(None),
        native_speech_worker: Arc::new(tokio::sync::Semaphore::new(1)),
        native_voice_work: Arc::new(PromptCleanupTracker::default()),
        native_final_asr: Arc::new(tokio::sync::Semaphore::new(1)),
        voice_input_reset_pending: AtomicBool::new(true),
        voice_auto_stop: AtomicBool::new(true),
        voice_autostart_available: AtomicBool::new(true),
        voice_effects: Mutex::new(desktop_voice_adapter::VoiceEffects::new()),
        native_voice_cue: Mutex::new(None),
        native_cue_preparing: AtomicBool::new(false),
        voice_clock_origin: Instant::now(),
        completion_update_guard: Arc::new(Mutex::new(None)),
        update_installation_gate: Arc::new(UpdateActivity::default()),
        tts_playback: Arc::new(Mutex::new(TtsPlaybackState::default())),
        voice_cue_cache: Arc::new(voice_cues::CueCache::default()),
        cue_playback_workers: Arc::new(tokio::sync::Semaphore::new(2)),
        wake_clip_writers: Arc::new(tokio::sync::Semaphore::new(
            WAKE_CLIP_WRITER_PERMITS as usize,
        )),
        tts_audio_playback: Arc::new(voxgolem_audio::playback::AudioPlaybackService::new()),
        shutdown_lock: tokio::sync::Mutex::new(()),
        shutdown_complete: AtomicBool::new(false),
        selected_response_profile: init.selected_response_profile,
        ui_preferences: Arc::new(Mutex::new(resolved_ui_preferences(&persisted))),
        settings_operation_lock: Arc::new(tokio::sync::Mutex::new(())),
        ui_preferences_operation_lock: Mutex::new(()),
        supported_response_profiles: init.supported_response_profiles,
        response_profile_switch_generation: init.response_profile_switch_generation,
        response_backend_operation_lock: Mutex::new(()),
        voice_pipeline_config: init.voice_pipeline_config,
        voice_pipeline_state: Arc::new(Mutex::new(init.voice_pipeline_state)),
        wake_word_runtime: init.wake_word_runtime,
        voice_activity_runtime: init.voice_activity_runtime,
        parakeet_runtime: init.parakeet_runtime,
        partial_transcription: new_partial_transcription_scheduler(),
        partial_voice_session: AtomicU64::new(0),
        native_partial_authority: Mutex::new(None),
        completion_runtime: Mutex::new(None),
        completion_request: Arc::new(Mutex::new(None)),
        completion_context: Arc::new(Mutex::new(None)),
        completion_generation: AtomicU64::new(0),
        completion_lifecycle_lock: Arc::new(Mutex::new(())),
        telemetry_sink: init.telemetry_sink,
        prefetch_cleanup: Arc::new(PromptCleanupTracker::default()),
        tts_operation_lock: tokio::sync::Mutex::new(()),
        tts_startup_generation: Arc::new(AtomicU64::new(0)),
        local_tts_runtime: Arc::new(Mutex::new(init.local_tts_runtime.map(Arc::new))),
        llama_cpp_runtime: init.llama_cpp_runtime,
        llama_cpp_system_prompt: init.llama_cpp_system_prompt,
        opencode_server: Arc::new(Mutex::new(None)),
        opencode_startup: Arc::new(OpencodeStartup::default()),
        prefetch_generation: Arc::new(AtomicU64::new(0)),
        prefetch_cache: Arc::new(Mutex::new(None)),
        prefetch_task: Arc::new(Mutex::new(None)),
        llama_startups: init.llama_startups,
        exit_cleanup_started: init.exit_cleanup_started,
    }
}

fn build_app_state<R: tauri::Runtime>(_app: &tauri::AppHandle<R>) -> AppState {
    let fallback_voice_pipeline_config = default_voice_pipeline_config();
    let cue_asset_paths = embedded_cue_asset_paths();
    if let Err(error) = cleanup_orphan_state_temps() {
        eprintln!("failed to clean persisted state temporaries: {error}");
    }

    #[cfg(test)]
    let config_path = Some(test_storage::configuration_path());
    #[cfg(not(test))]
    let config_path: Option<PathBuf> = None;
    match voxgolem_core::config::load_runtime_config(config_path.as_deref()) {
        Ok(config) => {
            let telemetry_sink = new_telemetry_sink(config.telemetry, config.logging.enabled);
            let mut capabilities = configured_capabilities(&config);
            let voice_pipeline_config = configured_voice_pipeline(&config);
            let supported_response_profiles = supported_response_profiles(&config.response_backend);
            let selected_response_profile = Arc::new(Mutex::new(
                resolve_selected_response_profile(&supported_response_profiles),
            ));
            let selected_profile_at_startup = selected_response_profile
                .lock()
                .map(|guard| *guard)
                .unwrap_or_else(|_| default_response_profile());
            let assistant_settings =
                resolve_assistant_settings(&config, &capabilities, selected_profile_at_startup);
            let lifecycle_gate = Arc::new(Mutex::new(()));
            let exit_cleanup_started = Arc::new(AtomicBool::new(false));
            let response_profile_switch_generation = Arc::new(AtomicU64::new(0));
            let llama_startups = Arc::new(Mutex::new(Vec::new()));
            let wake_word_runtime: WakeWordRuntimeSlot = Arc::new(Mutex::new(None));
            let voice_activity_runtime: VoiceActivityRuntimeSlot = Arc::new(Mutex::new(None));
            let parakeet_runtime: ParakeetRuntimeSlot = Arc::new(Mutex::new(None));
            let effective_tts_enabled = resolve_effective_tts_enabled(
                config.local_tts.enabled,
                config.local_tts.is_configured(),
            );
            // TTS is optional and native provider construction can be slow or stuck. It is
            // warmed after the shell state exists so it cannot delay unrelated startup.
            let local_tts_runtime = None;
            let tts_enabled = local_tts_runtime.is_some();
            repair_tts_capability(&mut capabilities, tts_enabled, local_tts_runtime.as_ref());
            if effective_tts_enabled && local_tts_runtime.is_none() {
                mark_capability(
                    &mut capabilities,
                    "tts",
                    CapabilityStatePayload::Warming,
                    String::from("TTS runtime is warming up"),
                );
            }
            let tts_output_gain_db = config.local_tts.output_gain_db;
            let (voice_input_available, voice_input_error) =
                derive_voice_input_readiness(&capabilities, false, false, false);
            let llama_cpp_system_prompt = match &config.response_backend {
                voxgolem_core::config::ResponseBackendConfig::LlamaCpp { .. } => {
                    match load_llama_cpp_system_prompt() {
                        Ok(prompt) => Some(prompt),
                        Err(error) => {
                            return build_startup_error_app_state(
                                voice_pipeline_config,
                                format!("failed to load SOUL.md: {error}"),
                            );
                        }
                    }
                }
                voxgolem_core::config::ResponseBackendConfig::Opencode { .. } => None,
                voxgolem_core::config::ResponseBackendConfig::Unconfigured => None,
            };
            let startup_state = Arc::new(Mutex::new(match &config.response_backend {
                voxgolem_core::config::ResponseBackendConfig::LlamaCpp { .. } => {
                    let mut warming_capabilities = capabilities.clone();
                    mark_capability(
                        &mut warming_capabilities,
                        if selected_profile_at_startup == ResponseProfilePayload::Quality {
                            "local_quality"
                        } else {
                            "local_fast"
                        },
                        CapabilityStatePayload::Warming,
                        String::from("local model is loading"),
                    );
                    StartupStatePayload::WarmingModel {
                        cue_asset_paths: cue_asset_paths.clone(),
                        runtime_phase: RuntimePhasePayload::Initializing,
                        voice_input_available,
                        voice_input_error: voice_input_error.clone(),
                        initial_silence_timeout_ms: config.initial_silence_timeout_ms,
                        silence_timeout_ms: config.silence_timeout_ms,
                        message: String::from("Loading local Gemma model..."),
                        selected_response_profile: selected_profile_at_startup,
                        supported_response_profiles: supported_response_profiles.clone(),
                        prompt_cancellation_available: false,
                        tts_enabled,
                        tts_output_gain_db,
                        capabilities: warming_capabilities,
                    }
                }
                voxgolem_core::config::ResponseBackendConfig::Opencode { .. } => {
                    StartupStatePayload::Ready {
                        cue_asset_paths: cue_asset_paths.clone(),
                        runtime_phase: RuntimePhasePayload::Sleeping,
                        voice_input_available,
                        voice_input_error: voice_input_error.clone(),
                        initial_silence_timeout_ms: config.initial_silence_timeout_ms,
                        silence_timeout_ms: config.silence_timeout_ms,
                        selected_response_profile: selected_profile_at_startup,
                        supported_response_profiles: supported_response_profiles.clone(),
                        prompt_cancellation_available: true,
                        tts_enabled,
                        tts_output_gain_db,
                        capabilities: capabilities.clone(),
                    }
                }
                voxgolem_core::config::ResponseBackendConfig::Unconfigured => {
                    StartupStatePayload::Ready {
                        cue_asset_paths: cue_asset_paths.clone(),
                        runtime_phase: RuntimePhasePayload::Sleeping,
                        voice_input_available,
                        voice_input_error: voice_input_error.clone(),
                        initial_silence_timeout_ms: config.initial_silence_timeout_ms,
                        silence_timeout_ms: config.silence_timeout_ms,
                        selected_response_profile: selected_profile_at_startup,
                        supported_response_profiles: Vec::new(),
                        prompt_cancellation_available: true,
                        tts_enabled,
                        tts_output_gain_db,
                        capabilities: capabilities.clone(),
                    }
                }
            }));
            let llama_cpp_runtime = Arc::new(Mutex::new(None));
            if capabilities.iter().any(|capability| {
                capability.id == "local_fast"
                    && capability.state == CapabilityStatePayload::Available
            }) {
                if let voxgolem_core::config::ResponseBackendConfig::LlamaCpp {
                    server_path,
                    host,
                    port,
                    fast_model_path,
                    quality_model_path,
                } = &config.response_backend
                {
                    let startup_state = Arc::clone(&startup_state);
                    let lifecycle_gate = Arc::clone(&lifecycle_gate);
                    let llama_cpp_runtime = Arc::clone(&llama_cpp_runtime);
                    let wake_slot = Arc::clone(&wake_word_runtime);
                    let parakeet_slot = Arc::clone(&parakeet_runtime);
                    let vad_slot = Arc::clone(&voice_activity_runtime);
                    let response_profile_switch_generation =
                        Arc::clone(&response_profile_switch_generation);
                    let startup_generation =
                        response_profile_switch_generation.load(Ordering::SeqCst);
                    let startup_exit_cleanup = Arc::clone(&exit_cleanup_started);
                    let selected_response_profile = selected_profile_at_startup;
                    let supported_response_profiles = supported_response_profiles.clone();
                    let inference_policy = config
                        .llama_cpp
                        .as_ref()
                        .map(|llama| platform_inference_policy(llama.inference_provider))
                        .unwrap_or(voxgolem_platform::inference::InferencePolicy::Auto);
                    let model_path = match model_path_for_profile(
                        selected_response_profile,
                        fast_model_path,
                        quality_model_path.as_ref(),
                    ) {
                        Ok(path) => path.to_path_buf(),
                        Err(_) => fast_model_path.clone(),
                    };
                    let server_spec = voxgolem_platform::llama_cpp::LlamaCppServerSpec::new(
                        server_path.clone(),
                        model_path,
                        host.clone(),
                        *port,
                        LLAMA_CPP_MODEL_ALIAS,
                    );

                    let (startup_cancellation, startup_worker) =
                        voxgolem_platform::llama_cpp::LlamaCppRuntime::start_with_policy_cancellable(
                            server_spec, inference_policy);
                    let startup_coordinator = spawn_runtime_worker(move || {
                        let start_result = startup_worker.join().unwrap_or_else(|_| Err(voxgolem_platform::llama_cpp::LlamaCppRuntimeError::StartupCancelled));
                        if !runtime_startup_is_current(
                            &startup_exit_cleanup,
                            &response_profile_switch_generation,
                            startup_generation,
                        ) {
                            shutdown_llama_start_result(start_result);
                            return;
                        }

                        let local_start_result = match start_result {
                            Ok(runtime) => {
                                let actual_provider =
                                    actual_inference_provider_name(runtime.actual_provider());
                                if !store_llama_runtime_if_current(
                                    runtime,
                                    &llama_cpp_runtime,
                                    &response_profile_switch_generation,
                                    startup_generation,
                                ) {
                                    return;
                                }
                                Ok(actual_provider)
                            }
                            Err(error) => Err(format!(
                                "failed to initialize local llama.cpp runtime: {error}"
                            )),
                        };

                        let Ok(_lifecycle) = lifecycle_gate.lock() else {
                            return;
                        };
                        if !runtime_startup_is_current(
                            &startup_exit_cleanup,
                            &response_profile_switch_generation,
                            startup_generation,
                        ) {
                            return;
                        }
                        publish_initial_llama_startup_result(
                            &startup_state,
                            &wake_slot,
                            &parakeet_slot,
                            &vad_slot,
                            selected_response_profile,
                            supported_response_profiles,
                            local_start_result,
                        );
                    });
                    register_llama_startup(
                        &llama_startups,
                        &exit_cleanup_started,
                        startup_cancellation,
                        startup_coordinator,
                    );
                }
            }
            let voice_pipeline_state = apply_voice_pipeline_event_or_panic(
                voxgolem_core::voice_pipeline::VoicePipelineState::new(voice_pipeline_config)
                    .expect("voice pipeline should initialize with valid constants"),
                voice_pipeline_config,
                voxgolem_core::voice_pipeline::VoicePipelineEvent::StartupValidated,
                "startup validation should initialize the session to sleeping",
            );

            initialize_app_state(AppStateInit {
                startup_state,
                runtime_config: Some(config),
                selected_response_profile,
                supported_response_profiles,
                response_profile_switch_generation,
                voice_pipeline_config,
                voice_pipeline_state,
                wake_word_runtime,
                voice_activity_runtime,
                microphone_capture: create_microphone_capture(),
                parakeet_runtime,
                lifecycle_gate,
                telemetry_sink,
                assistant_policy: assistant_settings.into(),
                local_tts_runtime,
                llama_cpp_runtime,
                llama_cpp_system_prompt,
                llama_startups,
                exit_cleanup_started,
            })
        }
        Err(error) => build_nonfatal_config_error_app_state(
            fallback_voice_pipeline_config,
            cue_asset_paths,
            error.to_string(),
        ),
    }
}

fn initialize_local_tts_runtime(
    config: &voxgolem_core::config::LocalTtsConfig,
    enabled: bool,
    diagnostics: &diagnostics::Diagnostics,
) -> Result<Option<tts::LocalTtsRuntime>, String> {
    if !enabled {
        log_tts_runtime_event(diagnostics, diagnostics::TtsEvent::InitializationSkipped);
        return Ok(None);
    }

    log_tts_runtime_event(diagnostics, diagnostics::TtsEvent::InitializationStarted);
    let spec = tts::LocalTtsRuntimeSpec {
        options: voxgolem_platform::neural_tts::NeuralTtsOptions {
            endpoint: config.endpoint.clone(),
            start_command: config.start_command.clone(),
        },
        voice: config.voice.clone(),
        max_duration_s: config.max_duration_s,
    };

    match tts::LocalTtsRuntime::new(spec) {
        Ok(runtime) => {
            log_tts_runtime_event(diagnostics, diagnostics::TtsEvent::Ready);
            Ok(Some(runtime))
        }
        Err(error) => {
            let message = format!("failed to initialize local tts runtime: {error}");
            log_tts_runtime_event(diagnostics, diagnostics::TtsEvent::InitializationFailed);
            Err(message)
        }
    }
}

fn embedded_cue_asset_paths() -> CueAssetPathsPayload {
    CueAssetPathsPayload {
        start_listening: String::from("native:start"),
        stop_listening: String::from("native:stop"),
    }
}

fn build_startup_error_app_state(
    voice_pipeline_config: voxgolem_core::voice_pipeline::VoicePipelineConfig,
    message: String,
) -> AppState {
    let voice_pipeline_state = apply_voice_pipeline_event_or_panic(
        voxgolem_core::voice_pipeline::VoicePipelineState::new(voice_pipeline_config)
            .expect("voice pipeline should initialize with valid constants"),
        voice_pipeline_config,
        voxgolem_core::voice_pipeline::VoicePipelineEvent::StartupFailed {
            message: message.clone(),
        },
        "startup failure should initialize the session to error",
    );

    initialize_app_state(AppStateInit {
        startup_state: Arc::new(Mutex::new(StartupStatePayload::Error { message })),
        runtime_config: None,
        selected_response_profile: Arc::new(Mutex::new(default_response_profile())),
        supported_response_profiles: vec![default_response_profile()],
        response_profile_switch_generation: Arc::new(AtomicU64::new(0)),
        voice_pipeline_config,
        voice_pipeline_state,
        wake_word_runtime: Arc::new(Mutex::new(None)),
        voice_activity_runtime: Arc::new(Mutex::new(None)),
        microphone_capture: create_microphone_capture(),
        parakeet_runtime: Arc::new(Mutex::new(None)),
        lifecycle_gate: Arc::new(Mutex::new(())),
        telemetry_sink: default_telemetry_sink(),
        assistant_policy: AssistantSettingsPayload::default().into(),
        local_tts_runtime: None,
        llama_cpp_runtime: Arc::new(Mutex::new(None)),
        llama_cpp_system_prompt: None,
        llama_startups: Arc::new(Mutex::new(Vec::new())),
        exit_cleanup_started: Arc::new(AtomicBool::new(false)),
    })
}

fn build_nonfatal_config_error_app_state(
    voice_pipeline_config: voxgolem_core::voice_pipeline::VoicePipelineConfig,
    cue_asset_paths: CueAssetPathsPayload,
    message: String,
) -> AppState {
    let voice_pipeline_state = apply_voice_pipeline_event_or_panic(
        voxgolem_core::voice_pipeline::VoicePipelineState::new(voice_pipeline_config)
            .expect("voice pipeline should initialize with valid constants"),
        voice_pipeline_config,
        voxgolem_core::voice_pipeline::VoicePipelineEvent::StartupValidated,
        "nonfatal config failure should leave the shell usable",
    );
    initialize_app_state(AppStateInit {
        startup_state: Arc::new(Mutex::new(StartupStatePayload::Ready {
            cue_asset_paths,
            runtime_phase: RuntimePhasePayload::Sleeping,
            voice_input_available: false,
            voice_input_error: Some(message.clone()),
            initial_silence_timeout_ms: DEFAULT_INITIAL_SILENCE_TIMEOUT_MS,
            silence_timeout_ms: DEFAULT_SILENCE_TIMEOUT_MS,
            selected_response_profile: default_response_profile(),
            supported_response_profiles: Vec::new(),
            prompt_cancellation_available: false,
            tts_enabled: false,
            tts_output_gain_db: 3.0,
            capabilities: failed_capabilities(message),
        })),
        runtime_config: None,
        selected_response_profile: Arc::new(Mutex::new(default_response_profile())),
        supported_response_profiles: Vec::new(),
        response_profile_switch_generation: Arc::new(AtomicU64::new(0)),
        voice_pipeline_config,
        voice_pipeline_state,
        wake_word_runtime: Arc::new(Mutex::new(None)),
        voice_activity_runtime: Arc::new(Mutex::new(None)),
        microphone_capture: create_microphone_capture(),
        parakeet_runtime: Arc::new(Mutex::new(None)),
        lifecycle_gate: Arc::new(Mutex::new(())),
        telemetry_sink: default_telemetry_sink(),
        assistant_policy: AssistantSettingsPayload::default().into(),
        local_tts_runtime: None,
        llama_cpp_runtime: Arc::new(Mutex::new(None)),
        llama_cpp_system_prompt: None,
        llama_startups: Arc::new(Mutex::new(Vec::new())),
        exit_cleanup_started: Arc::new(AtomicBool::new(false)),
    })
}

fn load_llama_cpp_system_prompt() -> Result<String, String> {
    let soul_path = application_config_path()
        .map_err(|_| String::from("could not resolve the application configuration directory"))?
        .with_file_name(WINDOWS_SOUL_FILE_NAME);
    let contents = fs::read_to_string(&soul_path).map_err(|_| {
        String::from("could not read SOUL.md; create a readable UTF-8 SOUL.md beside config.toml")
    })?;
    let trimmed = contents.trim();

    if trimmed.is_empty() {
        return Err(String::from(
            "SOUL.md is empty; add a system prompt beside config.toml",
        ));
    }

    Ok(format!(
        "{trimmed}\n\nNo tools or web lookup are available on this local model route. Answer from the conversation and existing knowledge; explain when current information cannot be verified. Never claim a lookup or invent retrieved evidence."
    ))
}

fn current_runtime_phase(
    voice_pipeline_state: &Mutex<voxgolem_core::voice_pipeline::VoicePipelineState>,
) -> Result<RuntimePhasePayload, String> {
    let guard = voice_pipeline_state
        .lock()
        .map_err(|_| String::from("voice pipeline lock is poisoned"))?;

    Ok(to_runtime_phase_payload(guard.session().runtime().phase()))
}

fn ensure_response_profile_switch_runtime_is_idle(
    voice_pipeline_state: &Mutex<voxgolem_core::voice_pipeline::VoicePipelineState>,
) -> Result<(), String> {
    let runtime_phase = current_runtime_phase(voice_pipeline_state)?;

    if runtime_phase != RuntimePhasePayload::Sleeping {
        return Err(format!(
            "response profile switch is only allowed while runtime is sleeping; current phase is {}",
            runtime_phase.as_str()
        ));
    }

    Ok(())
}

fn update_installation_busy_reason(
    startup_ready: bool,
    runtime_phase: RuntimePhasePayload,
    active_prompt: bool,
    response_operation_busy: bool,
    tts_operation_busy: bool,
) -> Option<&'static str> {
    if !startup_ready
        || runtime_phase != RuntimePhasePayload::Sleeping
        || active_prompt
        || response_operation_busy
        || tts_operation_busy
    {
        Some("Update installation requires VoxGolem to be idle.")
    } else {
        None
    }
}

fn begin_update_sensitive_operation(
    gate: &Arc<UpdateActivity>,
) -> Result<UpdateOperationLease, String> {
    gate.operation()
}

fn begin_native_microphone_operation(
    gate: &Arc<UpdateActivity>,
) -> Result<UpdateOperationLease, String> {
    begin_update_sensitive_operation(gate)
}

pub(crate) fn begin_update_installation(
    app_state: &AppState,
) -> Result<tokio::sync::OwnedRwLockWriteGuard<()>, String> {
    app_state.update_installation_gate.installation()
}

pub(crate) fn ensure_update_installation_is_idle(app_state: &AppState) -> Result<(), String> {
    let _lifecycle = app_state
        .lifecycle_gate
        .lock()
        .map_err(|_| String::from("lifecycle gate is poisoned"))?;
    if app_state.exit_cleanup_started.load(Ordering::Acquire)
        || app_state.reset_in_progress.load(Ordering::Acquire)
        || app_state
            .settings_publication_in_progress
            .load(Ordering::Acquire)
        || app_state.prompt_cleanup.has_pending()
        || app_state.prefetch_cleanup.has_pending()
        || app_state.native_voice_work.has_pending()
        || app_state.opencode_startup.physical.has_pending()
        || tts::physical_work_pending()
        || app_state.native_speech_running.load(Ordering::Acquire)
        || (app_state.native_voice.current_capture_id().is_none()
            && app_state.native_voice.pending_workers() != 0)
        || app_state
            .conversation_session
            .lock()
            .map_err(|_| String::from("conversation session lock is poisoned"))?
            .has_active_execution()
    {
        return Err(String::from(
            "Update installation requires VoxGolem to be idle.",
        ));
    }
    let startup_ready = app_state
        .startup_state
        .lock()
        .map_err(|_| String::from("startup state lock is poisoned"))
        .map(|state| matches!(*state, StartupStatePayload::Ready { .. }))?;
    let runtime_phase = current_runtime_phase(&app_state.voice_pipeline_state)?;
    let active_prompt = app_state
        .active_prompt
        .lock()
        .map_err(|_| String::from("active prompt lock is poisoned"))?
        .is_some();
    let response_operation_busy = app_state
        .response_backend_operation_lock
        .try_lock()
        .is_err();
    let tts_playback_busy = app_state
        .tts_playback
        .lock()
        .map_err(|_| String::from("TTS playback state lock is poisoned"))?
        .current_id
        .is_some();
    let tts_operation_busy = app_state.tts_operation_lock.try_lock().is_err() || tts_playback_busy;

    update_installation_busy_reason(
        startup_ready,
        runtime_phase,
        active_prompt,
        response_operation_busy,
        tts_operation_busy,
    )
    .map_or(Ok(()), |reason| Err(String::from(reason)))
}

fn ensure_startup_ready_for_prompt(
    startup_state: &Arc<Mutex<StartupStatePayload>>,
) -> Result<(), String> {
    let startup_state = startup_state
        .lock()
        .map_err(|_| String::from("startup state lock should not be poisoned"))?;

    match &*startup_state {
        StartupStatePayload::Ready { .. } => Ok(()),
        StartupStatePayload::WarmingModel { .. } => {
            Err(String::from("local Gemma model is still warming up"))
        }
        StartupStatePayload::Error { message } => Err(format!("startup error: {message}")),
    }
}

fn ensure_voice_input_ready(state: &AppState) -> Result<(), String> {
    ensure_startup_ready_for_prompt(&state.startup_state)?;
    let (voice_input_available, voice_input_error) = {
        let startup = state
            .startup_state
            .lock()
            .map_err(|_| String::from("startup state lock should not be poisoned"))?;
        match &*startup {
            StartupStatePayload::Ready {
                voice_input_available,
                voice_input_error,
                capabilities,
                ..
            } => {
                let all_voice_caps_available =
                    ["wake_word", "parakeet", "vad"].into_iter().all(|id| {
                        capabilities.iter().any(|capability| {
                            capability.id == id
                                && capability.state == CapabilityStatePayload::Available
                        })
                    });
                (
                    *voice_input_available && all_voice_caps_available,
                    voice_input_error.clone(),
                )
            }
            StartupStatePayload::WarmingModel { .. } => {
                return Err(String::from("local Gemma model is still warming up"));
            }
            StartupStatePayload::Error { message } => {
                return Err(format!("startup error: {message}"));
            }
        }
    };
    let slots_ready = state.wake_word_runtime().is_some()
        && state.parakeet_runtime().is_some()
        && state.voice_activity_runtime().is_some();
    if voice_input_available && slots_ready {
        Ok(())
    } else {
        Err(voice_input_error.unwrap_or_else(|| String::from("voice input is not ready")))
    }
}

fn ensure_startup_ready_for_profile_switch(
    startup_state: &Arc<Mutex<StartupStatePayload>>,
) -> Result<(), String> {
    let startup_state = startup_state
        .lock()
        .map_err(|_| String::from("startup state lock should not be poisoned"))?;

    match &*startup_state {
        StartupStatePayload::Ready { .. } => Ok(()),
        StartupStatePayload::WarmingModel { .. } => Err(String::from(
            "response backend is busy; wait for the active operation to finish",
        )),
        StartupStatePayload::Error { message } => Err(format!("startup error: {message}")),
    }
}

fn lock_response_backend_operation<'a>(
    operation_lock: &'a Mutex<()>,
) -> Result<MutexGuard<'a, ()>, String> {
    operation_lock
        .lock()
        .map_err(|_| String::from("response backend operation lock is poisoned"))
}

#[allow(dead_code)]
fn current_silence_deadline(
    voice_pipeline_state: &Mutex<voxgolem_core::voice_pipeline::VoicePipelineState>,
    voice_pipeline_config: voxgolem_core::voice_pipeline::VoicePipelineConfig,
) -> Result<u64, String> {
    let guard = voice_pipeline_state
        .lock()
        .map_err(|_| String::from("voice pipeline lock is poisoned"))?;

    let last_activity_ms = guard.session().voice_turn().last_activity_ms().unwrap_or(0);
    let timeout_ms = if guard.session().voice_turn().heard_speech() {
        voice_pipeline_config
            .session()
            .voice_turn()
            .silence_timeout_ms()
    } else {
        voice_pipeline_config
            .session()
            .voice_turn()
            .initial_silence_timeout_ms()
    };
    Ok(last_activity_ms.saturating_add(timeout_ms))
}

fn current_runtime_phase_response(
    voice_pipeline_state: &Mutex<voxgolem_core::voice_pipeline::VoicePipelineState>,
    transcription_ready_samples: Option<usize>,
    transcript_text: Option<String>,
) -> Result<RuntimePhaseResponsePayload, String> {
    let guard = voice_pipeline_state
        .lock()
        .map_err(|_| String::from("voice pipeline lock is poisoned"))?;

    Ok(runtime_phase_response_from_state(
        &guard,
        transcription_ready_samples,
        transcript_text,
        None,
    ))
}

fn runtime_phase_response_from_state(
    voice_pipeline_state: &voxgolem_core::voice_pipeline::VoicePipelineState,
    transcription_ready_samples: Option<usize>,
    transcript_text: Option<String>,
    telemetry: Option<RuntimeTelemetryPayload>,
) -> RuntimePhaseResponsePayload {
    RuntimePhaseResponsePayload {
        runtime_phase: to_runtime_phase_payload(voice_pipeline_state.session().runtime().phase()),
        transcription_ready_samples,
        transcript_text,
        last_activity_ms: voice_pipeline_state
            .session()
            .voice_turn()
            .last_activity_ms(),
        heard_speech: voice_pipeline_state.session().voice_turn().heard_speech(),
        capturing_utterance: voice_pipeline_state.capture().capturing_utterance(),
        preroll_samples: voice_pipeline_state.capture().preroll_len(),
        utterance_samples: voice_pipeline_state.capture().utterance_len(),
        telemetry,
    }
}

fn clone_runtime_slot<T>(
    slot: &Mutex<Option<Arc<Mutex<T>>>>,
) -> Result<Option<Arc<Mutex<T>>>, String> {
    slot.lock()
        .map(|guard| guard.as_ref().map(Arc::clone))
        .map_err(|_| String::from("voice runtime slot lock is poisoned"))
}

fn process_wake_word_frame(
    wake_word_runtime: &Mutex<Option<SharedWakeWordRuntime>>,
    frame: &[f32],
) -> Result<(Option<wake_word::WakeWordDetection>, Option<f32>), String> {
    let Some(wake_word_runtime) = clone_runtime_slot(wake_word_runtime)? else {
        return Ok((None, None));
    };

    let mut guard = wake_word_runtime
        .lock()
        .map_err(|_| String::from("wake word runtime lock is poisoned"))?;

    let detection = guard.process_sleeping_frame(frame)?;
    let confidence = detection
        .map(|result| result.confidence)
        .or_else(|| guard.latest_confidence());
    Ok((detection, confidence))
}

fn reset_wake_word_runtime(
    wake_word_runtime: &Mutex<Option<SharedWakeWordRuntime>>,
) -> Result<(), String> {
    let Some(wake_word_runtime) = clone_runtime_slot(wake_word_runtime)? else {
        return Ok(());
    };

    let mut guard = wake_word_runtime
        .lock()
        .map_err(|_| String::from("wake word runtime lock is poisoned"))?;
    guard.reset();
    Ok(())
}

fn process_voice_activity_frame(
    voice_activity_runtime: &Mutex<Option<SharedVoiceActivityRuntime>>,
    frame: &[f32],
) -> Result<bool, String> {
    let Some(voice_activity_runtime) = clone_runtime_slot(voice_activity_runtime)? else {
        return Ok(false);
    };

    let mut guard = voice_activity_runtime
        .lock()
        .map_err(|_| String::from("voice activity runtime lock is poisoned"))?;

    guard
        .process_frame(frame)
        .map_err(|error| format!("voice activity detection failed: {error:?}"))
}

fn reset_voice_activity_runtime(
    voice_activity_runtime: &Mutex<Option<SharedVoiceActivityRuntime>>,
) -> Result<(), String> {
    let Some(voice_activity_runtime) = clone_runtime_slot(voice_activity_runtime)? else {
        return Ok(());
    };

    let mut guard = voice_activity_runtime
        .lock()
        .map_err(|_| String::from("voice activity runtime lock is poisoned"))?;
    guard.reset();
    Ok(())
}

fn current_time_ms() -> Result<u64, String> {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis() as u64)
        .map_err(|error| format!("system clock is before unix epoch: {error}"))
}

#[cfg(test)]
fn ingest_audio_frame_with_optional_wake_word_detection(
    voice_pipeline_state: &voxgolem_core::voice_pipeline::VoicePipelineState,
    voice_pipeline_config: voxgolem_core::voice_pipeline::VoicePipelineConfig,
    frame: Vec<f32>,
    wake_word_now_ms: Option<u64>,
) -> Result<voxgolem_core::voice_pipeline::VoicePipelineState, String> {
    if matches!(
        voice_pipeline_state.session().runtime().phase(),
        voxgolem_core::runtime::RuntimePhase::Sleeping
    ) {
        if let Some(now_ms) = wake_word_now_ms {
            let listening_state = voxgolem_core::voice_pipeline::apply_voice_pipeline_event(
                voice_pipeline_state,
                voice_pipeline_config,
                voxgolem_core::voice_pipeline::VoicePipelineEvent::WakeWordDetected { now_ms },
            )
            .map_err(|error| format!("wake word transition failed: {error:?}"))?
            .0;

            return voxgolem_core::voice_pipeline::ingest_audio_frame(
                &listening_state,
                voice_pipeline_config,
                frame,
            )
            .map_err(|error| format!("voice pipeline frame ingestion failed: {error:?}"));
        }
    }

    voxgolem_core::voice_pipeline::ingest_audio_frame(
        voice_pipeline_state,
        voice_pipeline_config,
        frame,
    )
    .map_err(|error| format!("voice pipeline frame ingestion failed: {error:?}"))
}

#[cfg(test)]
fn apply_optional_speech_activity(
    voice_pipeline_state: voxgolem_core::voice_pipeline::VoicePipelineState,
    voice_pipeline_config: voxgolem_core::voice_pipeline::VoicePipelineConfig,
    speech_detected: bool,
    now_ms: u64,
) -> Result<voxgolem_core::voice_pipeline::VoicePipelineState, String> {
    if !speech_detected
        || !matches!(
            voice_pipeline_state.session().runtime().phase(),
            voxgolem_core::runtime::RuntimePhase::Listening
        )
    {
        return Ok(voice_pipeline_state);
    }

    voxgolem_core::voice_pipeline::apply_voice_pipeline_event(
        &voice_pipeline_state,
        voice_pipeline_config,
        voxgolem_core::voice_pipeline::VoicePipelineEvent::SpeechDetected { now_ms },
    )
    .map(|(next_state, _)| next_state)
    .map_err(|error| format!("speech activity transition failed: {error:?}"))
}

#[cfg(test)]
fn wake_word_event_timestamp(
    now_ms: u64,
    wake_word_detection: Option<wake_word::WakeWordDetection>,
) -> Option<u64> {
    wake_word_detection.map(|_| now_ms)
}

fn to_runtime_phase_payload(
    runtime_phase: voxgolem_core::runtime::RuntimePhase,
) -> RuntimePhasePayload {
    match runtime_phase {
        voxgolem_core::runtime::RuntimePhase::Initializing => RuntimePhasePayload::Initializing,
        voxgolem_core::runtime::RuntimePhase::Sleeping => RuntimePhasePayload::Sleeping,
        voxgolem_core::runtime::RuntimePhase::Listening => RuntimePhasePayload::Listening,
        voxgolem_core::runtime::RuntimePhase::Processing => RuntimePhasePayload::Processing,
        voxgolem_core::runtime::RuntimePhase::Executing => RuntimePhasePayload::Executing,
        voxgolem_core::runtime::RuntimePhase::Error => RuntimePhasePayload::Error,
    }
}

fn configured_voice_pipeline(
    config: &voxgolem_core::config::RuntimeConfig,
) -> voxgolem_core::voice_pipeline::VoicePipelineConfig {
    voice_pipeline_config_with_silence_timeouts(
        config.initial_silence_timeout_ms,
        config.silence_timeout_ms,
    )
}

fn default_voice_pipeline_config() -> voxgolem_core::voice_pipeline::VoicePipelineConfig {
    voice_pipeline_config_with_silence_timeouts(
        DEFAULT_INITIAL_SILENCE_TIMEOUT_MS,
        DEFAULT_SILENCE_TIMEOUT_MS,
    )
}

fn voice_pipeline_config_with_silence_timeouts(
    initial_silence_timeout_ms: u64,
    silence_timeout_ms: u64,
) -> voxgolem_core::voice_pipeline::VoicePipelineConfig {
    let voice_turn = voxgolem_core::voice_turn::VoiceTurnConfig::with_timeouts(
        initial_silence_timeout_ms,
        silence_timeout_ms,
    )
    .expect("silence timeout constant should be valid");
    let capture = voxgolem_core::turn_capture::TurnCaptureConfig::new(
        DEFAULT_PREROLL_MAX_SAMPLES,
        DEFAULT_UTTERANCE_MAX_SAMPLES,
    )
    .expect("turn capture constants should be valid");

    voxgolem_core::voice_pipeline::VoicePipelineConfig::new(
        voxgolem_core::session::SessionConfig::new(voice_turn),
        capture,
        voxgolem_model::parakeet::PARAKEET_SAMPLE_RATE_HZ,
    )
}

fn apply_voice_pipeline_transition(
    voice_pipeline_state: &Mutex<voxgolem_core::voice_pipeline::VoicePipelineState>,
    voice_pipeline_config: voxgolem_core::voice_pipeline::VoicePipelineConfig,
    event: voxgolem_core::voice_pipeline::VoicePipelineEvent,
) -> Result<voxgolem_core::voice_pipeline::VoicePipelineAction, String> {
    let mut guard = voice_pipeline_state
        .lock()
        .map_err(|_| String::from("voice pipeline lock is poisoned"))?;

    let (next_state, action) = voxgolem_core::voice_pipeline::apply_voice_pipeline_event(
        &guard,
        voice_pipeline_config,
        event,
    )
    .map_err(|error| format!("voice pipeline transition failed: {error:?}"))?;

    *guard = next_state;
    Ok(action)
}

#[cfg(test)]
fn apply_silence_check_with_input_reset(
    app_state: &AppState,
    now_ms: u64,
) -> Result<voxgolem_core::voice_pipeline::VoicePipelineAction, String> {
    let _lifecycle = app_state
        .lifecycle_gate
        .lock()
        .map_err(|_| String::from("lifecycle gate is poisoned"))?;
    let mut guard = app_state
        .voice_pipeline_state
        .lock()
        .map_err(|_| String::from("voice pipeline lock is poisoned"))?;
    let (next_state, action) = voxgolem_core::voice_pipeline::apply_voice_pipeline_event(
        &guard,
        app_state.voice_pipeline_config,
        voxgolem_core::voice_pipeline::VoicePipelineEvent::SilenceCheck { now_ms },
    )
    .map_err(|error| format!("voice pipeline transition failed: {error:?}"))?;
    if matches!(
        action,
        voxgolem_core::voice_pipeline::VoicePipelineAction::ExpiredWithoutSpeech
    ) {
        reset_wake_word_runtime(&app_state.wake_word_runtime)?;
        reset_voice_activity_runtime(&app_state.voice_activity_runtime)?;
        app_state
            .partial_transcription
            .lock()
            .map_err(|_| String::from("partial transcription lock is poisoned"))?
            .reset();
    }
    *guard = next_state;
    Ok(action)
}

#[cfg(test)]
fn apply_voice_pipeline_transition_with_input_runtime_reset(
    voice_pipeline_state: &Mutex<voxgolem_core::voice_pipeline::VoicePipelineState>,
    wake_word_runtime: &Mutex<Option<SharedWakeWordRuntime>>,
    voice_activity_runtime: &Mutex<Option<SharedVoiceActivityRuntime>>,
    voice_pipeline_config: voxgolem_core::voice_pipeline::VoicePipelineConfig,
    event: voxgolem_core::voice_pipeline::VoicePipelineEvent,
) -> Result<voxgolem_core::voice_pipeline::VoicePipelineAction, String> {
    let mut voice_pipeline_guard = voice_pipeline_state
        .lock()
        .map_err(|_| String::from("voice pipeline lock is poisoned"))?;

    reset_wake_word_runtime(wake_word_runtime)?;
    reset_voice_activity_runtime(voice_activity_runtime)?;

    let (next_state, action) = voxgolem_core::voice_pipeline::apply_voice_pipeline_event(
        &voice_pipeline_guard,
        voice_pipeline_config,
        event,
    )
    .map_err(|error| format!("voice pipeline transition failed: {error:?}"))?;

    *voice_pipeline_guard = next_state;
    Ok(action)
}

fn apply_voice_pipeline_event_or_panic(
    state: voxgolem_core::voice_pipeline::VoicePipelineState,
    config: voxgolem_core::voice_pipeline::VoicePipelineConfig,
    event: voxgolem_core::voice_pipeline::VoicePipelineEvent,
    message: &str,
) -> voxgolem_core::voice_pipeline::VoicePipelineState {
    voxgolem_core::voice_pipeline::apply_voice_pipeline_event(&state, config, event)
        .expect(message)
        .0
}

fn validate_prompt_text(prompt: String) -> Result<String, String> {
    if prompt.trim().is_empty() {
        return Err(String::from("invalid prompt: prompt must not be empty"));
    }
    if prompt.len() > PROMPT_MAX_BYTES {
        return Err(format!(
            "invalid prompt: prompt exceeds {PROMPT_MAX_BYTES} bytes"
        ));
    }

    Ok(prompt)
}

fn bounded_provider_history(
    history: &[voxgolem_core::assistant::ConversationTurn],
) -> &[voxgolem_core::assistant::ConversationTurn] {
    let mut start = history.len();
    let mut bytes = 0_usize;

    while start >= 2 {
        let pair_start = start - 2;
        if history.len() - pair_start > voxgolem_core::agent_pipeline::MAX_HISTORY_ENTRIES {
            break;
        }
        let pair_bytes = history[pair_start..start]
            .iter()
            .map(|turn| assistant_content_text(&turn.content).len())
            .sum::<usize>();
        let Some(next_bytes) = bytes.checked_add(pair_bytes) else {
            break;
        };
        if next_bytes > PROVIDER_HISTORY_MAX_BYTES {
            break;
        }
        bytes = next_bytes;
        start = pair_start;
    }

    &history[start..]
}

fn validate_prompt_request_id(request_id: &str) -> Result<(), String> {
    voxgolem_core::conversation::validate_request_id(request_id)
        .map_err(|_| String::from("invalid request correlation"))?;
    let Some((timestamp, nonce)) = request_id
        .strip_prefix("request-")
        .and_then(|value| value.split_once('-'))
    else {
        return Err(String::from(
            "request ID must be an opaque generated identifier",
        ));
    };
    if timestamp.is_empty()
        || timestamp.len() > 20
        || !timestamp.bytes().all(|byte| byte.is_ascii_digit())
        || nonce.is_empty()
        || nonce.len() > 32
        || !nonce.bytes().all(|byte| byte.is_ascii_alphanumeric())
    {
        return Err(String::from(
            "request ID must be an opaque generated identifier",
        ));
    }
    Ok(())
}

fn build_llama_prompt_input(
    system_prompt: &str,
    prompt: &str,
    conversation: &[LlamaConversationTurn],
) -> LlamaPromptInput {
    let user_prompt = render_llama_user_prompt(conversation, prompt);
    if estimate_llama_input_tokens(system_prompt, &user_prompt) <= llama_cpp_input_token_limit() {
        return LlamaPromptInput {
            user_prompt,
            rolled_over: false,
        };
    }

    if conversation.is_empty() {
        return LlamaPromptInput {
            user_prompt,
            rolled_over: false,
        };
    }

    LlamaPromptInput {
        user_prompt: render_llama_user_prompt(&[], prompt),
        rolled_over: true,
    }
}

fn render_llama_user_prompt(conversation: &[LlamaConversationTurn], prompt: &str) -> String {
    if conversation.is_empty() {
        return prompt.to_string();
    }

    let mut rendered = String::from("Conversation so far:\n");
    for turn in conversation {
        rendered.push_str("User: ");
        rendered.push_str(&turn.user);
        rendered.push('\n');
        rendered.push_str("Assistant: ");
        rendered.push_str(&turn.assistant);
        rendered.push_str("\n\n");
    }
    rendered.push_str("Current user message:\n");
    rendered.push_str(prompt);
    rendered
}

fn llama_cpp_input_token_limit() -> usize {
    LLAMA_CPP_CONTEXT_WINDOW_TOKENS
        .saturating_sub(usize::from(LLAMA_CPP_MAX_TOKENS))
        .saturating_sub(LLAMA_CPP_CONTEXT_SAFETY_MARGIN_TOKENS)
}

fn estimate_llama_input_tokens(system_prompt: &str, user_prompt: &str) -> usize {
    let system_prompt = voxgolem_core::response_style::compose_instructions(system_prompt);
    estimate_text_tokens(&system_prompt)
        .saturating_add(estimate_text_tokens(user_prompt))
        .saturating_add(LLAMA_CPP_CHAT_WRAPPER_TOKENS)
}

fn estimate_text_tokens(text: &str) -> usize {
    let char_count = text.chars().count();
    if char_count == 0 {
        0
    } else {
        char_count.div_ceil(4)
    }
}

fn is_llama_context_overflow_error(error_message: &str) -> bool {
    let normalized = error_message.to_ascii_lowercase();
    let has_status = normalized.contains("status 400") || normalized.contains("status 413");
    let mentions_context = normalized.contains("context");
    let mentions_overflow = normalized.contains("exceed")
        || normalized.contains("too long")
        || normalized.contains("limit")
        || normalized.contains("maximum")
        || normalized.contains("window");

    has_status && mentions_context && mentions_overflow
}

#[cfg(test)]
fn transcription_ready_samples(
    action: &voxgolem_core::voice_pipeline::VoicePipelineAction,
) -> Option<usize> {
    match action {
        voxgolem_core::voice_pipeline::VoicePipelineAction::FinishedUtterance {
            transcription_input,
        } => Some(transcription_input.samples().len()),
        _ => None,
    }
}

#[cfg(test)]
fn transcribe_finished_utterance(
    action: &voxgolem_core::voice_pipeline::VoicePipelineAction,
    parakeet_runtime: &Mutex<Option<SharedParakeetRuntime>>,
) -> Result<Option<String>, String> {
    let voxgolem_core::voice_pipeline::VoicePipelineAction::FinishedUtterance {
        transcription_input,
    } = action
    else {
        return Ok(None);
    };

    let parakeet_runtime = clone_runtime_slot(parakeet_runtime)?
        .ok_or_else(|| String::from("parakeet runtime is not ready"))?;
    #[cfg(feature = "app-benchmark")]
    app_benchmark::mark("final_asr_started");
    let mut guard = parakeet_runtime
        .lock()
        .map_err(|_| String::from("parakeet runtime lock is poisoned"))?;
    let transcript = guard
        .transcribe(transcription_input)
        .map_err(|error| format!("utterance transcription failed: {error:?}"))?;
    #[cfg(feature = "app-benchmark")]
    app_benchmark::mark("final_asr_completed");

    Ok(Some(transcript.text().to_string()))
}

#[cfg(test)]
fn build_mark_silence_response(
    voice_pipeline_state: &Mutex<voxgolem_core::voice_pipeline::VoicePipelineState>,
    action: &voxgolem_core::voice_pipeline::VoicePipelineAction,
    transcript_text: Option<String>,
    telemetry: Option<RuntimeTelemetryPayload>,
) -> Result<RuntimePhaseResponsePayload, String> {
    let guard = voice_pipeline_state
        .lock()
        .map_err(|_| String::from("voice pipeline lock is poisoned"))?;

    Ok(runtime_phase_response_from_state(
        &guard,
        transcription_ready_samples(action),
        transcript_text,
        telemetry,
    ))
}

#[cfg(test)]
fn reset_voice_pipeline_to_waiting(
    voice_pipeline_state: &Mutex<voxgolem_core::voice_pipeline::VoicePipelineState>,
    wake_word_runtime: &Mutex<Option<SharedWakeWordRuntime>>,
    voice_activity_runtime: &Mutex<Option<SharedVoiceActivityRuntime>>,
    voice_pipeline_config: voxgolem_core::voice_pipeline::VoicePipelineConfig,
) -> Result<(), String> {
    apply_voice_pipeline_transition_with_input_runtime_reset(
        voice_pipeline_state,
        wake_word_runtime,
        voice_activity_runtime,
        voice_pipeline_config,
        voxgolem_core::voice_pipeline::VoicePipelineEvent::ResetToIdle,
    )?;

    Ok(())
}

async fn shutdown_llama_cpp_runtime_for_exit(app_state: &AppState) {
    let runtime = app_state
        .llama_cpp_runtime
        .lock()
        .map(|mut guard| guard.take())
        .unwrap_or(None);

    if let Some(mut runtime) = runtime {
        let _ = spawn_runtime_blocking(move || runtime.shutdown_owned()).await;
    }
}

async fn shutdown_completion_runtime(app_state: &AppState) {
    let runtime = {
        let Ok(_lifecycle) = app_state.completion_lifecycle_lock.lock() else {
            return;
        };
        if let Ok(mut request) = app_state.completion_request.lock() {
            if let Some(request) = request.take() {
                request.clear();
            }
        }
        if let Ok(mut context) = app_state.completion_context.lock() {
            context.take();
        }
        app_state
            .completion_runtime
            .lock()
            .map(|mut runtime| runtime.take())
            .unwrap_or(None)
    };
    if let Some(mut runtime) = runtime {
        let _ = runtime.shutdown().await;
    }
}

async fn shutdown_prefetch(app_state: &AppState) {
    app_state.prefetch_generation.fetch_add(1, Ordering::SeqCst);
    let active = app_state
        .prefetch_task
        .lock()
        .map(|mut task| task.take())
        .unwrap_or(None);
    if let Some(mut active) = active {
        active.cancelled.store(true, Ordering::SeqCst);
        active.cancellation_signal.send_replace(true);
        if let Some(mut task) = active.task.take() {
            if tokio::time::timeout(Duration::from_secs(3), &mut task)
                .await
                .is_err()
            {
                task.abort();
            }
        }
    }
}

pub(crate) fn shutdown_runtime_for_exit(app_state: &AppState) {
    tauri::async_runtime::block_on(shutdown_runtime(app_state));
}

#[cfg(target_os = "windows")]
pub(crate) async fn shutdown_runtime_for_update(app_state: &AppState) -> Result<(), String> {
    shutdown_runtime(app_state).await;
    if app_state.shutdown_complete.load(Ordering::Acquire) {
        Ok(())
    } else {
        Err(String::from(
            "Native work is still retiring; update installation was not started",
        ))
    }
}

async fn shutdown_runtime(app_state: &AppState) {
    begin_exit_cleanup(app_state);
    // Logical cancellation is independent of whether an unrelated native call
    // can physically retire. Never defer provider cancellation to that wait.
    let request_id = app_state
        .active_prompt
        .lock()
        .ok()
        .and_then(|active| active.as_ref().map(|active| active.request_id.clone()));
    if let Some(request_id) = request_id {
        let _ = cancel_prompt_if_active(app_state, &request_id);
    }
    let _ = invalidate_prefetch(app_state);
    let _ = clear_completion_state(app_state);
    run_serialized_shutdown(
        &app_state.shutdown_lock,
        &app_state.exit_cleanup_started,
        &app_state.shutdown_complete,
        || async {
            let voice = Arc::clone(&app_state.native_voice);
            let capture = Arc::clone(&app_state.microphone_capture);
            let voice_retirement = spawn_runtime_blocking(move || {
                let deadline = Instant::now() + Duration::from_secs(8);
                let _ = voice.shutdown();
                capture.shutdown();
                voice.wait_for_retirement(deadline.saturating_duration_since(Instant::now()))
                    && capture
                        .wait_for_retirement(deadline.saturating_duration_since(Instant::now()))
            });
            let tts_retirement = spawn_runtime_blocking(|| {
                tts::wait_for_physical_retirement(Duration::from_secs(8))
            });
            let (voice_retired, tts_retired, inference_retired) = tokio::join!(
                voice_retirement,
                tts_retirement,
                tokio::time::timeout(Duration::from_secs(8), app_state.native_voice_work.wait()),
            );
            if !voice_retired.unwrap_or(false)
                || !tts_retired.unwrap_or(false)
                || inference_retired.is_err()
            {
                // Native calls cannot be preempted safely. Retain their owners and
                // report incomplete cleanup rather than authorizing an installer.
                return false;
            }
            {
                let _lifecycle = app_state.lifecycle_gate.lock().ok();
                app_state.set_wake_word_runtime(None);
                app_state.set_voice_activity_runtime(None);
                app_state.set_parakeet_runtime(None);
            }
            shutdown_prefetch(app_state).await;
            app_state.conversation.retire_search().await;
            app_state.prefetch_cleanup.wait().await;
            shutdown_llama_startups_for_exit(app_state);
            let process_deadline = Instant::now() + Duration::from_secs(8);
            let opencode_startup_retired = app_state
                .opencode_startup
                .wait(process_deadline.saturating_duration_since(Instant::now()))
                .await;
            let opencode_server = app_state
                .opencode_server
                .lock()
                .map(|mut server| server.take())
                .unwrap_or(None);
            // Request every shutdown even if a sibling fails. The supervisor's
            // retained obligations, not individual request receipts, decide drain.
            let _ = tokio::time::timeout(
                process_deadline.saturating_duration_since(Instant::now()),
                async {
                    tokio::join!(
                        shutdown_llama_cpp_runtime_for_exit(app_state),
                        shutdown_completion_runtime(app_state),
                        async move {
                            if let Some(server) = opencode_server {
                                let _ = server.shutdown().await;
                            }
                        },
                    );
                },
            )
            .await;
            app_state.microphone_capture.shutdown();
            let playback = Arc::clone(&app_state.tts_audio_playback);
            let _ = spawn_runtime_blocking(move || playback.shutdown()).await;
            {
                let _tts_operation = app_state.tts_operation_lock.lock().await;
                shutdown_tts_runtime(app_state);
            }
            let processes_retired =
                voxgolem_platform::managed_process::wait_for_process_retirement(
                    process_deadline.saturating_duration_since(Instant::now()),
                )
                .await
                .is_ok();
            app_state.telemetry_sink.request_shutdown();
            // No unbounded join: a blocked filesystem worker remains unretired.
            let deadline = Instant::now() + Duration::from_millis(250);
            while !app_state.telemetry_sink.status().stopped && Instant::now() < deadline {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            // Optional local diagnostics cannot veto retired essential native
            // resources or updater eligibility. Its own status remains honest.
            opencode_startup_retired && processes_retired
        },
    )
    .await;
}

async fn run_serialized_shutdown<F, Fut>(
    lock: &tokio::sync::Mutex<()>,
    started: &AtomicBool,
    complete: &AtomicBool,
    cleanup: F,
) where
    F: FnOnce() -> Fut,
    Fut: std::future::Future<Output = bool>,
{
    let _guard = lock.lock().await;
    if complete.load(Ordering::Acquire) {
        return;
    }
    started.store(true, Ordering::Release);
    let retired = cleanup().await;
    complete.store(retired, Ordering::Release);
}

fn invalidate_runtime_startups_for_exit(app_state: &AppState) {
    app_state
        .response_profile_switch_generation
        .fetch_add(1, Ordering::SeqCst);
    app_state
        .tts_startup_generation
        .fetch_add(1, Ordering::SeqCst);
}

fn begin_exit_cleanup(app_state: &AppState) -> bool {
    let _lifecycle = app_state.lifecycle_gate.lock().ok();
    if app_state.exit_cleanup_started.swap(true, Ordering::SeqCst) {
        return false;
    }
    app_state.opencode_startup.cancel();
    let _ = app_state.native_voice.request_stop(None);
    desktop_voice_adapter::cancel_voice_cue(app_state);
    cancel_active_tts_generation(app_state);
    invalidate_runtime_startups_for_exit(app_state);
    app_state.update_installation_gate.signal_change();
    true
}

#[cfg(test)]
fn shutdown_tts_runtime_for_exit(app_state: &AppState) {
    let _operation = tauri::async_runtime::block_on(app_state.tts_operation_lock.lock());
    shutdown_tts_runtime(app_state);
}

fn shutdown_tts_runtime(app_state: &AppState) {
    if let Ok(mut runtime) = app_state.local_tts_runtime.lock() {
        if let Some(runtime) = runtime.as_ref() {
            runtime.cancel_generation();
        }
        if let Some(runtime) = runtime.take() {
            if let Ok(mut runtime) = Arc::try_unwrap(runtime) {
                runtime.shutdown_bounded();
            }
        }
    }
}

fn runtime_startup_is_current(
    exit_cleanup_started: &AtomicBool,
    generation: &AtomicU64,
    expected_generation: u64,
) -> bool {
    !exit_cleanup_started.load(Ordering::SeqCst)
        && generation.load(Ordering::SeqCst) == expected_generation
}

fn store_completion_runtime(
    lifecycle_lock: &Mutex<()>,
    runtime_slot: &Mutex<Option<voxgolem_platform::completion::CompletionRuntime>>,
    request_slot: &Mutex<Option<voxgolem_platform::completion::CompletionRequestHandle>>,
    exit_cleanup_started: &AtomicBool,
    runtime: voxgolem_platform::completion::CompletionRuntime,
    request: voxgolem_platform::completion::CompletionRequestHandle,
) -> Option<voxgolem_platform::completion::CompletionRuntime> {
    let Ok(_lifecycle) = lifecycle_lock.lock() else {
        return Some(runtime);
    };
    let Ok(mut request_slot) = request_slot.lock() else {
        return Some(runtime);
    };
    let Ok(mut runtime_slot) = runtime_slot.lock() else {
        return Some(runtime);
    };
    if exit_cleanup_started.load(Ordering::SeqCst) {
        return Some(runtime);
    }
    *request_slot = Some(request);
    *runtime_slot = Some(runtime);
    None
}

fn shutdown_llama_start_result(
    start_result: Result<
        voxgolem_platform::llama_cpp::LlamaCppRuntime,
        voxgolem_platform::llama_cpp::LlamaCppRuntimeError,
    >,
) {
    if let Ok(mut runtime) = start_result {
        let _ = runtime.shutdown_owned();
    }
}

fn store_llama_runtime_if_current(
    mut runtime: voxgolem_platform::llama_cpp::LlamaCppRuntime,
    llama_cpp_runtime: &Arc<Mutex<Option<voxgolem_platform::llama_cpp::LlamaCppRuntime>>>,
    response_profile_switch_generation: &Arc<AtomicU64>,
    expected_generation: u64,
) -> bool {
    if response_profile_switch_generation.load(Ordering::SeqCst) != expected_generation {
        let _ = runtime.shutdown_owned();
        return false;
    }

    let Ok(mut guard) = llama_cpp_runtime.lock() else {
        let _ = runtime.shutdown_owned();
        return false;
    };

    if response_profile_switch_generation.load(Ordering::SeqCst) != expected_generation {
        let _ = runtime.shutdown_owned();
        return false;
    }

    *guard = Some(runtime);

    if response_profile_switch_generation.load(Ordering::SeqCst) != expected_generation {
        if let Some(mut stale_runtime) = guard.take() {
            let _ = stale_runtime.shutdown_owned();
        }
        return false;
    }

    true
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    let startup_diagnostics =
        std::env::var_os("VOXGOLEM_STARTUP_DIAGNOSTICS").is_some_and(|value| value == "1");
    if startup_diagnostics {
        eprintln!("VOXGOLEM_STARTUP_ENTER");
    }
    let context = tauri::generate_context!();
    #[cfg(feature = "app-benchmark")]
    if let Err(error) = app_benchmark::validate_application_id(&context.config().identifier) {
        eprintln!("{error}");
        std::process::exit(2);
    }
    #[cfg(feature = "app-benchmark")]
    if let Err(error) = app_benchmark::validate_environment() {
        eprintln!("{error}");
        std::process::exit(2);
    }
    let builder = tauri::Builder::default();
    // Benchmark processes must never send the shipping single-instance activation
    // message. The controller owns its diagnostic instance and Job Object instead.
    #[cfg(all(target_os = "windows", not(feature = "app-benchmark")))]
    let builder = builder.plugin(tauri_plugin_single_instance::init(|app, _, _| {
        if let Some(window) = app.get_webview_window("main") {
            let _ = window.unminimize();
            let _ = window.show();
            let _ = window.set_focus();
        }
    }));
    let builder = builder.plugin(tauri_plugin_updater::Builder::new().build());

    let builder = builder
        .manage(app_updates::PendingUpdate::default())
        .setup(move |app| {
            if startup_diagnostics {
                eprintln!("VOXGOLEM_SETUP_ENTER");
            }
            let app_state = build_app_state(app.handle());
            if startup_diagnostics {
                eprintln!("VOXGOLEM_STATE_BUILT");
            }
            let auto_update_download = load_auto_update_download().unwrap_or(false);
            let auto_update_install = load_auto_update_install().unwrap_or(false);
            app_updates::configure_auto_download(
                &app.state::<app_updates::PendingUpdate>(),
                auto_update_download,
            );
            app_updates::configure_auto_install(
                &app.state::<app_updates::PendingUpdate>(),
                auto_update_install,
            );
            let completion_config = app_state
                .runtime_config
                .as_ref()
                .and_then(|config| config.completion.clone());
            let opencode_config = app_state
                .runtime_config
                .as_ref()
                .and_then(|config| config.opencode.clone());
            app.manage(app_state);
            start_voice_runtime_initialization(&app.state::<AppState>());
            if let Some(config) = opencode_config {
                let publisher = app.handle().clone();
                let queued = queue_opencode_startup(
                    &app.state::<AppState>(),
                    move || opencode_server_config(&config),
                    |config, cancelled| async move {
                        voxgolem_platform::opencode::OpencodeServer::start_with_cancellation(
                            config,
                            Some(cancelled),
                        )
                        .await
                        .map_err(|error| error.to_string())
                    },
                    move |result, initial_policy_generation| {
                        finish_opencode_startup(
                            &publisher.state::<AppState>(),
                            result,
                            initial_policy_generation,
                        )
                    },
                    |server| async move {
                        let _ = server.shutdown().await;
                    },
                );
                if queued.is_err() {
                    let state = app.state::<AppState>();
                    if let Ok(_lifecycle) = state.lifecycle_gate.lock() {
                        project_opencode_startup(
                            &state,
                            CapabilityStatePayload::Failed,
                            "OpenCode startup unavailable",
                        );
                    };
                }
            }
            if let Some(config) = app.state::<AppState>().runtime_config.as_ref() {
                if resolve_effective_tts_enabled(
                    config.local_tts.enabled,
                    config.local_tts.is_configured(),
                ) {
                    let tts_config = config.local_tts.clone();
                    let startup_generation = app
                        .state::<AppState>()
                        .tts_startup_generation
                        .fetch_add(1, Ordering::SeqCst)
                        .saturating_add(1);
                    let startup_generation_state =
                        Arc::clone(&app.state::<AppState>().tts_startup_generation);
                    let app_handle = app.handle().clone();
                    let startup_update_guard = begin_update_sensitive_operation(
                        &app.state::<AppState>().update_installation_gate,
                    )
                    .map_err(std::io::Error::other)?;
                    tauri::async_runtime::spawn_blocking(move || {
                        let _startup_update_guard = startup_update_guard;
                        let state = app_handle.state::<AppState>();
                        let _operation_guard =
                            tauri::async_runtime::block_on(state.tts_operation_lock.lock());
                        if !runtime_startup_is_current(
                            &state.exit_cleanup_started,
                            &startup_generation_state,
                            startup_generation,
                        ) {
                            return;
                        }
                        let result =
                            initialize_local_tts_runtime(&tts_config, true, &state.telemetry_sink)
                                .and_then(|runtime| {
                                    if let Some(runtime) = runtime.as_ref() {
                                        let preferences =
                                            state.network_preferences.lock().map_err(|_| {
                                                String::from("speech preferences unavailable")
                                            })?;
                                        runtime.set_neural_voice(
                                            preferences.speech_tts_voice.as_str(),
                                        )?;
                                    }
                                    Ok(runtime)
                                });
                        if !runtime_startup_is_current(
                            &state.exit_cleanup_started,
                            &startup_generation_state,
                            startup_generation,
                        ) {
                            if let Ok(mut runtime) = result {
                                if let Some(mut runtime) = runtime.take() {
                                    runtime.shutdown_owned();
                                }
                            }
                            return;
                        }
                        let Ok(_lifecycle) = state.lifecycle_gate.lock() else {
                            if let Ok(Some(mut runtime)) = result {
                                runtime.shutdown_owned();
                            }
                            return;
                        };
                        if !runtime_startup_is_current(
                            &state.exit_cleanup_started,
                            &startup_generation_state,
                            startup_generation,
                        ) {
                            if let Ok(Some(mut runtime)) = result {
                                runtime.shutdown_owned();
                            }
                            return;
                        }
                        match result {
                            Ok(Some(runtime)) => {
                                let runtime = Arc::new(runtime);
                                if let Ok(mut slot) = state.local_tts_runtime.lock() {
                                    *slot = Some(Arc::clone(&runtime));
                                }
                                if let Ok(mut startup) = state.startup_state.lock() {
                                    if let StartupStatePayload::Ready {
                                        capabilities,
                                        tts_enabled,
                                        ..
                                    }
                                    | StartupStatePayload::WarmingModel {
                                        capabilities,
                                        tts_enabled,
                                        ..
                                    } = &mut *startup
                                    {
                                        *tts_enabled = true;
                                        repair_tts_capability(
                                            capabilities,
                                            true,
                                            Some(runtime.as_ref()),
                                        );
                                    }
                                }
                            }
                            Ok(None) | Err(_) => {
                                if let Ok(mut startup) = state.startup_state.lock() {
                                    if let StartupStatePayload::Ready { capabilities, .. }
                                    | StartupStatePayload::WarmingModel {
                                        capabilities, ..
                                    } = &mut *startup
                                    {
                                        mark_capability(
                                            capabilities,
                                            "tts",
                                            CapabilityStatePayload::Failed,
                                            String::from("TTS runtime failed to initialize"),
                                        );
                                    }
                                }
                            }
                        }
                    });
                }
            }
            if let Some(config) = completion_config {
                let app_handle = app.handle().clone();
                let startup_update_guard = begin_update_sensitive_operation(
                    &app.state::<AppState>().update_installation_gate,
                )
                .map_err(std::io::Error::other)?;
                tauri::async_runtime::spawn(async move {
                    match start_completion_runtime_for_publication(&config).await {
                        Ok(runtime) => {
                            let actual_provider =
                                actual_inference_provider_name(runtime.actual_provider());
                            let predictor = runtime.client().predictor();
                            let request = predictor.request_handle();
                            let context = {
                                let state = app_handle.state::<AppState>();
                                if let Some(mut runtime) = store_completion_runtime(
                                    &state.completion_lifecycle_lock,
                                    &state.completion_runtime,
                                    &state.completion_request,
                                    &state.exit_cleanup_started,
                                    runtime,
                                    request,
                                ) {
                                    let _ = runtime.shutdown().await;
                                    return;
                                }
                                Arc::clone(&state.completion_context)
                            };
                            set_startup_capability_provider(
                                &app_handle.state::<AppState>().lifecycle_gate,
                                &app_handle.state::<AppState>().startup_state,
                                "qwen_prediction",
                                actual_provider,
                            );
                            drop(startup_update_guard);
                            emit_completion_predictions(app_handle, predictor, context).await;
                        }
                        Err(error) => fail_startup_capability(
                            &app_handle.state::<AppState>().lifecycle_gate,
                            &app_handle.state::<AppState>().startup_state,
                            "qwen_prediction",
                            error,
                        ),
                    }
                });
            }
            eprintln!("{STARTUP_READY_MARKER}");
            #[cfg(not(feature = "app-benchmark"))]
            {
                app_updates::start_background_update(app.handle().clone());
                spawn_custom_and_web_prewarm(app.handle());
            }
            Ok(())
        })
        .invoke_handler({
            let regular: fn(tauri::ipc::Invoke<tauri::Wry>) -> bool = tauri::generate_handler![
                get_app_snapshot,
                read_desktop_runtime,
                get_desktop_request_owner,
                set_voice_auto_stop,
                set_preferences,
                app_updates::check_for_update,
                app_updates::download_update,
                app_updates::install_update,
                app_updates::discard_update,
                app_updates::set_auto_update_download,
                app_updates::set_auto_update_install,
                app_updates::get_update_snapshot,
                app_updates::restart_for_update,
                get_startup_state,
                chatgpt_auth::chatgpt_auth,
                chatgpt_auth::open_chatgpt_sign_in,
                set_tts_enabled,
                reserve_local_tts_playback_id,
                prepare_voice_cues,
                reserve_cue_playback_id,
                activate_voice_cue,
                finish_cue_playback,
                set_native_audio_active,
                speak_local_tts,
                finish_tts_playback,
                reserve_native_microphone_capture_id,
                list_audio_input_devices,
                start_native_microphone,
                stop_native_microphone,
                get_ui_text_size,
                set_ui_text_size,
                get_ui_theme,
                set_ui_theme,
                get_assistant_settings,
                set_assistant_settings,
                switch_response_profile,
                record_frontend_runtime_diagnostic,
                set_wake_diagnostics,
                get_wake_diagnostics,
                mark_wake_diagnostics,
                get_wake_clip_settings,
                set_wake_clip_settings,
                list_wake_clips,
                play_wake_clip,
                label_wake_clip,
                delete_wake_clip,
                submit_prompt,
                cancel_prompt,
                reset_session,
                discard_unsaved_and_new_chat,
                request_completion,
                clear_completion
            ];
            #[cfg(feature = "app-benchmark")]
            let benchmark: fn(tauri::ipc::Invoke<tauri::Wry>) -> bool = tauri::generate_handler![
                app_benchmark::benchmark_queue,
                app_benchmark::benchmark_begin_flow,
                app_benchmark::benchmark_snapshot
            ];
            move |invoke: tauri::ipc::Invoke<tauri::Wry>| {
                #[cfg(feature = "app-benchmark")]
                let _benchmark_command = app_benchmark::command(invoke.message.command());
                #[cfg(feature = "app-benchmark")]
                if matches!(
                    invoke.message.command(),
                    "benchmark_queue" | "benchmark_snapshot" | "benchmark_begin_flow"
                ) {
                    return benchmark(invoke);
                }
                regular(invoke)
            }
        });

    let app = match builder.build(context) {
        Ok(app) => app,
        Err(error) => {
            eprintln!("failed to build vox-golem tauri shell: {error}");
            std::process::exit(1);
        }
    };

    if startup_diagnostics {
        eprintln!("VOXGOLEM_SHELL_BUILT");
    }

    #[cfg(unix)]
    install_unix_signal_exit_handlers(app.handle());

    app.run(|app_handle, event| {
        #[cfg(feature = "app-benchmark")]
        if let tauri::RunEvent::WindowEvent {
            event: tauri::WindowEvent::Focused(focused),
            ..
        } = &event
        {
            app_benchmark::mark(if *focused {
                "window_focus_gained"
            } else {
                "window_focus_lost"
            });
        }
        if let tauri::RunEvent::ExitRequested { ref api, .. } = event {
            if app_handle
                .state::<app_updates::PendingUpdate>()
                .handle_exit_request()
            {
                api.prevent_exit();
                return;
            }
        }
        if matches!(event, tauri::RunEvent::Exit) {
            let app_state = app_handle.state::<AppState>();
            shutdown_runtime_for_exit(&app_state);
            #[cfg(feature = "app-benchmark")]
            app_benchmark::write_automatic_diagnostic(&app_state);
        }
    });
}

fn shutdown_llama_startups_for_exit(app_state: &AppState) {
    let startups = app_state.llama_startups.lock().map_or_else(
        |poisoned| poisoned.into_inner().drain(..).collect::<Vec<_>>(),
        |mut startups| startups.drain(..).collect::<Vec<_>>(),
    );
    for (cancellation, worker) in startups {
        cancellation.cancel();
        let _ = worker.join();
    }
}

#[cfg(unix)]
fn install_unix_signal_exit_handlers(app_handle: &tauri::AppHandle) {
    for kind in [
        tokio::signal::unix::SignalKind::terminate(),
        tokio::signal::unix::SignalKind::interrupt(),
        tokio::signal::unix::SignalKind::hangup(),
        tokio::signal::unix::SignalKind::quit(),
    ] {
        let app_handle = app_handle.clone();
        tauri::async_runtime::spawn(async move {
            let Ok(mut signals) = tokio::signal::unix::signal(kind) else {
                return;
            };
            if signals.recv().await.is_some() {
                app_handle.exit(0);
            }
        });
    }
}

fn register_llama_startup(
    registry: &LlamaStartupRegistry,
    exit_cleanup_started: &AtomicBool,
    cancellation: voxgolem_platform::llama_cpp::LlamaCppStartupCancellation,
    worker: std::thread::JoinHandle<()>,
) {
    let mut guard = registry.lock().expect("llama startup lock");
    let mut finished = Vec::new();
    let mut pending = Vec::new();
    std::mem::swap(&mut *guard, &mut pending);
    for entry in pending {
        if entry.1.is_finished() {
            finished.push(entry);
        } else {
            guard.push(entry);
        }
    }
    drop(guard);
    for (_, handle) in finished {
        let _ = handle.join();
    }
    match register_owned_work(registry, exit_cleanup_started, (cancellation, worker)) {
        Ok(()) => {}
        Err((cancellation, worker)) => {
            cancellation.cancel();
            let _ = worker.join();
        }
    }
}

fn register_owned_work<T>(
    registry: &Mutex<Vec<T>>,
    exit_cleanup_started: &AtomicBool,
    entry: T,
) -> Result<(), T> {
    let Ok(mut registry) = registry.lock() else {
        return Err(entry);
    };
    if exit_cleanup_started.load(Ordering::SeqCst) {
        return Err(entry);
    }
    registry.push(entry);
    Ok(())
}

#[cfg(test)]
fn allows_user_media_from_uri(uri: Option<&str>, audio: bool, video: bool) -> bool {
    audio
        && !video
        && uri.is_some_and(|uri| {
            let (scheme, rest) = uri.split_once("://").unwrap_or(("", ""));
            let (authority, _) = rest.split_once(['/', '?', '#']).unwrap_or((rest, ""));
            match scheme {
                "tauri" => authority == "localhost",
                "http" => cfg!(debug_assertions) && authority == "localhost:5173",
                _ => false,
            }
        })
}

#[cfg(test)]
mod tests {
    use std::cell::{Cell, RefCell};
    use std::fs;
    use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
    use std::time::{Duration, Instant};

    use super::{
        agent_history, allows_user_media_from_uri, apply_opencode_startup_failure,
        apply_optional_speech_activity, assistant_completion_enabled, atomic_replace_state_file,
        begin_exit_cleanup, begin_native_microphone_operation, begin_update_installation,
        begin_update_sensitive_operation, bounded_capability_reason, bounded_provider_history,
        build_ipc_app_snapshot, build_mark_silence_response, build_nonfatal_config_error_app_state,
        build_startup_error_app_state, cancel_current_tts_playback_state,
        cancel_tts_playback_state, claim_cancelled_prompt_publication,
        cleanup_orphan_state_temps_with, cleanup_sequential, clear_active_prompt,
        clear_completion_request_state_locked, current_runtime_phase_response,
        current_silence_deadline, default_response_profile, default_voice_pipeline_config,
        ensure_app_running, ensure_assistant_settings_available,
        ensure_update_installation_is_idle, finish_tts_playback_state,
        fit_review_history_to_prompt_budget, get_app_snapshot_from_state,
        ingest_audio_frame_with_optional_wake_word_detection, initial_stage_sequence,
        invalidate_runtime_startups_for_exit, load_auto_update_download, load_auto_update_install,
        load_llama_cpp_system_prompt, load_persisted_state, load_persisted_tts_enabled,
        load_persisted_ui_text_size, load_persisted_ui_theme, lock_live_settings_operation,
        lock_persisted_state_file, lock_ready_response_backend_operation,
        merge_profile_startup_publication, model_path_for_profile, parse_deep_agent_json,
        parse_persisted_state, parse_review_agent_json, partial_transcription_worker_guard,
        persist_assistant_settings, persist_auto_update_download, persist_auto_update_install,
        persist_prepared_local_instant_model_with, persist_selected_response_profile,
        persist_state, persist_tts_enabled, persist_ui_text_size, persist_ui_theme,
        persist_validated_preferences, preference_command_error, prepare_local_instant_model_with,
        process_wake_word_frame, race_durable_cancellation, record_terminal_kind,
        register_active_prompt, register_owned_work, register_tts_playback,
        replace_owned_runtime_transaction, reset_conversation_execution, reset_runtime_session,
        reset_voice_pipeline_to_waiting, reset_wake_word_runtime, resolve_effective_tts_enabled,
        response_profile_state_path, run_serialized_shutdown, runtime_phase_response_from_state,
        runtime_startup_is_current, set_preferences_from_state,
        shutdown_llama_cpp_runtime_for_exit, shutdown_tts_runtime_for_exit,
        startup_warming_state_from_snapshot, supported_response_profiles,
        take_and_invalidate_prefetch, to_runtime_phase_payload, transcribe_finished_utterance,
        transcription_ready_samples, tts_runtime_needs_initialization,
        update_installation_busy_reason, update_restored_profile_capabilities,
        validate_prompt_request_id, validate_prompt_text, wake_word_event_timestamp,
        ActivePromptGuard, AgentChoicePayload, AssistantSettingsPayload, CapabilityPayload,
        CapabilityStatePayload, CommitAssistantResult, CueAssetPathsPayload, DeepStageResult,
        DeepTask, InstantChoicePayload, PersistedState, PrefetchEntry, PrefetchKey,
        ProfilePersistenceRollback, PromptExecutionEventPayload, ResponseProfilePayload,
        RuntimePhasePayload, RuntimePhaseResponsePayload, RuntimeReplacement,
        RuntimeTelemetryPayload, StagePayload, StageStatusPayload, StartupSnapshot,
        StartupStatePayload, SupervisedCreation, TerminalKind, UiPreferencesState,
        UiTextSizePayload, UiThemePayload, DEFAULT_INITIAL_SILENCE_TIMEOUT_MS,
        DEFAULT_SILENCE_TIMEOUT_MS, PROMPT_MAX_BYTES, PROVIDER_HISTORY_MAX_BYTES,
    };

    #[derive(Debug, PartialEq, Eq)]
    struct FakeRuntime {
        name: &'static str,
        owned: bool,
    }

    fn fake_runtime(name: &'static str, owned: bool) -> FakeRuntime {
        FakeRuntime { name, owned }
    }

    fn run_fake_runtime_transaction<V>(
        current: Option<FakeRuntime>,
        starts: Vec<Result<FakeRuntime, &'static str>>,
        is_current: impl Fn() -> bool,
        prepare: impl FnOnce(&FakeRuntime) -> Result<V, String>,
    ) -> (RuntimeReplacement<FakeRuntime, V>, Vec<String>) {
        let events = RefCell::new(Vec::new());
        let mut starts = starts.into_iter();
        let result = replace_owned_runtime_transaction(
            current,
            ("requested", "old"),
            |runtime| runtime.owned,
            is_current,
            |runtime| {
                events.borrow_mut().push(format!("stop:{}", runtime.name));
                Ok(())
            },
            |spec| {
                events.borrow_mut().push(format!("start:{spec}"));
                starts.next().expect("fake startup result")
            },
            prepare,
        );
        assert!(
            starts.next().is_none(),
            "all fake startup results should be used"
        );
        (result, events.into_inner())
    }

    #[test]
    fn owned_runtime_transaction_stops_old_runtime_and_commits_requested_runtime() {
        let (result, events) = run_fake_runtime_transaction(
            Some(fake_runtime("old", true)),
            vec![Ok(fake_runtime("requested", true))],
            || true,
            |_| Ok("prepared"),
        );

        assert_eq!(
            result,
            RuntimeReplacement::Applied {
                runtime: fake_runtime("requested", true),
                value: "prepared",
            }
        );
        assert_eq!(events, ["stop:old", "start:requested"]);
    }

    #[test]
    fn failed_process_retirement_never_starts_replacement_or_restoration() {
        let starts = Cell::new(0);
        let result = replace_owned_runtime_transaction(
            Some(fake_runtime("old", true)),
            ("requested", "old"),
            |runtime| runtime.owned,
            || true,
            |_| Err(std::io::Error::other("synthetic_wait_failure")),
            |_| {
                starts.set(starts.get() + 1);
                Ok::<_, &'static str>(fake_runtime("unexpected", true))
            },
            |_| Ok(()),
        );
        assert_eq!(starts.get(), 0);
        assert_eq!(
            result,
            RuntimeReplacement::RestoreFailed {
                error: String::from("managed_process_retirement_failed"),
                restore_error: String::from("replacement_not_started"),
            }
        );
    }

    #[test]
    fn failed_retirement_after_preparation_error_does_not_restore() {
        let starts = Cell::new(0);
        let result = replace_owned_runtime_transaction(
            None,
            ("requested", "old"),
            |runtime: &FakeRuntime| runtime.owned,
            || true,
            |_| Err(std::io::Error::other("synthetic_wait_failure")),
            |_| {
                starts.set(starts.get() + 1);
                Ok::<_, &'static str>(fake_runtime("requested", true))
            },
            |_| Err::<(), _>(String::from("synthetic_prepare_failure")),
        );
        assert_eq!(starts.get(), 1);
        assert!(matches!(result, RuntimeReplacement::RestoreFailed { .. }));
    }

    #[test]
    fn owned_runtime_transaction_restores_old_runtime_after_requested_start_failure() {
        let (result, events) = run_fake_runtime_transaction(
            Some(fake_runtime("old", true)),
            vec![Err("requested failed"), Ok(fake_runtime("old", true))],
            || true,
            |_| Ok(()),
        );

        assert_eq!(
            result,
            RuntimeReplacement::Restored {
                runtime: fake_runtime("old", true),
                error: String::from("requested failed"),
            }
        );
        assert_eq!(events, ["stop:old", "start:requested", "start:old"]);
    }

    #[test]
    fn owned_runtime_transaction_restores_old_runtime_after_preparation_failure() {
        let (result, events) = run_fake_runtime_transaction(
            Some(fake_runtime("old", true)),
            vec![
                Ok(fake_runtime("requested", true)),
                Ok(fake_runtime("old", true)),
            ],
            || true,
            |_| Err::<(), _>(String::from("preparation failed")),
        );

        assert_eq!(
            result,
            RuntimeReplacement::PreparationRestored {
                runtime: fake_runtime("old", true),
                error: String::from("preparation failed"),
            }
        );
        assert_eq!(
            events,
            ["stop:old", "start:requested", "stop:requested", "start:old"]
        );
    }

    #[test]
    fn owned_runtime_transaction_reports_restore_failure() {
        let (result, events) = run_fake_runtime_transaction(
            Some(fake_runtime("old", true)),
            vec![Err("requested failed"), Err("old failed")],
            || true,
            |_| Ok(()),
        );

        assert_eq!(
            result,
            RuntimeReplacement::RestoreFailed {
                error: String::from("requested failed"),
                restore_error: String::from("old failed"),
            }
        );
        assert_eq!(events, ["stop:old", "start:requested", "start:old"]);
    }

    #[test]
    fn owned_runtime_transaction_rejects_external_runtime_without_mutation() {
        let (result, events) = run_fake_runtime_transaction(
            Some(fake_runtime("external", false)),
            vec![],
            || true,
            |_| Ok(()),
        );

        assert_eq!(
            result,
            RuntimeReplacement::RejectedExistingExternal {
                runtime: fake_runtime("external", false),
            }
        );
        assert!(events.is_empty());
    }

    #[test]
    fn owned_runtime_transaction_rejects_external_requested_runtime_from_empty_slot() {
        let prepared = Cell::new(false);

        let (result, events) = run_fake_runtime_transaction(
            None,
            vec![Ok(fake_runtime("requested", false))],
            || true,
            |_| {
                prepared.set(true);
                Ok(())
            },
        );

        assert_eq!(result, RuntimeReplacement::RejectedStartedExternal);
        assert_eq!(events, ["start:requested"]);
        assert!(!prepared.get());
    }

    #[test]
    fn owned_runtime_transaction_rejects_external_requested_runtime_after_stopping_owned_runtime() {
        let prepared = Cell::new(false);

        let (result, events) = run_fake_runtime_transaction(
            Some(fake_runtime("old", true)),
            vec![Ok(fake_runtime("requested", false))],
            || true,
            |_| {
                prepared.set(true);
                Ok(())
            },
        );

        assert_eq!(result, RuntimeReplacement::RejectedStartedExternal);
        assert_eq!(events, ["stop:old", "start:requested"]);
        assert!(!prepared.get());
    }

    #[test]
    fn owned_runtime_transaction_rejects_external_fallback_runtime() {
        let prepared = Cell::new(false);

        let (result, events) = run_fake_runtime_transaction(
            Some(fake_runtime("old", true)),
            vec![Err("requested failed"), Ok(fake_runtime("old", false))],
            || true,
            |_| {
                prepared.set(true);
                Ok(())
            },
        );

        assert_eq!(result, RuntimeReplacement::RejectedStartedExternal);
        assert_eq!(events, ["stop:old", "start:requested", "start:old"]);
        assert!(!prepared.get());
    }

    #[test]
    fn owned_runtime_transaction_preserves_preparation_failure_for_external_fallback() {
        let (result, events) = run_fake_runtime_transaction(
            Some(fake_runtime("old", true)),
            vec![
                Ok(fake_runtime("requested", true)),
                Ok(fake_runtime("old", false)),
            ],
            || true,
            |_| Err::<(), _>(String::from("persistence failed")),
        );

        assert_eq!(
            result,
            RuntimeReplacement::PreparationRejectedStartedExternal {
                error: String::from("persistence failed"),
            }
        );
        assert_eq!(
            events,
            ["stop:old", "start:requested", "stop:requested", "start:old"]
        );
    }

    #[test]
    fn owned_runtime_transaction_stops_requested_runtime_when_superseded_after_preparation() {
        let current_checks = Cell::new(0);

        let (result, events) = run_fake_runtime_transaction(
            Some(fake_runtime("old", true)),
            vec![Ok(fake_runtime("requested", true))],
            || {
                let check = current_checks.get();
                current_checks.set(check + 1);
                check == 0
            },
            |_| Ok(()),
        );

        assert_eq!(result, RuntimeReplacement::Superseded);
        assert_eq!(events, ["stop:old", "start:requested", "stop:requested"]);
    }

    #[test]
    fn tts_preparation_only_initializes_when_enabling_without_runtime() {
        assert!(tts_runtime_needs_initialization(true, false));
        assert!(!tts_runtime_needs_initialization(true, true));
        assert!(!tts_runtime_needs_initialization(false, false));
        assert!(!tts_runtime_needs_initialization(false, true));
    }

    #[test]
    fn speech_startup_metadata_reports_engines_without_model_paths_or_provider_inference() {
        let temp_dir = tempfile::tempdir().expect("synthetic app data directory");
        let _storage_root = super::test_storage::ScopedRoot::new(temp_dir.path().to_path_buf());
        let mut state = missing_llama_app_state(std::path::Path::new("/synthetic/private-models"));
        if let StartupStatePayload::Ready { capabilities, .. } =
            &mut *state.startup_state.lock().expect("startup state")
        {
            capabilities.push(CapabilityPayload {
                id: "tts",
                state: CapabilityStatePayload::Available,
                reason: String::from("ready"),
                actual_provider: Some("cuda"),
            });
        }
        let payload = serde_json::to_value(super::get_startup_state_from_state(&state))
            .expect("startup metadata should serialize");
        assert_eq!(payload["kind"], "ready");
        assert_eq!(
            payload["speech_services"]["stt"]["configured_engine"],
            "Parakeet"
        );
        assert_eq!(
            payload["speech_services"]["tts"]["configured_engine"],
            "Neural TTS"
        );
        for service in ["stt", "tts"] {
            for field in [
                "runtime_engine",
                "configured_model",
                "configured_voice",
                "configured_locale",
            ] {
                assert!(payload["speech_services"][service][field].is_null());
            }
        }
        assert!(!payload["speech_services"]
            .to_string()
            .contains("private-models"));

        state
            .runtime_config
            .as_mut()
            .expect("synthetic config")
            .capability_issues
            .push(voxgolem_core::config::CapabilityConfigIssue {
                capability: "tts",
                reason: String::from("synthetic configured asset is missing"),
            });
        let payload = serde_json::to_value(super::get_startup_state_from_state(&state))
            .expect("unavailable configured metadata should serialize");
        assert_eq!(
            payload["speech_services"]["tts"]["configured_engine"],
            "Neural TTS"
        );
        assert!(payload["speech_services"]["tts"]["runtime_engine"].is_null());

        state
            .runtime_config
            .as_mut()
            .expect("synthetic config")
            .capability_issues
            .push(voxgolem_core::config::CapabilityConfigIssue {
                capability: "tts",
                reason: String::from("not configured"),
            });
        let payload = serde_json::to_value(super::get_startup_state_from_state(&state))
            .expect("unconfigured metadata should serialize");
        assert!(payload["speech_services"]["tts"]["configured_engine"].is_null());
        state
            .runtime_config
            .as_mut()
            .expect("synthetic config")
            .capability_issues
            .push(voxgolem_core::config::CapabilityConfigIssue {
                capability: "parakeet",
                reason: String::from("not configured"),
            });
        let payload = serde_json::to_value(super::get_startup_state_from_state(&state))
            .expect("unconfigured recognition metadata should serialize");
        assert!(payload["speech_services"]["stt"]["configured_engine"].is_null());
        state.runtime_config = None;
        let payload = serde_json::to_value(super::get_startup_state_from_state(&state))
            .expect("missing metadata should serialize");
        assert!(payload.get("speech_services").is_none());
    }

    #[test]
    fn ipc_app_snapshot_maps_one_reachable_desktop_state() {
        let mut session = voxgolem_core::conversation::ConversationSession::execution_only(
            AssistantSettingsPayload {
                instant: InstantChoicePayload::CustomSolHigh,
                deep: AgentChoicePayload::OpenCodeSolHigh,
                review: AgentChoicePayload::CustomLuna6Low,
                deep_enabled: true,
                review_enabled: false,
                prefetch: true,
                completion: false,
            }
            .into(),
        );
        let execution = session
            .admit_with_context("request-1", "hello", Vec::new())
            .expect("prompt should be admitted");
        let startup = StartupStatePayload::Ready {
            cue_asset_paths: super::embedded_cue_asset_paths(),
            runtime_phase: RuntimePhasePayload::Sleeping,
            voice_input_available: false,
            voice_input_error: None,
            initial_silence_timeout_ms: DEFAULT_INITIAL_SILENCE_TIMEOUT_MS,
            silence_timeout_ms: DEFAULT_SILENCE_TIMEOUT_MS,
            selected_response_profile: ResponseProfilePayload::Quality,
            supported_response_profiles: vec![
                ResponseProfilePayload::Fast,
                ResponseProfilePayload::Quality,
            ],
            prompt_cancellation_available: true,
            tts_enabled: true,
            tts_output_gain_db: 3.0,
            capabilities: vec![
                CapabilityPayload {
                    id: "custom_provider",
                    state: CapabilityStatePayload::Available,
                    reason: String::from("ready"),
                    actual_provider: Some("cpu"),
                },
                CapabilityPayload {
                    id: "opencode",
                    state: CapabilityStatePayload::Failed,
                    reason: String::from("not running"),
                    actual_provider: None,
                },
            ],
        };

        let snapshot = build_ipc_app_snapshot(
            session.session_id().0.into(),
            Vec::new(),
            session.active_summary().as_ref().map(Into::into),
            None,
            session.policy(),
            voxgolem_core::runtime::RuntimePhase::Executing,
            &startup,
            ResponseProfilePayload::Quality,
            UiPreferencesState {
                theme: UiThemePayload::Light,
                text_size: UiTextSizePayload::Large,
            },
            super::NetworkPreferences {
                web_enabled: false,
                speech_network_fallback: false,
                fast_mode: false,
                speech_language: super::validated_ipc_text("synthetic-language"),
                speech_tts_provider: super::validated_ipc_text("synthetic-tts"),
                speech_tts_voice: super::validated_ipc_text("synthetic-voice"),
            },
        );

        assert_eq!(snapshot.session_id.as_str(), "1");
        assert_eq!(
            snapshot
                .active_request
                .as_ref()
                .expect("active request")
                .execution_id
                .generation
                .as_str(),
            execution.execution_id.generation.0.to_string()
        );
        assert_eq!(
            snapshot.runtime_phase,
            voxgolem_core::ipc::RuntimePhase::Executing
        );
        assert_eq!(
            snapshot.preferences.response_profile,
            voxgolem_core::ipc::ResponseProfile::Quality
        );
        assert!(snapshot.preferences.tts_enabled);
        assert!(!snapshot.preferences.web_enabled);
        assert!(!snapshot.preferences.speech_network_fallback);
        assert_eq!(
            snapshot.preferences.speech_language.as_str(),
            "synthetic-language"
        );
        assert_eq!(
            snapshot.preferences.speech_tts_provider.as_str(),
            "synthetic-tts"
        );
        assert_eq!(
            snapshot.preferences.speech_tts_voice.as_str(),
            "synthetic-voice"
        );
        assert_eq!(
            snapshot.preferences.ui_theme,
            voxgolem_core::ipc::UiTheme::Light
        );
        assert_eq!(
            snapshot.preferences.ui_text_size,
            voxgolem_core::ipc::UiTextSize::Large
        );
        assert_eq!(snapshot.capabilities.len(), 2);
        assert_eq!(
            snapshot.model_options.len(),
            InstantChoicePayload::ALL.len()
        );
        let model_option = |id: &str| {
            snapshot
                .model_options
                .iter()
                .find(|option| option.id.as_str() == id)
                .unwrap_or_else(|| panic!("missing model option {id}"))
        };
        assert!(model_option("custom-sol-low").available);
        assert!(model_option("custom-luna-none").available);
        let opencode_option = model_option("opencode-sol-high");
        assert!(!opencode_option.available);
        assert_eq!(
            opencode_option
                .unavailable_reason
                .as_ref()
                .expect("unavailable reason")
                .as_str(),
            "not running"
        );
    }

    #[test]
    fn app_snapshot_waits_for_an_atomic_lifecycle_publication() {
        let state = std::sync::Arc::new(build_nonfatal_config_error_app_state(
            default_voice_pipeline_config(),
            super::embedded_cue_asset_paths(),
            String::from("not configured"),
        ));
        let lifecycle = state.lifecycle_gate.lock().expect("lifecycle gate");
        let (started_tx, started_rx) = std::sync::mpsc::channel();
        let (snapshot_tx, snapshot_rx) = std::sync::mpsc::channel();
        let snapshot_state = std::sync::Arc::clone(&state);
        let snapshot_thread = std::thread::spawn(move || {
            started_tx.send(()).expect("started signal");
            snapshot_tx
                .send(get_app_snapshot_from_state(&snapshot_state))
                .expect("snapshot result");
        });
        started_rx.recv().expect("snapshot attempt should start");
        assert!(snapshot_rx.recv_timeout(Duration::from_millis(20)).is_err());

        let mut session = state
            .conversation_session
            .lock()
            .expect("conversation session");
        session.reset();
        let mut policy = session.policy().clone();
        policy.instant_model = voxgolem_core::assistant::InstantModel::LocalQuality;
        session
            .replace_policy(policy)
            .expect("idle session should accept policy");
        drop(session);
        state.ui_preferences.lock().expect("UI preferences").theme = UiThemePayload::Light;
        *state
            .selected_response_profile
            .lock()
            .expect("response profile") = ResponseProfilePayload::Quality;
        if let StartupStatePayload::Ready { tts_enabled, .. } =
            &mut *state.startup_state.lock().expect("startup state")
        {
            *tts_enabled = true;
        }
        drop(lifecycle);

        let snapshot = snapshot_rx
            .recv_timeout(Duration::from_secs(1))
            .expect("snapshot should finish")
            .expect("snapshot should be valid");
        snapshot_thread.join().expect("snapshot thread");
        assert_eq!(snapshot.session_id.as_str(), "0");
        assert_eq!(
            snapshot.preferences.response_profile,
            voxgolem_core::ipc::ResponseProfile::Quality
        );
        assert_eq!(
            snapshot.preferences.ui_theme,
            voxgolem_core::ipc::UiTheme::Light
        );
        assert!(snapshot.preferences.tts_enabled);
    }

    #[test]
    fn assistant_settings_command_payload_preserves_explicit_network_policy() {
        let input = serde_json::json!({
            "instant": "local-fast", "deep": "opencode-sol-high", "review": "opencode-sol-high",
            "deep_enabled": false, "review_enabled": false, "prefetch": false, "completion": false,
            "web_enabled": false, "speech_network_fallback": false,
            "speech_language": "en-AU", "speech_tts_provider": "synthetic-engine", "speech_tts_voice": "synthetic-voice"
        });
        let parsed: super::AssistantSettingsCommandPayload = serde_json::from_value(input).unwrap();
        let returned = serde_json::to_value(parsed).unwrap();
        assert_eq!(returned["web_enabled"], false);
        assert_eq!(returned["speech_network_fallback"], false);
        assert_eq!(returned["speech_language"], "en-AU");
    }

    #[test]
    fn canonical_preferences_publish_and_persist_as_one_zero_asset_state() {
        let temp_dir = tempfile::tempdir().expect("temp dir should be created");
        let _storage_root = super::test_storage::ScopedRoot::new(temp_dir.path().to_path_buf());
        let state = build_nonfatal_config_error_app_state(
            default_voice_pipeline_config(),
            super::embedded_cue_asset_paths(),
            String::from("not configured"),
        );
        let mut requested = get_app_snapshot_from_state(&state)
            .expect("initial snapshot")
            .preferences;
        requested.completion = false;
        requested.web_enabled = false;
        requested.speech_network_fallback = false;
        requested.speech_language = super::validated_ipc_text("synthetic-language");
        requested.speech_tts_provider = super::validated_ipc_text("synthetic-tts");
        requested.speech_tts_voice = super::validated_ipc_text("synthetic-voice");
        requested.ui_theme = voxgolem_core::ipc::UiTheme::Light;
        requested.ui_text_size = voxgolem_core::ipc::UiTextSize::ExtraLarge;

        let accepted =
            tauri::async_runtime::block_on(set_preferences_from_state(requested.clone(), &state))
                .expect("zero-asset preferences should update");
        let snapshot = get_app_snapshot_from_state(&state).expect("updated snapshot");
        let persisted = load_persisted_state().expect("updated state should reload");

        assert_eq!(accepted, requested);
        assert_eq!(snapshot.preferences, requested);
        assert_eq!(persisted, PersistedState::from(&requested));
    }

    #[test]
    fn canonical_themes_round_trip_publication_storage_and_restart() {
        use voxgolem_core::ipc::UiTheme;
        let directory = tempfile::tempdir().unwrap();
        let _root = super::test_storage::ScopedRoot::new(directory.path().to_path_buf());
        let state = build_nonfatal_config_error_app_state(
            default_voice_pipeline_config(),
            super::embedded_cue_asset_paths(),
            "synthetic".into(),
        );
        let mut requested = get_app_snapshot_from_state(&state).unwrap().preferences;
        assert_eq!(requested.ui_theme, UiTheme::Dark);
        for theme in [UiTheme::Light, UiTheme::Dark] {
            requested.ui_theme = theme;
            let accepted = tauri::async_runtime::block_on(set_preferences_from_state(
                requested.clone(),
                &state,
            ))
            .unwrap();
            assert_eq!(accepted.ui_theme, theme);
            assert_eq!(
                get_app_snapshot_from_state(&state)
                    .unwrap()
                    .preferences
                    .ui_theme,
                theme
            );
            assert_eq!(
                load_persisted_state().unwrap(),
                PersistedState::from(&requested)
            );
            let restarted = build_nonfatal_config_error_app_state(
                default_voice_pipeline_config(),
                super::embedded_cue_asset_paths(),
                "synthetic".into(),
            );
            assert_eq!(
                get_app_snapshot_from_state(&restarted)
                    .unwrap()
                    .preferences
                    .ui_theme,
                theme
            );
        }
    }

    #[test]
    fn canonical_preferences_disable_tts_in_the_same_publication() {
        let temp_dir = tempfile::tempdir().expect("temp dir should be created");
        let _storage_root = super::test_storage::ScopedRoot::new(temp_dir.path().to_path_buf());
        let state = build_nonfatal_config_error_app_state(
            default_voice_pipeline_config(),
            super::embedded_cue_asset_paths(),
            String::from("not configured"),
        );
        if let StartupStatePayload::Ready { tts_enabled, .. } =
            &mut *state.startup_state.lock().expect("startup state")
        {
            *tts_enabled = true;
        }
        let mut requested = get_app_snapshot_from_state(&state)
            .expect("initial snapshot")
            .preferences;
        requested.tts_enabled = false;

        let playback_id = state
            .tts_audio_playback
            .reserve(voxgolem_audio::playback::PlaybackPurpose::Speech)
            .unwrap();
        register_tts_playback(&state.tts_playback, playback_id).unwrap();

        let accepted =
            tauri::async_runtime::block_on(set_preferences_from_state(requested.clone(), &state))
                .expect("TTS should disable without preparing a runtime");
        let snapshot = get_app_snapshot_from_state(&state).expect("updated snapshot");
        let persisted = load_persisted_state().expect("updated state should reload");

        assert_eq!(accepted, requested);
        assert_eq!(snapshot.preferences, requested);
        assert_eq!(persisted.tts_enabled, Some(false));
        assert!(state.tts_playback.lock().unwrap().current_id.is_none());
        assert!(super::ensure_tts_playback_current(&state.tts_playback, playback_id).is_err());
        assert!(!state
            .tts_audio_playback
            .owns(
                playback_id,
                voxgolem_audio::playback::PlaybackPurpose::Speech
            )
            .unwrap());
        assert!(state
            .tts_audio_playback
            .reserve(voxgolem_audio::playback::PlaybackPurpose::Cue)
            .is_ok());
    }

    #[test]
    fn startup_config_failure_does_not_publish_private_parser_input() {
        let directory = tempfile::tempdir().unwrap();
        let _storage_root = super::test_storage::ScopedRoot::new(directory.path().to_path_buf());
        let path = directory.path().join("synthetic-private-config-path.toml");
        std::fs::write(&path, "web_enabled = \"synthetic-private-source\"").unwrap();
        let error = voxgolem_core::config::load_runtime_config(Some(&path)).unwrap_err();
        let state = build_nonfatal_config_error_app_state(
            default_voice_pipeline_config(),
            super::embedded_cue_asset_paths(),
            error.to_string(),
        );
        let startup = state.startup_state.lock().unwrap();
        let super::StartupStatePayload::Ready {
            voice_input_available,
            voice_input_error,
            capabilities,
            ..
        } = &*startup
        else {
            panic!("config failure should leave the shell usable");
        };
        assert!(!voice_input_available);
        assert!(voice_input_error
            .as_ref()
            .unwrap()
            .contains("failed to parse config file"));
        let published = serde_json::to_string(&*startup).unwrap();
        assert!(!published.contains("synthetic-private"));
        assert!(!published.contains(&directory.path().display().to_string()));
        assert!(!capabilities.is_empty());
    }

    #[test]
    fn persisted_state_parser_errors_do_not_expose_private_source() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("synthetic-private-state-path.toml");
        let store = super::state_store::StateStore::new(path.clone());
        for contents in [
            "synthetic_private_key = \"synthetic-private-source\"\n[",
            "web_enabled = \"synthetic-private-source\"",
            "synthetic_private_source_key = true",
            "selected_response_profile = \"synthetic-private-source\"",
        ] {
            std::fs::write(&path, contents).unwrap();
            let error = super::parse_persisted_state(contents).unwrap_err();
            assert_eq!(error, "invalid state.toml: invalid TOML or state schema");
            assert_eq!(store.load().unwrap_err(), error);
        }
    }

    #[test]
    fn network_preferences_default_from_config_and_saved_settings_override_without_resetting_old_payloads(
    ) {
        let old = super::parse_persisted_state("").unwrap();
        assert_eq!(
            super::resolve_network_preferences(true, &old),
            super::NetworkPreferences::default()
        );
        assert!(!super::resolve_network_preferences(false, &old).web_enabled);
        for web in [false, true] {
            for speech in [false, true] {
                let persisted = super::parse_persisted_state(&format!(
                    "web_enabled = {web}\nspeech_network_fallback = {speech}\n"
                ))
                .unwrap();
                let resolved = super::resolve_network_preferences(!web, &persisted);
                assert_eq!(resolved.web_enabled, web);
                assert_eq!(resolved.speech_network_fallback, speech);
            }
        }
    }

    #[test]
    fn persisted_speech_choices_round_trip_through_the_real_toml_path_with_escaping_and_byte_bounds(
    ) {
        for value in [
            "synthetic \"quoted\" \\ voice\n界🧪".to_owned(),
            "🧪".repeat(128),
        ] {
            let choice = super::SpeechChoice::new(value).unwrap();
            let state = PersistedState {
                web_enabled: Some(false),
                speech_network_fallback: Some(false),
                speech_language: choice.clone(),
                speech_tts_provider: choice.clone(),
                speech_tts_voice: choice,
                ..PersistedState::default()
            };
            let wire = super::serialize_persisted_state(&state).unwrap();
            let parsed = super::parse_persisted_state(&wire).unwrap();
            assert_eq!(parsed, state);
            let resolved = super::resolve_network_preferences(true, &parsed);
            assert_eq!(resolved.speech_language, state.speech_language);
            assert_eq!(resolved.speech_tts_provider, state.speech_tts_provider);
            assert_eq!(resolved.speech_tts_voice, state.speech_tts_voice);
            assert!(!resolved.web_enabled);
            assert!(!resolved.speech_network_fallback);
        }
        for field in ["speech_language", "speech_tts_provider", "speech_tts_voice"] {
            for invalid in [
                "true".to_owned(),
                "1".to_owned(),
                "[]".to_owned(),
                "null".to_owned(),
                format!("\"{}\"", "🧪".repeat(129)),
            ] {
                assert!(
                    super::parse_persisted_state(&format!("{field} = {invalid}\n")).is_err(),
                    "{field} must retain its bounded string contract"
                );
            }
        }
    }

    #[test]
    fn legacy_speech_choices_default_independently_without_erasing_a_saved_sibling() {
        assert_eq!(
            super::serialize_persisted_state(&PersistedState::default()).unwrap(),
            ""
        );
        let empty =
            super::resolve_network_preferences(true, &super::parse_persisted_state("").unwrap());
        assert!(empty.speech_language.as_str().is_empty());
        assert!(empty.speech_tts_provider.as_str().is_empty());
        assert!(empty.speech_tts_voice.as_str().is_empty());
        for field in ["speech_language", "speech_tts_provider", "speech_tts_voice"] {
            let state = super::parse_persisted_state(&format!("web_enabled = false\nspeech_network_fallback = false\n{field} = \"synthetic-saved-choice\"\n")).unwrap();
            let resolved = super::resolve_network_preferences(true, &state);
            for (name, choice) in [
                ("speech_language", resolved.speech_language),
                ("speech_tts_provider", resolved.speech_tts_provider),
                ("speech_tts_voice", resolved.speech_tts_voice),
            ] {
                assert_eq!(
                    choice.as_str(),
                    if name == field {
                        "synthetic-saved-choice"
                    } else {
                        ""
                    }
                );
            }
            assert!(!resolved.web_enabled);
            assert!(!resolved.speech_network_fallback);
        }
    }

    #[test]
    fn unrelated_saved_preferences_preserve_bounded_speech_choices_and_network_flags() {
        let root = tempfile::tempdir().unwrap();
        let _storage_root = super::test_storage::ScopedRoot::new(root.path().to_path_buf());
        let saved = PersistedState {
            web_enabled: Some(false),
            speech_network_fallback: Some(false),
            speech_language: super::validated_ipc_text("synthetic-language"),
            speech_tts_provider: super::validated_ipc_text("synthetic-tts"),
            speech_tts_voice: super::validated_ipc_text("synthetic \"voice\" \\ 界"),
            ..PersistedState::default()
        };
        persist_state(saved.clone()).unwrap();
        super::persist_tts_enabled(false).unwrap();
        super::persist_ui_theme(UiThemePayload::Light).unwrap();
        super::persist_selected_response_profile(ResponseProfilePayload::Quality).unwrap();
        let reloaded = load_persisted_state().unwrap();
        assert_eq!(reloaded.speech_language, saved.speech_language);
        assert_eq!(reloaded.speech_tts_provider, saved.speech_tts_provider);
        assert_eq!(reloaded.speech_tts_voice, saved.speech_tts_voice);
        assert_eq!(reloaded.web_enabled, saved.web_enabled);
        assert_eq!(
            reloaded.speech_network_fallback,
            saved.speech_network_fallback
        );
    }

    #[test]
    fn canonical_preferences_wait_for_warming_tts_before_snapshotting() {
        let temp_dir = tempfile::tempdir().expect("temp dir should be created");
        let _storage_root = super::test_storage::ScopedRoot::new(temp_dir.path().to_path_buf());
        let state = Arc::new(build_nonfatal_config_error_app_state(
            default_voice_pipeline_config(),
            super::embedded_cue_asset_paths(),
            String::from("not configured"),
        ));
        let tts_operation = tauri::async_runtime::block_on(state.tts_operation_lock.lock());
        let requested = get_app_snapshot_from_state(&state)
            .expect("initial snapshot")
            .preferences;
        let (started_tx, started_rx) = std::sync::mpsc::channel();
        let (result_tx, result_rx) = std::sync::mpsc::channel();
        let command_state = Arc::clone(&state);
        let command = super::spawn_runtime_worker(move || {
            started_tx.send(()).expect("command start");
            result_tx
                .send(tauri::async_runtime::block_on(set_preferences_from_state(
                    requested,
                    &command_state,
                )))
                .expect("command result");
        });
        started_rx.recv().expect("command should start");
        assert!(result_rx.recv_timeout(Duration::from_millis(20)).is_err());
        if let StartupStatePayload::Ready { tts_enabled, .. } =
            &mut *state.startup_state.lock().expect("startup state")
        {
            *tts_enabled = true;
        }
        drop(tts_operation);
        let accepted = result_rx
            .recv_timeout(Duration::from_secs(1))
            .expect("command should finish")
            .expect("canonical preferences should disable warmed TTS");
        command.join().expect("command thread");
        let snapshot = get_app_snapshot_from_state(&state).expect("updated snapshot");

        assert!(!accepted.tts_enabled);
        assert!(!snapshot.preferences.tts_enabled);
    }

    #[test]
    fn canonical_preference_errors_hide_local_details_and_remain_bounded() {
        let path_error = preference_command_error(
            voxgolem_core::ipc::CommandErrorCode::Internal,
            "failed at /home/private/model",
        );
        let oversized_error = preference_command_error(
            voxgolem_core::ipc::CommandErrorCode::Unavailable,
            "x".repeat(600),
        );

        assert_eq!(
            path_error.code(),
            voxgolem_core::ipc::CommandErrorCode::Internal
        );
        assert!(!path_error.message().contains("/home/private/model"));
        assert!(
            oversized_error.message().len() <= voxgolem_core::ipc::CommandError::MAX_MESSAGE_BYTES
        );
    }

    #[test]
    fn canonical_preferences_reject_mismatched_local_model_and_profile() {
        let state = build_nonfatal_config_error_app_state(
            default_voice_pipeline_config(),
            super::embedded_cue_asset_paths(),
            String::from("not configured"),
        );
        let previous = get_app_snapshot_from_state(&state)
            .expect("initial snapshot")
            .preferences;
        let mut requested = previous.clone();
        requested.response_profile = voxgolem_core::ipc::ResponseProfile::Quality;

        let error = tauri::async_runtime::block_on(set_preferences_from_state(requested, &state))
            .expect_err("mismatched local preferences should be rejected");

        assert_eq!(
            error.code(),
            voxgolem_core::ipc::CommandErrorCode::InvalidInput
        );
        assert_eq!(
            get_app_snapshot_from_state(&state)
                .expect("unchanged snapshot")
                .preferences,
            previous
        );
    }

    #[test]
    fn canonical_completion_cleanup_invalidates_prefetch() {
        let state = build_nonfatal_config_error_app_state(
            default_voice_pipeline_config(),
            super::embedded_cue_asset_paths(),
            String::from("not configured"),
        );
        let publication_state = super::PreferencePublicationState::new(&state);
        let before = state.prefetch_generation.load(Ordering::SeqCst);
        *state.completion_update_guard.lock().unwrap() = Some(
            begin_update_sensitive_operation(&state.update_installation_gate)
                .expect("reserve synthetic completion lease"),
        );

        super::clear_disabled_completion_after_publication(&publication_state)
            .expect("completion cleanup should succeed");

        assert_eq!(state.prefetch_generation.load(Ordering::SeqCst), before + 1);
        assert!(state.completion_update_guard.lock().unwrap().is_none());
        assert!(state.update_installation_gate.try_write().is_ok());
    }

    #[test]
    fn shutdown_closes_prompt_admission_before_any_request_mutation() {
        let state = build_nonfatal_config_error_app_state(
            default_voice_pipeline_config(),
            super::embedded_cue_asset_paths(),
            String::from("synthetic unavailable assets"),
        );
        let phase = super::current_runtime_phase(&state.voice_pipeline_state).unwrap();
        assert!(super::begin_exit_cleanup(&state));
        let result = super::begin_registered_assistant_request(
            &state,
            "synthetic-after-exit",
            "Synthetic question",
            super::CompletionSource::Typed,
        );
        let admitted = result.is_ok();
        drop(result);
        assert!(
            !admitted,
            "exit must close canonical and physical admission"
        );
        assert!(!state
            .conversation_session
            .lock()
            .unwrap()
            .has_active_execution());
        assert!(state.active_prompt.lock().unwrap().is_none());
        assert_eq!(
            super::current_runtime_phase(&state.voice_pipeline_state).unwrap(),
            phase
        );
        assert_eq!(state.active_prompt_generation.load(Ordering::Acquire), 0);
    }

    #[test]
    fn canonical_runtime_publication_rechecks_shutdown_inside_lifecycle_gate() {
        let state = build_nonfatal_config_error_app_state(
            default_voice_pipeline_config(),
            super::embedded_cue_asset_paths(),
            String::from("not configured"),
        );
        let preferences = get_app_snapshot_from_state(&state)
            .expect("initial snapshot")
            .preferences;
        let previous_ui = *state.ui_preferences.lock().expect("UI preferences");
        state
            .settings_publication_in_progress
            .store(true, Ordering::Release);
        let publication = super::SettingsPublicationGuard {
            in_progress: Arc::clone(&state.settings_publication_in_progress),
            armed: true,
        };
        let token = super::RuntimePublicationToken {
            exit_cleanup_started: Arc::new(AtomicBool::new(true)),
            switch_generation: Arc::new(AtomicU64::new(4)),
            expected_generation: 4,
        };

        let error = super::publish_validated_preferences(
            &super::PreferencePublicationState::new(&state),
            &preferences,
            AssistantSettingsPayload::from(&preferences),
            ResponseProfilePayload::Fast,
            UiPreferencesState {
                theme: UiThemePayload::Light,
                text_size: UiTextSizePayload::ExtraLarge,
            },
            false,
            false,
            None,
            None,
            None,
            Some(&token),
            publication,
        )
        .expect_err("shutdown should supersede final publication");

        assert_eq!(error.code(), voxgolem_core::ipc::CommandErrorCode::Busy);
        assert_eq!(
            *state.ui_preferences.lock().expect("UI preferences"),
            previous_ui
        );
        assert!(!state
            .settings_publication_in_progress
            .load(Ordering::Acquire));
    }

    #[test]
    fn canonical_non_profile_publication_rechecks_shutdown_inside_lifecycle_gate() {
        let state = build_nonfatal_config_error_app_state(
            default_voice_pipeline_config(),
            super::embedded_cue_asset_paths(),
            String::from("not configured"),
        );
        let preferences = get_app_snapshot_from_state(&state)
            .expect("initial snapshot")
            .preferences;
        let previous_ui = *state.ui_preferences.lock().expect("UI preferences");
        state.exit_cleanup_started.store(true, Ordering::SeqCst);
        state
            .settings_publication_in_progress
            .store(true, Ordering::Release);
        let publication = super::SettingsPublicationGuard {
            in_progress: Arc::clone(&state.settings_publication_in_progress),
            armed: true,
        };

        let error = super::publish_validated_preferences(
            &super::PreferencePublicationState::new(&state),
            &preferences,
            AssistantSettingsPayload::from(&preferences),
            ResponseProfilePayload::Fast,
            UiPreferencesState {
                theme: UiThemePayload::Light,
                text_size: UiTextSizePayload::ExtraLarge,
            },
            false,
            false,
            None,
            None,
            None,
            None,
            publication,
        )
        .expect_err("shutdown should supersede non-profile publication");

        assert_eq!(error.code(), voxgolem_core::ipc::CommandErrorCode::Busy);
        assert_eq!(
            *state.ui_preferences.lock().expect("UI preferences"),
            previous_ui
        );
        assert!(!state
            .settings_publication_in_progress
            .load(Ordering::Acquire));
    }

    #[test]
    fn failed_native_tts_publication_keeps_the_canonical_snapshot_unchanged() {
        let state = build_nonfatal_config_error_app_state(
            default_voice_pipeline_config(),
            super::embedded_cue_asset_paths(),
            "synthetic".into(),
        );
        let previous = get_app_snapshot_from_state(&state).unwrap();
        let mut preferences = previous.preferences.clone();
        preferences.prefetch = !preferences.prefetch;
        preferences.tts_enabled = true;
        state.tts_audio_playback.shutdown();
        state
            .settings_publication_in_progress
            .store(true, Ordering::Release);
        let publication = super::SettingsPublicationGuard {
            in_progress: Arc::clone(&state.settings_publication_in_progress),
            armed: true,
        };
        let error = super::publish_validated_preferences(
            &super::PreferencePublicationState::new(&state),
            &preferences,
            AssistantSettingsPayload::from(&preferences),
            ResponseProfilePayload::Quality,
            UiPreferencesState {
                theme: UiThemePayload::Light,
                text_size: UiTextSizePayload::ExtraLarge,
            },
            true,
            true,
            None,
            None,
            None,
            None,
            publication,
        )
        .expect_err("closed native playback must reject publication");
        assert_eq!(error.code(), voxgolem_core::ipc::CommandErrorCode::Internal);
        assert_eq!(get_app_snapshot_from_state(&state).unwrap(), previous);
        assert_eq!(
            state.assistant_settings_generation.load(Ordering::Acquire),
            0
        );
        assert!(!state
            .settings_publication_in_progress
            .load(Ordering::Acquire));
    }

    #[test]
    fn canonical_non_profile_shutdown_after_write_restores_exact_previous_state() {
        let temp_dir = tempfile::tempdir().expect("temp dir should be created");
        let _storage_root = super::test_storage::ScopedRoot::new(temp_dir.path().to_path_buf());
        let state = Arc::new(build_nonfatal_config_error_app_state(
            default_voice_pipeline_config(),
            super::embedded_cue_asset_paths(),
            String::from("not configured"),
        ));
        let previous = get_app_snapshot_from_state(&state)
            .expect("initial snapshot")
            .preferences;
        persist_validated_preferences(&previous).expect("previous preferences should persist");
        let state_path = response_profile_state_path().expect("state path");
        let state_file_lock = lock_persisted_state_file(&state_path).expect("state file lock");
        let mut requested = previous.clone();
        requested.ui_theme = voxgolem_core::ipc::UiTheme::Light;
        let (result_tx, result_rx) = std::sync::mpsc::channel();
        let command_state = Arc::clone(&state);
        let command = super::spawn_runtime_worker(move || {
            result_tx
                .send(tauri::async_runtime::block_on(set_preferences_from_state(
                    requested,
                    &command_state,
                )))
                .expect("command result");
        });
        let deadline = std::time::Instant::now() + Duration::from_secs(1);
        while !state
            .settings_publication_in_progress
            .load(Ordering::Acquire)
        {
            assert!(
                std::time::Instant::now() < deadline,
                "command did not reserve publication"
            );
            std::thread::yield_now();
        }
        assert!(begin_exit_cleanup(&state));
        drop(state_file_lock);
        let error = result_rx
            .recv_timeout(Duration::from_secs(1))
            .expect("command should finish")
            .expect_err("exit should supersede preference publication");
        command.join().expect("command thread");
        let snapshot = get_app_snapshot_from_state(&state).expect("unchanged snapshot");
        let persisted = load_persisted_state().expect("restored persisted state");

        assert_eq!(error.code(), voxgolem_core::ipc::CommandErrorCode::Busy);
        assert_eq!(snapshot.preferences, previous);
        assert_eq!(persisted, PersistedState::from(&previous));
    }

    #[test]
    fn exit_reservation_waits_for_the_lifecycle_publication_boundary() {
        let state = Arc::new(build_nonfatal_config_error_app_state(
            default_voice_pipeline_config(),
            super::embedded_cue_asset_paths(),
            String::from("not configured"),
        ));
        let lifecycle = state.lifecycle_gate.lock().expect("lifecycle gate");
        let (result_tx, result_rx) = std::sync::mpsc::channel();
        let exit_state = Arc::clone(&state);
        let exit = std::thread::spawn(move || {
            result_tx
                .send(begin_exit_cleanup(&exit_state))
                .expect("exit result");
        });

        assert!(result_rx.recv_timeout(Duration::from_millis(20)).is_err());
        drop(lifecycle);
        assert!(result_rx
            .recv_timeout(Duration::from_secs(1))
            .expect("exit should reserve cleanup"));
        exit.join().expect("exit thread");
        assert!(state.exit_cleanup_started.load(Ordering::SeqCst));
    }

    #[test]
    fn canonical_persistence_failure_does_not_publish_preferences() {
        let temp_dir = tempfile::tempdir().expect("temp dir should be created");
        let invalid_appdata = temp_dir.path().join("not-a-directory");
        fs::write(&invalid_appdata, b"file").expect("invalid APPDATA fixture");
        let _storage_root = super::test_storage::ScopedRoot::new(temp_dir.path().to_path_buf());
        let state = build_nonfatal_config_error_app_state(
            default_voice_pipeline_config(),
            super::embedded_cue_asset_paths(),
            String::from("not configured"),
        );
        let previous = get_app_snapshot_from_state(&state)
            .expect("initial snapshot")
            .preferences;
        // Keep the real conversation DB available while independently failing
        // preferences persistence; the snapshot no longer hides storage failure.
        let _invalid_preferences_root = super::test_storage::ScopedRoot::new(invalid_appdata);
        let mut requested = previous.clone();
        requested.ui_theme = voxgolem_core::ipc::UiTheme::Light;

        let error = tauri::async_runtime::block_on(set_preferences_from_state(requested, &state))
            .expect_err("invalid persistence directory should reject the update");
        let snapshot = get_app_snapshot_from_state(&state).expect("unchanged snapshot");

        assert_eq!(error.code(), voxgolem_core::ipc::CommandErrorCode::Internal);
        assert_eq!(snapshot.preferences, previous);
        assert!(!state
            .settings_publication_in_progress
            .load(Ordering::Acquire));
    }

    #[test]
    fn canonical_preferences_preserve_incompatible_persisted_state_bytes() {
        let cases = [
            "unknown_field = true\n",
            "[future]\nvalue = 1\n",
            "ui_theme = \"dark\"\nui_theme = \"light\"\n",
            "ui_theme =\n",
            "tts_enabled = \"true\"\n",
        ];
        for (index, contents) in cases.into_iter().enumerate() {
            let temp_dir = tempfile::tempdir().expect("temp dir should be created");
            let _storage_root = super::test_storage::ScopedRoot::new(temp_dir.path().to_path_buf());
            let state_path = response_profile_state_path().expect("state path");
            fs::create_dir_all(state_path.parent().expect("state parent"))
                .expect("state directory");
            fs::write(&state_path, contents).expect("incompatible state fixture");
            let state = build_nonfatal_config_error_app_state(
                default_voice_pipeline_config(),
                super::embedded_cue_asset_paths(),
                String::from("not configured"),
            );
            let mut requested = get_app_snapshot_from_state(&state)
                .expect("initial snapshot")
                .preferences;
            requested.ui_theme = match requested.ui_theme {
                voxgolem_core::ipc::UiTheme::Light => voxgolem_core::ipc::UiTheme::Dark,
                voxgolem_core::ipc::UiTheme::Dark => voxgolem_core::ipc::UiTheme::Light,
            };

            let result =
                tauri::async_runtime::block_on(set_preferences_from_state(requested, &state));
            let Err(error) = result else {
                panic!("case {index} should reject incompatible state");
            };

            assert_eq!(error.code(), voxgolem_core::ipc::CommandErrorCode::Internal);
            assert_eq!(
                fs::read(&state_path).expect("state bytes"),
                contents.as_bytes()
            );
        }
    }

    fn missing_llama_app_state(root: &std::path::Path) -> super::AppState {
        let mut state = build_nonfatal_config_error_app_state(
            default_voice_pipeline_config(),
            super::embedded_cue_asset_paths(),
            String::from("not configured"),
        );
        let missing_server = root.join("missing-llama-server");
        let fast_model = root.join("fast.gguf");
        let quality_model = root.join("quality.gguf");
        state.runtime_config = Some(voxgolem_core::config::RuntimeConfig {
            file_tools: Default::default(),
            web_enabled: true,
            wake_word_model_path: root.join("wake.onnx"),
            parakeet_model_dir: root.join("parakeet"),
            silero_vad_model: root.join("vad.onnx"),
            initial_silence_timeout_ms: DEFAULT_INITIAL_SILENCE_TIMEOUT_MS,
            silence_timeout_ms: DEFAULT_SILENCE_TIMEOUT_MS,
            wake_word_detection_threshold: 0.5,
            local_tts: voxgolem_core::config::LocalTtsConfig {
                endpoint: String::from("http://127.0.0.1:8765"),
                voice: String::new(),
                start_command: Vec::new(),
                enabled: false,
                max_duration_s: 300,
                output_gain_db: 3.0,
            },
            logging: voxgolem_core::config::LoggingConfig { enabled: false },
            telemetry: voxgolem_core::config::TelemetryConfig {
                enabled: false,
                max_bytes: 10 * 1024 * 1024,
                backup_count: 3,
            },
            response_backend: voxgolem_core::config::ResponseBackendConfig::LlamaCpp {
                server_path: missing_server.clone(),
                host: String::from("127.0.0.1"),
                port: 65_300,
                fast_model_path: fast_model.clone(),
                quality_model_path: Some(quality_model.clone()),
            },
            opencode: None,
            llama_cpp: Some(voxgolem_core::config::LlamaCppConfig {
                server_path: missing_server,
                host: String::from("127.0.0.1"),
                port: 65_300,
                fast_model_path: fast_model,
                quality_model_path: Some(quality_model),
                inference_provider: voxgolem_core::config::InferencePolicy::Auto,
            }),
            custom_openai: None,
            completion: None,
            capability_issues: Vec::new(),
        });
        state.supported_response_profiles = vec![
            ResponseProfilePayload::Fast,
            ResponseProfilePayload::Quality,
        ];
        *state.startup_state.lock().expect("startup state") = StartupStatePayload::Ready {
            cue_asset_paths: super::embedded_cue_asset_paths(),
            runtime_phase: RuntimePhasePayload::Sleeping,
            voice_input_available: false,
            voice_input_error: None,
            initial_silence_timeout_ms: DEFAULT_INITIAL_SILENCE_TIMEOUT_MS,
            silence_timeout_ms: DEFAULT_SILENCE_TIMEOUT_MS,
            selected_response_profile: ResponseProfilePayload::Fast,
            supported_response_profiles: state.supported_response_profiles.clone(),
            prompt_cancellation_available: true,
            tts_enabled: false,
            tts_output_gain_db: 3.0,
            capabilities: vec![
                CapabilityPayload {
                    id: "local_fast",
                    state: CapabilityStatePayload::Available,
                    reason: String::from("ready"),
                    actual_provider: Some("cpu"),
                },
                CapabilityPayload {
                    id: "local_quality",
                    state: CapabilityStatePayload::Available,
                    reason: String::from("configured"),
                    actual_provider: None,
                },
            ],
        };
        state
    }

    #[test]
    fn canonical_profile_startup_failure_keeps_previous_preferences() {
        let temp_dir = tempfile::tempdir().expect("temp dir should be created");
        let _storage_root = super::test_storage::ScopedRoot::new(temp_dir.path().to_path_buf());
        let state = missing_llama_app_state(temp_dir.path());
        let previous = get_app_snapshot_from_state(&state)
            .expect("initial snapshot")
            .preferences;
        persist_validated_preferences(&previous).expect("previous preferences should persist");
        let mut requested = previous.clone();
        requested.instant = voxgolem_core::ipc::InstantModelChoice::LocalQuality;
        requested.response_profile = voxgolem_core::ipc::ResponseProfile::Quality;

        let error = tauri::async_runtime::block_on(set_preferences_from_state(requested, &state))
            .expect_err("missing llama.cpp server should reject the update");
        let snapshot = get_app_snapshot_from_state(&state).expect("restored snapshot");
        let persisted = load_persisted_state().expect("restored state should reload");

        assert_eq!(
            error.code(),
            voxgolem_core::ipc::CommandErrorCode::Unavailable
        );
        assert_eq!(snapshot.preferences, previous);
        assert_eq!(persisted, PersistedState::from(&previous));
        assert!(!state
            .settings_publication_in_progress
            .load(Ordering::Acquire));
        assert!(state
            .llama_cpp_runtime
            .lock()
            .expect("llama runtime")
            .is_none());
    }

    #[test]
    fn canonical_restore_failure_preserves_newer_unrelated_capabilities() {
        let temp_dir = tempfile::tempdir().expect("temp dir should be created");
        let state = missing_llama_app_state(temp_dir.path());
        let stale_snapshot = super::startup_snapshot_for_profile_switch(
            &state.startup_state,
            ResponseProfilePayload::Quality,
            state.supported_response_profiles.clone(),
        )
        .expect("startup snapshot");
        if let StartupStatePayload::Ready { capabilities, .. } =
            &mut *state.startup_state.lock().expect("startup state")
        {
            capabilities.push(CapabilityPayload {
                id: "qwen_prediction",
                state: CapabilityStatePayload::Available,
                reason: String::from("ready"),
                actual_provider: Some("cpu"),
            });
        }
        let failure = super::startup_state_after_profile_restore_failure(
            &stale_snapshot,
            ResponseProfilePayload::Quality,
            ResponseProfilePayload::Fast,
            "requested failed",
            "restore failed",
        );
        state
            .settings_publication_in_progress
            .store(true, Ordering::Release);
        let publication = super::SettingsPublicationGuard {
            in_progress: Arc::clone(&state.settings_publication_in_progress),
            armed: true,
        };
        let token = super::RuntimePublicationToken {
            exit_cleanup_started: Arc::new(AtomicBool::new(false)),
            switch_generation: Arc::new(AtomicU64::new(9)),
            expected_generation: 9,
        };

        super::publish_preference_startup_failure(
            &super::PreferencePublicationState::new(&state),
            failure,
            &token,
            publication,
        )
        .expect("profile failure should publish");
        let startup = state.startup_state.lock().expect("startup state");
        let StartupStatePayload::Ready { capabilities, .. } = &*startup else {
            panic!("profile failure should keep the shell ready");
        };

        assert!(capabilities.iter().any(|capability| {
            capability.id == "qwen_prediction"
                && capability.state == CapabilityStatePayload::Available
        }));
        assert!(capabilities.iter().any(|capability| {
            capability.id == "local_quality" && capability.state == CapabilityStatePayload::Failed
        }));
    }

    #[test]
    fn exit_flag_rejects_work_waiting_to_register() {
        let registry = Arc::new(Mutex::new(Vec::new()));
        let exit = Arc::new(AtomicBool::new(false));
        let guard = registry.lock().expect("registry lock");
        let (started_tx, started_rx) = std::sync::mpsc::channel();
        let registry_for_thread = Arc::clone(&registry);
        let exit_for_thread = Arc::clone(&exit);
        let worker = std::thread::spawn(move || {
            started_tx.send(()).expect("started signal");
            register_owned_work(&registry_for_thread, &exit_for_thread, 7)
        });
        started_rx.recv().expect("registration should start");
        exit.store(true, Ordering::SeqCst);
        drop(guard);

        assert_eq!(worker.join().expect("registration thread"), Err(7));
        assert!(registry.lock().expect("registry lock").is_empty());
    }

    #[test]
    fn runtime_startup_publication_requires_current_generation_and_live_app() {
        let exit = AtomicBool::new(false);
        let generation = AtomicU64::new(4);
        assert!(runtime_startup_is_current(&exit, &generation, 4));
        assert!(!runtime_startup_is_current(&exit, &generation, 3));
        exit.store(true, Ordering::SeqCst);
        assert!(!runtime_startup_is_current(&exit, &generation, 4));
    }

    #[test]
    fn tts_exit_cleanup_waits_for_the_startup_operation() {
        let state = Arc::new(build_startup_error_app_state(
            default_voice_pipeline_config(),
            String::from("test"),
        ));
        let operation = tauri::async_runtime::block_on(state.tts_operation_lock.lock());
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let cleanup_state = Arc::clone(&state);
        let cleanup = std::thread::spawn(move || {
            shutdown_tts_runtime_for_exit(&cleanup_state);
            done_tx.send(()).expect("cleanup signal");
        });
        assert!(done_rx.recv_timeout(Duration::from_millis(20)).is_err());
        drop(operation);
        done_rx
            .recv_timeout(Duration::from_secs(1))
            .expect("cleanup should finish");
        cleanup.join().expect("cleanup thread");
    }

    #[test]
    fn queued_runtime_operations_recheck_exit_after_locking() {
        let settings_state = Arc::new(build_startup_error_app_state(
            default_voice_pipeline_config(),
            String::from("test"),
        ));
        let settings_operation = tauri::async_runtime::block_on(
            Arc::clone(&settings_state.settings_operation_lock).lock_owned(),
        );
        let (settings_started_tx, settings_started_rx) = std::sync::mpsc::channel();
        let (settings_tx, settings_rx) = std::sync::mpsc::channel();
        let queued_settings_state = Arc::clone(&settings_state);
        let settings_worker = std::thread::spawn(move || {
            settings_started_tx.send(()).expect("settings started");
            let result = tauri::async_runtime::block_on(lock_live_settings_operation(
                &queued_settings_state,
            ));
            settings_tx.send(result.map(drop)).expect("settings result");
        });
        settings_started_rx.recv().expect("settings should start");
        assert!(settings_rx.recv_timeout(Duration::from_millis(20)).is_err());
        settings_state
            .exit_cleanup_started
            .store(true, Ordering::SeqCst);
        drop(settings_operation);
        assert_eq!(
            settings_rx
                .recv_timeout(Duration::from_secs(1))
                .expect("settings result"),
            Err(String::from("application shutdown is in progress"))
        );
        settings_worker.join().expect("settings worker");

        let profile_state = Arc::new(build_nonfatal_config_error_app_state(
            default_voice_pipeline_config(),
            super::embedded_cue_asset_paths(),
            String::from("test"),
        ));
        let profile_operation = profile_state
            .response_backend_operation_lock
            .lock()
            .expect("profile operation lock");
        let (profile_tx, profile_rx) = std::sync::mpsc::channel();
        let queued_profile_state = Arc::clone(&profile_state);
        let profile_worker = std::thread::spawn(move || {
            let result = lock_ready_response_backend_operation(
                &queued_profile_state.response_backend_operation_lock,
                &queued_profile_state.startup_state,
            )
            .and_then(|_guard| ensure_app_running(&queued_profile_state.exit_cleanup_started));
            profile_tx.send(result).expect("profile result");
        });
        profile_state
            .exit_cleanup_started
            .store(true, Ordering::SeqCst);
        drop(profile_operation);
        assert_eq!(
            profile_rx
                .recv_timeout(Duration::from_secs(1))
                .expect("profile result"),
            Err(String::from("application shutdown is in progress"))
        );
        profile_worker.join().expect("profile worker");

        let tts_state = Arc::new(build_startup_error_app_state(
            default_voice_pipeline_config(),
            String::from("test"),
        ));
        let tts_operation = tauri::async_runtime::block_on(tts_state.tts_operation_lock.lock());
        let (tts_tx, tts_rx) = std::sync::mpsc::channel();
        let queued_tts_state = Arc::clone(&tts_state);
        let tts_worker = std::thread::spawn(move || {
            let result = tauri::async_runtime::block_on(async {
                let _guard = queued_tts_state.tts_operation_lock.lock().await;
                ensure_app_running(&queued_tts_state.exit_cleanup_started)
            });
            tts_tx.send(result).expect("TTS result");
        });
        tts_state.exit_cleanup_started.store(true, Ordering::SeqCst);
        drop(tts_operation);
        assert_eq!(
            tts_rx
                .recv_timeout(Duration::from_secs(1))
                .expect("TTS result"),
            Err(String::from("application shutdown is in progress"))
        );
        tts_worker.join().expect("TTS worker");
    }

    #[test]
    fn oversized_capability_reasons_use_an_explicit_diagnostic() {
        for reason in [
            "x".repeat(voxgolem_core::ipc::DISPLAY_TEXT_MAX_BYTES + 1),
            "界".repeat(voxgolem_core::ipc::DISPLAY_TEXT_MAX_BYTES),
        ] {
            assert_eq!(
                bounded_capability_reason(&reason).as_str(),
                "details omitted; see local logs"
            );
        }
    }

    #[test]
    fn warming_profile_snapshot_disables_the_requested_model() {
        let startup_snapshot = StartupSnapshot {
            cue_asset_paths: super::embedded_cue_asset_paths(),
            voice_input_available: false,
            voice_input_error: None,
            initial_silence_timeout_ms: DEFAULT_INITIAL_SILENCE_TIMEOUT_MS,
            silence_timeout_ms: DEFAULT_SILENCE_TIMEOUT_MS,
            tts_enabled: false,
            tts_output_gain_db: 3.0,
            supported_response_profiles: vec![
                ResponseProfilePayload::Fast,
                ResponseProfilePayload::Quality,
            ],
            capabilities: vec![CapabilityPayload {
                id: "local_quality",
                state: CapabilityStatePayload::Available,
                reason: String::from("ready"),
                actual_provider: Some("cpu"),
            }],
        };
        let warming =
            startup_warming_state_from_snapshot(&startup_snapshot, ResponseProfilePayload::Quality);
        let session = voxgolem_core::conversation::ConversationSession::execution_only(
            AssistantSettingsPayload {
                instant: InstantChoicePayload::LocalQuality,
                ..AssistantSettingsPayload::default()
            }
            .into(),
        );
        let snapshot = build_ipc_app_snapshot(
            session.session_id().0.into(),
            Vec::new(),
            session.active_summary().as_ref().map(Into::into),
            None,
            session.policy(),
            voxgolem_core::runtime::RuntimePhase::Sleeping,
            &warming,
            ResponseProfilePayload::Fast,
            UiPreferencesState {
                theme: UiThemePayload::Dark,
                text_size: UiTextSizePayload::Medium,
            },
            super::NetworkPreferences::default(),
        );
        let quality = snapshot
            .model_options
            .iter()
            .find(|option| option.id.as_str() == "local-quality")
            .expect("quality model option");
        assert!(!quality.available);
        assert_eq!(
            quality
                .unavailable_reason
                .as_ref()
                .expect("warming reason")
                .as_str(),
            "local model is loading"
        );
    }

    #[test]
    fn profile_publication_preserves_newer_unrelated_capabilities() {
        let capabilities = vec![
            CapabilityPayload {
                id: "local_fast",
                state: CapabilityStatePayload::Available,
                reason: String::from("ready"),
                actual_provider: Some("cpu"),
            },
            CapabilityPayload {
                id: "local_quality",
                state: CapabilityStatePayload::Warming,
                reason: String::from("local model is loading"),
                actual_provider: None,
            },
            CapabilityPayload {
                id: "qwen_prediction",
                state: CapabilityStatePayload::Available,
                reason: String::from("ready"),
                actual_provider: Some("cuda"),
            },
            CapabilityPayload {
                id: "tts",
                state: CapabilityStatePayload::Unavailable,
                reason: String::from("disabled"),
                actual_provider: None,
            },
        ];
        let mut current = StartupStatePayload::WarmingModel {
            cue_asset_paths: super::embedded_cue_asset_paths(),
            runtime_phase: RuntimePhasePayload::Initializing,
            voice_input_available: false,
            voice_input_error: None,
            initial_silence_timeout_ms: DEFAULT_INITIAL_SILENCE_TIMEOUT_MS,
            silence_timeout_ms: DEFAULT_SILENCE_TIMEOUT_MS,
            message: String::from("Loading local Gemma model..."),
            selected_response_profile: ResponseProfilePayload::Quality,
            supported_response_profiles: vec![
                ResponseProfilePayload::Fast,
                ResponseProfilePayload::Quality,
            ],
            prompt_cancellation_available: false,
            tts_enabled: false,
            tts_output_gain_db: 3.0,
            capabilities,
        };
        let stale_profile_snapshot = StartupSnapshot {
            cue_asset_paths: super::embedded_cue_asset_paths(),
            voice_input_available: false,
            voice_input_error: None,
            initial_silence_timeout_ms: DEFAULT_INITIAL_SILENCE_TIMEOUT_MS,
            silence_timeout_ms: DEFAULT_SILENCE_TIMEOUT_MS,
            tts_enabled: true,
            tts_output_gain_db: 3.0,
            supported_response_profiles: vec![
                ResponseProfilePayload::Fast,
                ResponseProfilePayload::Quality,
            ],
            capabilities: vec![
                CapabilityPayload {
                    id: "local_fast",
                    state: CapabilityStatePayload::Available,
                    reason: String::from("ready"),
                    actual_provider: Some("cpu"),
                },
                CapabilityPayload {
                    id: "local_quality",
                    state: CapabilityStatePayload::Available,
                    reason: String::from("ready"),
                    actual_provider: Some("cuda"),
                },
                CapabilityPayload {
                    id: "qwen_prediction",
                    state: CapabilityStatePayload::Warming,
                    reason: String::from("stale"),
                    actual_provider: None,
                },
                CapabilityPayload {
                    id: "tts",
                    state: CapabilityStatePayload::Available,
                    reason: String::from("stale"),
                    actual_provider: Some("cuda"),
                },
            ],
        };
        merge_profile_startup_publication(
            &mut current,
            super::startup_ready_state_from_snapshot(
                &stale_profile_snapshot,
                ResponseProfilePayload::Quality,
            ),
        );

        let StartupStatePayload::Ready {
            tts_enabled,
            capabilities,
            ..
        } = current
        else {
            panic!("profile publication should finish warming")
        };
        assert!(!tts_enabled);
        let capability = |id| {
            capabilities
                .iter()
                .find(|capability| capability.id == id)
                .expect("capability")
        };
        assert_eq!(
            capability("qwen_prediction").state,
            CapabilityStatePayload::Available
        );
        assert_eq!(capability("tts").state, CapabilityStatePayload::Unavailable);
        assert_eq!(
            capability("local_quality").state,
            CapabilityStatePayload::Available
        );
        assert_eq!(capability("local_quality").actual_provider, Some("cuda"));
    }

    #[test]
    fn update_installation_requires_every_backend_activity_to_be_idle() {
        assert_eq!(
            update_installation_busy_reason(
                true,
                RuntimePhasePayload::Sleeping,
                false,
                false,
                false,
            ),
            None
        );
        for state in [
            (false, RuntimePhasePayload::Sleeping, false, false, false),
            (true, RuntimePhasePayload::Listening, false, false, false),
            (true, RuntimePhasePayload::Sleeping, true, false, false),
            (true, RuntimePhasePayload::Sleeping, false, true, false),
            (true, RuntimePhasePayload::Sleeping, false, false, true),
        ] {
            assert_eq!(
                update_installation_busy_reason(state.0, state.1, state.2, state.3, state.4),
                Some("Update installation requires VoxGolem to be idle.")
            );
        }
    }

    #[tokio::test]
    async fn pausing_wake_clip_saving_waits_for_a_writer_before_reporting_success() {
        let writers = std::sync::Arc::new(tokio::sync::Semaphore::new(2));
        let active_write = std::sync::Arc::clone(&writers)
            .try_acquire_owned()
            .expect("first synthetic clip write");
        let enabled = std::sync::Arc::new(AtomicBool::new(true));
        let (started, started_receiver) = tokio::sync::oneshot::channel();
        let pause = {
            let writers = std::sync::Arc::clone(&writers);
            let enabled = std::sync::Arc::clone(&enabled);
            tokio::spawn(async move {
                started.send(()).expect("pause starts");
                super::update_wake_clip_settings_with_writers(writers, || {
                    enabled.store(false, Ordering::SeqCst);
                    Ok(super::wake_clips::ClipSettings {
                        enabled: false,
                        directory: String::from("/synthetic/clips"),
                    })
                })
                .await
            })
        };
        started_receiver.await.expect("pause task started");
        tokio::task::yield_now().await;
        assert!(
            !pause.is_finished(),
            "Pause must wait for an active clip writer"
        );
        assert!(enabled.load(Ordering::SeqCst));

        drop(active_write);
        let settings = tokio::time::timeout(Duration::from_secs(1), pause)
            .await
            .expect("Pause settles after writer finishes")
            .expect("Pause task")
            .expect("Pause succeeds");
        assert!(!settings.enabled);
        assert!(!enabled.load(Ordering::SeqCst));
    }

    #[tokio::test]
    async fn incomplete_shutdown_is_retried_without_racing_another_attempt() {
        let lock = std::sync::Arc::new(tokio::sync::Mutex::new(()));
        let started = std::sync::Arc::new(AtomicBool::new(false));
        let complete = std::sync::Arc::new(AtomicBool::new(false));
        let attempts = std::sync::Arc::new(AtomicUsize::new(0));

        let failed = {
            let lock = std::sync::Arc::clone(&lock);
            let started = std::sync::Arc::clone(&started);
            let complete = std::sync::Arc::clone(&complete);
            let attempts = std::sync::Arc::clone(&attempts);
            tokio::spawn(async move {
                run_serialized_shutdown(&lock, &started, &complete, || async move {
                    attempts.fetch_add(1, Ordering::SeqCst);
                    panic!("synthetic incomplete shutdown");
                })
                .await;
            })
        };
        assert!(failed.await.is_err());
        assert!(started.load(Ordering::SeqCst));
        assert!(!complete.load(Ordering::SeqCst));

        let retries = (0..2)
            .map(|_| {
                let lock = std::sync::Arc::clone(&lock);
                let started = std::sync::Arc::clone(&started);
                let complete = std::sync::Arc::clone(&complete);
                let attempts = std::sync::Arc::clone(&attempts);
                tokio::spawn(async move {
                    run_serialized_shutdown(&lock, &started, &complete, || async move {
                        attempts.fetch_add(1, Ordering::SeqCst);
                        tokio::task::yield_now().await;
                        true
                    })
                    .await;
                })
            })
            .collect::<Vec<_>>();
        for retry in retries {
            retry.await.expect("retry shutdown task");
        }

        assert!(complete.load(Ordering::SeqCst));
        assert_eq!(attempts.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn incomplete_physical_retirement_never_publishes_shutdown_success() {
        let lock = tokio::sync::Mutex::new(());
        let started = AtomicBool::new(false);
        let complete = AtomicBool::new(false);
        run_serialized_shutdown(&lock, &started, &complete, || async { false }).await;
        assert!(
            !complete.load(Ordering::Acquire),
            "an incomplete attempt must not authorize an installer"
        );
        let attempts = AtomicUsize::new(0);
        run_serialized_shutdown(&lock, &started, &complete, || async {
            attempts.fetch_add(1, Ordering::SeqCst);
            true
        })
        .await;
        assert_eq!(
            attempts.load(Ordering::SeqCst),
            1,
            "incomplete cleanup remains retryable"
        );
        assert!(complete.load(Ordering::Acquire));
    }

    #[test]
    fn update_installation_gate_excludes_new_and_active_operations() {
        let gate = std::sync::Arc::new(super::UpdateActivity::default());
        let operation = begin_update_sensitive_operation(&gate).expect("begin operation");
        assert!(gate.installation().is_err());
        drop(operation);

        let installation = gate.installation().expect("begin installation");
        assert!(begin_update_sensitive_operation(&gate).is_err());
        drop(installation);

        let app_state = build_startup_error_app_state(
            default_voice_pipeline_config(),
            String::from("test startup"),
        );
        let operation = begin_update_sensitive_operation(&app_state.update_installation_gate)
            .expect("begin app operation");
        assert!(begin_update_installation(&app_state).is_err());
        drop(operation);
        assert!(begin_update_installation(&app_state).is_ok());
    }

    #[test]
    fn update_installation_excludes_unified_publication_and_detached_cleanup() {
        let state = build_nonfatal_config_error_app_state(
            default_voice_pipeline_config(),
            super::embedded_cue_asset_paths(),
            "synthetic".into(),
        );
        ensure_update_installation_is_idle(&state).expect("synthetic shell is idle");
        let prompt_cleanup = state.prompt_cleanup.register();
        assert!(ensure_update_installation_is_idle(&state).is_err());
        drop(prompt_cleanup);
        let prefetch_cleanup = state.prefetch_cleanup.register();
        assert!(ensure_update_installation_is_idle(&state).is_err());
        drop(prefetch_cleanup);
        state.reset_in_progress.store(true, Ordering::Release);
        assert!(ensure_update_installation_is_idle(&state).is_err());
        state.reset_in_progress.store(false, Ordering::Release);
        state
            .settings_publication_in_progress
            .store(true, Ordering::Release);
        assert!(ensure_update_installation_is_idle(&state).is_err());
        state
            .settings_publication_in_progress
            .store(false, Ordering::Release);
        ensure_update_installation_is_idle(&state).expect("retired work releases installation");
        super::begin_exit_cleanup(&state);
        assert!(ensure_update_installation_is_idle(&state).is_err());
    }

    #[tokio::test]
    async fn canonical_preferences_share_the_update_installation_gate() {
        let state = build_nonfatal_config_error_app_state(
            default_voice_pipeline_config(),
            super::embedded_cue_asset_paths(),
            "synthetic".into(),
        );
        let previous = get_app_snapshot_from_state(&state).unwrap().preferences;
        let _installation = begin_update_installation(&state).unwrap();
        let error = set_preferences_from_state(previous.clone(), &state)
            .await
            .unwrap_err();
        assert_eq!(error.code(), voxgolem_core::ipc::CommandErrorCode::Busy);
        assert_eq!(
            get_app_snapshot_from_state(&state).unwrap().preferences,
            previous
        );
    }

    #[tokio::test]
    async fn serialized_shutdown_drains_unified_cleanup_before_completing() {
        let state = Arc::new(build_nonfatal_config_error_app_state(
            default_voice_pipeline_config(),
            super::embedded_cue_asset_paths(),
            "synthetic".into(),
        ));
        let prompt_cleanup = state.prompt_cleanup.register();
        let worker_state = Arc::clone(&state);
        let mut worker = tokio::spawn(async move {
            super::shutdown_runtime(&worker_state).await;
        });
        let started = tokio::time::timeout(Duration::from_secs(5), async {
            while !state.exit_cleanup_started.load(Ordering::Acquire) {
                tokio::task::yield_now().await;
            }
        })
        .await;
        let incomplete = !state.shutdown_complete.load(Ordering::Acquire);
        drop(prompt_cleanup);
        let result = tokio::time::timeout(Duration::from_secs(5), &mut worker).await;
        if result.is_err() {
            worker.abort();
        }
        assert!(
            started.is_ok(),
            "shutdown must reserve exit before draining"
        );
        assert!(
            incomplete,
            "detached cleanup must still exclude shutdown completion"
        );
        result.unwrap().unwrap();
        assert!(state.shutdown_complete.load(Ordering::Acquire));
        super::shutdown_runtime(&state).await;
    }

    #[test]
    fn completion_and_prefetch_guards_block_installation_for_their_full_lifetime() {
        let app_state = build_startup_error_app_state(
            default_voice_pipeline_config(),
            String::from("test startup"),
        );
        let completion = begin_update_sensitive_operation(&app_state.update_installation_gate)
            .expect("begin completion");
        *app_state.completion_update_guard.lock().unwrap() = Some(completion);
        assert!(begin_update_installation(&app_state).is_err());
        app_state.completion_update_guard.lock().unwrap().take();

        for provider in ["local", "custom", "opencode"] {
            let prefetch = begin_update_sensitive_operation(&app_state.update_installation_gate)
                .unwrap_or_else(|_| panic!("begin {provider} prefetch"));
            assert!(begin_update_installation(&app_state).is_err());
            drop(prefetch);
        }
        assert!(begin_update_installation(&app_state).is_ok());
    }

    #[tokio::test]
    async fn optional_blocked_diagnostics_do_not_veto_completed_native_shutdown() {
        let root = tempfile::tempdir().unwrap();
        let blocked = super::diagnostics::BlockedTestOwner::new(
            root.path().join("diagnostics"),
            || 1000,
            || 1000,
        );
        let mut state = build_nonfatal_config_error_app_state(
            default_voice_pipeline_config(),
            super::embedded_cue_asset_paths(),
            "synthetic".into(),
        );
        state.telemetry_sink = Arc::clone(&blocked.owner);
        state
            .telemetry_sink
            .record(super::diagnostics::Record::Frontend(
                super::diagnostics::FrontendKind::FrontendNotice,
            ));
        blocked.wait_blocked();
        let shutdown =
            tokio::time::timeout(Duration::from_secs(5), super::shutdown_runtime(&state)).await;
        let essential_complete = state.shutdown_complete.load(Ordering::Acquire);
        let diagnostics = state.telemetry_sink.status();
        let installer_eligible = begin_update_installation(&state).is_ok();
        blocked.finish();
        shutdown.expect("optional diagnostics must not indefinitely delay cleanup");
        assert!(
            essential_complete,
            "retired native resources must authorize update cleanup"
        );
        assert!(installer_eligible);
        assert!(diagnostics.stopping);
        assert!(
            !diagnostics.stopped,
            "a blocked writer was not physically retired"
        );
    }

    #[test]
    fn optional_runtime_startup_guards_close_both_spawn_races() {
        let app_state = build_startup_error_app_state(
            default_voice_pipeline_config(),
            String::from("test startup"),
        );
        for runtime in ["completion", "tts", "microphone"] {
            let startup = begin_update_sensitive_operation(&app_state.update_installation_gate)
                .unwrap_or_else(|_| panic!("begin {runtime} startup"));
            assert!(begin_update_installation(&app_state).is_err());
            drop(startup);
        }

        let installation = begin_update_installation(&app_state).expect("begin installation");
        for runtime in ["completion", "tts", "microphone"] {
            assert!(
                begin_update_sensitive_operation(&app_state.update_installation_gate).is_err(),
                "{runtime} startup must not begin during installation"
            );
        }
        drop(installation);
    }

    #[test]
    fn native_microphone_reservation_and_start_share_the_installation_gate() {
        let gate = std::sync::Arc::new(super::UpdateActivity::default());
        let reservation = begin_native_microphone_operation(&gate).expect("reserve microphone");
        assert!(gate.installation().is_err());
        drop(reservation);

        let installation = gate.installation().expect("begin installation");
        assert!(begin_native_microphone_operation(&gate).is_err());
        drop(installation);
    }

    #[test]
    fn tts_synthesis_and_playback_remain_authoritatively_busy() {
        let app_state = build_nonfatal_config_error_app_state(
            default_voice_pipeline_config(),
            CueAssetPathsPayload {
                start_listening: String::from("start"),
                stop_listening: String::from("stop"),
            },
            String::from("test startup"),
        );
        assert!(ensure_update_installation_is_idle(&app_state).is_ok());

        let synthesis = begin_update_sensitive_operation(&app_state.update_installation_gate)
            .expect("begin synthesis");
        register_tts_playback(&app_state.tts_playback, 1).expect("register playback");
        assert!(begin_update_installation(&app_state).is_err());
        drop(synthesis);

        let installation = begin_update_installation(&app_state).expect("begin installation");
        assert!(ensure_update_installation_is_idle(&app_state).is_err());
        finish_tts_playback_state(&app_state.tts_playback, 1).expect("finish playback");
        assert!(ensure_update_installation_is_idle(&app_state).is_ok());
        drop(installation);

        register_tts_playback(&app_state.tts_playback, 2).expect("register old playback");
        register_tts_playback(&app_state.tts_playback, 3).expect("register current playback");
        finish_tts_playback_state(&app_state.tts_playback, 2).expect("finish stale playback");
        assert!(ensure_update_installation_is_idle(&app_state).is_err());
        finish_tts_playback_state(&app_state.tts_playback, 3).expect("finish current playback");
        assert!(ensure_update_installation_is_idle(&app_state).is_ok());
    }

    #[test]
    fn stale_tts_cancellation_does_not_cancel_the_current_synthesis() {
        let state = std::sync::Mutex::new(super::TtsPlaybackState::default());
        register_tts_playback(&state, 1).expect("register old playback");
        register_tts_playback(&state, 2).expect("register current playback");

        assert!(!cancel_tts_playback_state(&state, 1).expect("cancel stale playback"));
        assert!(super::ensure_tts_playback_current(&state, 2).is_ok());

        assert!(cancel_tts_playback_state(&state, 2).expect("cancel current playback"));
        assert!(super::ensure_tts_playback_current(&state, 2).is_err());
    }

    #[test]
    fn native_tts_reservations_survive_renderer_replacement() {
        let state = std::sync::Mutex::new(super::TtsPlaybackState::default());
        let playback = voxgolem_audio::playback::AudioPlaybackService::new();
        let first = playback
            .reserve(voxgolem_audio::playback::PlaybackPurpose::Speech)
            .expect("reserve first playback");
        register_tts_playback(&state, first).expect("register first playback");
        finish_tts_playback_state(&state, first).expect("finish first playback");

        let replacement = playback
            .reserve(voxgolem_audio::playback::PlaybackPurpose::Speech)
            .expect("reserve replacement");
        assert!(replacement > first);
        register_tts_playback(&state, replacement).expect("register replacement playback");
        assert!(register_tts_playback(&state, replacement).is_err());

        finish_tts_playback_state(&state, first).expect("finish stale playback");
        assert!(super::ensure_tts_playback_current(&state, replacement).is_ok());
        assert!(!cancel_tts_playback_state(&state, first).expect("cancel stale playback"));
        assert!(super::ensure_tts_playback_current(&state, replacement).is_ok());
    }

    #[test]
    fn concurrent_tts_reservations_are_unique_and_bounded() {
        let state = std::sync::Arc::new(voxgolem_audio::playback::AudioPlaybackService::new());
        let (ready_tx, ready_rx) = std::sync::mpsc::channel();
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let mut releases = Vec::new();
        let workers = (0..32)
            .map(|_| {
                let state = std::sync::Arc::clone(&state);
                let ready = ready_tx.clone();
                let done = done_tx.clone();
                let (release, start) = std::sync::mpsc::channel();
                releases.push(release);
                std::thread::spawn(move || {
                    ready.send(()).expect("worker ready");
                    let result = start
                        .recv_timeout(Duration::from_secs(5))
                        .map_err(|error| error.to_string())
                        .and_then(|()| {
                            state
                                .reserve(voxgolem_audio::playback::PlaybackPurpose::Speech)
                                .map_err(|error| error.to_string())
                        });
                    let _ = done.send(result);
                })
            })
            .collect::<Vec<_>>();
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        let ready = (0..32).try_for_each(|_| {
            ready_rx.recv_timeout(deadline.saturating_duration_since(std::time::Instant::now()))
        });
        // Always release before assertions: a setup failure must not strand workers.
        for release in releases {
            let _ = release.send(());
        }
        ready.expect("all reservation workers reach the start boundary");
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        let mut reservations = (0..32)
            .map(|_| {
                done_rx
                    .recv_timeout(deadline.saturating_duration_since(std::time::Instant::now()))
                    .expect("reservation completes within the phase bound")
                    .expect("reserve playback")
            })
            .collect::<Vec<_>>();
        for worker in workers {
            worker.join().expect("completed reservation worker");
        }
        reservations.sort_unstable();
        assert_eq!(reservations, (1..=32).collect::<Vec<_>>());
    }

    #[test]
    fn disabling_tts_invalidates_the_authorized_playback_id() {
        let state = std::sync::Mutex::new(super::TtsPlaybackState::default());
        register_tts_playback(&state, 8).expect("register authorized playback");

        assert_eq!(
            cancel_current_tts_playback_state(&state).expect("invalidate current playback"),
            Some(8)
        );
        assert!(super::ensure_tts_playback_current(&state, 8).is_err());
        assert!(register_tts_playback(&state, 8).is_err());
        register_tts_playback(&state, 9).expect("register post-enable playback");
    }

    #[test]
    fn partial_transcription_guard_survives_reset_and_excludes_installation() {
        let app_state = build_nonfatal_config_error_app_state(
            default_voice_pipeline_config(),
            CueAssetPathsPayload {
                start_listening: String::from("start"),
                stop_listening: String::from("stop"),
            },
            String::from("test startup"),
        );
        let command_guard = begin_update_sensitive_operation(&app_state.update_installation_gate)
            .expect("begin ingest command");
        let action = super::partial_transcription::PartialTranscriptionAction::StartSnapshot {
            session_id: 1,
            revision: 1,
            samples: vec![0.0],
        };
        let worker_guard = partial_transcription_worker_guard(&action, command_guard)
            .expect("handoff partial transcription guard");

        reset_runtime_session(&app_state).expect("reset while worker remains active");
        assert!(begin_update_installation(&app_state).is_err());
        drop(worker_guard);

        let installation = begin_update_installation(&app_state).expect("begin installation");
        assert!(begin_update_sensitive_operation(&app_state.update_installation_gate).is_err());
        drop(installation);
    }

    #[test]
    fn invalid_completion_input_releases_existing_update_guard() {
        for prompt in [
            String::from("   "),
            "x".repeat(super::COMPLETION_PROMPT_MAX_BYTES + 1),
        ] {
            let app_state = build_startup_error_app_state(
                default_voice_pipeline_config(),
                String::from("test startup"),
            );
            let guard = begin_update_sensitive_operation(&app_state.update_installation_gate)
                .expect("begin completion");
            *app_state.completion_update_guard.lock().unwrap() = Some(guard);

            super::queue_completion_request(
                super::CompletionSource::Typed,
                1,
                None,
                prompt,
                &app_state,
            )
            .expect("invalid input must retire its lease even after the predictor is unavailable");

            assert!(begin_update_installation(&app_state).is_ok());
        }
    }

    #[test]
    fn assistant_runtime_controls_follow_persisted_preferences() {
        let disabled = AssistantSettingsPayload {
            completion: false,
            ..AssistantSettingsPayload::default()
        };
        let coordinator = std::sync::Mutex::new(
            voxgolem_core::conversation::ConversationSession::execution_only(disabled.into()),
        );
        let settings_generation = std::sync::atomic::AtomicU64::new(0);
        let lifecycle = std::sync::Mutex::new(());
        assert!(!assistant_completion_enabled(&coordinator).unwrap());

        let policy = prepare_local_instant_model_with(
            &coordinator,
            &lifecycle,
            &settings_generation,
            0,
            ResponseProfilePayload::Quality,
        )
        .unwrap()
        .unwrap();
        assert_eq!(
            coordinator.lock().unwrap().policy().instant_model,
            voxgolem_core::assistant::InstantModel::LocalFast
        );
        assert_eq!(settings_generation.load(Ordering::SeqCst), 0);
        assert_eq!(policy.profile, ResponseProfilePayload::Quality);
        assert_eq!(policy.settings.instant, InstantChoicePayload::LocalQuality);
        coordinator
            .lock()
            .unwrap()
            .replace_policy(policy.policy)
            .unwrap();
        settings_generation.fetch_add(1, Ordering::SeqCst);
        assert!(!policy.settings.completion);
        assert!(prepare_local_instant_model_with(
            &coordinator,
            &lifecycle,
            &settings_generation,
            0,
            ResponseProfilePayload::Fast,
        )
        .unwrap()
        .is_none());
    }

    #[test]
    fn profile_persistence_failure_does_not_commit_preferences_or_generation() {
        let coordinator = std::sync::Mutex::new(
            voxgolem_core::conversation::ConversationSession::execution_only(
                AssistantSettingsPayload::default().into(),
            ),
        );
        let generation = std::sync::atomic::AtomicU64::new(4);
        let lifecycle = std::sync::Mutex::new(());
        let prepared = prepare_local_instant_model_with(
            &coordinator,
            &lifecycle,
            &generation,
            4,
            ResponseProfilePayload::Quality,
        )
        .expect("candidate derivation must succeed")
        .expect("candidate should remain current");

        let error = persist_prepared_local_instant_model_with(prepared, |_, _| {
            Err(String::from("injected persistence failure"))
        })
        .expect_err("persistence failure must be returned");

        assert_eq!(error, "injected persistence failure");
        assert_eq!(generation.load(Ordering::SeqCst), 4);
        assert_eq!(
            coordinator.lock().unwrap().policy().instant_model,
            voxgolem_core::assistant::InstantModel::LocalFast
        );
    }

    #[test]
    fn profile_persistence_does_not_hold_the_conversation_session_lock() {
        let coordinator = std::sync::Mutex::new(
            voxgolem_core::conversation::ConversationSession::execution_only(
                AssistantSettingsPayload::default().into(),
            ),
        );
        let generation = std::sync::atomic::AtomicU64::new(0);
        let lifecycle = std::sync::Mutex::new(());

        let prepared = prepare_local_instant_model_with(
            &coordinator,
            &lifecycle,
            &generation,
            0,
            ResponseProfilePayload::Quality,
        )
        .expect("profile synchronization should succeed")
        .expect("profile synchronization should remain current");
        persist_prepared_local_instant_model_with(prepared, |_, _| {
            assert!(coordinator.try_lock().is_ok());
            Ok(())
        })
        .expect("profile persistence should succeed");
    }

    #[test]
    fn profile_candidate_derivation_rejects_an_active_prompt() {
        let mut session = voxgolem_core::conversation::ConversationSession::execution_only(
            AssistantSettingsPayload::default().into(),
        );
        session
            .admit_with_context("request", "prompt", Vec::new())
            .expect("prompt should start");
        let coordinator = std::sync::Mutex::new(session);
        let generation = std::sync::atomic::AtomicU64::new(0);
        let lifecycle = std::sync::Mutex::new(());

        let error = prepare_local_instant_model_with(
            &coordinator,
            &lifecycle,
            &generation,
            0,
            ResponseProfilePayload::Quality,
        )
        .expect_err("active prompt must reject profile preparation");
        assert_eq!(
            error,
            "assistant settings cannot change while a prompt is active"
        );
    }

    #[test]
    fn settings_publication_reservation_excludes_prompt_admission() {
        let app_state = super::build_nonfatal_config_error_app_state(
            default_voice_pipeline_config(),
            CueAssetPathsPayload {
                start_listening: String::from("start"),
                stop_listening: String::from("stop"),
            },
            String::from("test"),
        );
        app_state
            .settings_publication_in_progress
            .store(true, Ordering::Release);

        assert_eq!(
            super::begin_registered_assistant_request(
                &app_state,
                "request",
                "prompt",
                super::CompletionSource::Typed,
            )
            .err()
            .as_deref(),
            Some("assistant settings update is in progress")
        );
        app_state
            .settings_publication_in_progress
            .store(false, Ordering::Release);
        let registered = super::begin_registered_assistant_request(
            &app_state,
            "request",
            "prompt",
            super::CompletionSource::Typed,
        )
        .expect("admission should resume after settings publication");
        drop(registered);
    }

    #[test]
    fn request_admission_captures_network_permission_instead_of_reading_mutable_settings_later() {
        let root = tempfile::tempdir().unwrap();
        let _storage_root = super::test_storage::ScopedRoot::new(root.path().to_path_buf());
        let state = super::build_nonfatal_config_error_app_state(
            default_voice_pipeline_config(),
            super::embedded_cue_asset_paths(),
            "Synthetic configuration".into(),
        );
        state.network_preferences.lock().unwrap().web_enabled = false;
        let registered = super::begin_registered_assistant_request(
            &state,
            "synthetic-request",
            "Synthetic question",
            super::CompletionSource::Typed,
        )
        .unwrap();
        state.network_preferences.lock().unwrap().web_enabled = true;
        assert!(!registered.request.web_enabled);
        assert!(state.network_preferences.lock().unwrap().web_enabled);
        drop(registered);
    }

    #[test]
    fn user_media_policy_matches_only_trusted_origins() {
        assert!(allows_user_media_from_uri(
            Some("tauri://localhost/route?q=1#f"),
            true,
            false
        ));
        assert!(
            cfg!(debug_assertions)
                == allows_user_media_from_uri(Some("http://localhost:5173/nested"), true, false)
        );
        for uri in [
            "tauri://localhost.evil/",
            "tauri://user@localhost/",
            "tauri://localhost:443/",
            "https://localhost/",
            "http://localhost:5174/",
        ] {
            assert!(!allows_user_media_from_uri(Some(uri), true, false), "{uri}");
        }
    }
    use crate::wake_word::{WakeWordDetection, WakeWordRuntime};
    use std::path::{Path, PathBuf};
    use std::sync::{Arc, Mutex};

    #[test]
    fn prompt_request_ids_must_be_opaque_generated_identifiers() {
        assert!(validate_prompt_request_id("request-1721419200000-k3jf91").is_ok());
        assert!(validate_prompt_request_id("request-user-prompt-text").is_err());
        assert!(validate_prompt_request_id("release-notes").is_err());
    }

    #[test]
    fn assistant_settings_use_pinned_opencode_wire_names() {
        let settings = AssistantSettingsPayload {
            instant: InstantChoicePayload::OpenCodeSolHigh,
            deep: AgentChoicePayload::OpenCodeLunaLow,
            review: AgentChoicePayload::OpenCodeSolHigh,
            ..AssistantSettingsPayload::default()
        };

        let wire = serde_json::to_value(settings).expect("assistant settings should serialize");

        assert_eq!(wire["instant"], "opencode-sol-high");
        assert_eq!(wire["deep"], "opencode-luna-low");
        assert_eq!(wire["review"], "opencode-sol-high");
    }

    #[test]
    fn direct_sol_low_reasoning_choice_round_trips_as_custom_instant() {
        let settings = AssistantSettingsPayload {
            instant: InstantChoicePayload::CustomSolLow,
            ..AssistantSettingsPayload::default()
        };
        let wire = serde_json::to_value(settings).unwrap();
        assert_eq!(wire["instant"], "custom-sol-low");
        assert_eq!(settings.instant.capability_id(), "custom_provider");
        assert_eq!(
            AssistantSettingsPayload::from(&voxgolem_core::assistant::AssistantPolicy::from(
                settings
            )),
            settings
        );
        assert_eq!(
            parse_persisted_state("assistant_instant = \"custom-sol-low\"\nassistant_deep = \"custom-sol-high\"\nassistant_review = \"custom-sol-high\"\nassistant_deep_enabled = false\nassistant_review_enabled = false\nassistant_prefetch = false\nassistant_completion = false\n").unwrap().assistant_settings.unwrap().instant,
            InstantChoicePayload::CustomSolLow
        );
        assert_eq!(
            super::instant_telemetry_identity(voxgolem_core::assistant::InstantModel::CustomSolLow)
                .0,
            crate::telemetry::Provider::Custom
        );
    }

    #[test]
    fn custom_instant_admission_does_not_require_an_opencode_server() {
        use voxgolem_core::assistant::InstantModel;

        for model in [
            InstantModel::CustomSolHigh,
            InstantModel::CustomSolLow,
            InstantModel::CustomLunaNone,
            InstantModel::CustomLuna6Low,
        ] {
            let state = build_nonfatal_config_error_app_state(
                default_voice_pipeline_config(),
                super::embedded_cue_asset_paths(),
                String::from("synthetic unconfigured backend"),
            );
            let mut policy = state.conversation_session.lock().unwrap().policy().clone();
            policy.instant_model = model;
            policy.deep_enabled = false;
            policy.review_enabled = false;
            state
                .conversation_session
                .lock()
                .unwrap()
                .replace_policy(policy)
                .unwrap();
            assert!(state.opencode_server.lock().unwrap().is_none());
            let registered = super::begin_registered_assistant_request(
                &state,
                "synthetic-request",
                "Synthetic prompt",
                super::CompletionSource::Typed,
            )
            .expect("Custom admission must not require OpenCode");
            assert!(registered.opencode_client.is_none());
            assert_eq!(registered.request.instant_model, model);
            assert_eq!(registered.request.preferences.instant_model, model);
        }
    }

    #[test]
    fn canonical_switch_to_custom_luna_none_admits_without_opencode() {
        let directory = tempfile::tempdir().unwrap();
        let _storage_root = super::test_storage::ScopedRoot::new(directory.path().to_path_buf());
        let state = build_nonfatal_config_error_app_state(
            default_voice_pipeline_config(),
            super::embedded_cue_asset_paths(),
            String::from("synthetic unconfigured backend"),
        );
        if let StartupStatePayload::Ready { capabilities, .. } =
            &mut *state.startup_state.lock().unwrap()
        {
            capabilities.push(CapabilityPayload {
                id: "custom_provider",
                state: CapabilityStatePayload::Available,
                reason: String::from("synthetic ready"),
                actual_provider: None,
            });
        } else {
            panic!("synthetic shell must be ready");
        }
        let mut requested = get_app_snapshot_from_state(&state).unwrap().preferences;
        assert_ne!(
            requested.instant,
            voxgolem_core::ipc::InstantModelChoice::CustomLunaNone
        );
        requested.instant = voxgolem_core::ipc::InstantModelChoice::CustomLunaNone;
        requested.deep_enabled = false;
        requested.review_enabled = false;
        requested.completion = false;
        requested.prefetch = false;
        tauri::async_runtime::block_on(set_preferences_from_state(requested, &state))
            .expect("canonical Custom model switch must publish");
        let registered = super::begin_registered_assistant_request(
            &state,
            "synthetic-request",
            "Synthetic prompt",
            super::CompletionSource::Typed,
        )
        .expect("published Custom choice must admit without OpenCode");
        assert!(registered.opencode_client.is_none());
        assert_eq!(
            registered.request.instant_model,
            voxgolem_core::assistant::InstantModel::CustomLunaNone
        );
        drop(registered);

        let mut policy = state.conversation_session.lock().unwrap().policy().clone();
        policy.instant_model = voxgolem_core::assistant::InstantModel::OpenCodeSolHigh;
        state
            .conversation_session
            .lock()
            .unwrap()
            .replace_policy(policy)
            .unwrap();
        let error = super::begin_registered_assistant_request(
            &state,
            "synthetic-opencode-request",
            "Synthetic prompt",
            super::CompletionSource::Typed,
        )
        .err()
        .expect("OpenCode must still require its server");
        assert_eq!(error, "OpenCode server is not available");
    }

    #[test]
    fn direct_luna_no_reasoning_choice_round_trips_as_custom_instant() {
        let settings = AssistantSettingsPayload {
            instant: InstantChoicePayload::CustomLunaNone,
            ..AssistantSettingsPayload::default()
        };
        let wire = serde_json::to_value(settings).unwrap();
        assert_eq!(wire["instant"], "custom-luna-none");
        assert_eq!(settings.instant.capability_id(), "custom_provider");
        assert_eq!(
            AssistantSettingsPayload::from(&voxgolem_core::assistant::AssistantPolicy::from(
                settings
            )),
            settings
        );
        assert_eq!(
            parse_persisted_state("assistant_instant = \"custom-luna-none\"\nassistant_deep = \"custom-sol-high\"\nassistant_review = \"custom-sol-high\"\nassistant_deep_enabled = false\nassistant_review_enabled = false\nassistant_prefetch = false\nassistant_completion = false\n").unwrap().assistant_settings.unwrap().instant,
            settings.instant
        );
        assert_eq!(
            super::instant_telemetry_identity(
                voxgolem_core::assistant::InstantModel::CustomLunaNone
            )
            .1,
            crate::telemetry::Model::Luna6
        );
    }

    #[test]
    fn sol_high_telemetry_matches_the_selected_remote_model() {
        use voxgolem_core::assistant::{AgentModel, InstantModel};

        for model in [InstantModel::CustomSolHigh, InstantModel::OpenCodeSolHigh] {
            assert_eq!(
                super::instant_telemetry_identity(model).1,
                crate::telemetry::Model::Sol
            );
        }
        for model in [AgentModel::CustomSolHigh, AgentModel::OpenCodeSolHigh] {
            assert_eq!(
                super::agent_telemetry_identity(model).1,
                crate::telemetry::Model::Sol
            );
        }
    }

    #[test]
    fn prompt_text_is_bounded_before_provider_dispatch() {
        assert!(validate_prompt_text("x".repeat(PROMPT_MAX_BYTES)).is_ok());
        assert!(validate_prompt_text("x".repeat(PROMPT_MAX_BYTES + 1)).is_err());
    }

    #[test]
    fn provider_history_keeps_only_complete_recent_pairs_within_budget() {
        use voxgolem_core::assistant::{Content, ConversationTurn, Role};

        let text = "x".repeat(PROVIDER_HISTORY_MAX_BYTES / 3);
        let history = vec![
            ConversationTurn {
                role: Role::User,
                content: Content::Text(format!("old-user-{text}")),
            },
            ConversationTurn {
                role: Role::Assistant,
                content: Content::Text(format!("old-assistant-{text}")),
            },
            ConversationTurn {
                role: Role::User,
                content: Content::Text(format!("new-user-{text}")),
            },
            ConversationTurn {
                role: Role::Assistant,
                content: Content::Text(format!("new-assistant-{text}")),
            },
        ];

        let bounded = bounded_provider_history(&history);

        assert_eq!(bounded, &history[2..]);
    }

    #[test]
    fn provider_history_caps_short_sessions_at_complete_pair_boundary() {
        use voxgolem_core::assistant::{Content, ConversationTurn, Role};

        let history = (0..65)
            .flat_map(|index| {
                [
                    ConversationTurn {
                        role: Role::User,
                        content: Content::Text(format!("user-{index}")),
                    },
                    ConversationTurn {
                        role: Role::Assistant,
                        content: Content::Text(format!("assistant-{index}")),
                    },
                ]
            })
            .collect::<Vec<_>>();

        let bounded = bounded_provider_history(&history);
        let review_history = agent_history(&history);

        assert_eq!(bounded.len(), 128);
        assert_eq!(bounded, &history[2..]);
        assert_eq!(review_history.len(), 128);
        voxgolem_core::agent_pipeline::validate_review_input(
            &voxgolem_core::agent_pipeline::ReviewInput {
                original_request: String::from("next question"),
                canonical_history: review_history,
                instant: voxgolem_core::agent_pipeline::StageStatus::Success(Content::Text(
                    String::from("answer"),
                )),
                deep: voxgolem_core::agent_pipeline::StageStatus::Failure(String::from("disabled")),
                materiality_policy: String::from("material factual defects only"),
                sources: Vec::new(),
            },
        )
        .unwrap();
    }

    #[test]
    fn review_history_drops_oldest_complete_pairs_to_fit_aggregate_prompt() {
        use voxgolem_core::agent_pipeline::{ReviewInput, StageStatus};
        use voxgolem_core::assistant::{Content, ConversationTurn, Role};

        let text = "x".repeat(65_519);
        let history = (0..4)
            .flat_map(|index| {
                [
                    ConversationTurn {
                        role: Role::User,
                        content: Content::Text(format!("{index}{text}")),
                    },
                    ConversationTurn {
                        role: Role::Assistant,
                        content: Content::Text(format!("{index}{text}")),
                    },
                ]
            })
            .collect::<Vec<_>>();
        let review_history = agent_history(&history);
        assert_eq!(review_history.len(), 8);
        let input = ReviewInput {
            original_request: String::from("next question"),
            canonical_history: review_history,
            instant: StageStatus::Success(Content::Text(String::from("instant answer"))),
            deep: StageStatus::Failure(String::from("disabled")),
            materiality_policy: String::from("material factual defects only"),
            sources: Vec::new(),
        };

        let fitted = fit_review_history_to_prompt_budget(input).unwrap();

        assert_eq!(fitted.canonical_history.len(), 6);
        assert_eq!(
            fitted.canonical_history[0].content,
            Content::Text(format!("1{text}"))
        );
        voxgolem_core::agent_pipeline::validate_review_input(&fitted).unwrap();
    }

    #[test]
    fn review_history_fitting_surfaces_non_history_bounds_with_empty_history() {
        let input = voxgolem_core::agent_pipeline::ReviewInput {
            original_request: "x".repeat(voxgolem_core::agent_pipeline::MAX_TEXT_BYTES + 1),
            canonical_history: Vec::new(),
            instant: voxgolem_core::agent_pipeline::StageStatus::Success(
                voxgolem_core::assistant::Content::Text(String::from("answer")),
            ),
            deep: voxgolem_core::agent_pipeline::StageStatus::Failure(String::from("disabled")),
            materiality_policy: String::from("material factual defects only"),
            sources: Vec::new(),
        };

        let error = fit_review_history_to_prompt_budget(input).unwrap_err();

        assert_eq!(error, "review input exceeds bounds");
    }

    #[tokio::test]
    async fn optional_review_admission_failure_skips_provider_and_resolves_successful_instant() {
        use voxgolem_core::agent_pipeline::{ReviewInput, StageStatus, MAX_TEXT_BYTES};
        use voxgolem_core::assistant::{
            Content, InstantOutcome, ReviewOutcome, Stage, StageResult,
        };
        let state = build_nonfatal_config_error_app_state(
            default_voice_pipeline_config(),
            super::embedded_cue_asset_paths(),
            "synthetic".into(),
        );
        state
            .conversation_session
            .lock()
            .unwrap()
            .replace_policy(
                AssistantSettingsPayload {
                    instant: InstantChoicePayload::CustomSolHigh,
                    review_enabled: true,
                    ..AssistantSettingsPayload::default()
                }
                .into(),
            )
            .unwrap();
        let registered = super::begin_registered_assistant_request(
            &state,
            "synthetic-review-fallback",
            "Synthetic question",
            super::CompletionSource::Typed,
        )
        .unwrap();
        let answer = Content::Text("Synthetic successful answer".into());
        assert_eq!(
            super::finish_assistant_request(
                &state,
                "synthetic-review-fallback",
                registered.physical_generation,
                registered.request.generation,
                InstantOutcome::Complete(answer.clone()),
            )
            .unwrap(),
            voxgolem_core::conversation::UpdateResult::Provisional(answer.clone())
        );
        let called = AtomicBool::new(false);
        let input = ReviewInput {
            original_request: "x".repeat(MAX_TEXT_BYTES + 1),
            canonical_history: vec![],
            instant: StageStatus::Success(answer.clone()),
            deep: StageStatus::Failure("Deep stage disabled".into()),
            materiality_policy: "Only material factual defects justify rewrite.".into(),
            sources: vec![],
        };
        let error = super::dispatch_review(input, |_| async {
            called.store(true, Ordering::Release);
            panic!("invalid optional Review input must not reach the provider");
        })
        .await
        .err()
        .expect("real Review admission must reject the oversized field");
        assert!(!called.load(Ordering::Acquire));
        let resolved = super::accept_assistant_stage_if_active(
            &state,
            "synthetic-review-fallback",
            registered.physical_generation,
            registered.request.generation,
            Stage::Review,
            StageResult::Review(ReviewOutcome::Failure(error)),
        )
        .unwrap();
        assert_eq!(
            resolved,
            voxgolem_core::conversation::UpdateResult::Resolved {
                content: answer.clone(),
                final_stage: Stage::Review,
            }
        );
        {
            let mut session = state.conversation_session.lock().unwrap();
            let settled = session.settle(
                registered.request.generation,
                voxgolem_core::conversation::SettlementIntent::Success,
            );
            match settled {
                voxgolem_core::conversation::SettlementResult::Applied(
                    voxgolem_core::conversation::AppliedOutcome::Completed(turn)
                    | voxgolem_core::conversation::AppliedOutcome::Refused(turn),
                ) => assert_eq!(turn.answer.content, answer),
                other => panic!("unexpected settlement: {other:?}"),
            }
            assert!(!session.has_active_execution());
        }
        drop(registered);
    }

    #[test]
    fn prefetch_promotes_only_an_exact_prompt_history_and_model_match() {
        let key = PrefetchKey {
            prompt: String::from("explain ownership"),
            history: Vec::new(),
            model: voxgolem_core::assistant::InstantModel::LocalFast,
            context: Default::default(),
        };
        let cache = Mutex::new(Some(PrefetchEntry {
            generation: 1,
            settings_generation: 0,
            key: key.clone(),
            answer: voxgolem_core::assistant::Content::Text(String::from(
                "Ownership controls resource lifetime.",
            )),
        }));
        let generation = std::sync::atomic::AtomicU64::new(1);
        let settings_generation = std::sync::atomic::AtomicU64::new(0);
        let mut mismatch = key.clone();
        mismatch.prompt.push('?');
        assert_eq!(
            take_and_invalidate_prefetch(&cache, &generation, &settings_generation, &mismatch,)
                .unwrap(),
            None
        );
        assert!(cache.lock().unwrap().is_none());

        *cache.lock().unwrap() = Some(PrefetchEntry {
            generation: 2,
            settings_generation: 0,
            key: key.clone(),
            answer: voxgolem_core::assistant::Content::Text(String::from(
                "Ownership controls resource lifetime.",
            )),
        });
        assert_eq!(
            take_and_invalidate_prefetch(&cache, &generation, &settings_generation, &key).unwrap(),
            Some(voxgolem_core::assistant::Content::Text(String::from(
                "Ownership controls resource lifetime.",
            )))
        );
        assert!(cache.lock().unwrap().is_none());
    }

    #[test]
    fn final_voice_completion_clear_preserves_prefetch_for_submission() {
        let app_state = build_startup_error_app_state(
            default_voice_pipeline_config(),
            String::from("startup failed"),
        );
        let key = PrefetchKey {
            prompt: String::from("explain ownership"),
            history: Vec::new(),
            model: voxgolem_core::assistant::InstantModel::LocalFast,
            context: Default::default(),
        };
        *app_state.prefetch_cache.lock().unwrap() = Some(PrefetchEntry {
            generation: 1,
            settings_generation: 0,
            key: key.clone(),
            answer: voxgolem_core::assistant::Content::Text(String::from(
                "Ownership controls resource lifetime.",
            )),
        });

        clear_completion_request_state_locked(&app_state, false).unwrap();

        assert_eq!(
            app_state
                .prefetch_cache
                .lock()
                .unwrap()
                .as_ref()
                .map(|entry| &entry.key),
            Some(&key)
        );
    }

    #[test]
    fn blank_prefetch_entry_is_rejected_as_a_cache_miss() {
        let key = PrefetchKey {
            prompt: String::from("question"),
            history: Vec::new(),
            model: voxgolem_core::assistant::InstantModel::LocalFast,
            context: Default::default(),
        };
        let cache = Mutex::new(Some(PrefetchEntry {
            generation: 1,
            settings_generation: 0,
            key: key.clone(),
            answer: voxgolem_core::assistant::Content::Text(String::from(" \n\t ")),
        }));
        let generation = AtomicU64::new(1);
        let settings_generation = AtomicU64::new(0);
        assert_eq!(
            take_and_invalidate_prefetch(&cache, &generation, &settings_generation, &key).unwrap(),
            None
        );
        assert!(cache.lock().unwrap().is_none());
    }

    #[test]
    fn prefetch_completion_rejects_retired_settings_generation() {
        let app_state = build_startup_error_app_state(
            default_voice_pipeline_config(),
            String::from("startup failed"),
        );
        let key = PrefetchKey {
            prompt: String::from("question"),
            history: Vec::new(),
            model: voxgolem_core::assistant::InstantModel::LocalFast,
            context: Default::default(),
        };
        let cancelled = AtomicBool::new(false);
        app_state.prefetch_generation.store(7, Ordering::SeqCst);

        assert!(super::prefetch_result_is_current(
            &app_state, &key, 7, 0, &cancelled,
        ));
        app_state
            .assistant_settings_generation
            .fetch_add(1, Ordering::SeqCst);
        assert!(!super::prefetch_result_is_current(
            &app_state, &key, 7, 0, &cancelled,
        ));
    }

    #[tokio::test]
    async fn exit_invalidates_pending_runtime_startups_before_shutdown() {
        let app_state = build_startup_error_app_state(
            default_voice_pipeline_config(),
            String::from("startup failed"),
        );

        invalidate_runtime_startups_for_exit(&app_state);
        shutdown_llama_cpp_runtime_for_exit(&app_state).await;

        assert_eq!(
            app_state
                .response_profile_switch_generation
                .load(std::sync::atomic::Ordering::SeqCst),
            1
        );
        assert_eq!(
            app_state
                .tts_startup_generation
                .load(std::sync::atomic::Ordering::SeqCst),
            1
        );
        assert!(app_state
            .llama_cpp_runtime
            .lock()
            .expect("runtime lock should not be poisoned")
            .is_none());
    }

    #[test]
    fn prompt_update_serializes_without_request_correlation() {
        let payload = serde_json::to_value(PromptExecutionEventPayload::Tool {
            tool: String::from("bash"),
            status: String::from("running"),
            detail: String::from("Checking status"),
        })
        .expect("prompt update should serialize");

        assert!(payload.get("request_id").is_none());
        assert_eq!(payload["kind"], "tool");
        assert_eq!(payload["tool"], "bash");
        assert_eq!(payload["status"], "running");
        assert_eq!(payload["detail"], "Checking status");
    }

    #[test]
    fn custom_direct_timing_event_serializes_measured_milliseconds() {
        let payload = serde_json::to_value(PromptExecutionEventPayload::CustomDirectTimings {
            first_text_ms: 450,
            completed_ms: 1250,
        })
        .expect("timing event should serialize");
        assert_eq!(payload["kind"], "custom_direct_timings");
        assert_eq!(payload["first_text_ms"], 450);
        assert_eq!(payload["completed_ms"], 1250);
    }

    #[test]
    fn prompt_update_channel_delivers_the_typed_payload() {
        let delivered = Arc::new(Mutex::new(None));
        let delivered_for_channel = Arc::clone(&delivered);
        let channel = tauri::ipc::Channel::new(move |body| {
            let tauri::ipc::InvokeResponseBody::Json(json) = body else {
                panic!("prompt update should use JSON IPC");
            };
            delivered_for_channel.lock().unwrap().replace(json);
            Ok(())
        });

        channel
            .send(PromptExecutionEventPayload::Text {
                text: String::from("hello"),
            })
            .unwrap();

        let payload: serde_json::Value = serde_json::from_str(
            delivered
                .lock()
                .unwrap()
                .as_deref()
                .expect("channel should receive an update"),
        )
        .unwrap();
        assert_eq!(
            payload,
            serde_json::json!({ "kind": "text", "text": "hello" })
        );
    }

    #[test]
    fn stage_event_serialization_uses_typed_lifecycle_values() {
        let payload = serde_json::to_value(PromptExecutionEventPayload::Stage {
            stage: StagePayload::Review,
            status: StageStatusPayload::Corrected,
            detail: Some(String::from("material defect corrected")),
        })
        .expect("stage event should serialize");
        assert_eq!(payload["kind"], "stage");
        assert_eq!(payload["stage"], "review");
        assert_eq!(payload["status"], "corrected");
        assert_eq!(payload["detail"], "material defect corrected");
    }

    #[test]
    fn stage_lifecycle_does_not_promote_failed_deep_to_completed() {
        let failed = PromptExecutionEventPayload::Stage {
            stage: StagePayload::Deep,
            status: StageStatusPayload::Failed,
            detail: Some(String::from("provider failed")),
        };
        let encoded = serde_json::to_value(failed).unwrap();
        assert_eq!(encoded["status"], "failed");
        assert_ne!(encoded["status"], "completed");
    }

    #[test]
    fn cancellation_signal_wakes_two_registered_waiters() {
        use std::time::Duration;
        let (signal, _) = tokio::sync::watch::channel(false);
        tauri::async_runtime::block_on(async {
            let mut first = signal.subscribe();
            let mut second = signal.subscribe();
            signal.send_replace(true);
            tokio::time::timeout(Duration::from_secs(1), first.changed())
                .await
                .expect("first waiter should wake")
                .expect("cancellation sender should remain alive");
            tokio::time::timeout(Duration::from_secs(1), second.changed())
                .await
                .expect("second waiter should wake")
                .expect("cancellation sender should remain alive");
        });
    }

    #[test]
    fn deep_task_join_disarms_cancellation_after_completion() {
        let (signal, _) = tokio::sync::watch::channel(false);
        let cancellation = Arc::new(signal);
        let handle = tauri::async_runtime::spawn(async {
            DeepStageResult {
                report: None,
                elapsed_ms: 0,
                model: voxgolem_core::assistant::AgentModel::CustomSolHigh,
            }
        });
        let abort = handle.inner().abort_handle();
        let task = DeepTask {
            handle: Arc::new(Mutex::new(Some(handle))),
            abort: Arc::new(Mutex::new(Some(abort))),
            cancellation: Arc::clone(&cancellation),
        };
        tauri::async_runtime::block_on(async {
            task.join().await.expect("deep task should complete");
        });
        assert!(!*cancellation.subscribe().borrow());
    }

    #[test]
    fn dropping_pending_deep_task_cancels_and_aborts_it() {
        let (signal, _) = tokio::sync::watch::channel(false);
        let cancellation = Arc::new(signal);
        let handle =
            tauri::async_runtime::spawn(async { std::future::pending::<DeepStageResult>().await });
        let abort = handle.inner().abort_handle();
        let task = DeepTask {
            handle: Arc::new(Mutex::new(Some(handle))),
            abort: Arc::new(Mutex::new(Some(abort))),
            cancellation: Arc::clone(&cancellation),
        };
        drop(task);
        assert!(*cancellation.subscribe().borrow());
    }

    #[test]
    fn abandoning_pending_deep_join_keeps_cancellation_set() {
        let (signal, _) = tokio::sync::watch::channel(false);
        let cancellation = Arc::new(signal);
        let handle =
            tauri::async_runtime::spawn(async { std::future::pending::<DeepStageResult>().await });
        let abort = handle.inner().abort_handle();
        let task = DeepTask {
            handle: Arc::new(Mutex::new(Some(handle))),
            abort: Arc::new(Mutex::new(Some(abort))),
            cancellation: Arc::clone(&cancellation),
        };
        tauri::async_runtime::block_on(async {
            let mut join = Box::pin(task.join());
            let waker = futures_util::task::noop_waker();
            let mut context = std::task::Context::from_waker(&waker);
            assert!(matches!(
                std::future::Future::poll(join.as_mut(), &mut context),
                std::task::Poll::Pending
            ));
            drop(join);
        });
        assert!(*cancellation.subscribe().borrow());
    }

    #[test]
    fn active_prompt_guard_abandonment_publishes_durable_cancellation() {
        let active = Arc::new(Mutex::new(None));
        let lifecycle = Arc::new(Mutex::new(()));
        let session = Arc::new(Mutex::new(
            voxgolem_core::conversation::ConversationSession::execution_only(
                voxgolem_core::assistant::AssistantPolicy::default(),
            ),
        ));
        let execution_id = session
            .lock()
            .unwrap()
            .admit_with_context("request", "prompt", Vec::new())
            .unwrap()
            .execution_id;
        let generations = AtomicU64::new(0);
        let (generation, cancelled, cancellation_signal, settled) =
            register_active_prompt(&active, &generations, "request", execution_id, None, 0)
                .expect("registration should succeed");
        let (terminal_kind, abort_client) = active
            .lock()
            .unwrap()
            .as_ref()
            .map(|active| {
                (
                    Arc::clone(&active.terminal_kind),
                    Arc::clone(&active.abort_client),
                )
            })
            .unwrap();
        let guard = ActivePromptGuard {
            active_prompt: Arc::clone(&active),
            conversation_session: Arc::clone(&session),
            request_id: String::from("request"),
            generation,
            execution_id,
            cancelled: Arc::clone(&cancelled),
            armed: Arc::new(AtomicBool::new(true)),
            abort_client,
            prompt_cleanup: Arc::new(super::PromptCleanupTracker::default()),
            settled,
            lifecycle_gate: lifecycle,
            terminal_kind,
            voice_pipeline_state: Arc::new(Mutex::new(
                voxgolem_core::voice_pipeline::VoicePipelineState::new(
                    default_voice_pipeline_config(),
                )
                .unwrap(),
            )),
            voice_pipeline_config: default_voice_pipeline_config(),
        };
        let _receiver = cancellation_signal.subscribe();
        drop(guard);
        assert!(cancelled.load(Ordering::Acquire));
        assert!(*cancellation_signal.subscribe().borrow());
        assert!(active.lock().unwrap().is_none());
        assert!(!session.lock().unwrap().has_active_execution());
    }

    #[test]
    fn active_prompt_guard_finish_disarms_terminal_cleanup() {
        let active = Arc::new(Mutex::new(None));
        let session = Arc::new(Mutex::new(
            voxgolem_core::conversation::ConversationSession::execution_only(
                voxgolem_core::assistant::AssistantPolicy::default(),
            ),
        ));
        let execution_id = voxgolem_core::conversation::ExecutionId {
            session_id: voxgolem_core::conversation::SessionId(1),
            generation: voxgolem_core::conversation::GenerationId(1),
        };
        let generations = AtomicU64::new(0);
        let (generation, cancelled, cancellation_signal, settled) = register_active_prompt(
            active.as_ref(),
            &generations,
            "request",
            execution_id,
            None,
            0,
        )
        .expect("registration should succeed");
        let guard = ActivePromptGuard {
            active_prompt: Arc::clone(&active),
            conversation_session: session,
            request_id: String::from("request"),
            generation,
            execution_id,
            cancelled: Arc::clone(&cancelled),
            armed: Arc::new(AtomicBool::new(true)),
            abort_client: active
                .lock()
                .unwrap()
                .as_ref()
                .map(|active| Arc::clone(&active.abort_client))
                .unwrap(),
            prompt_cleanup: Arc::new(super::PromptCleanupTracker::default()),
            settled,
            lifecycle_gate: Arc::new(Mutex::new(())),
            terminal_kind: Arc::new(Mutex::new(None)),
            voice_pipeline_state: Arc::new(Mutex::new(
                voxgolem_core::voice_pipeline::VoicePipelineState::new(
                    default_voice_pipeline_config(),
                )
                .unwrap(),
            )),
            voice_pipeline_config: default_voice_pipeline_config(),
        };
        guard.finish();
        drop(guard);
        assert!(!cancelled.load(Ordering::Acquire));
        assert!(!*cancellation_signal.subscribe().borrow());
        assert!(active.lock().unwrap().is_none());
    }

    #[tokio::test]
    async fn stale_prompt_cancellation_does_not_cancel_newer_tts() {
        let active = Arc::new(Mutex::new(None));
        let generations = AtomicU64::new(0);
        register_active_prompt(
            active.as_ref(),
            &generations,
            "old-request",
            voxgolem_core::conversation::ExecutionId {
                session_id: voxgolem_core::conversation::SessionId(1),
                generation: voxgolem_core::conversation::GenerationId(1),
            },
            None,
            0,
        )
        .expect("register old prompt");
        let tts_operation_lock = Arc::new(tokio::sync::Mutex::new(()));
        let operation_guard = tts_operation_lock.lock().await;
        let cancellations = Arc::new(AtomicUsize::new(0));
        let stale_cancellations = Arc::clone(&cancellations);
        let stale_lock = Arc::clone(&tts_operation_lock);
        let stale_active = Arc::clone(&active);
        let stale = tokio::spawn(async move {
            let _tts_operation = stale_lock.lock().await;
            let active = stale_active.lock().unwrap();
            super::cancel_matching_prompt_tts(active.as_ref(), "old-request", || {
                stale_cancellations.fetch_add(1, Ordering::SeqCst);
            })
        });
        tokio::task::yield_now().await;
        *active.lock().expect("active prompt lock") = None;
        register_active_prompt(
            active.as_ref(),
            &generations,
            "new-request",
            voxgolem_core::conversation::ExecutionId {
                session_id: voxgolem_core::conversation::SessionId(1),
                generation: voxgolem_core::conversation::GenerationId(2),
            },
            None,
            0,
        )
        .expect("register new prompt");

        drop(operation_guard);

        assert!(!stale.await.expect("stale cancellation task"));
        assert_eq!(cancellations.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn prompt_cancel_signal_does_not_wait_for_tts_operation_lock() {
        let state = build_nonfatal_config_error_app_state(
            default_voice_pipeline_config(),
            super::embedded_cue_asset_paths(),
            "synthetic".into(),
        );
        let registered = super::begin_registered_assistant_request(
            &state,
            "active-request",
            "synthetic prompt",
            super::CompletionSource::Typed,
        )
        .expect("register active prompt");
        let (cancelled, cancellation_signal) = {
            let active = state.active_prompt.lock().expect("active prompt lock");
            let active = active.as_ref().expect("active prompt");
            (
                Arc::clone(&active.cancelled),
                Arc::clone(&active.cancellation_signal),
            )
        };
        let _operation_guard = state.tts_operation_lock.lock().await;

        assert!(
            super::cancel_prompt_if_active(&state, "active-request").expect("cancel prompt state")
        );

        assert!(state.active_prompt.lock().unwrap().is_none());
        assert!(cancelled.load(Ordering::SeqCst));
        assert!(*cancellation_signal.borrow());
        drop(registered);
    }

    #[test]
    fn terminal_kind_is_first_writer_wins() {
        let terminal = Mutex::new(None);
        assert_eq!(
            record_terminal_kind(&terminal, TerminalKind::Cancelled),
            TerminalKind::Cancelled
        );
        assert_eq!(
            record_terminal_kind(&terminal, TerminalKind::Failed),
            TerminalKind::Cancelled
        );
        assert_eq!(*terminal.lock().unwrap(), Some(TerminalKind::Cancelled));
    }

    #[test]
    fn abort_ownership_can_be_claimed_only_once() {
        let slot = Mutex::new(Some(7_u8));
        assert_eq!(super::take_once(&slot), Some(7));
        assert_eq!(super::take_once(&slot), None);
    }

    #[test]
    fn reset_cancels_only_the_execution_it_invalidates() {
        use voxgolem_core::assistant::{
            AssistantPolicy, Content, InstantOutcome, Stage, StageResult,
        };
        use voxgolem_core::conversation::{
            ConversationSession, SettlementIntent, SettlementResult, UpdateResult,
        };

        let lifecycle = Mutex::new(());
        let reset_in_progress = AtomicBool::new(false);
        let prompt_cleanup = Arc::new(super::PromptCleanupTracker::default());
        let active = Mutex::new(None);
        let generations = AtomicU64::new(0);
        let session = Mutex::new(ConversationSession::execution_only(
            AssistantPolicy::default(),
        ));
        let execution = session
            .lock()
            .unwrap()
            .admit_with_context("request", "prompt", Vec::new())
            .unwrap()
            .execution_id;
        let registration =
            register_active_prompt(&active, &generations, "request", execution, None, 0).unwrap();

        let invalidated = reset_conversation_execution(
            &Mutex::new(()),
            &AtomicU64::new(0),
            &lifecycle,
            (&reset_in_progress, &prompt_cleanup),
            &active,
            &session,
            || Ok(()),
        )
        .unwrap()
        .cleanup
        .take()
        .expect("active execution should be invalidated")
        .active;
        assert!(invalidated.cancelled.load(Ordering::Acquire));
        assert_eq!(
            *invalidated.terminal_kind.lock().unwrap(),
            Some(TerminalKind::Cancelled)
        );
        assert_eq!(
            session
                .lock()
                .unwrap()
                .settle(execution, SettlementIntent::Failed),
            SettlementResult::IgnoredStale
        );
        clear_active_prompt(&active, "request", registration.0).unwrap();

        let next = session
            .lock()
            .unwrap()
            .admit_with_context("next", "prompt", Vec::new())
            .unwrap()
            .execution_id;
        assert!(register_active_prompt(&active, &generations, "next", next, None, 0).is_ok());

        let mut session = session.lock().unwrap();
        assert!(matches!(
            session.update(
                next,
                Stage::Instant,
                StageResult::Instant(InstantOutcome::Complete(Content::Text("answer".into())))
            ),
            UpdateResult::Resolved { .. }
        ));
    }

    #[test]
    fn reset_does_not_overwrite_an_already_committed_terminal() {
        use voxgolem_core::assistant::{
            AssistantPolicy, Content, InstantOutcome, Stage, StageResult,
        };
        use voxgolem_core::conversation::{
            AppliedOutcome, ConversationSession, SettlementIntent, SettlementResult,
        };

        let lifecycle = Mutex::new(());
        let reset_in_progress = AtomicBool::new(false);
        let prompt_cleanup = Arc::new(super::PromptCleanupTracker::default());
        let active = Mutex::new(None);
        let generations = AtomicU64::new(0);
        let session = Mutex::new(ConversationSession::execution_only(
            AssistantPolicy::default(),
        ));
        let execution = session
            .lock()
            .unwrap()
            .admit_with_context("request", "prompt", Vec::new())
            .unwrap()
            .execution_id;
        register_active_prompt(&active, &generations, "request", execution, None, 0).unwrap();
        {
            let mut session = session.lock().unwrap();
            session.update(
                execution,
                Stage::Instant,
                StageResult::Instant(InstantOutcome::Complete(Content::Text("answer".into()))),
            );
            assert!(matches!(
                session.settle(execution, SettlementIntent::Success),
                SettlementResult::Applied(AppliedOutcome::Completed(_))
            ));
        }
        let terminal = active
            .lock()
            .unwrap()
            .as_ref()
            .map(|active| Arc::clone(&active.terminal_kind))
            .unwrap();
        record_terminal_kind(&terminal, TerminalKind::Completed);

        let physical = reset_conversation_execution(
            &Mutex::new(()),
            &AtomicU64::new(0),
            &lifecycle,
            (&reset_in_progress, &prompt_cleanup),
            &active,
            &session,
            || Ok(()),
        )
        .unwrap()
        .cleanup
        .take()
        .expect("reset should claim the pre-reset physical prompt")
        .active;
        assert_eq!(*terminal.lock().unwrap(), Some(TerminalKind::Completed));
        assert!(!physical.cancelled.load(Ordering::Acquire));
    }

    #[test]
    fn reset_claims_an_already_cancelled_physical_prompt() {
        use voxgolem_core::assistant::AssistantPolicy;
        use voxgolem_core::conversation::{
            AppliedOutcome, ConversationSession, SettlementIntent, SettlementResult,
        };

        let lifecycle = Mutex::new(());
        let reset_in_progress = AtomicBool::new(false);
        let prompt_cleanup = Arc::new(super::PromptCleanupTracker::default());
        let active = Mutex::new(None);
        let generations = AtomicU64::new(0);
        let session = Mutex::new(ConversationSession::execution_only(
            AssistantPolicy::default(),
        ));
        let execution = session
            .lock()
            .unwrap()
            .admit_with_context("request", "prompt", Vec::new())
            .unwrap()
            .execution_id;
        register_active_prompt(&active, &generations, "request", execution, None, 0).unwrap();
        let terminal = active
            .lock()
            .unwrap()
            .as_ref()
            .map(|active| Arc::clone(&active.terminal_kind))
            .unwrap();
        assert!(matches!(
            session
                .lock()
                .unwrap()
                .settle(execution, SettlementIntent::Cancelled),
            SettlementResult::Applied(AppliedOutcome::Cancelled)
        ));
        record_terminal_kind(&terminal, TerminalKind::Cancelled);

        let physical = reset_conversation_execution(
            &Mutex::new(()),
            &AtomicU64::new(0),
            &lifecycle,
            (&reset_in_progress, &prompt_cleanup),
            &active,
            &session,
            || Ok(()),
        )
        .unwrap()
        .cleanup
        .take()
        .expect("reset should claim the pre-reset physical prompt")
        .active;
        assert_eq!(
            *physical.terminal_kind.lock().unwrap(),
            Some(TerminalKind::Cancelled)
        );
    }

    #[test]
    fn active_execution_rejects_profile_transition_without_changing_startup_state() {
        let lifecycle = Mutex::new(());
        let session = Mutex::new(
            voxgolem_core::conversation::ConversationSession::execution_only(
                voxgolem_core::assistant::AssistantPolicy::default(),
            ),
        );
        let voice_pipeline_config = default_voice_pipeline_config();
        let voice = Mutex::new(
            voxgolem_core::voice_pipeline::apply_voice_pipeline_event(
                &voxgolem_core::voice_pipeline::VoicePipelineState::new(voice_pipeline_config)
                    .unwrap(),
                voice_pipeline_config,
                voxgolem_core::voice_pipeline::VoicePipelineEvent::StartupValidated,
            )
            .unwrap()
            .0,
        );
        session
            .lock()
            .unwrap()
            .admit_with_context("request", "prompt", Vec::new())
            .unwrap();
        let startup = Mutex::new(StartupStatePayload::Ready {
            cue_asset_paths: CueAssetPathsPayload {
                start_listening: String::from("start"),
                stop_listening: String::from("stop"),
            },
            runtime_phase: RuntimePhasePayload::Sleeping,
            voice_input_available: false,
            voice_input_error: None,
            initial_silence_timeout_ms: DEFAULT_INITIAL_SILENCE_TIMEOUT_MS,
            silence_timeout_ms: DEFAULT_SILENCE_TIMEOUT_MS,
            selected_response_profile: ResponseProfilePayload::Fast,
            supported_response_profiles: vec![ResponseProfilePayload::Fast],
            prompt_cancellation_available: false,
            tts_enabled: false,
            tts_output_gain_db: 0.0,
            capabilities: Vec::new(),
        });
        let warming = StartupStatePayload::WarmingModel {
            cue_asset_paths: CueAssetPathsPayload {
                start_listening: String::from("start"),
                stop_listening: String::from("stop"),
            },
            runtime_phase: RuntimePhasePayload::Initializing,
            voice_input_available: false,
            voice_input_error: None,
            initial_silence_timeout_ms: DEFAULT_INITIAL_SILENCE_TIMEOUT_MS,
            silence_timeout_ms: DEFAULT_SILENCE_TIMEOUT_MS,
            message: String::from("warming"),
            selected_response_profile: ResponseProfilePayload::Quality,
            supported_response_profiles: vec![ResponseProfilePayload::Fast],
            prompt_cancellation_available: false,
            tts_enabled: false,
            tts_output_gain_db: 0.0,
            capabilities: Vec::new(),
        };

        assert_eq!(
            super::begin_response_profile_switch_transition(
                &lifecycle,
                &AtomicBool::new(false),
                &session,
                &voice,
                &startup,
                warming,
            ),
            Err(String::from(
                "response profile cannot change while a prompt is active"
            ))
        );
        assert!(matches!(
            *startup.lock().unwrap(),
            StartupStatePayload::Ready {
                selected_response_profile: ResponseProfilePayload::Fast,
                ..
            }
        ));
    }

    #[test]
    fn profile_transition_rechecks_voice_runtime_after_waiting_for_lifecycle() {
        let lifecycle = Mutex::new(());
        let session = Mutex::new(
            voxgolem_core::conversation::ConversationSession::execution_only(
                voxgolem_core::assistant::AssistantPolicy::default(),
            ),
        );
        let voice_pipeline_config = default_voice_pipeline_config();
        let voice = Mutex::new(
            voxgolem_core::voice_pipeline::apply_voice_pipeline_event(
                &voxgolem_core::voice_pipeline::VoicePipelineState::new(voice_pipeline_config)
                    .unwrap(),
                voice_pipeline_config,
                voxgolem_core::voice_pipeline::VoicePipelineEvent::StartupValidated,
            )
            .unwrap()
            .0,
        );
        let startup = Mutex::new(StartupStatePayload::Ready {
            cue_asset_paths: CueAssetPathsPayload {
                start_listening: String::from("start"),
                stop_listening: String::from("stop"),
            },
            runtime_phase: RuntimePhasePayload::Sleeping,
            voice_input_available: true,
            voice_input_error: None,
            initial_silence_timeout_ms: DEFAULT_INITIAL_SILENCE_TIMEOUT_MS,
            silence_timeout_ms: DEFAULT_SILENCE_TIMEOUT_MS,
            selected_response_profile: ResponseProfilePayload::Fast,
            supported_response_profiles: vec![ResponseProfilePayload::Fast],
            prompt_cancellation_available: false,
            tts_enabled: false,
            tts_output_gain_db: 0.0,
            capabilities: Vec::new(),
        });
        let warming = StartupStatePayload::WarmingModel {
            cue_asset_paths: CueAssetPathsPayload {
                start_listening: String::from("start"),
                stop_listening: String::from("stop"),
            },
            runtime_phase: RuntimePhasePayload::Initializing,
            voice_input_available: true,
            voice_input_error: None,
            initial_silence_timeout_ms: DEFAULT_INITIAL_SILENCE_TIMEOUT_MS,
            silence_timeout_ms: DEFAULT_SILENCE_TIMEOUT_MS,
            message: String::from("warming"),
            selected_response_profile: ResponseProfilePayload::Quality,
            supported_response_profiles: vec![ResponseProfilePayload::Fast],
            prompt_cancellation_available: false,
            tts_enabled: false,
            tts_output_gain_db: 0.0,
            capabilities: Vec::new(),
        };
        let held_lifecycle = lifecycle.lock().unwrap();
        let (started_sender, started_receiver) = std::sync::mpsc::channel();

        std::thread::scope(|scope| {
            let waiter = scope.spawn(|| {
                started_sender.send(()).unwrap();
                super::begin_response_profile_switch_transition(
                    &lifecycle,
                    &AtomicBool::new(false),
                    &session,
                    &voice,
                    &startup,
                    warming,
                )
            });
            started_receiver.recv().unwrap();
            super::apply_voice_pipeline_transition(
                &voice,
                voice_pipeline_config,
                voxgolem_core::voice_pipeline::VoicePipelineEvent::WakeWordDetected { now_ms: 1 },
            )
            .unwrap();
            drop(held_lifecycle);

            assert_eq!(
                waiter.join().unwrap(),
                Err(String::from(
                    "response profile switch is only allowed while runtime is sleeping; current phase is listening",
                ))
            );
        });
        assert!(matches!(
            *startup.lock().unwrap(),
            StartupStatePayload::Ready { .. }
        ));
    }

    #[test]
    fn assistant_settings_update_rejects_warming_profile_transition() {
        let operation_lock = Mutex::new(());
        let startup = Arc::new(Mutex::new(StartupStatePayload::WarmingModel {
            cue_asset_paths: CueAssetPathsPayload {
                start_listening: String::from("start"),
                stop_listening: String::from("stop"),
            },
            runtime_phase: RuntimePhasePayload::Initializing,
            voice_input_available: false,
            voice_input_error: None,
            initial_silence_timeout_ms: DEFAULT_INITIAL_SILENCE_TIMEOUT_MS,
            silence_timeout_ms: DEFAULT_SILENCE_TIMEOUT_MS,
            message: String::from("warming"),
            selected_response_profile: ResponseProfilePayload::Quality,
            supported_response_profiles: vec![ResponseProfilePayload::Fast],
            prompt_cancellation_available: false,
            tts_enabled: false,
            tts_output_gain_db: 0.0,
            capabilities: Vec::new(),
        }));

        assert!(super::lock_ready_response_backend_operation(&operation_lock, &startup).is_err());
    }

    #[test]
    fn serialized_response_operation_rechecks_startup_after_waiting() {
        let operation_lock = Arc::new(Mutex::new(()));
        let startup = Arc::new(Mutex::new(StartupStatePayload::Ready {
            cue_asset_paths: CueAssetPathsPayload {
                start_listening: String::from("start"),
                stop_listening: String::from("stop"),
            },
            runtime_phase: RuntimePhasePayload::Sleeping,
            voice_input_available: false,
            voice_input_error: None,
            initial_silence_timeout_ms: DEFAULT_INITIAL_SILENCE_TIMEOUT_MS,
            silence_timeout_ms: DEFAULT_SILENCE_TIMEOUT_MS,
            selected_response_profile: ResponseProfilePayload::Fast,
            supported_response_profiles: vec![ResponseProfilePayload::Fast],
            prompt_cancellation_available: false,
            tts_enabled: false,
            tts_output_gain_db: 0.0,
            capabilities: Vec::new(),
        }));
        let first = operation_lock.lock().unwrap();
        let operation_for_waiter = Arc::clone(&operation_lock);
        let startup_for_waiter = Arc::clone(&startup);
        let waiter = std::thread::spawn(move || {
            super::lock_ready_response_backend_operation(&operation_for_waiter, &startup_for_waiter)
                .is_err()
        });
        *startup.lock().unwrap() = StartupStatePayload::WarmingModel {
            cue_asset_paths: CueAssetPathsPayload {
                start_listening: String::from("start"),
                stop_listening: String::from("stop"),
            },
            runtime_phase: RuntimePhasePayload::Initializing,
            voice_input_available: false,
            voice_input_error: None,
            initial_silence_timeout_ms: DEFAULT_INITIAL_SILENCE_TIMEOUT_MS,
            silence_timeout_ms: DEFAULT_SILENCE_TIMEOUT_MS,
            message: String::from("warming"),
            selected_response_profile: ResponseProfilePayload::Quality,
            supported_response_profiles: vec![ResponseProfilePayload::Fast],
            prompt_cancellation_available: false,
            tts_enabled: false,
            tts_output_gain_db: 0.0,
            capabilities: Vec::new(),
        };
        drop(first);

        assert!(waiter.join().unwrap());
    }

    #[test]
    fn cancellation_winning_before_commit_returns_cancelled() {
        let app_state = super::build_nonfatal_config_error_app_state(
            default_voice_pipeline_config(),
            CueAssetPathsPayload {
                start_listening: String::from("start"),
                stop_listening: String::from("stop"),
            },
            String::from("test"),
        );
        let execution = app_state
            .conversation_session
            .lock()
            .unwrap()
            .admit_with_context("request", "prompt", Vec::new())
            .unwrap()
            .execution_id;
        let (physical_generation, ..) = register_active_prompt(
            &app_state.active_prompt,
            &app_state.active_prompt_generation,
            "request",
            execution,
            None,
            0,
        )
        .unwrap();
        let control = app_state
            .active_prompt
            .lock()
            .unwrap()
            .as_ref()
            .cloned()
            .unwrap();
        let deep_handle =
            tauri::async_runtime::spawn(async { std::future::pending::<DeepStageResult>().await });
        control
            .deep_abort
            .lock()
            .unwrap()
            .replace(deep_handle.inner().abort_handle());
        control.deep_handle.lock().unwrap().replace(deep_handle);
        super::apply_voice_pipeline_transition(
            &app_state.voice_pipeline_state,
            app_state.voice_pipeline_config,
            voxgolem_core::voice_pipeline::VoicePipelineEvent::SubmitPrompt,
        )
        .unwrap();
        assert!(matches!(
            super::cancel_assistant_request(&app_state, execution),
            voxgolem_core::conversation::SettlementResult::Applied(
                voxgolem_core::conversation::AppliedOutcome::Cancelled
            )
        ));
        assert!(app_state.active_prompt.lock().unwrap().is_none());
        assert!(control.deep_abort.lock().unwrap().is_none());
        assert!(control.deep_handle.lock().unwrap().is_none());
        assert_eq!(
            super::current_runtime_phase(&app_state.voice_pipeline_state).unwrap(),
            RuntimePhasePayload::Sleeping
        );
        assert_eq!(
            super::cancel_assistant_request(&app_state, execution),
            voxgolem_core::conversation::SettlementResult::IgnoredStale
        );

        assert_eq!(
            super::commit_assistant_request_if_active(
                &app_state,
                "request",
                physical_generation,
                execution,
                &control,
            ),
            Ok(CommitAssistantResult::Cancelled)
        );
        let next = super::begin_registered_assistant_request(
            &app_state,
            "next-request",
            "next prompt",
            super::CompletionSource::Typed,
        )
        .expect("winning cancellation should immediately release logical admission");
        assert_eq!(
            super::current_runtime_phase(&app_state.voice_pipeline_state).unwrap(),
            RuntimePhasePayload::Executing
        );
        assert_eq!(
            super::commit_assistant_request_if_active(
                &app_state,
                "request",
                physical_generation,
                execution,
                &control,
            ),
            Ok(CommitAssistantResult::Cancelled)
        );
        assert_eq!(
            super::current_runtime_phase(&app_state.voice_pipeline_state).unwrap(),
            RuntimePhasePayload::Executing
        );
        drop(next);
    }

    #[test]
    fn cancel_prompt_reports_only_a_matching_active_execution() {
        let app_state = super::build_nonfatal_config_error_app_state(
            default_voice_pipeline_config(),
            CueAssetPathsPayload {
                start_listening: String::from("start"),
                stop_listening: String::from("stop"),
            },
            String::from("test"),
        );
        assert_eq!(
            super::cancel_prompt_if_active(&app_state, "missing"),
            Ok(false)
        );

        let request = super::begin_registered_assistant_request(
            &app_state,
            "request",
            "prompt",
            super::CompletionSource::Typed,
        )
        .unwrap();
        assert_eq!(
            super::cancel_prompt_if_active(&app_state, "other"),
            Ok(false)
        );
        assert_eq!(
            super::cancel_prompt_if_active(&app_state, "request"),
            Ok(true)
        );
        assert_eq!(
            super::cancel_prompt_if_active(&app_state, "request"),
            Ok(false)
        );
        drop(request);
    }

    #[test]
    fn successful_settlement_repairs_runtime_and_releases_admission_together() {
        let app_state = super::build_nonfatal_config_error_app_state(
            default_voice_pipeline_config(),
            CueAssetPathsPayload {
                start_listening: String::from("start"),
                stop_listening: String::from("stop"),
            },
            String::from("test"),
        );
        let request = super::begin_registered_assistant_request(
            &app_state,
            "request",
            "prompt",
            super::CompletionSource::Typed,
        )
        .unwrap();
        super::finish_assistant_request(
            &app_state,
            "request",
            request.physical_generation,
            request.request.generation,
            voxgolem_core::assistant::InstantOutcome::Complete(
                voxgolem_core::assistant::Content::Text(String::from("answer")),
            ),
        )
        .unwrap();

        assert_eq!(
            super::commit_assistant_request_if_active(
                &app_state,
                "request",
                request.physical_generation,
                request.request.generation,
                &request.control,
            ),
            Ok(CommitAssistantResult::Committed)
        );
        assert_eq!(
            super::current_runtime_phase(&app_state.voice_pipeline_state).unwrap(),
            RuntimePhasePayload::Sleeping
        );
        assert!(app_state.active_prompt.lock().unwrap().is_none());
        drop(request);
    }

    #[test]
    fn failure_repairs_runtime_before_the_next_request_executes() {
        let app_state = super::build_nonfatal_config_error_app_state(
            default_voice_pipeline_config(),
            CueAssetPathsPayload {
                start_listening: String::from("start"),
                stop_listening: String::from("stop"),
            },
            String::from("test"),
        );
        let request = super::begin_registered_assistant_request(
            &app_state,
            "request",
            "prompt",
            super::CompletionSource::Typed,
        )
        .unwrap();

        assert!(matches!(
            super::fail_assistant_request(
                &app_state,
                request.request.generation,
                "provider failed",
            ),
            voxgolem_core::conversation::SettlementResult::Applied(
                voxgolem_core::conversation::AppliedOutcome::Failed
            )
        ));
        assert_eq!(
            super::current_runtime_phase(&app_state.voice_pipeline_state).unwrap(),
            RuntimePhasePayload::Error
        );

        let next = super::begin_registered_assistant_request(
            &app_state,
            "next-request",
            "next prompt",
            super::CompletionSource::Typed,
        )
        .expect("the next request should recover the terminal runtime state");
        assert_eq!(
            super::current_runtime_phase(&app_state.voice_pipeline_state).unwrap(),
            RuntimePhasePayload::Executing
        );
        drop(next);
        drop(request);
    }

    #[test]
    fn blocked_event_publication_does_not_block_logical_cancellation() {
        let app_state = super::build_nonfatal_config_error_app_state(
            default_voice_pipeline_config(),
            CueAssetPathsPayload {
                start_listening: String::from("start"),
                stop_listening: String::from("stop"),
            },
            String::from("test"),
        );
        let request = super::begin_registered_assistant_request(
            &app_state,
            "request",
            "prompt",
            super::CompletionSource::Typed,
        )
        .unwrap();
        let publication = app_state.prompt_publication_gate.lock().unwrap();
        let (sender, receiver) = std::sync::mpsc::channel();

        std::thread::scope(|scope| {
            let worker = scope.spawn(|| {
                let result =
                    super::cancel_assistant_request(&app_state, request.request.generation);
                sender.send(result).unwrap();
            });
            let result = receiver.recv_timeout(Duration::from_secs(1));
            drop(publication);
            worker.join().expect("cancellation worker");
            assert!(matches!(
                result.expect("logical cancellation must not wait for event publication"),
                voxgolem_core::conversation::SettlementResult::Applied(
                    voxgolem_core::conversation::AppliedOutcome::Cancelled
                )
            ));
        });
        drop(request);
    }

    #[test]
    fn reset_operations_are_serialized() {
        let app_state =
            build_startup_error_app_state(default_voice_pipeline_config(), String::from("test"));

        tauri::async_runtime::block_on(async {
            let first = app_state.reset_operation_lock.lock().await;
            assert!(tokio::time::timeout(
                Duration::from_millis(10),
                app_state.reset_operation_lock.lock(),
            )
            .await
            .is_err());
            drop(first);
            let _second = tokio::time::timeout(
                Duration::from_secs(1),
                app_state.reset_operation_lock.lock(),
            )
            .await
            .expect("next reset should acquire the operation lock after release");
        });
    }

    #[test]
    fn reset_barrier_rejects_admission_until_cleanup_finishes() {
        let app_state = super::build_nonfatal_config_error_app_state(
            default_voice_pipeline_config(),
            CueAssetPathsPayload {
                start_listening: String::from("start"),
                stop_listening: String::from("stop"),
            },
            String::from("test"),
        );
        reset_conversation_execution(
            &app_state.prompt_publication_gate,
            &app_state.prompt_publication_epoch,
            &app_state.lifecycle_gate,
            (&app_state.reset_in_progress, &app_state.prompt_cleanup),
            &app_state.active_prompt,
            &app_state.conversation_session,
            || Ok(()),
        )
        .unwrap();
        let reset_guard = super::ResetAdmissionGuard {
            lifecycle_gate: Arc::clone(&app_state.lifecycle_gate),
            reset_in_progress: Arc::clone(&app_state.reset_in_progress),
        };

        assert_eq!(
            super::begin_registered_assistant_request(
                &app_state,
                "request",
                "prompt",
                super::CompletionSource::Typed,
            )
            .err()
            .as_deref(),
            Some("session reset is in progress")
        );
        drop(reset_guard);
        assert!(super::begin_registered_assistant_request(
            &app_state,
            "request",
            "prompt",
            super::CompletionSource::Typed,
        )
        .is_ok());
    }

    #[test]
    fn registered_admission_publishes_and_drops_core_and_shell_together() {
        let app_state = super::build_nonfatal_config_error_app_state(
            default_voice_pipeline_config(),
            CueAssetPathsPayload {
                start_listening: String::from("start"),
                stop_listening: String::from("stop"),
            },
            String::from("test"),
        );
        let registered = super::begin_registered_assistant_request(
            &app_state,
            "request",
            "prompt",
            super::CompletionSource::Typed,
        )
        .expect("admission should register its physical lease");

        assert_eq!(
            app_state
                .conversation_session
                .lock()
                .unwrap()
                .active_execution(),
            Some(registered.request.generation)
        );
        assert_eq!(
            app_state
                .active_prompt
                .lock()
                .unwrap()
                .as_ref()
                .map(|active| active.assistant_generation),
            Some(registered.request.generation)
        );

        drop(registered);
        assert!(!app_state
            .conversation_session
            .lock()
            .unwrap()
            .has_active_execution());
        assert!(app_state.active_prompt.lock().unwrap().is_none());
    }

    #[test]
    fn pending_physical_cleanup_does_not_retain_logical_admission() {
        let app_state = super::build_nonfatal_config_error_app_state(
            default_voice_pipeline_config(),
            CueAssetPathsPayload {
                start_listening: String::from("start"),
                stop_listening: String::from("stop"),
            },
            String::from("test"),
        );
        let _cleanup_permit = app_state.prompt_cleanup.register();

        let registered = super::begin_registered_assistant_request(
            &app_state,
            "request",
            "prompt",
            super::CompletionSource::Typed,
        )
        .expect("detached physical cleanup must not block a new logical request");
        assert!(app_state
            .conversation_session
            .lock()
            .unwrap()
            .has_active_execution());
        assert!(app_state.active_prompt.lock().unwrap().is_some());
        drop(registered);
    }

    #[test]
    fn detached_cleanup_keeps_permit_until_inner_work_finishes() {
        let tracker = Arc::new(super::PromptCleanupTracker::default());
        let cleanup_permit = tracker.register();

        tauri::async_runtime::block_on(async {
            let (started, started_receiver) = tokio::sync::oneshot::channel();
            let (release, release_receiver) = tokio::sync::oneshot::channel();
            let inner = tauri::async_runtime::spawn(async move {
                let _cleanup_permit = cleanup_permit;
                let _ = started.send(());
                let _ = release_receiver.await;
            });
            let outer = tauri::async_runtime::spawn(async move {
                let _ = inner.await;
            });
            started_receiver.await.expect("inner cleanup should start");
            outer.abort();
            tokio::task::yield_now().await;
            assert!(tracker.has_pending());
            assert!(
                tokio::time::timeout(Duration::from_millis(10), tracker.wait())
                    .await
                    .is_err()
            );

            let _ = release.send(());
            tokio::time::timeout(Duration::from_secs(1), tracker.wait())
                .await
                .expect("detached cleanup should release its permit");
            assert!(!tracker.has_pending());
        });
    }

    #[test]
    fn cancelled_prompt_terminal_publication_is_claimed_once() {
        let active = Mutex::new(None);
        let generations = AtomicU64::new(0);
        let (_, cancelled, _, _) = register_active_prompt(
            &active,
            &generations,
            "request",
            voxgolem_core::conversation::ExecutionId {
                session_id: voxgolem_core::conversation::SessionId(1),
                generation: voxgolem_core::conversation::GenerationId(1),
            },
            None,
            0,
        )
        .expect("registration should succeed");
        let prompt = active.lock().unwrap();
        assert!(!claim_cancelled_prompt_publication(
            prompt.as_ref().unwrap()
        ));
        cancelled.store(true, Ordering::Release);
        assert!(claim_cancelled_prompt_publication(prompt.as_ref().unwrap()));
        assert!(!claim_cancelled_prompt_publication(
            prompt.as_ref().unwrap()
        ));
    }

    #[test]
    fn reset_epoch_suppresses_a_detached_terminal_publication() {
        let active = Mutex::new(None);
        let generations = AtomicU64::new(0);
        register_active_prompt(
            &active,
            &generations,
            "request",
            voxgolem_core::conversation::ExecutionId {
                session_id: voxgolem_core::conversation::SessionId(1),
                generation: voxgolem_core::conversation::GenerationId(1),
            },
            None,
            4,
        )
        .unwrap();
        let prompt = active.lock().unwrap();
        let prompt = prompt.as_ref().unwrap();
        record_terminal_kind(&prompt.terminal_kind, TerminalKind::Completed);

        assert!(!super::claim_terminal_prompt_publication(prompt, 5, 1));
        assert!(!prompt.terminal_published.load(Ordering::Acquire));
    }

    #[test]
    fn reset_waits_for_terminal_publication_before_rotating_the_session() {
        let app_state = super::build_nonfatal_config_error_app_state(
            default_voice_pipeline_config(),
            CueAssetPathsPayload {
                start_listening: String::from("start"),
                stop_listening: String::from("stop"),
            },
            String::from("test"),
        );
        let request = super::begin_registered_assistant_request(
            &app_state,
            "request",
            "prompt",
            super::CompletionSource::Typed,
        )
        .unwrap();
        let publication = app_state.prompt_publication_gate.lock().unwrap();
        let (started_sender, started_receiver) = std::sync::mpsc::channel();
        let (done_sender, done_receiver) = std::sync::mpsc::channel();

        std::thread::scope(|scope| {
            let app_state = &app_state;
            let worker = scope.spawn(move || {
                started_sender.send(()).unwrap();
                done_sender
                    .send(reset_conversation_execution(
                        &app_state.prompt_publication_gate,
                        &app_state.prompt_publication_epoch,
                        &app_state.lifecycle_gate,
                        (&app_state.reset_in_progress, &app_state.prompt_cleanup),
                        &app_state.active_prompt,
                        &app_state.conversation_session,
                        || Ok(()),
                    ))
                    .unwrap();
            });
            let started = started_receiver.recv_timeout(Duration::from_secs(5));
            let premature = done_receiver.recv_timeout(Duration::from_millis(20));
            let active = app_state
                .conversation_session
                .lock()
                .unwrap()
                .has_active_execution();
            let finished_early = premature.is_ok();
            drop(publication);
            let result = premature.or_else(|_| done_receiver.recv_timeout(Duration::from_secs(5)));
            worker.join().expect("reset worker");
            assert!(started.is_ok(), "reset worker must start");
            assert!(!finished_early, "reset must wait for terminal publication");
            assert!(active);
            result
                .expect("reset should continue after terminal publication")
                .expect("reset should succeed");
        });

        assert_eq!(
            app_state.prompt_publication_epoch.load(Ordering::Acquire),
            1
        );
        assert!(!app_state
            .conversation_session
            .lock()
            .unwrap()
            .has_active_execution());
        app_state.reset_in_progress.store(false, Ordering::Release);
        drop(request);
    }

    #[test]
    fn reused_request_id_rejects_the_retired_physical_generation() {
        let active = Mutex::new(None);
        let generations = AtomicU64::new(0);
        let execution = voxgolem_core::conversation::ExecutionId {
            session_id: voxgolem_core::conversation::SessionId(1),
            generation: voxgolem_core::conversation::GenerationId(1),
        };
        let (retired_generation, ..) =
            register_active_prompt(&active, &generations, "request", execution, None, 0).unwrap();
        let retired = clear_active_prompt(&active, "request", retired_generation)
            .unwrap()
            .expect("first registration should be removed");
        let (current_generation, ..) =
            register_active_prompt(&active, &generations, "request", execution, None, 0).unwrap();
        {
            let active = active.lock().unwrap();
            let active = active.as_ref().unwrap();
            assert!(!super::prompt_event_identity_matches(
                active,
                "request",
                retired_generation,
            ));
            assert!(super::prompt_event_identity_matches(
                active,
                "request",
                current_generation,
            ));
        }
        clear_active_prompt(&active, "request", current_generation)
            .unwrap()
            .expect("second registration should be removed");
        record_terminal_kind(&retired.terminal_kind, TerminalKind::Cancelled);

        assert!(!super::claim_terminal_prompt_publication(
            &retired,
            0,
            generations.load(Ordering::Acquire),
        ));
        assert!(!retired.terminal_published.load(Ordering::Acquire));
    }

    #[test]
    fn transient_cleanup_runs_delete_after_abort_timeout() {
        let deleted = Arc::new(AtomicBool::new(false));
        let deleted_for_test = Arc::clone(&deleted);
        tauri::async_runtime::block_on(async move {
            cleanup_sequential(
                Duration::from_millis(10),
                || async { std::future::pending::<()>().await },
                || async move {
                    deleted_for_test.store(true, Ordering::Release);
                },
            )
            .await;
        });
        assert!(deleted.load(Ordering::Acquire));
    }

    #[test]
    fn dropping_transient_creation_supervises_pending_task() {
        let (release, receiver) = tokio::sync::oneshot::channel();
        let cleanup_count = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let cleaned_token = Arc::new(AtomicU64::new(0));
        let cleanup_count_for_callback = Arc::clone(&cleanup_count);
        let cleaned_token_for_callback = Arc::clone(&cleaned_token);
        let handle: tauri::async_runtime::JoinHandle<u64> =
            tauri::async_runtime::spawn(async move {
                let _ = receiver.await;
                42
            });
        let owner = SupervisedCreation::new(
            handle,
            Box::new(move |token| {
                Box::pin(async move {
                    cleaned_token_for_callback.store(token, Ordering::Release);
                    cleanup_count_for_callback.fetch_add(1, Ordering::AcqRel);
                })
            }),
        );
        drop(owner);
        let _ = release.send(());
        tauri::async_runtime::block_on(async {
            tokio::time::timeout(Duration::from_secs(1), async {
                while cleanup_count.load(Ordering::Acquire) == 0 {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .expect("supervised creation should clean the returned token");
        });
        assert_eq!(cleanup_count.load(Ordering::Acquire), 1);
        assert_eq!(cleaned_token.load(Ordering::Acquire), 42);
    }

    #[test]
    fn durable_cancellation_race_cancels_event_setup_promptly() {
        let (signal, _) = tokio::sync::watch::channel(false);
        tauri::async_runtime::block_on(async {
            let (started, started_receiver) = tokio::sync::oneshot::channel();
            let dropped = Arc::new(AtomicBool::new(false));
            let late_callback = Arc::new(AtomicBool::new(false));
            let dropped_for_task = Arc::clone(&dropped);
            let late_callback_for_task = Arc::clone(&late_callback);
            let mut receiver = signal.subscribe();
            let task = tauri::async_runtime::spawn(async move {
                struct DropMarker(Arc<AtomicBool>);
                impl Drop for DropMarker {
                    fn drop(&mut self) {
                        self.0.store(true, Ordering::Release);
                    }
                }
                race_durable_cancellation(&mut receiver, async move {
                    let _marker = DropMarker(dropped_for_task);
                    let _ = started.send(());
                    std::future::pending::<()>().await;
                    late_callback_for_task.store(true, Ordering::Release);
                })
                .await
            });
            let started = tokio::time::timeout(Duration::from_secs(5), started_receiver).await;
            if started.is_err() {
                task.abort();
                let _ = tokio::time::timeout(Duration::from_secs(5), task).await;
                panic!("setup future was not polled before its failure deadline");
            }
            started.unwrap().expect("setup future should be polled");
            signal.send_replace(true);
            assert!(tokio::time::timeout(Duration::from_secs(1), task)
                .await
                .expect("event setup cancellation should settle promptly")
                .expect("event setup task should join")
                .is_err());
            assert!(dropped.load(Ordering::Acquire));
            assert!(!late_callback.load(Ordering::Acquire));
        });
    }

    #[test]
    fn durable_cancellation_race_cancels_prompt_setup_without_late_callback() {
        let (signal, _) = tokio::sync::watch::channel(false);
        tauri::async_runtime::block_on(async {
            let (started, started_receiver) = tokio::sync::oneshot::channel();
            let dropped = Arc::new(AtomicBool::new(false));
            let late_callback = Arc::new(AtomicBool::new(false));
            let dropped_for_task = Arc::clone(&dropped);
            let late_callback_for_task = Arc::clone(&late_callback);
            let mut receiver = signal.subscribe();
            let task = tauri::async_runtime::spawn(async move {
                struct DropMarker(Arc<AtomicBool>);
                impl Drop for DropMarker {
                    fn drop(&mut self) {
                        self.0.store(true, Ordering::Release);
                    }
                }
                race_durable_cancellation(&mut receiver, async move {
                    let _marker = DropMarker(dropped_for_task);
                    let _ = started.send(());
                    std::future::pending::<()>().await;
                    late_callback_for_task.store(true, Ordering::Release);
                })
                .await
            });
            let started = tokio::time::timeout(Duration::from_secs(5), started_receiver).await;
            if started.is_err() {
                task.abort();
                let _ = tokio::time::timeout(Duration::from_secs(5), task).await;
                panic!("setup future was not polled before its failure deadline");
            }
            started.unwrap().expect("setup future should be polled");
            signal.send_replace(true);
            assert!(tokio::time::timeout(Duration::from_secs(1), task)
                .await
                .expect("prompt setup cancellation should settle promptly")
                .expect("prompt setup task should join")
                .is_err());
            assert!(dropped.load(Ordering::Acquire));
            assert!(!late_callback.load(Ordering::Acquire));
        });
    }

    #[test]
    fn cancellation_before_waiter_registration_is_observed_by_watch() {
        let (signal, receiver) = tokio::sync::watch::channel(false);
        drop(receiver);
        signal.send_replace(true);
        assert!(*signal.subscribe().borrow());
    }

    #[test]
    fn adopted_refusal_prefetch_preserves_typed_content() {
        let key = PrefetchKey {
            prompt: String::from("refuse"),
            history: Vec::new(),
            model: voxgolem_core::assistant::InstantModel::CustomLuna6Low,
            context: Default::default(),
        };
        let cache = Mutex::new(Some(PrefetchEntry {
            generation: 1,
            settings_generation: 0,
            key: key.clone(),
            answer: voxgolem_core::assistant::Content::Refusal(String::from("cannot comply")),
        }));
        let generation = std::sync::atomic::AtomicU64::new(1);
        let settings_generation = std::sync::atomic::AtomicU64::new(0);
        assert_eq!(
            take_and_invalidate_prefetch(&cache, &generation, &settings_generation, &key).unwrap(),
            Some(voxgolem_core::assistant::Content::Refusal(String::from(
                "cannot comply"
            )))
        );
    }

    #[test]
    fn stage_telemetry_uses_the_provider_outcome_not_pending_optional_stages_or_request_text() {
        for succeeded in [true, false] {
            let directory = tempfile::tempdir().unwrap();
            let _storage_root =
                super::test_storage::ScopedRoot::new(directory.path().to_path_buf());
            let state = build_nonfatal_config_error_app_state(
                default_voice_pipeline_config(),
                super::embedded_cue_asset_paths(),
                "synthetic".into(),
            );
            state
                .conversation_session
                .lock()
                .unwrap()
                .replace_policy(
                    AssistantSettingsPayload {
                        instant: InstantChoicePayload::CustomSolHigh,
                        review_enabled: true,
                        ..AssistantSettingsPayload::default()
                    }
                    .into(),
                )
                .unwrap();
            let id = format!("synthetic-telemetry-{succeeded}");
            let request = super::begin_registered_assistant_request(
                &state,
                &id,
                "SYNTHETIC_PRIVATE_PROMPT_SENTINEL",
                super::CompletionSource::Typed,
            )
            .unwrap();
            let outcome = if succeeded {
                voxgolem_core::assistant::InstantOutcome::Complete(
                    voxgolem_core::assistant::Content::Text(
                        "SYNTHETIC_PRIVATE_ANSWER_SENTINEL".into(),
                    ),
                )
            } else {
                voxgolem_core::assistant::InstantOutcome::Failure(
                    "SYNTHETIC_PRIVATE_ERROR_SENTINEL".into(),
                )
            };
            let update = super::finish_assistant_request(
                &state,
                &id,
                request.physical_generation,
                request.request.generation,
                outcome,
            )
            .unwrap();
            if succeeded {
                assert_eq!(
                    update,
                    voxgolem_core::conversation::UpdateResult::Provisional(
                        voxgolem_core::assistant::Content::Text(
                            "SYNTHETIC_PRIVATE_ANSWER_SENTINEL".into()
                        )
                    )
                );
            }
            let reported = state
                .conversation
                .instant_stage_succeeded(request.request.generation)
                .unwrap();
            assert_eq!(reported, succeeded);
            super::record_assistant_stage_telemetry(
                &state,
                &request.request,
                super::telemetry::Stage::Generation,
                super::instant_telemetry_identity(request.request.instant_model),
                7,
                reported,
            );
            state.telemetry_sink.request_shutdown();
            let deadline = Instant::now() + Duration::from_secs(3);
            while !state.telemetry_sink.status().stopped {
                assert!(Instant::now() < deadline, "diagnostics did not retire");
                std::thread::sleep(Duration::from_millis(1));
            }
            assert_eq!(state.telemetry_sink.status().written, 1);
            let bytes = fs::read_to_string(
                directory
                    .path()
                    .join("VoxGolem/diagnostics/events-000.jsonl"),
            )
            .unwrap();
            let value: serde_json::Value = serde_json::from_str(bytes.trim()).unwrap();
            assert_eq!(
                value["record"]["event"]["status"],
                if succeeded { "ok" } else { "error" }
            );
            assert_eq!(value["record"]["event"]["duration_ms"], 7);
            assert!(value["record"]["event"].get("request_id").is_none());
            assert!(!bytes.contains("SYNTHETIC_PRIVATE_"));
            drop(request);
        }
    }

    #[test]
    fn deep_running_event_is_distinct_from_queued_event() {
        let queued = serde_json::to_value(PromptExecutionEventPayload::Stage {
            stage: StagePayload::Deep,
            status: StageStatusPayload::Queued,
            detail: None,
        })
        .unwrap();
        let running = serde_json::to_value(PromptExecutionEventPayload::Stage {
            stage: StagePayload::Deep,
            status: StageStatusPayload::Running,
            detail: None,
        })
        .unwrap();
        assert_eq!(queued["status"], "queued");
        assert_eq!(running["status"], "running");
    }

    #[test]
    fn main_capability_grants_only_event_listener_permissions() {
        let capability: serde_json::Value =
            serde_json::from_str(include_str!("../capabilities/main.json"))
                .expect("main capability should contain valid JSON");

        assert_eq!(capability["identifier"], "main");
        assert_eq!(capability["windows"], serde_json::json!(["main"]));
        assert_eq!(
            capability["permissions"],
            serde_json::json!(["core:event:allow-listen", "core:event:allow-unlisten"])
        );
    }

    #[tokio::test]
    async fn privacy_completion_loader_failure_publishes_categorical_capability() {
        let root = tempfile::Builder::new()
            .prefix("SYNTHETIC_PRIVATE_COMPLETION_")
            .tempdir()
            .unwrap();
        let config = voxgolem_core::config::CompletionConfig {
            server_path: root.path().join("missing-server"),
            model_path: root.path().join("missing-model.gguf"),
            inference_provider: voxgolem_core::config::InferencePolicy::Auto,
        };
        let raw_error = match voxgolem_platform::completion::CompletionRuntime::start_with_policy(
            &config.server_path,
            &config.model_path,
            super::platform_inference_policy(config.inference_provider),
        )
        .await
        {
            Err(error) => error.to_string(),
            Ok(_) => panic!("synthetic missing server must fail before process launch"),
        };
        assert!(raw_error.contains("SYNTHETIC_PRIVATE_COMPLETION_"));
        let reason = match super::start_completion_runtime_for_publication(&config).await {
            Err(reason) => reason,
            Ok(_) => panic!("synthetic missing server must fail before process launch"),
        };
        let startup = Arc::new(Mutex::new(StartupStatePayload::Ready {
            cue_asset_paths: super::embedded_cue_asset_paths(),
            runtime_phase: RuntimePhasePayload::Sleeping,
            voice_input_available: false,
            voice_input_error: None,
            initial_silence_timeout_ms: DEFAULT_INITIAL_SILENCE_TIMEOUT_MS,
            silence_timeout_ms: DEFAULT_SILENCE_TIMEOUT_MS,
            selected_response_profile: ResponseProfilePayload::Fast,
            supported_response_profiles: vec![ResponseProfilePayload::Fast],
            prompt_cancellation_available: false,
            tts_enabled: false,
            tts_output_gain_db: 0.0,
            capabilities: vec![CapabilityPayload {
                id: "qwen_prediction",
                state: CapabilityStatePayload::Warming,
                reason: String::from("completion model is loading"),
                actual_provider: Some("cpu"),
            }],
        }));
        super::fail_startup_capability(&Mutex::new(()), &startup, "qwen_prediction", reason);
        let payload = serde_json::to_value(&*startup.lock().unwrap()).unwrap();
        let serialized = payload.to_string();
        assert!(!serialized.contains("SYNTHETIC_PRIVATE_COMPLETION_"));
        assert!(!serialized.contains(&raw_error));
        assert!(!serialized.contains("missing-server"));
        assert!(!serialized.contains("missing-model.gguf"));
        assert_eq!(payload["kind"], "ready");
        assert_eq!(payload["capabilities"][0]["state"], "failed");
        assert!(payload["capabilities"][0]["actual_provider"].is_null());
        assert_eq!(
            payload["capabilities"][0]["reason"],
            "completion runtime failed to initialize; check the completion server and model configuration, then restart the app"
        );
        let ipc = super::ipc_capabilities(&startup.lock().unwrap());
        assert_eq!(serde_json::to_value(ipc).unwrap(), payload["capabilities"]);
    }

    #[test]
    fn privacy_soul_failures_publish_categorical_startup_payloads() {
        let root = tempfile::Builder::new()
            .prefix("SYNTHETIC_PRIVATE_SOUL_")
            .tempdir()
            .unwrap();
        let _scope = super::test_storage::ScopedRoot::new(root.path().to_path_buf());
        let soul = super::test_storage::configuration_path().with_file_name("SOUL.md");
        std::fs::create_dir_all(soul.parent().unwrap()).unwrap();
        for (case, expected) in [
            (
                "missing",
                "could not read SOUL.md; create a readable UTF-8 SOUL.md beside config.toml",
            ),
            (
                "empty",
                "SOUL.md is empty; add a system prompt beside config.toml",
            ),
            (
                "invalid_utf8",
                "could not read SOUL.md; create a readable UTF-8 SOUL.md beside config.toml",
            ),
            (
                "directory",
                "could not read SOUL.md; create a readable UTF-8 SOUL.md beside config.toml",
            ),
        ] {
            match case {
                "empty" => std::fs::write(&soul, " \n\t").unwrap(),
                "invalid_utf8" => std::fs::write(&soul, [0xff]).unwrap(),
                "directory" => {
                    std::fs::remove_file(&soul).unwrap();
                    std::fs::create_dir(&soul).unwrap();
                }
                _ => {}
            }
            let error = load_llama_cpp_system_prompt().unwrap_err();
            let state = build_startup_error_app_state(
                default_voice_pipeline_config(),
                format!("failed to load SOUL.md: {error}"),
            );
            let payload = serde_json::to_value(&*state.startup_state.lock().unwrap()).unwrap();
            assert!(
                !payload.to_string().contains("SYNTHETIC_PRIVATE_SOUL_"),
                "{case}: {payload}"
            );
            assert_eq!(payload["kind"], "error");
            assert_eq!(
                payload["message"],
                format!("failed to load SOUL.md: {expected}")
            );
        }
    }

    #[test]
    fn privacy_voice_loader_stderr_and_payloads_exclude_private_details() {
        const CHILD: &str = "VOXGOLEM_SYNTHETIC_PRIVACY_CHILD";
        if std::env::var_os(CHILD).is_none() {
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "tests::privacy_voice_loader_stderr_and_payloads_exclude_private_details",
                    "--nocapture",
                ])
                .env(CHILD, "1")
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
            let stderr = String::from_utf8(output.stderr).unwrap();
            assert!(!stderr.contains("SYNTHETIC_PRIVATE_LOADER"), "{stderr}");
            assert_eq!(
                stderr,
                concat!(
                    "wake word runtime failed to initialize\n",
                    "Parakeet runtime failed to initialize\n",
                    "VAD runtime failed to initialize\n",
                )
            );
            return;
        }
        let root = tempfile::Builder::new()
            .prefix("SYNTHETIC_PRIVATE_LOADER_")
            .tempdir()
            .unwrap();
        let _scope = super::test_storage::ScopedRoot::new(root.path().to_path_buf());
        let state = configured_voice_test_state(root.path());
        let mut jobs = Vec::new();
        super::start_voice_runtime_initialization_with(
            &state,
            |_, _| {
                Err(String::from(
                    "/synthetic/SYNTHETIC_PRIVATE_LOADER/wake.onnx: synthetic failure",
                ))
            },
            |_| {
                Err(String::from(
                    "C:\\synthetic\\SYNTHETIC_PRIVATE_LOADER: synthetic failure",
                ))
            },
            |path| {
                std::fs::remove_file(path).unwrap();
                super::voice_activity::VoiceActivityRuntime::load(path)
                    .map(super::VoiceActivityRuntimeSlotValue::Real)
                    .map_err(|error| format!("{error:?}"))
            },
            |job| jobs.push(job),
        );
        assert_eq!(jobs.len(), 3);
        for job in jobs {
            job();
        }
        let payload = serde_json::to_string(&*state.startup_state.lock().unwrap()).unwrap();
        assert!(!payload.contains("SYNTHETIC_PRIVATE_LOADER"));
        assert!(super::ensure_voice_input_ready(&state).is_err());
        assert!(state.wake_word_runtime().is_none());
    }

    #[test]
    fn load_llama_cpp_system_prompt_reads_soul_file_from_appdata() {
        let temp_dir = tempfile::tempdir().expect("temp dir should be created");
        let appdata_path = temp_dir.path().join("VoxGolem");
        std::fs::create_dir_all(&appdata_path).expect("appdata path should be creatable");
        std::fs::write(
            appdata_path.join("SOUL.md"),
            "  You are JARVIS, concise and precise.  ",
        )
        .expect("SOUL.md should be writable");

        let _storage_root = super::test_storage::ScopedRoot::new(temp_dir.path().to_path_buf());

        let result = load_llama_cpp_system_prompt();

        assert_eq!(
            result.expect("SOUL.md should load"),
            "You are JARVIS, concise and precise.\n\nNo tools or web lookup are available on this local model route. Answer from the conversation and existing knowledge; explain when current information cannot be verified. Never claim a lookup or invent retrieved evidence."
        );
    }

    #[test]
    fn supported_response_profiles_includes_quality_when_configured() {
        let profiles =
            supported_response_profiles(&voxgolem_core::config::ResponseBackendConfig::LlamaCpp {
                server_path: PathBuf::from("llama-server.exe"),
                host: String::from("127.0.0.1"),
                port: 11_435,
                fast_model_path: PathBuf::from("fast.gguf"),
                quality_model_path: Some(PathBuf::from("quality.gguf")),
            });

        assert_eq!(
            profiles,
            vec![
                ResponseProfilePayload::Fast,
                ResponseProfilePayload::Quality
            ]
        );
    }

    #[test]
    fn opencode_startup_failure_reconciles_dependent_capabilities_and_settings() {
        let capability = |id, state| CapabilityPayload {
            id,
            state,
            reason: String::from("ready"),
            actual_provider: None,
        };
        let settings = AssistantSettingsPayload {
            instant: InstantChoicePayload::OpenCodeSolHigh,
            deep: AgentChoicePayload::OpenCodeSolHigh,
            review: AgentChoicePayload::OpenCodeLunaLow,
            deep_enabled: true,
            review_enabled: true,
            ..AssistantSettingsPayload::default()
        };

        let mut without_fallback = vec![
            capability("custom_provider", CapabilityStatePayload::NotConfigured),
            capability("opencode", CapabilityStatePayload::Available),
            capability("deep", CapabilityStatePayload::Available),
            capability("review", CapabilityStatePayload::Available),
        ];
        let reconciled = apply_opencode_startup_failure(
            &mut without_fallback,
            settings,
            String::from("OpenCode failed"),
        );
        assert!(!reconciled.deep_enabled);
        assert!(!reconciled.review_enabled);
        for id in ["opencode", "deep", "review"] {
            assert_eq!(
                without_fallback
                    .iter()
                    .find(|capability| capability.id == id)
                    .expect("capability")
                    .state,
                CapabilityStatePayload::Failed
            );
        }

        let mut with_custom = vec![
            capability("custom_provider", CapabilityStatePayload::Available),
            capability("opencode", CapabilityStatePayload::Available),
            capability("deep", CapabilityStatePayload::Available),
            capability("review", CapabilityStatePayload::Available),
        ];
        let reconciled = apply_opencode_startup_failure(
            &mut with_custom,
            settings,
            String::from("OpenCode failed"),
        );
        assert_eq!(reconciled.instant, InstantChoicePayload::CustomSolHigh);
        assert_eq!(reconciled.deep, AgentChoicePayload::CustomSolHigh);
        assert_eq!(reconciled.review, AgentChoicePayload::CustomLuna6Low);
        assert!(reconciled.deep_enabled);
        assert!(reconciled.review_enabled);
        assert!(with_custom.iter().any(|capability| {
            capability.id == "deep" && capability.state == CapabilityStatePayload::Available
        }));
        assert!(with_custom.iter().any(|capability| {
            capability.id == "review" && capability.state == CapabilityStatePayload::Available
        }));

        let mut with_custom = vec![
            capability("custom_provider", CapabilityStatePayload::Available),
            capability("opencode", CapabilityStatePayload::Available),
        ];
        let reconciled = apply_opencode_startup_failure(
            &mut with_custom,
            AssistantSettingsPayload {
                instant: InstantChoicePayload::OpenCodeLunaLow,
                ..settings
            },
            String::from("OpenCode failed"),
        );
        assert_eq!(reconciled.instant, InstantChoicePayload::CustomLuna6Low);
    }

    fn opencode_startup_test_state(settings: AssistantSettingsPayload) -> super::AppState {
        let state = build_nonfatal_config_error_app_state(
            default_voice_pipeline_config(),
            super::embedded_cue_asset_paths(),
            "synthetic startup".into(),
        );
        *state.conversation_session.lock().unwrap() =
            voxgolem_core::conversation::ConversationSession::execution_only(settings.into());
        if let StartupStatePayload::Ready { capabilities, .. } =
            &mut *state.startup_state.lock().unwrap()
        {
            *capabilities = ["custom_provider", "opencode", "deep", "review"]
                .into_iter()
                .map(|id| CapabilityPayload {
                    id,
                    state: if id == "custom_provider" {
                        CapabilityStatePayload::Available
                    } else {
                        CapabilityStatePayload::Warming
                    },
                    reason: "OpenCode startup is pending".into(),
                    actual_provider: None,
                })
                .collect();
        }
        state
    }

    #[test]
    fn opencode_failure_while_active_preserves_policy_and_settles_warming_dependents() {
        let settings = AssistantSettingsPayload {
            instant: InstantChoicePayload::CustomSolHigh,
            deep: AgentChoicePayload::OpenCodeSolHigh,
            review: AgentChoicePayload::OpenCodeSolHigh,
            deep_enabled: false,
            review_enabled: false,
            ..Default::default()
        };
        let state = opencode_startup_test_state(settings);
        state
            .conversation_session
            .lock()
            .unwrap()
            .admit_with_context("synthetic-request", "synthetic prompt", Vec::new())
            .unwrap();
        super::fail_opencode_startup(&state, "synthetic failure".into());
        assert_eq!(
            AssistantSettingsPayload::from(state.conversation_session.lock().unwrap().policy()),
            settings
        );
        assert!(state
            .conversation_session
            .lock()
            .unwrap()
            .has_active_execution());
        assert_eq!(
            state.assistant_settings_generation.load(Ordering::SeqCst),
            0
        );
        let startup = state.startup_state.lock().unwrap();
        let StartupStatePayload::Ready { capabilities, .. } = &*startup else {
            panic!("shell stays ready")
        };
        for id in ["opencode", "deep", "review"] {
            assert_eq!(
                capabilities
                    .iter()
                    .find(|capability| capability.id == id)
                    .unwrap()
                    .state,
                if id == "opencode" {
                    CapabilityStatePayload::Failed
                } else {
                    CapabilityStatePayload::Available
                }
            );
        }
    }

    #[tokio::test]
    async fn opencode_failure_idle_fallback_restores_custom_generation_readiness() {
        let settings = AssistantSettingsPayload {
            instant: InstantChoicePayload::OpenCodeSolHigh,
            deep: AgentChoicePayload::OpenCodeSolHigh,
            review: AgentChoicePayload::OpenCodeSolHigh,
            ..Default::default()
        };
        let state = opencode_startup_test_state(settings);
        super::fail_opencode_startup(&state, "synthetic failure".into());
        assert!(state.opencode_startup.wait(Duration::from_secs(3)).await);
        assert_eq!(
            AssistantSettingsPayload::from(state.conversation_session.lock().unwrap().policy())
                .instant
                .capability_id(),
            "custom_provider"
        );
        let startup = state.startup_state.lock().unwrap();
        let StartupStatePayload::Ready { capabilities, .. } = &*startup else {
            panic!("shell stays ready")
        };
        for id in ["custom_provider", "deep", "review"] {
            assert_eq!(
                capabilities
                    .iter()
                    .find(|capability| capability.id == id)
                    .unwrap()
                    .state,
                CapabilityStatePayload::Available
            );
        }
    }

    fn custom_startup_settings() -> AssistantSettingsPayload {
        AssistantSettingsPayload {
            instant: InstantChoicePayload::CustomSolHigh,
            deep: AgentChoicePayload::CustomSolHigh,
            review: AgentChoicePayload::CustomSolHigh,
            ..Default::default()
        }
    }

    #[test]
    fn opencode_failure_preserves_policy_during_preparation_or_reset() {
        for resetting in [false, true] {
            let initial = AssistantSettingsPayload {
                instant: InstantChoicePayload::OpenCodeSolHigh,
                deep: AgentChoicePayload::OpenCodeSolHigh,
                review: AgentChoicePayload::OpenCodeSolHigh,
                ..Default::default()
            };
            let state = opencode_startup_test_state(initial);
            let preparation = if resetting {
                state.reset_in_progress.store(true, Ordering::SeqCst);
                None
            } else {
                Some(
                    state
                        .conversation
                        .reserve_preparation("synthetic-preparing-request")
                        .unwrap(),
                )
            };
            let persisted = super::load_assistant_settings().unwrap();
            super::fail_opencode_startup(&state, "synthetic start failure".into());
            assert_eq!(
                AssistantSettingsPayload::from(state.conversation_session.lock().unwrap().policy()),
                initial
            );
            assert_eq!(
                state.assistant_settings_generation.load(Ordering::SeqCst),
                0
            );
            assert_eq!(super::load_assistant_settings().unwrap(), persisted);
            assert!(!state.opencode_startup.physical.has_pending());
            drop(preparation);
        }
    }

    #[test]
    fn opencode_warming_only_gates_generation_when_it_is_the_only_ready_provider() {
        let state = opencode_startup_test_state(custom_startup_settings());
        {
            let mut startup = state.startup_state.lock().unwrap();
            let StartupStatePayload::Ready { capabilities, .. } = &mut *startup else {
                panic!("ready shell")
            };
            super::mark_capability(
                capabilities,
                "custom_provider",
                CapabilityStatePayload::Unavailable,
                "synthetic unavailable".into(),
            );
        }
        super::project_opencode_startup(
            &state,
            CapabilityStatePayload::Warming,
            "OpenCode startup is pending",
        );
        super::ensure_startup_ready_for_prompt(&state.startup_state).unwrap();
        let startup = state.startup_state.lock().unwrap();
        let StartupStatePayload::Ready { capabilities, .. } = &*startup else {
            panic!("ready shell")
        };
        for id in ["opencode", "deep", "review"] {
            assert_eq!(
                capabilities.iter().find(|cap| cap.id == id).unwrap().state,
                CapabilityStatePayload::Warming
            );
        }
    }

    #[test]
    fn opencode_settlement_survives_an_older_profile_warming_snapshot() {
        for settled in [
            CapabilityStatePayload::Available,
            CapabilityStatePayload::Failed,
        ] {
            let state = opencode_startup_test_state(custom_startup_settings());
            let snapshot = super::startup_snapshot_for_profile_switch(
                &state.startup_state,
                ResponseProfilePayload::Fast,
                vec![ResponseProfilePayload::Fast],
            )
            .unwrap();
            let warming =
                super::startup_warming_state_from_snapshot(&snapshot, ResponseProfilePayload::Fast);
            super::project_opencode_startup(&state, settled, "synthetic settlement");
            super::begin_response_profile_switch_transition(
                &state.lifecycle_gate,
                &state.exit_cleanup_started,
                &state.conversation_session,
                &state.voice_pipeline_state,
                &state.startup_state,
                warming,
            )
            .unwrap();
            let startup = state.startup_state.lock().unwrap();
            let StartupStatePayload::WarmingModel { capabilities, .. } = &*startup else {
                panic!("local profile is warming")
            };
            assert_eq!(
                capabilities
                    .iter()
                    .find(|cap| cap.id == "opencode")
                    .unwrap()
                    .state,
                settled
            );
            for id in ["deep", "review"] {
                assert_eq!(
                    capabilities.iter().find(|cap| cap.id == id).unwrap().state,
                    CapabilityStatePayload::Available
                );
            }
        }
    }

    #[test]
    fn opencode_failure_does_not_reconcile_over_a_user_settings_operation() {
        let settings = AssistantSettingsPayload {
            instant: InstantChoicePayload::OpenCodeSolHigh,
            deep: AgentChoicePayload::OpenCodeSolHigh,
            review: AgentChoicePayload::OpenCodeSolHigh,
            ..Default::default()
        };
        let state = opencode_startup_test_state(settings);
        let _operation = Arc::clone(&state.settings_operation_lock)
            .try_lock_owned()
            .unwrap();
        super::fail_opencode_startup(&state, "synthetic failure".into());
        assert_eq!(
            AssistantSettingsPayload::from(state.conversation_session.lock().unwrap().policy()),
            settings
        );
        assert_eq!(
            state.assistant_settings_generation.load(Ordering::SeqCst),
            0
        );
    }

    #[test]
    fn opencode_startup_rejected_before_queue_leaves_no_physical_obligation() {
        for exiting in [false, true] {
            let state = opencode_startup_test_state(custom_startup_settings());
            state.exit_cleanup_started.store(exiting, Ordering::SeqCst);
            let installation =
                (!exiting).then(|| state.update_installation_gate.installation().unwrap());
            assert!(super::queue_opencode_startup(
                &state,
                || panic!("rejected work must never discover"),
                |_: (), _cancelled| async { Ok::<_, String>(7_u8) },
                |_, _| panic!("rejected work must never publish"),
                |_| async {},
            )
            .is_err());
            assert!(!state.opencode_startup.physical.has_pending());
            assert!(state.opencode_startup.ticket.lock().unwrap().is_none());
            assert!(state.opencode_startup.task.lock().unwrap().is_none());
            drop(installation);
            assert!(state.update_installation_gate.installation().is_ok());
        }
    }

    #[test]
    fn stale_opencode_startup_guard_cannot_unregister_a_successor() {
        let owner = Arc::new(super::OpencodeStartup::default());
        let update = Arc::new(super::UpdateActivity::default());
        let ticket = || {
            Arc::new(super::OpencodeStartupTicket {
                initial_policy_generation: 0,
                cancelled: tokio::sync::watch::channel(false).0,
            })
        };
        let old = ticket();
        let new = ticket();
        let guard = |ticket| super::OpencodeStartupGuard {
            owner: Arc::clone(&owner),
            ticket,
            _update: update.operation().unwrap(),
            _physical: owner.physical.register(),
        };
        let old_guard = guard(Arc::clone(&old));
        let new_guard = guard(Arc::clone(&new));
        *owner.ticket.lock().unwrap() = Some(Arc::clone(&new));
        drop(old_guard);
        assert!(Arc::ptr_eq(
            owner.ticket.lock().unwrap().as_ref().unwrap(),
            &new
        ));
        assert!(owner.physical.has_pending());
        assert!(update.installation().is_err());
        drop(new_guard);
        assert!(owner.ticket.lock().unwrap().is_none());
        assert!(!owner.physical.has_pending());
        assert!(update.installation().is_ok());
    }

    #[tokio::test]
    async fn opencode_background_discovery_does_not_hold_setup_or_custom_readiness() {
        let state = Arc::new(opencode_startup_test_state(custom_startup_settings()));
        let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let publisher = Arc::clone(&state);
        let published = Arc::new(AtomicBool::new(false));
        let publication = Arc::clone(&published);
        let caller = std::thread::current().id();
        super::queue_opencode_startup(
            &state,
            move || {
                entered_tx.send(std::thread::current().id()).unwrap();
                release_rx.recv().unwrap();
                Ok(())
            },
            |_, _cancelled| async { Ok::<_, String>(7_u8) },
            move |result, initial_policy_generation| {
                assert_eq!(initial_policy_generation, 0);
                assert_eq!(result.unwrap(), 7);
                publication.store(true, Ordering::SeqCst);
                super::project_opencode_startup(
                    &publisher,
                    CapabilityStatePayload::Available,
                    "ready",
                );
                None
            },
            |_| async { panic!("accepted synthetic server must not retire") },
        )
        .unwrap();
        let worker = tokio::time::timeout(Duration::from_secs(3), entered_rx)
            .await
            .unwrap()
            .unwrap();
        assert_ne!(worker, caller);
        assert!(!published.load(Ordering::SeqCst));
        assert!(!state.opencode_startup.wait(Duration::ZERO).await);
        assert!(state.update_installation_gate.installation().is_err());
        super::ensure_startup_ready_for_prompt(&state.startup_state).unwrap();
        {
            let startup = state.startup_state.lock().unwrap();
            let StartupStatePayload::Ready { capabilities, .. } = &*startup else {
                panic!("optional warming is not a global barrier")
            };
            assert_eq!(
                capabilities
                    .iter()
                    .find(|cap| cap.id == "opencode")
                    .unwrap()
                    .state,
                CapabilityStatePayload::Warming
            );
            assert_eq!(
                capabilities
                    .iter()
                    .find(|cap| cap.id == "custom_provider")
                    .unwrap()
                    .state,
                CapabilityStatePayload::Available
            );
        }
        release_tx.send(()).unwrap();
        assert!(state.opencode_startup.wait(Duration::from_secs(3)).await);
        assert!(published.load(Ordering::SeqCst));
        assert!(state.update_installation_gate.installation().is_ok());
    }

    #[tokio::test]
    async fn opencode_cancelled_waiter_keeps_blocking_discovery_and_update_lease_owned() {
        let state = opencode_startup_test_state(custom_startup_settings());
        let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        super::queue_opencode_startup(
            &state,
            move || {
                entered_tx.send(()).unwrap();
                release_rx.recv().unwrap();
                Ok(())
            },
            |_, _cancelled| async { Ok::<_, String>(7_u8) },
            |_, _| panic!("abandoned startup must not publish"),
            |_| async {},
        )
        .unwrap();
        tokio::time::timeout(Duration::from_secs(3), entered_rx)
            .await
            .unwrap()
            .unwrap();
        let task = state.opencode_startup.task.lock().unwrap().take().unwrap();
        task.abort();
        assert!(task.await.is_err());
        assert!(!state.opencode_startup.wait(Duration::ZERO).await);
        assert!(state.update_installation_gate.installation().is_err());
        assert!(super::queue_opencode_startup(
            &state,
            || Ok(()),
            |_, _cancelled| async { Ok::<_, String>(7_u8) },
            |_, _| None,
            |_| async {}
        )
        .is_err());
        release_tx.send(()).unwrap();
        assert!(state.opencode_startup.wait(Duration::from_secs(3)).await);
        assert!(state.update_installation_gate.installation().is_ok());
    }

    #[tokio::test]
    async fn opencode_late_success_after_exit_is_retired_before_physical_acknowledgement() {
        let state = Arc::new(opencode_startup_test_state(custom_startup_settings()));
        let (started_tx, started_rx) = tokio::sync::oneshot::channel();
        let (ready_tx, ready_rx) = std::sync::mpsc::channel();
        let (retiring_tx, retiring_rx) = tokio::sync::oneshot::channel();
        let (retired_tx, retired_rx) = tokio::sync::oneshot::channel();
        let published = Arc::new(AtomicBool::new(false));
        let publication = Arc::clone(&published);
        super::queue_opencode_startup(
            &state,
            || Ok(()),
            move |_, _cancelled| async move {
                // Models a synchronous native start returning in the same poll
                // after exit was requested; cancellation cannot preempt it.
                started_tx.send(()).unwrap();
                ready_rx.recv().unwrap();
                Ok::<_, String>(7_u8)
            },
            move |_, _initial_policy_generation| {
                publication.store(true, Ordering::SeqCst);
                panic!("exited startup must never publish");
            },
            move |server| async move {
                assert_eq!(server, 7);
                retiring_tx.send(()).unwrap();
                retired_rx.await.unwrap();
            },
        )
        .unwrap();
        tokio::time::timeout(Duration::from_secs(3), started_rx)
            .await
            .unwrap()
            .unwrap();
        super::begin_exit_cleanup(&state);
        assert!(!state.opencode_startup.wait(Duration::ZERO).await);
        run_serialized_shutdown(
            &state.shutdown_lock,
            &state.exit_cleanup_started,
            &state.shutdown_complete,
            || async { state.opencode_startup.wait(Duration::ZERO).await },
        )
        .await;
        assert!(
            !state.shutdown_complete.load(Ordering::Acquire),
            "queued/running startup cannot authorize an updater"
        );
        ready_tx.send(()).unwrap();
        tokio::time::timeout(Duration::from_secs(3), retiring_rx)
            .await
            .unwrap()
            .unwrap();
        assert!(!published.load(Ordering::SeqCst));
        assert!(!state.opencode_startup.wait(Duration::ZERO).await);
        assert!(state.update_installation_gate.installation().is_err());
        retired_tx.send(()).unwrap();
        assert!(state.opencode_startup.wait(Duration::from_secs(3)).await);
        assert!(state.update_installation_gate.installation().is_ok());
        run_serialized_shutdown(
            &state.shutdown_lock,
            &state.exit_cleanup_started,
            &state.shutdown_complete,
            || async { state.opencode_startup.wait(Duration::ZERO).await },
        )
        .await;
        assert!(state.shutdown_complete.load(Ordering::Acquire));
    }

    async fn write_opencode_test_settings(
        state: &super::AppState,
        settings: AssistantSettingsPayload,
    ) -> AssistantSettingsPayload {
        super::set_assistant_settings_from_state(
            super::AssistantSettingsCommandPayload {
                settings,
                web_enabled: None,
                speech_network_fallback: None,
                fast_mode: None,
                speech_language: None,
                speech_tts_provider: None,
                speech_tts_voice: None,
            },
            state,
        )
        .await
        .expect("real preference writer accepts synthetic settings")
        .settings
    }

    async fn assert_policy_write_preserves_opencode_startup(hold_discovery: bool) {
        let state = Arc::new(opencode_startup_test_state(custom_startup_settings()));
        let (discover_tx, discover_rx) = tokio::sync::oneshot::channel();
        let (discovery_ready_tx, discovery_ready_rx) = std::sync::mpsc::channel();
        let (started_tx, started_rx) = tokio::sync::oneshot::channel();
        let (ready_tx, ready_rx) = tokio::sync::oneshot::channel();
        let published = Arc::new(Mutex::new(None));
        let publication = Arc::clone(&published);
        let publisher = Arc::clone(&state);
        let retired = Arc::new(AtomicBool::new(false));
        let retirement = Arc::clone(&retired);
        super::queue_opencode_startup(
            &state,
            move || {
                let _ = discover_tx.send(());
                if hold_discovery {
                    discovery_ready_rx.recv().unwrap();
                }
                Ok(())
            },
            move |_, _cancelled| async move {
                let _ = started_tx.send(());
                if !hold_discovery {
                    ready_rx.await.unwrap();
                }
                Ok::<_, String>(7_u8)
            },
            move |result, initial_policy_generation| {
                super::finish_opencode_startup_result(
                    &publisher,
                    result,
                    initial_policy_generation,
                    |server| {
                        *publication.lock().unwrap() = Some(server);
                        None
                    },
                )
            },
            move |_| async move {
                retirement.store(true, Ordering::SeqCst);
            },
        )
        .unwrap();
        if hold_discovery {
            tokio::time::timeout(Duration::from_secs(3), discover_rx)
                .await
                .unwrap()
                .unwrap();
        } else {
            tokio::time::timeout(Duration::from_secs(3), started_rx)
                .await
                .unwrap()
                .unwrap();
        }
        let initial_generation = state.assistant_settings_generation.load(Ordering::SeqCst);
        let mut requested = custom_startup_settings();
        if hold_discovery {
            requested.prefetch = !requested.prefetch;
        } else {
            requested.instant = InstantChoicePayload::CustomSolMedium;
        }
        let acknowledged = write_opencode_test_settings(&state, requested).await;
        assert!(state.assistant_settings_generation.load(Ordering::SeqCst) > initial_generation);
        assert!(published.lock().unwrap().is_none());
        if hold_discovery {
            discovery_ready_tx.send(()).unwrap();
        } else {
            ready_tx.send(()).unwrap();
        }
        assert!(state.opencode_startup.wait(Duration::from_secs(3)).await);
        assert_eq!(
            *published.lock().unwrap(),
            Some(7),
            "valid immutable server configuration remains current"
        );
        assert!(!retired.load(Ordering::SeqCst));
        assert_eq!(
            AssistantSettingsPayload::from(state.conversation_session.lock().unwrap().policy()),
            acknowledged
        );
        assert_eq!(
            super::load_assistant_settings().unwrap(),
            Some(acknowledged)
        );
        let startup = state.startup_state.lock().unwrap();
        let StartupStatePayload::Ready { capabilities, .. } = &*startup else {
            panic!("ready shell")
        };
        assert_eq!(
            capabilities
                .iter()
                .find(|cap| cap.id == "opencode")
                .unwrap()
                .state,
            CapabilityStatePayload::Available
        );
    }

    #[tokio::test]
    async fn opencode_policy_change_during_discovery_preserves_ready_server() {
        assert_policy_write_preserves_opencode_startup(true).await;
    }

    #[tokio::test]
    async fn opencode_policy_change_during_server_start_preserves_ready_server() {
        assert_policy_write_preserves_opencode_startup(false).await;
    }

    #[tokio::test]
    async fn opencode_failure_after_policy_change_preserves_acknowledged_policy_and_file() {
        let initial = AssistantSettingsPayload {
            instant: InstantChoicePayload::OpenCodeSolHigh,
            deep: AgentChoicePayload::OpenCodeSolHigh,
            review: AgentChoicePayload::OpenCodeSolHigh,
            ..Default::default()
        };
        let state = Arc::new(opencode_startup_test_state(initial));
        let (started_tx, started_rx) = tokio::sync::oneshot::channel();
        let (ready_tx, ready_rx) = tokio::sync::oneshot::channel();
        let publisher = Arc::clone(&state);
        super::queue_opencode_startup(
            &state,
            || Ok(()),
            move |_, _cancelled| async move {
                started_tx.send(()).unwrap();
                ready_rx.await.unwrap();
                Err::<u8, _>("synthetic start failure".into())
            },
            move |result, initial_policy_generation| {
                super::finish_opencode_startup_result(
                    &publisher,
                    result,
                    initial_policy_generation,
                    |_| panic!("failed server cannot publish"),
                )
            },
            |_| async { panic!("failed start has no successful server") },
        )
        .unwrap();
        tokio::time::timeout(Duration::from_secs(3), started_rx)
            .await
            .unwrap()
            .unwrap();
        let requested = AssistantSettingsPayload {
            prefetch: !initial.prefetch,
            ..initial
        };
        let acknowledged = write_opencode_test_settings(&state, requested).await;
        let path = super::response_profile_state_path().unwrap();
        let bytes = std::fs::read(&path).unwrap();
        ready_tx.send(()).unwrap();
        assert!(state.opencode_startup.wait(Duration::from_secs(3)).await);
        assert_eq!(
            AssistantSettingsPayload::from(state.conversation_session.lock().unwrap().policy()),
            acknowledged
        );
        assert_eq!(
            std::fs::read(path).unwrap(),
            bytes,
            "startup must not overwrite a newer user acknowledgement"
        );
        let startup = state.startup_state.lock().unwrap();
        let StartupStatePayload::Ready { capabilities, .. } = &*startup else {
            panic!("ready shell")
        };
        let provider = capabilities
            .iter()
            .find(|cap| cap.id == "opencode")
            .unwrap();
        assert_eq!(provider.state, CapabilityStatePayload::Failed);
        assert_eq!(provider.reason, "synthetic start failure");
    }

    #[tokio::test]
    async fn opencode_discovery_failure_uses_current_failure_projection() {
        let state = Arc::new(opencode_startup_test_state(custom_startup_settings()));
        let publisher = Arc::clone(&state);
        super::queue_opencode_startup(
            &state,
            || Err::<(), _>("synthetic discovery failure".into()),
            |_, _cancelled| async {
                Err::<voxgolem_platform::opencode::OpencodeServer, _>("must not start".into())
            },
            move |result, initial_policy_generation| {
                super::finish_opencode_startup(&publisher, result, initial_policy_generation)
            },
            |server| async move {
                let _ = server.shutdown().await;
            },
        )
        .unwrap();
        assert!(state.opencode_startup.wait(Duration::from_secs(3)).await);
        let startup = state.startup_state.lock().unwrap();
        let StartupStatePayload::Ready { capabilities, .. } = &*startup else {
            panic!("shell stays ready")
        };
        assert_eq!(
            capabilities
                .iter()
                .find(|cap| cap.id == "opencode")
                .unwrap()
                .state,
            CapabilityStatePayload::Failed
        );
        assert_eq!(
            capabilities
                .iter()
                .find(|cap| cap.id == "custom_provider")
                .unwrap()
                .state,
            CapabilityStatePayload::Available
        );
    }

    #[tokio::test]
    async fn opencode_async_failure_persists_fallback_in_the_origin_scope() {
        let settings = AssistantSettingsPayload {
            instant: InstantChoicePayload::OpenCodeSolHigh,
            deep: AgentChoicePayload::OpenCodeSolHigh,
            review: AgentChoicePayload::OpenCodeSolHigh,
            ..Default::default()
        };
        let state = Arc::new(opencode_startup_test_state(settings));
        let publisher = Arc::clone(&state);
        super::queue_opencode_startup(
            &state,
            || Err::<(), _>("synthetic discovery failure".into()),
            |_, _cancelled| async {
                Err::<voxgolem_platform::opencode::OpencodeServer, _>("must not start".into())
            },
            move |result, initial_policy_generation| {
                super::finish_opencode_startup(&publisher, result, initial_policy_generation)
            },
            |server| async move {
                let _ = server.shutdown().await;
            },
        )
        .unwrap();
        assert!(state.opencode_startup.wait(Duration::from_secs(3)).await);
        let actual =
            AssistantSettingsPayload::from(state.conversation_session.lock().unwrap().policy());
        assert_eq!(actual.instant, InstantChoicePayload::CustomSolHigh);
        assert_eq!(super::load_assistant_settings().unwrap(), Some(actual));
    }

    #[test]
    fn model_path_for_profile_rejects_quality_when_missing() {
        let result = model_path_for_profile(
            ResponseProfilePayload::Quality,
            Path::new("fast.gguf"),
            None,
        );

        assert_eq!(
            result,
            Err(String::from("response profile `quality` is not supported"))
        );
    }

    #[test]
    fn restored_runtime_marks_requested_profile_failed() {
        let mut capabilities = vec![
            CapabilityPayload {
                id: "local_fast",
                state: CapabilityStatePayload::Available,
                reason: String::from("ready"),
                actual_provider: Some("cpu"),
            },
            CapabilityPayload {
                id: "local_quality",
                state: CapabilityStatePayload::Available,
                reason: String::from("ready"),
                actual_provider: Some("cpu"),
            },
        ];

        update_restored_profile_capabilities(
            &mut capabilities,
            ResponseProfilePayload::Quality,
            ResponseProfilePayload::Fast,
            "failed at /home/private/model.gguf on http://127.0.0.1:8080",
            "cpu",
        );

        assert_eq!(capabilities[0].state, CapabilityStatePayload::Available);
        assert_eq!(capabilities[0].actual_provider, Some("cpu"));
        assert_eq!(capabilities[1].state, CapabilityStatePayload::Failed);
        assert_eq!(
            capabilities[1].reason,
            "failed to initialize requested quality profile"
        );
        assert!(!capabilities[1].reason.contains("/home/private"));
        assert!(!capabilities[1].reason.contains("127.0.0.1"));
        assert_eq!(capabilities[1].actual_provider, None);
    }

    #[test]
    fn same_profile_restore_marks_recovered_runtime_available() {
        let mut capabilities = vec![CapabilityPayload {
            id: "local_fast",
            state: CapabilityStatePayload::Failed,
            reason: String::from("old failure"),
            actual_provider: None,
        }];

        update_restored_profile_capabilities(
            &mut capabilities,
            ResponseProfilePayload::Fast,
            ResponseProfilePayload::Fast,
            "transient failure",
            "cuda",
        );

        assert_eq!(capabilities[0].state, CapabilityStatePayload::Available);
        assert_eq!(capabilities[0].reason, "ready");
        assert_eq!(capabilities[0].actual_provider, Some("cuda"));
    }

    #[test]
    fn failed_same_profile_retry_keeps_shell_ready_with_failed_local_capability() {
        let snapshot = super::StartupSnapshot {
            cue_asset_paths: super::CueAssetPathsPayload {
                start_listening: String::from("start"),
                stop_listening: String::from("stop"),
            },
            voice_input_available: true,
            voice_input_error: None,
            initial_silence_timeout_ms: DEFAULT_INITIAL_SILENCE_TIMEOUT_MS,
            silence_timeout_ms: 1_500,
            tts_enabled: true,
            tts_output_gain_db: 0.0,
            supported_response_profiles: vec![ResponseProfilePayload::Fast],
            capabilities: vec![CapabilityPayload {
                id: "local_fast",
                state: CapabilityStatePayload::Available,
                reason: String::from("ready"),
                actual_provider: Some("cuda"),
            }],
        };

        let state = super::startup_state_after_profile_restore_failure(
            &snapshot,
            ResponseProfilePayload::Fast,
            ResponseProfilePayload::Fast,
            "failed at /home/private/requested.gguf",
            "failed at http://127.0.0.1:8080/restore",
        );

        let super::StartupStatePayload::Ready {
            selected_response_profile,
            capabilities,
            ..
        } = state
        else {
            panic!("local retry failure must not disable the shell");
        };
        assert_eq!(selected_response_profile, ResponseProfilePayload::Fast);
        assert_eq!(capabilities[0].state, CapabilityStatePayload::Failed);
        assert_eq!(
            capabilities[0].reason,
            "failed to initialize requested fast profile; retry failed"
        );
        assert!(!capabilities[0].reason.contains("/home/private"));
        assert!(!capabilities[0].reason.contains("127.0.0.1"));
        assert_eq!(capabilities[0].actual_provider, None);
    }

    #[test]
    fn parse_persisted_state_supports_fast_and_quality() {
        assert_eq!(
            parse_persisted_state("selected_response_profile = \"fast\"\n")
                .expect("fast profile should parse")
                .selected_response_profile,
            Some(ResponseProfilePayload::Fast)
        );
        assert_eq!(
            parse_persisted_state("selected_response_profile = \"quality\"\n")
                .expect("quality profile should parse")
                .selected_response_profile,
            Some(ResponseProfilePayload::Quality)
        );
    }

    #[test]
    fn parse_persisted_state_reads_profile_and_tts_flag() {
        let persisted =
            parse_persisted_state("selected_response_profile = \"fast\"\ntts_enabled = true\n")
                .expect("state should parse");

        assert_eq!(
            persisted.selected_response_profile,
            Some(ResponseProfilePayload::Fast)
        );
        assert_eq!(persisted.tts_enabled, Some(true));
    }

    #[test]
    fn parse_persisted_state_reads_ui_text_size() {
        let persisted = parse_persisted_state(
            "selected_response_profile = \"fast\"\ntts_enabled = true\nui_text_size = \"extra_large\"\n",
        )
        .expect("state should parse");

        assert_eq!(persisted.ui_text_size, Some(UiTextSizePayload::ExtraLarge));
    }

    #[test]
    fn parse_persisted_state_reads_ui_theme() {
        let persisted = parse_persisted_state(
            "selected_response_profile = \"fast\"\ntts_enabled = true\nui_text_size = \"large\"\nui_theme = \"dark\"\n",
        )
        .expect("state should parse");

        assert_eq!(persisted.ui_theme, Some(UiThemePayload::Dark));
    }

    #[test]
    fn legacy_slate_theme_publishes_and_persists_dark_on_next_write() {
        let directory = tempfile::tempdir().unwrap();
        let _root = super::test_storage::ScopedRoot::new(directory.path().to_path_buf());
        let legacy = parse_persisted_state("ui_theme = \"slate\"\n").unwrap();
        assert_eq!(legacy.ui_theme, Some(UiThemePayload::Dark));
        let path = super::response_profile_state_path().unwrap();
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, "ui_theme = \"slate\"\n").unwrap();
        let state = build_nonfatal_config_error_app_state(
            default_voice_pipeline_config(),
            super::embedded_cue_asset_paths(),
            "synthetic".into(),
        );
        let mut wire =
            serde_json::to_value(get_app_snapshot_from_state(&state).unwrap().preferences).unwrap();
        assert_eq!(wire["ui_theme"], "dark");
        wire["ui_theme"] = "slate".into();
        let requested = serde_json::from_value(wire).unwrap();
        let accepted =
            tauri::async_runtime::block_on(set_preferences_from_state(requested, &state)).unwrap();
        assert_eq!(accepted.ui_theme, UiThemePayload::Dark);
        assert_eq!(
            load_persisted_ui_theme().unwrap(),
            Some(UiThemePayload::Dark)
        );
        let persisted = fs::read_to_string(path).unwrap();
        assert!(persisted.contains("ui_theme = \"dark\""));
        assert!(!persisted.contains("slate"));
    }

    #[test]
    fn parse_persisted_state_reads_assistant_settings() {
        let state = parse_persisted_state(
            "assistant_instant = \"custom-luna-low\"\nassistant_deep = \"opencode-sol-high\"\nassistant_review = \"custom-sol-high\"\nassistant_deep_enabled = true\nassistant_review_enabled = false\nassistant_prefetch = true\nassistant_completion = false\n",
        )
        .expect("assistant settings should parse");

        assert_eq!(
            state.assistant_settings,
            Some(AssistantSettingsPayload {
                instant: InstantChoicePayload::CustomLuna6Low,
                deep: AgentChoicePayload::OpenCodeSolHigh,
                review: AgentChoicePayload::CustomSolHigh,
                deep_enabled: true,
                review_enabled: false,
                prefetch: true,
                completion: false,
            })
        );
    }

    #[test]
    fn parse_persisted_state_reads_and_validates_auto_update_download() {
        let enabled = parse_persisted_state("auto_update_download = true\n")
            .expect("automatic update preference should parse");

        assert_eq!(enabled.auto_update_download, Some(true));
        assert!(parse_persisted_state("auto_update_download = sometimes\n").is_err());
    }

    #[test]
    fn parse_persisted_state_reads_and_validates_auto_update_install() {
        let enabled = parse_persisted_state("auto_update_install = true\n")
            .expect("automatic install preference should parse");
        let disabled = parse_persisted_state("auto_update_install = false\n")
            .expect("automatic install preference should parse");

        assert_eq!(enabled.auto_update_install, Some(true));
        assert_eq!(disabled.auto_update_install, Some(false));
        assert!(parse_persisted_state("auto_update_install = sometimes\n").is_err());
    }

    #[test]
    fn automatic_update_preferences_default_on_and_persist_independently() {
        let temp_dir = tempfile::tempdir().expect("temp dir should be created");
        let _storage_root = super::test_storage::ScopedRoot::new(temp_dir.path().to_path_buf());

        assert!(load_auto_update_download().expect("missing download preference should default"));
        assert!(load_auto_update_install().expect("missing install preference should default"));
        persist_auto_update_download(false).expect("download preference should persist");
        persist_auto_update_install(false).expect("install preference should persist");
        let persisted = load_persisted_state().expect("preferences should reload");

        assert_eq!(persisted.auto_update_download, Some(false));
        assert_eq!(persisted.auto_update_install, Some(false));
    }

    #[test]
    fn agent_json_parsers_reject_unknown_fields_and_accept_escaped_text() {
        assert!(parse_deep_agent_json(
            r#"{"complete_answer":"answer","voice_summary":"Done.","sources":[],"extra":true}"#,
            1,
            true,
        )
        .is_err());
        let review = parse_review_agent_json(
            r#"{"decision":"rewrite","replacement":{"type":"text","content":"Use \"quoted\" text, then continue."},"correction":"Correction: Use the verified value."}"#,
        )
        .expect("escaped Review JSON should parse");
        assert!(matches!(
            review.decision,
            voxgolem_core::agent_pipeline::ReviewDecision::Rewrite { replacement, .. }
                if matches!(&replacement, voxgolem_core::assistant::Content::Text(text) if text.contains("quoted"))
        ));
        assert!(parse_review_agent_json(r#"{"decision":"keep","extra":true}"#).is_err());
    }

    #[test]
    fn persist_assistant_settings_preserves_legacy_profile() {
        let temp_dir = tempfile::tempdir().expect("temp dir should be created");
        let _storage_root = super::test_storage::ScopedRoot::new(temp_dir.path().to_path_buf());

        persist_selected_response_profile(ResponseProfilePayload::Quality)
            .expect("profile should persist");
        let settings = AssistantSettingsPayload {
            instant: InstantChoicePayload::OpenCodeLunaLow,
            completion: false,
            ..AssistantSettingsPayload::default()
        };
        persist_assistant_settings(settings).expect("assistant settings should persist");
        let persisted = load_persisted_state().expect("state should reload");

        assert_eq!(
            persisted.selected_response_profile,
            Some(ResponseProfilePayload::Quality)
        );
        assert_eq!(persisted.assistant_settings, Some(settings));
    }

    #[test]
    fn persist_validated_preferences_replaces_every_preference_in_one_state() {
        let temp_dir = tempfile::tempdir().expect("temp dir should be created");
        let _storage_root = super::test_storage::ScopedRoot::new(temp_dir.path().to_path_buf());
        let previous = PersistedState {
            web_enabled: Some(true),
            speech_network_fallback: Some(true),
            fast_mode: None,
            speech_language: super::validated_ipc_text("synthetic-old-language"),
            speech_tts_provider: super::validated_ipc_text("synthetic-old-tts"),
            speech_tts_voice: super::validated_ipc_text("synthetic-old-voice"),
            auto_update_download: Some(false),
            auto_update_install: Some(true),
            selected_response_profile: Some(ResponseProfilePayload::Fast),
            tts_enabled: Some(false),
            ui_text_size: Some(UiTextSizePayload::Small),
            ui_theme: Some(UiThemePayload::Light),
            assistant_settings: Some(AssistantSettingsPayload::default()),
        };
        persist_state(previous.clone()).expect("previous state should persist");
        let preferences = voxgolem_core::ipc::ValidatedPreferences {
            web_enabled: false,
            speech_network_fallback: false,
            fast_mode: false,
            speech_language: super::validated_ipc_text("synthetic-language"),
            speech_tts_provider: super::validated_ipc_text("synthetic-tts"),
            speech_tts_voice: super::validated_ipc_text("synthetic-voice"),
            instant: voxgolem_core::ipc::InstantModelChoice::CustomLuna6Low,
            deep: voxgolem_core::ipc::AgentModelChoice::CustomSolHigh,
            review: voxgolem_core::ipc::AgentModelChoice::OpenCodeLunaLow,
            deep_enabled: true,
            review_enabled: true,
            prefetch: true,
            completion: false,
            response_profile: voxgolem_core::ipc::ResponseProfile::Quality,
            tts_enabled: true,
            ui_theme: voxgolem_core::ipc::UiTheme::Dark,
            ui_text_size: voxgolem_core::ipc::UiTextSize::ExtraLarge,
        };

        let replaced = persist_validated_preferences(&preferences)
            .expect("complete preferences should persist");
        let persisted = load_persisted_state().expect("state should reload");

        assert_eq!(replaced, previous);
        assert_eq!(
            persisted,
            PersistedState {
                web_enabled: Some(false),
                speech_network_fallback: Some(false),
                fast_mode: None,
                speech_language: preferences.speech_language.clone(),
                speech_tts_provider: preferences.speech_tts_provider.clone(),
                speech_tts_voice: preferences.speech_tts_voice.clone(),
                selected_response_profile: Some(ResponseProfilePayload::Quality),
                auto_update_download: Some(false),
                auto_update_install: Some(true),
                tts_enabled: Some(true),
                ui_text_size: Some(UiTextSizePayload::ExtraLarge),
                ui_theme: Some(UiThemePayload::Dark),
                assistant_settings: Some(AssistantSettingsPayload {
                    instant: InstantChoicePayload::CustomLuna6Low,
                    deep: AgentChoicePayload::CustomSolHigh,
                    review: AgentChoicePayload::OpenCodeLunaLow,
                    deep_enabled: true,
                    review_enabled: true,
                    prefetch: true,
                    completion: false,
                }),
            }
        );
    }

    #[test]
    fn canonical_rollback_preserves_later_update_preferences() {
        let directory = tempfile::tempdir().unwrap();
        let _root = super::test_storage::ScopedRoot::new(directory.path().to_path_buf());
        let state = build_nonfatal_config_error_app_state(
            default_voice_pipeline_config(),
            super::embedded_cue_asset_paths(),
            "synthetic".into(),
        );
        let initial = get_app_snapshot_from_state(&state).unwrap().preferences;
        persist_state(PersistedState::from(&initial)).unwrap();
        let mut proposed = initial.clone();
        proposed.ui_theme = voxgolem_core::ipc::UiTheme::Light;
        let previous = persist_validated_preferences(&proposed).unwrap();
        super::persist_auto_update_install(false).unwrap();
        super::restore_persisted_state(previous, &proposed).unwrap();
        let restored = load_persisted_state().unwrap();
        assert_eq!(restored.ui_theme, PersistedState::from(&initial).ui_theme);
        assert_eq!(restored.auto_update_install, Some(false));
    }

    #[test]
    fn canonical_rollback_never_replaces_newer_preferences() {
        let directory = tempfile::tempdir().unwrap();
        let _root = super::test_storage::ScopedRoot::new(directory.path().to_path_buf());
        let state = build_nonfatal_config_error_app_state(
            default_voice_pipeline_config(),
            super::embedded_cue_asset_paths(),
            "synthetic".into(),
        );
        let initial = get_app_snapshot_from_state(&state).unwrap().preferences;
        let previous = persist_validated_preferences(&initial).unwrap();
        super::persist_ui_text_size(UiTextSizePayload::ExtraLarge).unwrap();
        let path = response_profile_state_path().unwrap();
        let bytes = fs::read(&path).unwrap();
        assert!(super::restore_persisted_state(previous, &initial).is_err());
        assert_eq!(fs::read(path).unwrap(), bytes);
    }

    #[test]
    fn startup_cleanup_removes_only_recognized_orphan_state_temps() {
        let temp_dir = tempfile::tempdir().expect("temp dir should be created");
        let _storage_root = super::test_storage::ScopedRoot::new(temp_dir.path().to_path_buf());
        let state_dir = temp_dir.path().join("VoxGolem");
        fs::create_dir_all(&state_dir).expect("state directory");
        let canonical = state_dir.join("state.toml");
        let orphan = state_dir.join("state.tmp-1234");
        let unrelated = state_dir.join("other.tmp-1234");
        let near_misses = [
            state_dir.join("state.tmp-"),
            state_dir.join("state.tmp-backup"),
            state_dir.join("state.tmp-1234.bak"),
        ];
        fs::write(&canonical, b"ui_theme = \"dark\"\n").expect("canonical fixture");
        fs::write(&orphan, b"partial").expect("orphan fixture");
        fs::write(&unrelated, b"keep").expect("unrelated fixture");
        for path in &near_misses {
            fs::write(path, b"keep").expect("near-miss fixture");
        }

        let state_lock = lock_persisted_state_file(&canonical).expect("state lock");
        let (started_tx, started_rx) = std::sync::mpsc::channel();
        let (cleanup_tx, cleanup_rx) = std::sync::mpsc::channel();
        let cleanup = super::spawn_runtime_worker(move || {
            cleanup_tx
                .send(cleanup_orphan_state_temps_with(|| {
                    started_tx.send(()).expect("cleanup started");
                }))
                .expect("cleanup result");
        });
        let started = started_rx.recv_timeout(Duration::from_secs(5));
        let blocked = cleanup_rx.recv_timeout(Duration::from_millis(20));
        drop(state_lock);
        started.expect("cleanup should reach lock boundary within the bound");
        assert!(matches!(
            blocked,
            Err(std::sync::mpsc::RecvTimeoutError::Timeout)
        ));
        cleanup_rx
            .recv_timeout(Duration::from_secs(1))
            .expect("cleanup result")
            .expect("orphan cleanup should succeed");
        cleanup.join().expect("cleanup worker");

        assert!(canonical.is_file());
        assert!(!orphan.exists());
        assert!(unrelated.is_file());
        assert!(near_misses.iter().all(|path| path.is_file()));
    }

    #[test]
    fn exit_rolls_back_a_profile_persisted_before_publication() {
        let temp_dir = tempfile::tempdir().expect("temp dir should be created");
        let _storage_root = super::test_storage::ScopedRoot::new(temp_dir.path().to_path_buf());
        let previous_settings = AssistantSettingsPayload::default();
        super::persist_profile_and_assistant_settings(
            ResponseProfilePayload::Fast,
            previous_settings,
        )
        .expect("previous profile should persist");
        super::persist_profile_and_assistant_settings(
            ResponseProfilePayload::Quality,
            AssistantSettingsPayload {
                instant: InstantChoicePayload::LocalQuality,
                ..previous_settings
            },
        )
        .expect("candidate profile should persist");

        let exit = Arc::new(AtomicBool::new(true));
        let generation = Arc::new(AtomicU64::new(8));
        drop(ProfilePersistenceRollback {
            previous_profile: ResponseProfilePayload::Fast,
            previous_settings,
            exit_cleanup_started: exit,
            switch_generation: generation,
            expected_generation: 7,
            armed: true,
        });
        let persisted = load_persisted_state().expect("state should reload");

        assert_eq!(
            persisted.selected_response_profile,
            Some(ResponseProfilePayload::Fast)
        );
        assert_eq!(persisted.assistant_settings, Some(previous_settings));
    }

    #[test]
    fn parse_persisted_state_rejects_invalid_ui_text_size() {
        let result = parse_persisted_state("ui_text_size = \"giant\"\n");

        assert!(result.is_err());
    }

    #[test]
    fn parse_persisted_state_rejects_invalid_ui_theme() {
        let result = parse_persisted_state("ui_theme = \"sepia\"\n");

        assert!(result.is_err());
    }

    #[test]
    fn load_persisted_tts_enabled_reads_boolean_flag_from_state_file() {
        let temp_dir = tempfile::tempdir().expect("temp dir should be created");
        let _storage_root = super::test_storage::ScopedRoot::new(temp_dir.path().to_path_buf());

        persist_tts_enabled(true).expect("tts flag should be written");
        let persisted = load_persisted_tts_enabled().expect("tts flag should load");

        assert_eq!(persisted, Some(true));
    }

    #[test]
    fn load_persisted_ui_text_size_reads_text_size_flag_from_state_file() {
        let temp_dir = tempfile::tempdir().expect("temp dir should be created");
        let _storage_root = super::test_storage::ScopedRoot::new(temp_dir.path().to_path_buf());

        persist_ui_text_size(UiTextSizePayload::Large).expect("text size should be written");
        let persisted = load_persisted_ui_text_size().expect("text size should load");

        assert_eq!(persisted, Some(UiTextSizePayload::Large));
    }

    #[test]
    fn load_persisted_ui_theme_reads_theme_flag_from_state_file() {
        let temp_dir = tempfile::tempdir().expect("temp dir should be created");
        let _storage_root = super::test_storage::ScopedRoot::new(temp_dir.path().to_path_buf());

        persist_ui_theme(UiThemePayload::Light).expect("theme should be written");
        let persisted = load_persisted_ui_theme().expect("theme should load");

        assert_eq!(persisted, Some(UiThemePayload::Light));
    }

    #[test]
    fn persist_selected_response_profile_preserves_tts_enabled_flag() {
        let temp_dir = tempfile::tempdir().expect("temp dir should be created");
        let _storage_root = super::test_storage::ScopedRoot::new(temp_dir.path().to_path_buf());

        persist_tts_enabled(true).expect("tts flag should be written");
        persist_selected_response_profile(ResponseProfilePayload::Quality)
            .expect("profile state should be written");

        let persisted = load_persisted_tts_enabled().expect("tts flag should load");

        assert_eq!(persisted, Some(true));
    }

    #[test]
    fn persist_ui_text_size_preserves_profile_and_tts_enabled_flags() {
        let temp_dir = tempfile::tempdir().expect("temp dir should be created");
        let _storage_root = super::test_storage::ScopedRoot::new(temp_dir.path().to_path_buf());

        persist_selected_response_profile(ResponseProfilePayload::Quality)
            .expect("profile state should be written");
        persist_tts_enabled(true).expect("tts flag should be written");
        persist_ui_text_size(UiTextSizePayload::Small).expect("text size should be written");
        let persisted = load_persisted_state().expect("persisted state should load");

        assert_eq!(
            persisted.selected_response_profile,
            Some(ResponseProfilePayload::Quality)
        );
        assert_eq!(persisted.tts_enabled, Some(true));
        assert_eq!(persisted.ui_text_size, Some(UiTextSizePayload::Small));
    }

    #[test]
    fn persist_ui_theme_preserves_existing_state_flags() {
        let temp_dir = tempfile::tempdir().expect("temp dir should be created");
        let _storage_root = super::test_storage::ScopedRoot::new(temp_dir.path().to_path_buf());

        persist_selected_response_profile(ResponseProfilePayload::Quality)
            .expect("profile state should be written");
        persist_tts_enabled(true).expect("tts flag should be written");
        persist_ui_text_size(UiTextSizePayload::ExtraLarge).expect("text size should be written");
        persist_ui_theme(UiThemePayload::Dark).expect("theme should be written");
        let persisted = load_persisted_state().expect("persisted state should load");

        assert_eq!(
            persisted.selected_response_profile,
            Some(ResponseProfilePayload::Quality)
        );
        assert_eq!(persisted.tts_enabled, Some(true));
        assert_eq!(persisted.ui_text_size, Some(UiTextSizePayload::ExtraLarge));
        assert_eq!(persisted.ui_theme, Some(UiThemePayload::Dark));
    }

    #[test]
    fn resolve_effective_tts_enabled_prefers_persisted_state() {
        let temp_dir = tempfile::tempdir().expect("temp dir should be created");
        let _storage_root = super::test_storage::ScopedRoot::new(temp_dir.path().to_path_buf());

        persist_tts_enabled(true).expect("tts flag should be written");
        let effective = resolve_effective_tts_enabled(false, true);

        assert!(effective);
    }

    #[test]
    fn resolve_effective_tts_enabled_ignores_persisted_true_without_service_configuration() {
        let temp_dir = tempfile::tempdir().expect("temp dir should be created");
        let _storage_root = super::test_storage::ScopedRoot::new(temp_dir.path().to_path_buf());

        persist_tts_enabled(true).expect("tts flag should be written");
        let effective = resolve_effective_tts_enabled(false, false);

        assert!(!effective);
    }

    #[test]
    fn persist_selected_response_profile_writes_state_file_in_appdata() {
        let temp_dir = tempfile::tempdir().expect("temp dir should be created");
        let _storage_root = super::test_storage::ScopedRoot::new(temp_dir.path().to_path_buf());

        persist_selected_response_profile(ResponseProfilePayload::Quality)
            .expect("profile state should be written");
        let state_path = response_profile_state_path().expect("state path should resolve");
        let state_contents =
            std::fs::read_to_string(&state_path).expect("state file should be readable");

        assert!(state_path
            .to_string_lossy()
            .replace('\\', "/")
            .ends_with("VoxGolem/state.toml"));
        assert_eq!(state_contents, "selected_response_profile = \"quality\"\n");
    }

    #[test]
    fn atomic_state_replacement_preserves_previous_file_when_write_fails() {
        let directory = tempfile::tempdir().expect("temporary directory");
        let path = directory.path().join("state.toml");
        std::fs::write(&path, b"previous").expect("previous state");
        let result = atomic_replace_state_file(&path.join("missing").join("state.toml"), b"next");
        assert!(result.is_err());
        assert_eq!(std::fs::read_to_string(path).unwrap(), "previous");
    }

    #[test]
    fn atomic_state_replacement_replaces_existing_file_repeatedly() {
        let directory = tempfile::tempdir().expect("temporary directory");
        let path = directory.path().join("state.toml");
        std::fs::write(&path, b"previous").expect("previous state");
        atomic_replace_state_file(&path, b"next").expect("replacement should succeed");
        assert_eq!(std::fs::read_to_string(path).unwrap(), "next");

        atomic_replace_state_file(&directory.path().join("state.toml"), b"latest")
            .expect("second replacement should succeed");
        assert_eq!(
            std::fs::read_to_string(directory.path().join("state.toml")).unwrap(),
            "latest"
        );
    }

    #[test]
    fn default_response_profile_stays_fast() {
        assert_eq!(default_response_profile(), ResponseProfilePayload::Fast);
    }

    #[test]
    fn maps_core_runtime_phase_to_payload() {
        assert!(matches!(
            to_runtime_phase_payload(voxgolem_core::runtime::RuntimePhase::Processing),
            RuntimePhasePayload::Processing
        ));
    }

    #[test]
    fn contract_response_profile_switch_requires_sleeping_runtime_phase() {
        let voice_pipeline_config = default_voice_pipeline_config();
        let voice_pipeline_state = Mutex::new(
            voxgolem_core::voice_pipeline::VoicePipelineState::new(voice_pipeline_config)
                .expect("voice pipeline should initialize"),
        );

        super::apply_voice_pipeline_transition(
            &voice_pipeline_state,
            voice_pipeline_config,
            voxgolem_core::voice_pipeline::VoicePipelineEvent::StartupValidated,
        )
        .expect("startup validation should set runtime to sleeping");
        assert_eq!(
            super::ensure_response_profile_switch_runtime_is_idle(&voice_pipeline_state),
            Ok(())
        );

        super::apply_voice_pipeline_transition(
            &voice_pipeline_state,
            voice_pipeline_config,
            voxgolem_core::voice_pipeline::VoicePipelineEvent::SubmitPrompt,
        )
        .expect("submit prompt should move runtime to executing");
        assert_eq!(
            super::ensure_response_profile_switch_runtime_is_idle(&voice_pipeline_state),
            Err(String::from(
                "response profile switch is only allowed while runtime is sleeping; current phase is executing"
            ))
        );
    }

    #[test]
    fn ingest_audio_processing_is_independent_of_response_backend_lock() {
        let state = build_nonfatal_config_error_app_state(
            default_voice_pipeline_config(),
            super::embedded_cue_asset_paths(),
            "synthetic".into(),
        );
        let response_operation = state.response_backend_operation_lock.lock().unwrap();
        let (sender, receiver) = std::sync::mpsc::channel();
        std::thread::scope(|scope| {
            let worker = scope.spawn(|| {
                let result = super::ingest_audio_frame_from_state(
                    vec![0.1, 0.2, 0.3],
                    Some("synthetic-frame".into()),
                    &state,
                )
                .map(|ingested| ingested.response);
                sender.send(result).unwrap();
            });
            let result = receiver.recv_timeout(Duration::from_secs(5));
            drop(response_operation);
            worker.join().expect("frame ingestion worker");
            let response = result
                .expect("actual frame ingestion must not wait for response ownership")
                .unwrap();
            assert_eq!(response.runtime_phase, RuntimePhasePayload::Sleeping);
            assert_eq!(response.preroll_samples, 3);
            assert_eq!(response.utterance_samples, 0);
        });
    }

    #[test]
    fn mark_silence_processing_allows_independent_audio_ingestion() {
        let state = build_nonfatal_config_error_app_state(
            default_voice_pipeline_config(),
            super::embedded_cue_asset_paths(),
            "synthetic".into(),
        );
        reset_voice_pipeline_to_waiting(
            &state.voice_pipeline_state,
            &state.wake_word_runtime,
            &state.voice_activity_runtime,
            state.voice_pipeline_config,
        )
        .expect("ready");
        super::apply_voice_pipeline_transition(
            &state.voice_pipeline_state,
            state.voice_pipeline_config,
            voxgolem_core::voice_pipeline::VoicePipelineEvent::WakeWordDetected { now_ms: 100 },
        )
        .expect("wake");
        super::apply_voice_pipeline_transition(
            &state.voice_pipeline_state,
            state.voice_pipeline_config,
            voxgolem_core::voice_pipeline::VoicePipelineEvent::SpeechDetected { now_ms: 200 },
        )
        .expect("speech");
        super::ingest_audio_frame_from_state(
            vec![0.1, 0.2, 0.3, 0.4],
            Some("utterance-frame".into()),
            &state,
        )
        .expect("ingest speech samples");
        state
            .partial_transcription
            .lock()
            .expect("partial scheduler")
            .start_session(1);

        let now_ms = 3_000;
        let action = super::apply_silence_check_with_input_reset(&state, now_ms)
            .expect("silence check should apply");
        assert!(matches!(
            action,
            voxgolem_core::voice_pipeline::VoicePipelineAction::FinishedUtterance { .. }
        ));

        let response_operation = state.response_backend_operation_lock.lock().unwrap();
        let (sender, receiver) = std::sync::mpsc::channel();
        std::thread::scope(|scope| {
            let worker = scope.spawn(|| {
                let result = super::ingest_audio_frame_from_state(
                    vec![0.1, 0.2, 0.3],
                    Some("preroll-frame".into()),
                    &state,
                )
                .map(|ingested| ingested.response);
                sender.send(result).unwrap();
            });
            let result = receiver.recv_timeout(Duration::from_secs(5));
            drop(response_operation);
            worker.join().expect("frame ingestion worker");
            let response = result
                .expect("actual frame ingestion must not wait for response ownership")
                .unwrap();
            assert_eq!(response.runtime_phase, RuntimePhasePayload::Processing);
            assert_eq!(response.preroll_samples, 3);
        });
    }

    #[test]
    fn invalidating_prefetch_waits_for_cancelled_task_to_settle() {
        let app_state = super::build_startup_error_app_state(
            super::default_voice_pipeline_config(),
            String::from("test"),
        );
        let cancelled = Arc::new(AtomicBool::new(false));
        let (sender, mut receiver) = tokio::sync::watch::channel(false);
        let cancellation_signal = Arc::new(sender);
        let task = tauri::async_runtime::spawn(async move {
            let _ = receiver.changed().await;
        });
        *app_state.prefetch_task.lock().unwrap() = Some(super::ActivePrefetch {
            generation: 1,
            cancelled: Arc::clone(&cancelled),
            cancellation_signal: Arc::clone(&cancellation_signal),
            local_cancellation: Arc::new(Mutex::new(None)),
            task: Some(task),
        });

        tauri::async_runtime::block_on(super::invalidate_and_wait_for_prefetch(&app_state))
            .expect("prefetch cancellation should settle");
        assert!(cancelled.load(Ordering::SeqCst));
        assert!(app_state.prefetch_task.lock().unwrap().is_none());
    }

    #[test]
    fn reset_prefetch_abort_does_not_wait_for_nonterminating_work() {
        let app_state = super::build_startup_error_app_state(
            super::default_voice_pipeline_config(),
            String::from("test"),
        );
        let cancelled = Arc::new(AtomicBool::new(false));
        let (sender, _) = tokio::sync::watch::channel(false);
        let cancellation_signal = Arc::new(sender);
        let task = tauri::async_runtime::spawn(async { std::future::pending::<()>().await });
        *app_state.prefetch_task.lock().unwrap() = Some(super::ActivePrefetch {
            generation: 1,
            cancelled: Arc::clone(&cancelled),
            cancellation_signal,
            local_cancellation: Arc::new(Mutex::new(None)),
            task: Some(task),
        });

        super::abort_prefetch(&app_state).expect("prefetch abort should be immediate");

        assert!(cancelled.load(Ordering::Acquire));
        assert!(app_state.prefetch_task.lock().unwrap().is_none());
    }

    #[test]
    fn contract_cue_assets_are_small_native_readiness_markers() {
        let cue_asset_paths = super::embedded_cue_asset_paths();

        assert_eq!(cue_asset_paths.start_listening, "native:start");
        assert_eq!(cue_asset_paths.stop_listening, "native:stop");
    }

    #[test]
    fn native_cue_entry_rejects_unowned_and_cancelled_tickets_without_output_access() {
        let state = build_nonfatal_config_error_app_state(
            default_voice_pipeline_config(),
            super::embedded_cue_asset_paths(),
            String::from("not configured"),
        );
        let result = tauri::async_runtime::block_on(super::activate_voice_cue_from_state(
            999,
            super::voice_cues::CueType::StartListening,
            &state,
        ));
        assert_eq!(result.unwrap().stage, "cancelled");
        let ticket = state
            .tts_audio_playback
            .reserve(voxgolem_audio::playback::PlaybackPurpose::Cue)
            .unwrap();
        state
            .tts_audio_playback
            .cancel_owned(ticket, voxgolem_audio::playback::PlaybackPurpose::Cue)
            .unwrap();
        let result = tauri::async_runtime::block_on(super::activate_voice_cue_from_state(
            ticket,
            super::voice_cues::CueType::StopListening,
            &state,
        ));
        assert_eq!(result.unwrap().stage, "cancelled");
    }

    #[test]
    fn start_listening_cue_is_a_short_lower_pitched_mono_chime() {
        let wav = super::START_LISTENING_CUE_WAV;
        assert_eq!(&wav[0..4], b"RIFF");
        assert_eq!(&wav[8..12], b"WAVE");
        assert_eq!(u16::from_le_bytes([wav[20], wav[21]]), 1);
        assert_eq!(u16::from_le_bytes([wav[22], wav[23]]), 1);
        let sample_rate = u32::from_le_bytes([wav[24], wav[25], wav[26], wav[27]]);
        assert_eq!(sample_rate, 48_000);
        assert_eq!(u16::from_le_bytes([wav[34], wav[35]]), 16);

        let data = wav
            .windows(4)
            .position(|chunk| chunk == b"data")
            .expect("cue should contain PCM data");
        let data_len =
            u32::from_le_bytes([wav[data + 4], wav[data + 5], wav[data + 6], wav[data + 7]])
                as usize;
        let samples = wav[data + 8..data + 8 + data_len]
            .chunks_exact(2)
            .map(|sample| i16::from_le_bytes([sample[0], sample[1]]))
            .collect::<Vec<_>>();
        let duration_ms = samples.len() as u64 * 1_000 / u64::from(sample_rate);
        assert!((180..=400).contains(&duration_ms));

        let positive_crossings = samples
            .windows(2)
            .filter(|pair| pair[0] <= 0 && pair[1] > 0)
            .count();
        let average_frequency = positive_crossings as u64 * 1_000 / duration_ms;
        assert!((300..=650).contains(&average_frequency));
        assert!(
            samples
                .iter()
                .map(|sample| sample.unsigned_abs())
                .max()
                .unwrap_or(0)
                <= 20_000
        );
    }

    #[test]
    fn stop_listening_cue_matches_the_soft_short_start_chime() {
        let wav = super::STOP_LISTENING_CUE_WAV;
        assert_eq!(&wav[0..4], b"RIFF");
        assert_eq!(&wav[8..12], b"WAVE");
        assert_eq!(u16::from_le_bytes([wav[20], wav[21]]), 1);
        assert_eq!(u16::from_le_bytes([wav[22], wav[23]]), 1);
        let sample_rate = u32::from_le_bytes([wav[24], wav[25], wav[26], wav[27]]);
        assert_eq!(sample_rate, 48_000);
        assert_eq!(u16::from_le_bytes([wav[34], wav[35]]), 16);

        let data = wav
            .windows(4)
            .position(|chunk| chunk == b"data")
            .expect("cue should contain PCM data");
        let data_len =
            u32::from_le_bytes([wav[data + 4], wav[data + 5], wav[data + 6], wav[data + 7]])
                as usize;
        let samples = wav[data + 8..data + 8 + data_len]
            .chunks_exact(2)
            .map(|sample| i16::from_le_bytes([sample[0], sample[1]]))
            .collect::<Vec<_>>();
        let duration_ms = samples.len() as u64 * 1_000 / u64::from(sample_rate);
        assert!((180..=400).contains(&duration_ms));

        let positive_crossings = samples
            .windows(2)
            .filter(|pair| pair[0] <= 0 && pair[1] > 0)
            .count();
        let average_frequency = positive_crossings as u64 * 1_000 / duration_ms;
        assert!((300..=650).contains(&average_frequency));
        assert!(samples.iter().all(|sample| sample.unsigned_abs() <= 12_000));
    }

    #[test]
    fn contract_response_profile_switch_requires_ready_startup_state() {
        let warming_state = Arc::new(Mutex::new(super::StartupStatePayload::WarmingModel {
            cue_asset_paths: super::CueAssetPathsPayload {
                start_listening: String::from("resources/start-listening.wav"),
                stop_listening: String::from("resources/stop-listening.wav"),
            },
            runtime_phase: RuntimePhasePayload::Initializing,
            voice_input_available: true,
            voice_input_error: None,
            initial_silence_timeout_ms: DEFAULT_INITIAL_SILENCE_TIMEOUT_MS,
            silence_timeout_ms: DEFAULT_SILENCE_TIMEOUT_MS,
            message: String::from("Loading local Gemma model..."),
            selected_response_profile: ResponseProfilePayload::Quality,
            supported_response_profiles: vec![
                ResponseProfilePayload::Fast,
                ResponseProfilePayload::Quality,
            ],
            prompt_cancellation_available: false,
            tts_enabled: false,
            tts_output_gain_db: 3.0,
            capabilities: Vec::new(),
        }));

        assert_eq!(
            super::ensure_startup_ready_for_profile_switch(&warming_state),
            Err(String::from(
                "response backend is busy; wait for the active operation to finish"
            ))
        );

        let ready_state = Arc::new(Mutex::new(super::StartupStatePayload::Ready {
            cue_asset_paths: super::CueAssetPathsPayload {
                start_listening: String::from("resources/start-listening.wav"),
                stop_listening: String::from("resources/stop-listening.wav"),
            },
            runtime_phase: RuntimePhasePayload::Sleeping,
            voice_input_available: true,
            voice_input_error: None,
            initial_silence_timeout_ms: DEFAULT_INITIAL_SILENCE_TIMEOUT_MS,
            silence_timeout_ms: DEFAULT_SILENCE_TIMEOUT_MS,
            selected_response_profile: ResponseProfilePayload::Fast,
            supported_response_profiles: vec![
                ResponseProfilePayload::Fast,
                ResponseProfilePayload::Quality,
            ],
            prompt_cancellation_available: false,
            tts_enabled: false,
            tts_output_gain_db: 3.0,
            capabilities: Vec::new(),
        }));

        assert_eq!(
            super::ensure_startup_ready_for_profile_switch(&ready_state),
            Ok(())
        );
    }

    #[test]
    fn current_silence_deadline_uses_refreshed_speech_activity_plus_timeout() {
        let voice_pipeline_config = default_voice_pipeline_config();
        let voice_pipeline_state = voxgolem_core::voice_pipeline::apply_voice_pipeline_event(
            &voxgolem_core::voice_pipeline::VoicePipelineState::new(voice_pipeline_config)
                .expect("voice pipeline should initialize"),
            voice_pipeline_config,
            voxgolem_core::voice_pipeline::VoicePipelineEvent::StartupValidated,
        )
        .expect("startup validation should succeed");
        let listening_state = voxgolem_core::voice_pipeline::apply_voice_pipeline_event(
            &voice_pipeline_state.0,
            voice_pipeline_config,
            voxgolem_core::voice_pipeline::VoicePipelineEvent::WakeWordDetected { now_ms: 100 },
        )
        .expect("wake word should start listening");
        assert_eq!(
            current_silence_deadline(
                &Mutex::new(listening_state.0.clone()),
                voice_pipeline_config
            ),
            Ok(DEFAULT_INITIAL_SILENCE_TIMEOUT_MS + 100)
        );
        let refreshed_state = voxgolem_core::voice_pipeline::apply_voice_pipeline_event(
            &listening_state.0,
            voice_pipeline_config,
            voxgolem_core::voice_pipeline::VoicePipelineEvent::SpeechDetected { now_ms: 450 },
        )
        .expect("speech activity should refresh listening deadline");
        let locked_state = Mutex::new(refreshed_state.0);

        assert_eq!(
            current_silence_deadline(&locked_state, voice_pipeline_config),
            Ok(DEFAULT_SILENCE_TIMEOUT_MS + 450)
        );
    }

    #[test]
    fn invariant_transcription_ready_samples_matches_finished_utterance_length() {
        let action = voxgolem_core::voice_pipeline::VoicePipelineAction::FinishedUtterance {
            transcription_input: voxgolem_model::parakeet::ParakeetTranscriptionInput::new(
                voxgolem_model::parakeet::PARAKEET_SAMPLE_RATE_HZ,
                vec![0.1, 0.2, 0.3],
            )
            .expect("valid transcription input"),
        };

        assert_eq!(transcription_ready_samples(&action), Some(3));
    }

    #[test]
    fn runtime_phase_response_from_state_reflects_capture_lengths() {
        let voice_pipeline_config = default_voice_pipeline_config();
        let ready_state = voxgolem_core::voice_pipeline::apply_voice_pipeline_event(
            &voxgolem_core::voice_pipeline::VoicePipelineState::new(voice_pipeline_config)
                .expect("voice pipeline should initialize"),
            voice_pipeline_config,
            voxgolem_core::voice_pipeline::VoicePipelineEvent::StartupValidated,
        )
        .expect("startup validation should succeed")
        .0;
        let preroll_state = voxgolem_core::voice_pipeline::ingest_audio_frame(
            &ready_state,
            voice_pipeline_config,
            vec![0.1, 0.2, 0.3],
        )
        .expect("sleeping frame should be recorded");
        let listening_state = voxgolem_core::voice_pipeline::apply_voice_pipeline_event(
            &preroll_state,
            voice_pipeline_config,
            voxgolem_core::voice_pipeline::VoicePipelineEvent::WakeWordDetected { now_ms: 100 },
        )
        .expect("wake word should start listening")
        .0;
        let utterance_state = voxgolem_core::voice_pipeline::ingest_audio_frame(
            &listening_state,
            voice_pipeline_config,
            vec![0.4, 0.5],
        )
        .expect("listening frame should be recorded");

        assert_eq!(
            runtime_phase_response_from_state(&utterance_state, None, None, None),
            RuntimePhaseResponsePayload {
                runtime_phase: RuntimePhasePayload::Listening,
                transcription_ready_samples: None,
                transcript_text: None,
                last_activity_ms: Some(100),
                heard_speech: false,
                capturing_utterance: true,
                preroll_samples: 3,
                utterance_samples: 2,
                telemetry: None,
            }
        );
    }

    #[test]
    fn contract_runtime_phase_response_from_state_surfaces_telemetry() {
        let voice_pipeline_config = default_voice_pipeline_config();
        let ready_state = voxgolem_core::voice_pipeline::apply_voice_pipeline_event(
            &voxgolem_core::voice_pipeline::VoicePipelineState::new(voice_pipeline_config)
                .expect("voice pipeline should initialize"),
            voice_pipeline_config,
            voxgolem_core::voice_pipeline::VoicePipelineEvent::StartupValidated,
        )
        .expect("startup validation should succeed")
        .0;
        let preroll_state = voxgolem_core::voice_pipeline::ingest_audio_frame(
            &ready_state,
            voice_pipeline_config,
            vec![0.1, 0.2, 0.3],
        )
        .expect("sleeping frame should be recorded");
        let listening_state = voxgolem_core::voice_pipeline::apply_voice_pipeline_event(
            &preroll_state,
            voice_pipeline_config,
            voxgolem_core::voice_pipeline::VoicePipelineEvent::WakeWordDetected { now_ms: 100 },
        )
        .expect("wake word should start listening")
        .0;
        let utterance_state = voxgolem_core::voice_pipeline::ingest_audio_frame(
            &listening_state,
            voice_pipeline_config,
            vec![0.4, 0.5],
        )
        .expect("listening frame should be recorded");
        let telemetry = RuntimeTelemetryPayload {
            frame_id: Some("frame-1".to_string()),
            backend_ingest_started_ms: Some(110),
            backend_ingest_completed_ms: Some(120),
            wake_detected_ms: Some(118),
            wake_confidence: Some(0.72),
            transcription_started_ms: None,
            transcription_completed_ms: None,
        };

        let response = runtime_phase_response_from_state(
            &utterance_state,
            None,
            None,
            Some(telemetry.clone()),
        );

        assert_eq!(response.runtime_phase, RuntimePhasePayload::Listening);
        assert_eq!(response.telemetry, Some(telemetry));
    }

    #[test]
    fn current_runtime_phase_response_reads_single_snapshot() {
        let voice_pipeline_config = default_voice_pipeline_config();
        let ready_state = voxgolem_core::voice_pipeline::apply_voice_pipeline_event(
            &voxgolem_core::voice_pipeline::VoicePipelineState::new(voice_pipeline_config)
                .expect("voice pipeline should initialize"),
            voice_pipeline_config,
            voxgolem_core::voice_pipeline::VoicePipelineEvent::StartupValidated,
        )
        .expect("startup validation should succeed")
        .0;
        let preroll_state = voxgolem_core::voice_pipeline::ingest_audio_frame(
            &ready_state,
            voice_pipeline_config,
            vec![0.1, 0.2],
        )
        .expect("sleeping frame should be recorded");
        let locked_state = Mutex::new(preroll_state);

        assert_eq!(
            current_runtime_phase_response(
                &locked_state,
                Some(2),
                Some("draft release notes".to_string()),
            ),
            Ok(RuntimePhaseResponsePayload {
                runtime_phase: RuntimePhasePayload::Sleeping,
                transcription_ready_samples: Some(2),
                transcript_text: Some("draft release notes".to_string()),
                last_activity_ms: None,
                heard_speech: false,
                capturing_utterance: false,
                preroll_samples: 2,
                utterance_samples: 0,
                telemetry: None,
            })
        );
    }

    #[test]
    fn transcribe_finished_utterance_returns_none_for_non_transcription_actions() {
        assert_eq!(
            transcribe_finished_utterance(
                &voxgolem_core::voice_pipeline::VoicePipelineAction::None,
                &Mutex::new(None),
            ),
            Ok(None)
        );
    }

    #[test]
    fn apply_optional_speech_activity_refreshes_last_activity_while_listening() {
        let voice_pipeline_config = default_voice_pipeline_config();
        let listening_state = voxgolem_core::voice_pipeline::apply_voice_pipeline_event(
            &voxgolem_core::voice_pipeline::VoicePipelineState::new(voice_pipeline_config)
                .expect("voice pipeline should initialize"),
            voice_pipeline_config,
            voxgolem_core::voice_pipeline::VoicePipelineEvent::StartupValidated,
        )
        .expect("startup validation should succeed")
        .0;
        let listening_state = voxgolem_core::voice_pipeline::apply_voice_pipeline_event(
            &listening_state,
            voice_pipeline_config,
            voxgolem_core::voice_pipeline::VoicePipelineEvent::WakeWordDetected { now_ms: 100 },
        )
        .expect("wake word should start listening")
        .0;

        let refreshed_state =
            apply_optional_speech_activity(listening_state, voice_pipeline_config, true, 450)
                .expect("speech activity should refresh listening state");

        assert_eq!(
            refreshed_state.session().voice_turn().last_activity_ms(),
            Some(450)
        );
        assert!(
            super::runtime_phase_response_from_state(&refreshed_state, None, None, None)
                .heard_speech
        );
    }

    #[test]
    fn waiting_for_first_speech_expires_without_transcription_or_processing_cue() {
        use voxgolem_core::voice_pipeline::{
            apply_voice_pipeline_event, VoicePipelineAction, VoicePipelineEvent, VoicePipelineState,
        };

        let config = default_voice_pipeline_config();
        let ready = apply_voice_pipeline_event(
            &VoicePipelineState::new(config).expect("synthetic pipeline"),
            config,
            VoicePipelineEvent::StartupValidated,
        )
        .expect("ready")
        .0;
        let listening = apply_voice_pipeline_event(
            &ready,
            config,
            VoicePipelineEvent::WakeWordDetected { now_ms: 100 },
        )
        .expect("listening")
        .0;
        let listening =
            voxgolem_core::voice_pipeline::ingest_audio_frame(&listening, config, vec![0.1, -0.1])
                .expect("synthetic silence frame");
        let (sleeping, action) = apply_voice_pipeline_event(
            &listening,
            config,
            VoicePipelineEvent::SilenceCheck { now_ms: 2_600 },
        )
        .expect("initial wait expires");
        assert_eq!(action, VoicePipelineAction::ExpiredWithoutSpeech);
        assert_eq!(
            sleeping.session().runtime().phase(),
            voxgolem_core::runtime::RuntimePhase::Sleeping
        );
        assert!(!sleeping.capture().capturing_utterance());
        assert_eq!(sleeping.capture().utterance_len(), 0);
        assert_eq!(
            transcribe_finished_utterance(&action, &Mutex::new(None)),
            Ok(None)
        );
        let response = build_mark_silence_response(&Mutex::new(sleeping), &action, None, None)
            .expect("silent expiry response");
        assert_eq!(response.runtime_phase, RuntimePhasePayload::Sleeping);
        assert_eq!(response.transcript_text, None);
        assert!(!response.heard_speech);
    }

    #[test]
    fn short_question_waits_for_full_silence_and_resumed_speech_restarts_it() {
        use voxgolem_core::voice_pipeline::{
            apply_voice_pipeline_event, prepare_audio_frame_update, prepare_silence_check,
            VoicePipelineAction, VoicePipelineEvent, VoicePipelineState,
        };
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(&path, "initial_silence_timeout_ms = 2700\n").unwrap();
        let runtime = voxgolem_core::config::load_runtime_config(Some(&path)).unwrap();
        let config = super::configured_voice_pipeline(&runtime);
        assert_eq!(
            config.session().voice_turn().initial_silence_timeout_ms(),
            2700
        );
        let mut state = VoicePipelineState::new(config).unwrap();
        for event in [
            VoicePipelineEvent::StartupValidated,
            VoicePipelineEvent::WakeWordDetected { now_ms: 0 },
        ] {
            state = apply_voice_pipeline_event(&state, config, event).unwrap().0;
        }
        // Twelve 30 ms voiced frames previously selected the 450 ms shortcut.
        for now in (30..=360).step_by(30) {
            prepare_audio_frame_update(&mut state, config, &[0.25; 480], None, Some(now))
                .unwrap()
                .commit();
        }
        for offset in [450, 600, 749] {
            assert_eq!(
                prepare_silence_check(&mut state, config, 360 + offset)
                    .unwrap()
                    .commit(),
                VoicePipelineAction::None
            );
        }
        let mut uninterrupted = state.clone();
        assert!(matches!(
            prepare_silence_check(&mut uninterrupted, config, 1110)
                .unwrap()
                .commit(),
            VoicePipelineAction::FinishedUtterance { .. }
        ));
        prepare_audio_frame_update(&mut state, config, &[0.5; 480], None, Some(1110))
            .unwrap()
            .commit();
        assert_eq!(
            prepare_silence_check(&mut state, config, 1859)
                .unwrap()
                .commit(),
            VoicePipelineAction::None
        );
        let VoicePipelineAction::FinishedUtterance {
            transcription_input,
        } = prepare_silence_check(&mut state, config, 1860)
            .unwrap()
            .commit()
        else {
            panic!("expected complete turn")
        };
        assert_eq!(transcription_input.samples().len(), 13 * 480);
        assert_eq!(transcription_input.samples().last(), Some(&0.5));
    }

    #[test]
    fn listening_noise_cannot_start_partial_transcription_before_vad_speech() {
        use voxgolem_core::voice_pipeline::{
            apply_voice_pipeline_event, ingest_audio_frame, VoicePipelineEvent, VoicePipelineState,
        };

        let config = default_voice_pipeline_config();
        let ready = apply_voice_pipeline_event(
            &VoicePipelineState::new(config).expect("synthetic pipeline"),
            config,
            VoicePipelineEvent::StartupValidated,
        )
        .expect("ready")
        .0;
        let listening = apply_voice_pipeline_event(
            &ready,
            config,
            VoicePipelineEvent::WakeWordDetected { now_ms: 100 },
        )
        .expect("listening")
        .0;
        let noisy = ingest_audio_frame(&listening, config, vec![0.0; 8_001])
            .expect("buffered synthetic noise");
        let scheduler = super::new_partial_transcription_scheduler();
        let mut scheduler = scheduler.lock().expect("partial scheduler");
        scheduler.start_session(1);
        assert!(matches!(
            super::request_partial_snapshot_after_detected_speech(&noisy, &mut scheduler, 500),
            super::partial_transcription::PartialTranscriptionAction::Ignore,
        ));

        let speech = apply_voice_pipeline_event(
            &noisy,
            config,
            VoicePipelineEvent::SpeechDetected { now_ms: 550 },
        )
        .expect("VAD detects speech")
        .0;
        assert!(matches!(
            super::request_partial_snapshot_after_detected_speech(&speech, &mut scheduler, 550),
            super::partial_transcription::PartialTranscriptionAction::StartSnapshot {
                session_id: 1,
                ..
            },
        ));
    }

    #[test]
    fn silent_expiry_clears_old_partial_session_before_a_new_wake_starts() {
        use voxgolem_core::voice_pipeline::{VoicePipelineAction, VoicePipelineEvent};

        let state = build_startup_error_app_state(
            default_voice_pipeline_config(),
            String::from("synthetic startup"),
        );
        reset_voice_pipeline_to_waiting(
            &state.voice_pipeline_state,
            &state.wake_word_runtime,
            &state.voice_activity_runtime,
            state.voice_pipeline_config,
        )
        .expect("ready");
        super::apply_voice_pipeline_transition(
            &state.voice_pipeline_state,
            state.voice_pipeline_config,
            VoicePipelineEvent::WakeWordDetected { now_ms: 100 },
        )
        .expect("first wake");
        state
            .partial_transcription
            .lock()
            .expect("partial scheduler")
            .start_session(1);
        assert_eq!(
            super::apply_silence_check_with_input_reset(&state, 2_600),
            Ok(VoicePipelineAction::ExpiredWithoutSpeech)
        );
        assert!(matches!(
            state
                .partial_transcription
                .lock()
                .expect("partial scheduler")
                .request_snapshot(2_600, &vec![0.0; 8_001]),
            super::partial_transcription::PartialTranscriptionAction::Ignore,
        ));

        super::apply_voice_pipeline_transition(
            &state.voice_pipeline_state,
            state.voice_pipeline_config,
            VoicePipelineEvent::WakeWordDetected { now_ms: 2_700 },
        )
        .expect("next wake can start");
        state
            .partial_transcription
            .lock()
            .expect("partial scheduler")
            .start_session(2);
        assert!(matches!(
            state
                .partial_transcription
                .lock()
                .expect("partial scheduler")
                .request_snapshot(2_700, &vec![0.0; 8_001]),
            super::partial_transcription::PartialTranscriptionAction::StartSnapshot {
                session_id: 2,
                ..
            },
        ));
    }

    #[test]
    fn silent_voice_expiry_preserves_an_unrelated_typed_completion() {
        use voxgolem_core::voice_pipeline::{VoicePipelineAction, VoicePipelineEvent};

        let state = build_startup_error_app_state(
            default_voice_pipeline_config(),
            String::from("synthetic startup"),
        );
        reset_voice_pipeline_to_waiting(
            &state.voice_pipeline_state,
            &state.wake_word_runtime,
            &state.voice_activity_runtime,
            state.voice_pipeline_config,
        )
        .expect("ready");
        super::apply_voice_pipeline_transition(
            &state.voice_pipeline_state,
            state.voice_pipeline_config,
            VoicePipelineEvent::WakeWordDetected { now_ms: 100 },
        )
        .expect("wake");
        *state.completion_context.lock().expect("completion context") =
            Some(super::CompletionRequestContext {
                backend_revision: 7,
                client_revision: 7,
                source: super::CompletionSource::Typed,
                voice_session_id: None,
                prompt: String::from("synthetic draft"),
                started: std::time::Instant::now(),
            });
        let prefetch_generation = state.prefetch_generation.load(Ordering::SeqCst);

        assert_eq!(
            super::apply_silence_check_with_input_reset(&state, 2_600),
            Ok(VoicePipelineAction::ExpiredWithoutSpeech)
        );
        assert!(state
            .completion_context
            .lock()
            .expect("completion context")
            .as_ref()
            .is_some_and(|context| context.source == super::CompletionSource::Typed));
        assert_eq!(
            state.prefetch_generation.load(Ordering::SeqCst),
            prefetch_generation
        );
    }

    #[test]
    fn build_mark_silence_response_surfaces_transcript_text() {
        let voice_pipeline_config = default_voice_pipeline_config();
        let processing_state = voxgolem_core::voice_pipeline::apply_voice_pipeline_event(
            &voxgolem_core::voice_pipeline::VoicePipelineState::new(voice_pipeline_config)
                .expect("voice pipeline should initialize"),
            voice_pipeline_config,
            voxgolem_core::voice_pipeline::VoicePipelineEvent::StartupValidated,
        )
        .expect("startup validation should succeed")
        .0;
        let processing_state = voxgolem_core::voice_pipeline::apply_voice_pipeline_event(
            &processing_state,
            voice_pipeline_config,
            voxgolem_core::voice_pipeline::VoicePipelineEvent::WakeWordDetected { now_ms: 100 },
        )
        .expect("wake word should start listening")
        .0;
        let processing_state = voxgolem_core::voice_pipeline::ingest_audio_frame(
            &processing_state,
            voice_pipeline_config,
            vec![0.1, 0.2, 0.3],
        )
        .expect("listening frame should be recorded before silence");
        let processing_state = voxgolem_core::voice_pipeline::apply_voice_pipeline_event(
            &processing_state,
            voice_pipeline_config,
            voxgolem_core::voice_pipeline::VoicePipelineEvent::SpeechDetected { now_ms: 101 },
        )
        .expect("VAD detects user speech")
        .0;
        let processing_state = voxgolem_core::voice_pipeline::apply_voice_pipeline_event(
            &processing_state,
            voice_pipeline_config,
            voxgolem_core::voice_pipeline::VoicePipelineEvent::SilenceCheck {
                now_ms: DEFAULT_SILENCE_TIMEOUT_MS + 101,
            },
        )
        .expect("silence should move runtime to processing")
        .0;
        let locked_state = Mutex::new(processing_state);
        let action = voxgolem_core::voice_pipeline::VoicePipelineAction::FinishedUtterance {
            transcription_input: voxgolem_model::parakeet::ParakeetTranscriptionInput::new(
                voxgolem_model::parakeet::PARAKEET_SAMPLE_RATE_HZ,
                vec![0.1, 0.2, 0.3],
            )
            .expect("valid transcription input"),
        };

        assert_eq!(
            build_mark_silence_response(
                &locked_state,
                &action,
                Some("draft release notes".to_string()),
                Some(RuntimeTelemetryPayload {
                    frame_id: Some("frame-2".to_string()),
                    backend_ingest_started_ms: None,
                    backend_ingest_completed_ms: None,
                    wake_detected_ms: None,
                    wake_confidence: None,
                    transcription_started_ms: Some(2000),
                    transcription_completed_ms: Some(2100),
                }),
            ),
            Ok(RuntimePhaseResponsePayload {
                runtime_phase: RuntimePhasePayload::Processing,
                transcription_ready_samples: Some(3),
                transcript_text: Some("draft release notes".to_string()),
                last_activity_ms: None,
                heard_speech: false,
                capturing_utterance: false,
                preroll_samples: 0,
                utterance_samples: 0,
                telemetry: Some(RuntimeTelemetryPayload {
                    frame_id: Some("frame-2".to_string()),
                    backend_ingest_started_ms: None,
                    backend_ingest_completed_ms: None,
                    wake_detected_ms: None,
                    wake_confidence: None,
                    transcription_started_ms: Some(2000),
                    transcription_completed_ms: Some(2100),
                }),
            })
        );
    }

    #[test]
    fn reset_voice_pipeline_to_waiting_returns_runtime_to_sleeping() {
        let voice_pipeline_config = default_voice_pipeline_config();
        let processing_state = voxgolem_core::voice_pipeline::apply_voice_pipeline_event(
            &voxgolem_core::voice_pipeline::VoicePipelineState::new(voice_pipeline_config)
                .expect("voice pipeline should initialize"),
            voice_pipeline_config,
            voxgolem_core::voice_pipeline::VoicePipelineEvent::StartupValidated,
        )
        .expect("startup validation should succeed")
        .0;
        let processing_state = voxgolem_core::voice_pipeline::apply_voice_pipeline_event(
            &processing_state,
            voice_pipeline_config,
            voxgolem_core::voice_pipeline::VoicePipelineEvent::WakeWordDetected { now_ms: 100 },
        )
        .expect("wake word should start listening")
        .0;
        let processing_state = voxgolem_core::voice_pipeline::ingest_audio_frame(
            &processing_state,
            voice_pipeline_config,
            vec![0.1, 0.2, 0.3],
        )
        .expect("listening frame should be recorded before silence");
        let processing_state = voxgolem_core::voice_pipeline::apply_voice_pipeline_event(
            &processing_state,
            voice_pipeline_config,
            voxgolem_core::voice_pipeline::VoicePipelineEvent::SilenceCheck {
                now_ms: DEFAULT_SILENCE_TIMEOUT_MS + 101,
            },
        )
        .expect("silence should move runtime to processing")
        .0;
        let locked_state = Mutex::new(processing_state);

        reset_voice_pipeline_to_waiting(
            &locked_state,
            &Mutex::new(None),
            &Mutex::new(None),
            voice_pipeline_config,
        )
        .expect("reset to waiting should succeed");
        assert_eq!(
            current_runtime_phase_response(&locked_state, None, None)
                .expect("runtime snapshot should succeed")
                .runtime_phase,
            RuntimePhasePayload::Sleeping
        );
    }

    #[test]
    fn ingest_audio_frame_wake_detection_starts_listening_without_seeding_preroll() {
        let voice_pipeline_config = default_voice_pipeline_config();
        let ready_state = voxgolem_core::voice_pipeline::apply_voice_pipeline_event(
            &voxgolem_core::voice_pipeline::VoicePipelineState::new(voice_pipeline_config)
                .expect("voice pipeline should initialize"),
            voice_pipeline_config,
            voxgolem_core::voice_pipeline::VoicePipelineEvent::StartupValidated,
        )
        .expect("startup validation should succeed")
        .0;
        let listening_state = ingest_audio_frame_with_optional_wake_word_detection(
            &ready_state,
            voice_pipeline_config,
            vec![0.1, 0.2, 0.3],
            Some(100),
        )
        .expect("wake word detection should promote sleeping to listening");

        assert_eq!(
            listening_state.session().runtime().phase(),
            voxgolem_core::runtime::RuntimePhase::Listening
        );
        assert!(listening_state.capture().capturing_utterance());
        assert_eq!(listening_state.capture().preroll_len(), 0);
        assert_eq!(listening_state.capture().utterance_len(), 3);
    }

    #[test]
    fn process_wake_word_frame_is_a_no_op_without_runtime() {
        assert_eq!(
            process_wake_word_frame(&Mutex::new(None), &[0.1, 0.2]),
            Ok((None, None))
        );
    }

    #[test]
    fn process_wake_word_frame_propagates_detector_errors() {
        let runtime = Mutex::new(Some(Arc::new(Mutex::new(
            WakeWordRuntime::new_failing_for_test(),
        ))));

        assert_eq!(
            process_wake_word_frame(&runtime, &[0.0; 8]),
            Err(String::from("synthetic wake word scorer failure"))
        );
    }

    #[test]
    fn reset_wake_word_runtime_is_a_no_op_without_runtime() {
        assert_eq!(reset_wake_word_runtime(&Mutex::new(None)), Ok(()));
    }

    #[test]
    fn build_startup_error_app_state_tracks_error_runtime_and_no_wake_word_runtime() {
        let app_state = build_startup_error_app_state(
            default_voice_pipeline_config(),
            "wake word init failed".to_string(),
        );

        assert!(matches!(
            *app_state
                .startup_state
                .lock()
                .expect("startup state lock should not be poisoned"),
            super::StartupStatePayload::Error { .. }
        ));
        assert!(app_state.runtime_config.is_none());
        assert!(app_state.wake_word_runtime().is_none());
        let snapshot = get_app_snapshot_from_state(&app_state).expect("snapshot should serialize");
        assert_eq!(snapshot.capabilities.len(), super::CAPABILITY_IDS.len());
        assert!(snapshot.capabilities.iter().all(|capability| {
            capability.state == voxgolem_core::ipc::CapabilityState::Failed
                && capability.reason.as_str() == "wake word init failed"
        }));
        assert!(snapshot.model_options.iter().all(|option| {
            !option.available
                && option
                    .unavailable_reason
                    .as_ref()
                    .is_some_and(|reason| reason.as_str() == "wake word init failed")
        }));
    }

    #[test]
    fn wake_word_runtime_reports_missing_model_file() {
        let temp_dir = tempfile::tempdir().expect("temp dir should be created");
        let wake_word_model_path = temp_dir.path().join("missing-hey-jarvis.onnx");

        let error = WakeWordRuntime::new(&wake_word_model_path, 0.5)
            .err()
            .expect("missing model file should fail");

        assert!(error.contains("failed to load wake word model"));
    }

    #[test]
    fn wake_diagnostics_bridge_marks_and_stops_without_requiring_a_microphone() {
        let state = build_startup_error_app_state(
            default_voice_pipeline_config(),
            String::from("synthetic startup"),
        );
        assert!(super::update_wake_diagnostics(&state, Some(true), None).is_err());
        state.set_wake_word_runtime(Some(Arc::new(Mutex::new(
            WakeWordRuntime::new_failing_for_test(),
        ))));
        let enabled = super::update_wake_diagnostics(&state, Some(true), None).unwrap();
        assert!(enabled.enabled);
        assert_eq!(
            enabled.phase,
            crate::wake_diagnostics::WakeDiagnosticPhase::Stopped
        );
        let marked = super::update_wake_diagnostics(
            &state,
            None,
            Some(crate::wake_diagnostics::WakeDiagnosticMarker::WakeAttempt),
        )
        .unwrap();
        assert!(matches!(
            marked.events.last(),
            Some(crate::wake_diagnostics::WakeDiagnosticEvent::Marker { .. })
        ));
        let stopped = super::update_wake_diagnostics(&state, Some(false), None).unwrap();
        assert!(!stopped.enabled);
        assert_eq!(stopped.events, marked.events);
    }

    #[test]
    fn wake_diagnostic_phase_distinguishes_mic_off_from_armed_and_busy() {
        use crate::wake_diagnostics::WakeDiagnosticPhase;
        for (runtime, diagnostic) in [
            (
                RuntimePhasePayload::Initializing,
                WakeDiagnosticPhase::Initializing,
            ),
            (RuntimePhasePayload::Sleeping, WakeDiagnosticPhase::Sleeping),
            (
                RuntimePhasePayload::Listening,
                WakeDiagnosticPhase::Listening,
            ),
            (
                RuntimePhasePayload::Processing,
                WakeDiagnosticPhase::Processing,
            ),
            (
                RuntimePhasePayload::Executing,
                WakeDiagnosticPhase::Executing,
            ),
            (RuntimePhasePayload::Error, WakeDiagnosticPhase::Error),
        ] {
            assert_eq!(
                super::wake_diagnostic_phase(runtime.clone(), true),
                diagnostic
            );
            assert_eq!(
                super::wake_diagnostic_phase(runtime, false),
                WakeDiagnosticPhase::Stopped
            );
        }
    }

    #[test]
    fn wake_word_event_timestamp_uses_backend_now_ms() {
        assert_eq!(
            wake_word_event_timestamp(
                42_000,
                Some(WakeWordDetection {
                    detected_at_ms: 60,
                    trailing_samples: 0,
                    confidence: 0.73,
                }),
            ),
            Some(42_000)
        );
        assert_eq!(wake_word_event_timestamp(42_000, None), None);
    }

    #[test]
    fn deep_launch_order_is_before_instant_stage() {
        assert_eq!(
            initial_stage_sequence(true),
            vec![StagePayload::Deep, StagePayload::Instant]
        );
        assert_eq!(initial_stage_sequence(false), vec![StagePayload::Instant]);
    }

    #[test]
    fn assistant_settings_ignore_failure_of_existing_optional_capability() {
        let state = Arc::new(Mutex::new(StartupStatePayload::Ready {
            cue_asset_paths: CueAssetPathsPayload {
                start_listening: String::new(),
                stop_listening: String::new(),
            },
            runtime_phase: RuntimePhasePayload::Sleeping,
            voice_input_available: true,
            voice_input_error: None,
            initial_silence_timeout_ms: DEFAULT_INITIAL_SILENCE_TIMEOUT_MS,
            silence_timeout_ms: 1_500,
            selected_response_profile: ResponseProfilePayload::Fast,
            supported_response_profiles: vec![ResponseProfilePayload::Fast],
            prompt_cancellation_available: true,
            tts_enabled: false,
            tts_output_gain_db: 0.0,
            capabilities: vec![CapabilityPayload {
                id: "qwen_prediction",
                state: CapabilityStatePayload::Failed,
                reason: String::from("failed later"),
                actual_provider: None,
            }],
        }));
        let previous = AssistantSettingsPayload {
            completion: true,
            ..Default::default()
        };
        let next = AssistantSettingsPayload {
            completion: true,
            prefetch: !previous.prefetch,
            ..previous
        };
        assert!(ensure_assistant_settings_available(&next, &previous, &state).is_ok());
    }

    #[test]
    fn instant_failure_deep_success_resolves_deep() {
        use voxgolem_core::assistant::*;
        use voxgolem_core::conversation::*;
        let preferences = AssistantPolicy {
            deep_enabled: true,
            ..Default::default()
        };
        let mut session = ConversationSession::execution_only(preferences);
        let generation = session
            .admit_with_context("request", "prompt", Vec::new())
            .unwrap()
            .execution_id;
        assert_eq!(
            session.update(
                generation,
                Stage::Instant,
                StageResult::Instant(InstantOutcome::Failure("instant failed".into()))
            ),
            UpdateResult::Pending
        );
        assert!(matches!(
            session.update(
                generation,
                Stage::Deep,
                StageResult::Deep(DeepOutcome::Success(DeepReport {
                    answer: Content::Text("deep".into())
                }))
            ),
            UpdateResult::Resolved { content: Content::Text(answer), .. } if answer == "deep"
        ));
    }

    #[test]
    fn deep_failure_keeps_successful_instant_and_both_fail() {
        use voxgolem_core::assistant::*;
        use voxgolem_core::conversation::*;
        let preferences = AssistantPolicy {
            deep_enabled: true,
            ..Default::default()
        };
        let mut session = ConversationSession::execution_only(preferences.clone());
        let generation = session
            .admit_with_context("request", "prompt", Vec::new())
            .unwrap()
            .execution_id;
        assert!(matches!(
            session.update(
                generation,
                Stage::Instant,
                StageResult::Instant(InstantOutcome::Complete(Content::Text("instant".into())))
            ),
            UpdateResult::Provisional(Content::Text(answer)) if answer == "instant"
        ));
        assert!(matches!(
            session.update(
                generation,
                Stage::Deep,
                StageResult::Deep(DeepOutcome::Failure("deep failed".into()))
            ),
            UpdateResult::Resolved { content: Content::Text(answer), .. } if answer == "instant"
        ));

        let mut session = ConversationSession::execution_only(preferences);
        let generation = session
            .admit_with_context("request", "prompt", Vec::new())
            .unwrap()
            .execution_id;
        session.update(
            generation,
            Stage::Instant,
            StageResult::Instant(InstantOutcome::Failure("instant failed".into())),
        );
        assert_eq!(
            session.update(
                generation,
                Stage::Deep,
                StageResult::Deep(DeepOutcome::Failure("deep failed".into()))
            ),
            UpdateResult::Pending
        );
    }

    fn configured_voice_test_state(root: &std::path::Path) -> super::AppState {
        let state = missing_llama_app_state(root);
        let wake_path = root.join("wake.onnx");
        let parakeet_dir = root.join("parakeet");
        let vad_path = root.join("vad.onnx");
        std::fs::write(&wake_path, b"synthetic-wake").unwrap();
        std::fs::create_dir_all(&parakeet_dir).unwrap();
        std::fs::write(&vad_path, b"synthetic-vad").unwrap();
        let config = state.runtime_config.as_ref().unwrap().clone();
        let capabilities = super::configured_capabilities(&config);
        let (voice_input_available, voice_input_error) =
            super::derive_voice_input_readiness(&capabilities, false, false, false);
        *state.startup_state.lock().unwrap() = StartupStatePayload::Ready {
            cue_asset_paths: super::embedded_cue_asset_paths(),
            runtime_phase: RuntimePhasePayload::Sleeping,
            voice_input_available,
            voice_input_error,
            initial_silence_timeout_ms: DEFAULT_INITIAL_SILENCE_TIMEOUT_MS,
            silence_timeout_ms: DEFAULT_SILENCE_TIMEOUT_MS,
            selected_response_profile: ResponseProfilePayload::Fast,
            supported_response_profiles: vec![ResponseProfilePayload::Fast],
            prompt_cancellation_available: true,
            tts_enabled: false,
            tts_output_gain_db: 3.0,
            capabilities,
        };
        state
    }

    #[test]
    fn configured_voice_capabilities_start_warming_without_provider_until_initialized() {
        let temp_dir = tempfile::tempdir().unwrap();
        let unconfigured_state = missing_llama_app_state(temp_dir.path());
        let unconfigured_caps =
            super::configured_capabilities(unconfigured_state.runtime_config.as_ref().unwrap());
        for id in ["wake_word", "vad", "parakeet"] {
            let cap = unconfigured_caps.iter().find(|c| c.id == id).unwrap();
            assert_eq!(cap.state, CapabilityStatePayload::NotConfigured);
            assert_eq!(cap.actual_provider, None);
        }

        let configured_state = configured_voice_test_state(temp_dir.path());
        let startup = configured_state.startup_state.lock().unwrap().clone();
        let StartupStatePayload::Ready {
            voice_input_available,
            voice_input_error,
            capabilities,
            ..
        } = startup
        else {
            panic!("expected ready startup state")
        };
        assert!(!voice_input_available);
        assert_eq!(
            voice_input_error.as_deref(),
            Some(
                "wake word runtime is loading; Parakeet runtime is loading; VAD runtime is loading"
            )
        );
        for (id, expected_reason) in [
            ("wake_word", "wake word runtime is loading"),
            ("parakeet", "Parakeet runtime is loading"),
            ("vad", "VAD runtime is loading"),
        ] {
            let cap = capabilities.iter().find(|c| c.id == id).unwrap();
            assert_eq!(cap.state, CapabilityStatePayload::Warming);
            assert_eq!(cap.reason, expected_reason);
            assert_eq!(cap.actual_provider, None);
        }
    }

    #[tokio::test]
    async fn async_voice_initialization_tracks_leases_and_only_enables_voice_when_all_three_succeed(
    ) {
        let temp_dir = tempfile::tempdir().unwrap();
        let state = configured_voice_test_state(temp_dir.path());
        let mut jobs = Vec::new();
        super::start_voice_runtime_initialization_with(
            &state,
            |_, _| Ok(WakeWordRuntime::new_failing_for_test()),
            |_| {
                Ok(super::ParakeetRuntimeSlotValue::Synthetic(Ok(
                    String::from("synthetic"),
                )))
            },
            |_| Ok(super::VoiceActivityRuntimeSlotValue::Synthetic),
            |job| jobs.push(job),
        );
        assert_eq!(jobs.len(), 3);

        // While loaders are in flight, update installation is blocked and native_voice_work is active.
        assert!(state.update_installation_gate.installation().is_err());
        assert!(
            tokio::time::timeout(Duration::from_millis(20), state.native_voice_work.wait())
                .await
                .is_err()
        );

        let mut iter = jobs.into_iter();
        // 1. Wake word finishes: still not voice_input_available.
        iter.next().unwrap()();
        assert!(state.wake_word_runtime().is_some());
        assert!(super::ensure_voice_input_ready(&state).is_err());
        assert!(state.update_installation_gate.installation().is_err());

        // 2. Parakeet finishes: still not voice_input_available until VAD finishes.
        iter.next().unwrap()();
        assert!(state.parakeet_runtime().is_some());
        assert!(super::ensure_voice_input_ready(&state).is_err());
        assert!(state.update_installation_gate.installation().is_err());

        // 3. VAD finishes: all 3 slots and capabilities are Available -> voice_input_available = true.
        iter.next().unwrap()();
        assert!(state.voice_activity_runtime().is_some());
        assert_eq!(super::ensure_voice_input_ready(&state), Ok(()));
        tokio::time::timeout(Duration::from_secs(1), state.native_voice_work.wait())
            .await
            .unwrap();
        assert!(state.update_installation_gate.installation().is_ok());

        let startup = state.startup_state.lock().unwrap().clone();
        let StartupStatePayload::Ready {
            voice_input_available,
            voice_input_error,
            capabilities,
            ..
        } = startup
        else {
            panic!("expected ready startup state")
        };
        assert!(voice_input_available);
        assert_eq!(voice_input_error, None);
        for id in ["wake_word", "parakeet", "vad"] {
            let cap = capabilities.iter().find(|c| c.id == id).unwrap();
            assert_eq!(cap.state, CapabilityStatePayload::Available);
            assert_eq!(cap.reason, "ready");
            assert_eq!(cap.actual_provider, Some("cpu"));
        }
    }

    #[test]
    fn microphone_admission_rejects_partial_or_failed_voice_initialization() {
        let temp_dir = tempfile::tempdir().unwrap();
        let state = configured_voice_test_state(temp_dir.path());
        assert_eq!(
            super::ensure_voice_input_ready(&state),
            Err(String::from(
                "wake word runtime is loading; Parakeet runtime is loading; VAD runtime is loading"
            ))
        );

        let mut jobs = Vec::new();
        super::start_voice_runtime_initialization_with(
            &state,
            |_, _| Ok(WakeWordRuntime::new_failing_for_test()),
            |_| Err(String::from("synthetic parakeet init error")),
            |_| Ok(super::VoiceActivityRuntimeSlotValue::Synthetic),
            |job| jobs.push(job),
        );
        for job in jobs {
            job();
        }
        assert_eq!(
            super::ensure_voice_input_ready(&state),
            Err(String::from("Parakeet runtime failed to initialize"))
        );
        let startup = state.startup_state.lock().unwrap().clone();
        let StartupStatePayload::Ready {
            voice_input_available,
            capabilities,
            ..
        } = startup
        else {
            panic!("expected ready startup state")
        };
        assert!(!voice_input_available);
        let parakeet_cap = capabilities.iter().find(|c| c.id == "parakeet").unwrap();
        assert_eq!(parakeet_cap.state, CapabilityStatePayload::Failed);
        assert_eq!(parakeet_cap.actual_provider, None);
    }

    #[test]
    fn llama_startup_and_profile_switch_transitions_preserve_settled_voice_readiness() {
        let temp_dir = tempfile::tempdir().unwrap();
        let state = configured_voice_test_state(temp_dir.path());
        *state.startup_state.lock().unwrap() = StartupStatePayload::WarmingModel {
            cue_asset_paths: super::embedded_cue_asset_paths(),
            runtime_phase: RuntimePhasePayload::Initializing,
            voice_input_available: false,
            voice_input_error: Some(String::from("warming")),
            initial_silence_timeout_ms: DEFAULT_INITIAL_SILENCE_TIMEOUT_MS,
            silence_timeout_ms: DEFAULT_SILENCE_TIMEOUT_MS,
            message: String::from("Loading local Gemma model..."),
            selected_response_profile: ResponseProfilePayload::Fast,
            supported_response_profiles: vec![
                ResponseProfilePayload::Fast,
                ResponseProfilePayload::Quality,
            ],
            prompt_cancellation_available: false,
            tts_enabled: false,
            tts_output_gain_db: 3.0,
            capabilities: super::configured_capabilities(state.runtime_config.as_ref().unwrap()),
        };

        // Snapshot taken BEFORE voice initialization settles.
        let older_snapshot = super::startup_snapshot_for_profile_switch(
            &state.startup_state,
            ResponseProfilePayload::Quality,
            vec![
                ResponseProfilePayload::Fast,
                ResponseProfilePayload::Quality,
            ],
        )
        .unwrap();
        let older_warming = super::startup_warming_state_from_snapshot(
            &older_snapshot,
            ResponseProfilePayload::Quality,
        );

        // Voice initialization settles while local model is still warming.
        let mut jobs = Vec::new();
        super::start_voice_runtime_initialization_with(
            &state,
            |_, _| Ok(WakeWordRuntime::new_failing_for_test()),
            |_| {
                Ok(super::ParakeetRuntimeSlotValue::Synthetic(Ok(
                    String::from("synthetic"),
                )))
            },
            |_| Ok(super::VoiceActivityRuntimeSlotValue::Synthetic),
            |job| jobs.push(job),
        );
        for job in jobs {
            job();
        }

        // Initial llama.cpp startup finishes and must preserve settled voice readiness.
        super::publish_initial_llama_startup_result(
            &state.startup_state,
            &state.wake_word_runtime,
            &state.parakeet_runtime,
            &state.voice_activity_runtime,
            ResponseProfilePayload::Fast,
            vec![
                ResponseProfilePayload::Fast,
                ResponseProfilePayload::Quality,
            ],
            Ok("cpu"),
        );
        assert_eq!(super::ensure_voice_input_ready(&state), Ok(()));

        // Starting a profile switch with the older pre-settlement snapshot must also preserve settled voice state.
        super::begin_response_profile_switch_transition(
            &state.lifecycle_gate,
            &state.exit_cleanup_started,
            &state.conversation_session,
            &state.voice_pipeline_state,
            &state.startup_state,
            older_warming,
        )
        .unwrap();
        {
            let startup = state.startup_state.lock().unwrap();
            let StartupStatePayload::WarmingModel {
                voice_input_available,
                voice_input_error,
                capabilities,
                ..
            } = &*startup
            else {
                panic!("expected warming model state")
            };
            assert!(*voice_input_available);
            assert_eq!(*voice_input_error, None);
            for id in ["wake_word", "parakeet", "vad"] {
                let cap = capabilities.iter().find(|c| c.id == id).unwrap();
                assert_eq!(cap.state, CapabilityStatePayload::Available);
                assert_eq!(cap.actual_provider, Some("cpu"));
            }
        }

        // Completing the profile switch with older_snapshot also preserves settled voice readiness.
        let stale_ready = super::startup_ready_state_from_snapshot(
            &older_snapshot,
            ResponseProfilePayload::Quality,
        );
        super::merge_profile_startup_publication(
            &mut state.startup_state.lock().unwrap(),
            stale_ready,
        );
        assert_eq!(super::ensure_voice_input_ready(&state), Ok(()));
    }

    #[tokio::test]
    async fn shutdown_prevents_in_flight_voice_loader_publication_and_waits_for_physical_drain() {
        let temp_dir = tempfile::tempdir().unwrap();
        let state = Arc::new(configured_voice_test_state(temp_dir.path()));
        let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let mut jobs = Vec::new();
        super::start_voice_runtime_initialization_with(
            &state,
            move |_, _| {
                entered_tx.send(()).unwrap();
                release_rx.recv().unwrap();
                Ok(WakeWordRuntime::new_failing_for_test())
            },
            |_| {
                Ok(super::ParakeetRuntimeSlotValue::Synthetic(Ok(
                    String::from("synthetic"),
                )))
            },
            |_| Ok(super::VoiceActivityRuntimeSlotValue::Synthetic),
            |job| jobs.push(job),
        );
        let mut iter = jobs.into_iter();
        let wake_job = iter.next().unwrap();
        for job in iter {
            job();
        }

        let worker = std::thread::spawn(wake_job);
        tokio::time::timeout(Duration::from_secs(3), entered_rx)
            .await
            .unwrap()
            .unwrap();

        let shutdown_state = Arc::clone(&state);
        let mut shutdown_task =
            tokio::spawn(async move { super::shutdown_runtime(&shutdown_state).await });
        tokio::time::timeout(Duration::from_secs(3), async {
            while !state.exit_cleanup_started.load(Ordering::SeqCst) {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        assert!(!shutdown_task.is_finished());

        release_tx.send(()).unwrap();
        worker.join().unwrap();
        tokio::time::timeout(Duration::from_secs(3), &mut shutdown_task)
            .await
            .unwrap()
            .unwrap();

        assert!(state.wake_word_runtime().is_none());
        assert!(state.parakeet_runtime().is_none());
        assert!(state.voice_activity_runtime().is_none());
        let startup = state.startup_state.lock().unwrap();
        let StartupStatePayload::Ready { capabilities, .. } = &*startup else {
            panic!("expected ready state")
        };
        assert_eq!(
            capabilities
                .iter()
                .find(|c| c.id == "wake_word")
                .unwrap()
                .state,
            CapabilityStatePayload::Warming
        );
    }
}
