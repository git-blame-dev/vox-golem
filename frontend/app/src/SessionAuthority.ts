import { DEFAULT_UI_THEME } from './ui/theme'
import { useCallback, useLayoutEffect, useRef, useSyncExternalStore } from 'react'
import type { Dispatch, SetStateAction } from 'react'
import { DEFAULT_ASSISTANT_SETTINGS, instantOptions } from './lib/assistantSettings'
import type { AssistantCapabilities, AssistantOption, AssistantSettings } from './lib/assistantSettings'
import type { AndroidAssistantProjection, ModelOption } from './lib/appSnapshot'
import type { AndroidVoiceStatus } from './lib/androidVoice'
import type { AudioInputDevice } from './lib/liveAudioSource'
import type { ChatMessage, RuntimeStatus, SpeechServiceMetadata, StartupState, UiTextSize, UiTheme, UserNotice } from './types/chat'
import { getInitialMessages } from './state/appShell'
import { applySnapshotModelOptions, capabilityMap, generationIneligibility } from './sessionPolicy'
import { transitionRuntimeStatus } from './state/runtimeMachine'
import type { AnswerSource, AnswerStageStatusEntry, AnswerPriorVersion } from './components/AnswerStage'
import { SessionPromptController, cancelPromptProjectionFrame } from './controllers/SessionPromptController'
export { cancelPromptProjectionFrame } from './controllers/SessionPromptController'
import { SessionSelectionController } from './controllers/SessionSelectionController'
import { SessionPreferencesController } from './controllers/SessionPreferencesController'
import { SessionAudioController } from './controllers/SessionAudioController'

export type PromptProjection = {
  nativeOwned?: boolean
  executionId?: import('./lib/appSnapshot').ExecutionId
  id: string
  userId: string
  assistantId: string
  text: string
  error: string | null
  terminal: boolean
  presentationCancelled: boolean
  cancelPending: boolean
  stages: AnswerStageStatusEntry[]
  priorVersions: AnswerPriorVersion[]
  sources: AnswerSource[]
  renderFrameId: number | null
  renderFrameRevision: number
  customDirectTimings?: import('./types/chat').CustomDirectTimings
  thinkingStatus?: string
  admittedAt?: number
}

export interface RuntimeProjection {
  readonly desktopRuntimeReady: boolean
  readonly startupState: StartupState
  readonly runtimeStatus: RuntimeStatus
  readonly assistantSettings: Readonly<AssistantSettings>
  readonly assistantSettingsPending: boolean
  readonly assistantSettingsLoadError: string | null
  readonly assistantSettingsWriteError: string | null
  readonly uiThemeWriteError: string | null
  readonly snapshotHydrationState: 'unavailable' | 'pending' | 'failed' | 'succeeded'
  readonly snapshotControlsFresh: boolean
  readonly snapshotControlsInvalidated: boolean
  readonly snapshotModelOptions: readonly ModelOption[] | null
  readonly uiTextSize: UiTextSize
  readonly uiTheme: UiTheme
  readonly ttsEnabled: boolean
  readonly autoStopOnSilence: boolean
  readonly audioInputDeviceId: string | null
  readonly audioInputDevices: readonly AudioInputDevice[]
}

export interface ConversationInteraction {
  readonly unsavedResult: import('./lib/appSnapshot').UnsavedResult | null
  readonly composerValue: string
  readonly shortcutStaging: boolean
  readonly androidAssistant: AndroidAssistantProjection | null
  readonly androidConversationId: string
  readonly conversationPagePending: boolean
  readonly headPagePending: boolean
  readonly androidVoiceActive: boolean
  readonly androidVoiceStatus: AndroidVoiceStatus | null
  readonly androidSpeechStatusError: string | null
  readonly partialTranscript: string
  readonly typedCompletionSuffix: string
  readonly voiceCompletionSuffix: string
  readonly ttsPlaying: boolean
  readonly pendingTtsCommands: number
  readonly wakeConfidence: number | null
  readonly wakePeak: number | null
  readonly isSwitchingResponseProfile: boolean
  readonly micStarting: boolean
  readonly micActive: boolean
  readonly voiceNotesOpen: boolean
  readonly notices: readonly UserNotice[]
  readonly noticeInteraction: { readonly focused: boolean; readonly hovered: boolean }
  readonly messages: readonly ChatMessage[]
  readonly responseAnnouncement: string
  readonly promptActivity: { readonly text: string; readonly compact: boolean } | null
  readonly promptState: 'idle' | 'executing' | 'stopping' | 'reconciling'
  readonly resetPending: boolean
}

export type SessionState = RuntimeProjection & ConversationInteraction
type State = { readonly runtimeProjection: RuntimeProjection; readonly conversationInteraction: ConversationInteraction }
type Cell<T> = { current: T }
type MutableProjection<T> = { -readonly [K in keyof T]?: T[K] }
export type ControlsSnapshot = Omit<SessionState, 'messages' | 'responseAnnouncement'>
export interface ModelsSnapshot {
  readonly assistantCapabilities: Readonly<AssistantCapabilities>
  readonly instantAssistantOptions: readonly Readonly<AssistantOption<AssistantSettings['instant']>>[]
}

function sameModelProjectionInputs(
  prior: ModelsSnapshot['assistantCapabilities'], next: AssistantCapabilities,
  priorModels: readonly ModelOption[] | null, nextModels: readonly ModelOption[] | null,
): boolean {
  if (!(Object.keys(next) as (keyof AssistantCapabilities)[]).every((key) => prior[key] === next[key])) return false
  return sameModelInventory(priorModels, nextModels)
}

function sameModelInventory(priorModels: readonly ModelOption[] | null, nextModels: readonly ModelOption[] | null): boolean {
  if (Object.is(priorModels, nextModels)) return true
  return priorModels !== null && nextModels !== null && priorModels.length === nextModels.length &&
    priorModels.every((model, index) => {
      const nextModel = nextModels[index]!
      return model.id === nextModel.id && model.label === nextModel.label &&
        model.available === nextModel.available && model.unavailableReason === nextModel.unavailableReason
    })
}

function sameSpeechService(prior: SpeechServiceMetadata, next: SpeechServiceMetadata): boolean {
  return Object.is(prior, next) || (prior.configuredEngine === next.configuredEngine &&
    prior.runtimeEngine === next.runtimeEngine && prior.configuredModel === next.configuredModel &&
    prior.configuredVoice === next.configuredVoice && prior.configuredLocale === next.configuredLocale)
}

/** Presentation equality only: accepted controls and runtime accessors retain their input identities. */
function sameStartupPresentation(prior: StartupState, next: StartupState): boolean {
  if (Object.is(prior, next)) return true
  switch (next.kind) {
    case 'loading': return prior.kind === 'loading'
    case 'error': return prior.kind === 'error' && prior.message === next.message
    case 'ready':
    case 'warming_model': {
      if (prior.kind !== next.kind || (prior.kind !== 'ready' && prior.kind !== 'warming_model')) return false
      if (next.kind === 'warming_model' && (prior.kind !== 'warming_model' || prior.message !== next.message)) return false
      return prior.runtimePhase === next.runtimePhase && prior.voiceInputAvailable === next.voiceInputAvailable &&
        prior.voiceInputError === next.voiceInputError && prior.initialSilenceTimeoutMs === next.initialSilenceTimeoutMs &&
        prior.silenceTimeoutMs === next.silenceTimeoutMs && prior.selectedResponseProfile === next.selectedResponseProfile &&
        prior.promptCancellationAvailable === next.promptCancellationAvailable && prior.ttsEnabled === next.ttsEnabled &&
        Object.is(prior.ttsOutputGainDb, next.ttsOutputGainDb) &&
        (Object.is(prior.cueAssetPaths, next.cueAssetPaths) || (
          prior.cueAssetPaths.startListening === next.cueAssetPaths.startListening &&
          prior.cueAssetPaths.stopListening === next.cueAssetPaths.stopListening &&
          prior.cueAssetPaths.stopListeningShort === next.cueAssetPaths.stopListeningShort)) &&
        (Object.is(prior.supportedResponseProfiles, next.supportedResponseProfiles) || (
          prior.supportedResponseProfiles.length === next.supportedResponseProfiles.length &&
          prior.supportedResponseProfiles.every((profile, index) => profile === next.supportedResponseProfiles[index]))) &&
        (Object.is(prior.capabilities, next.capabilities) || (
          prior.capabilities.length === next.capabilities.length && prior.capabilities.every((capability, index) => {
            const other = next.capabilities[index]!
            return capability.id === other.id && capability.state === other.state &&
              capability.reason === other.reason && capability.actualProvider === other.actualProvider
          }))) &&
        (Object.is(prior.speechServices, next.speechServices) || (
          prior.speechServices !== undefined && next.speechServices !== undefined &&
          sameSpeechService(prior.speechServices.stt, next.speechServices.stt) &&
          sameSpeechService(prior.speechServices.tts, next.speechServices.tts)))
    }
  }
}

const VIEW_KEYS = {
  shell: ['uiTextSize', 'uiTheme', 'runtimeStatus'],
  conversation: ['voiceNotesOpen', 'shortcutStaging', 'composerValue', 'uiTextSize', 'notices', 'unsavedResult'],
  runtime: ['desktopRuntimeReady', 'startupState', 'runtimeStatus', 'assistantSettings', 'assistantSettingsPending',
    'assistantSettingsLoadError', 'assistantSettingsWriteError', 'uiThemeWriteError',
    'snapshotHydrationState', 'snapshotControlsFresh', 'snapshotControlsInvalidated', 'snapshotModelOptions',
    'uiTextSize', 'uiTheme', 'ttsEnabled', 'autoStopOnSilence',
    'audioInputDeviceId', 'audioInputDevices', 'shortcutStaging', 'androidAssistant',
    'androidConversationId', 'conversationPagePending', 'headPagePending', 'androidVoiceActive',
    'androidVoiceStatus', 'androidSpeechStatusError', 'ttsPlaying', 'pendingTtsCommands',
    'isSwitchingResponseProfile', 'micStarting', 'micActive', 'voiceNotesOpen',
    'notices', 'noticeInteraction', 'promptActivity', 'promptState', 'resetPending', 'unsavedResult'],
  toolbar: ['startupState', 'runtimeStatus', 'assistantSettings', 'assistantSettingsPending',
    'snapshotHydrationState', 'snapshotControlsFresh', 'snapshotControlsInvalidated', 'snapshotModelOptions',
    'androidAssistant', 'androidConversationId', 'androidVoiceActive',
    'voiceNotesOpen', 'promptState', 'promptActivity', 'resetPending', 'unsavedResult', 'isSwitchingResponseProfile',
    'micStarting', 'micActive', 'headPagePending', 'conversationPagePending', 'shortcutStaging', 'uiTheme', 'ttsEnabled', 'ttsPlaying'],
  composer: ['startupState', 'runtimeStatus', 'assistantSettings', 'assistantSettingsPending',
    'assistantSettingsLoadError', 'snapshotControlsFresh', 'snapshotModelOptions',
    'composerValue', 'partialTranscript', 'typedCompletionSuffix', 'voiceCompletionSuffix', 'unsavedResult',
    'androidAssistant', 'androidVoiceActive', 'conversationPagePending', 'headPagePending', 'voiceNotesOpen',
    'promptState', 'promptActivity', 'resetPending', 'micStarting', 'micActive', 'shortcutStaging',
    'uiTextSize', 'wakeConfidence', 'wakePeak', 'isSwitchingResponseProfile', 'snapshotControlsInvalidated'],
  settings: ['startupState', 'runtimeStatus', 'assistantSettings', 'assistantSettingsPending',
    'assistantSettingsLoadError', 'assistantSettingsWriteError', 'uiThemeWriteError', 'snapshotControlsFresh', 'snapshotModelOptions',
    'uiTextSize', 'uiTheme', 'ttsEnabled', 'autoStopOnSilence', 'audioInputDevices', 'audioInputDeviceId',
    'androidVoiceStatus', 'androidSpeechStatusError', 'androidVoiceActive', 'promptState', 'resetPending',
    'isSwitchingResponseProfile', 'micStarting', 'ttsPlaying', 'pendingTtsCommands', 'androidAssistant'],
} as const satisfies Record<string, readonly (keyof ControlsSnapshot)[]>
type ViewName = keyof typeof VIEW_KEYS
type ViewSnapshot<N extends ViewName> = Pick<ControlsSnapshot, (typeof VIEW_KEYS)[N][number]>

/** Instance-local transition authority. Construction neither starts resources nor performs I/O. */
export class SessionAuthority {
  readonly prompt = new SessionPromptController()
  readonly selection = new SessionSelectionController()
  readonly preferences = new SessionPreferencesController()
  readonly audio = new SessionAudioController()
  private state: State
  private controls: ControlsSnapshot
  private messages: readonly ChatMessage[] = getInitialMessages()
  private announcement = ''
  private readonly listeners = new Set<() => void>()
  private readonly fields = new Map<keyof SessionState, Cell<unknown>>()
  private readonly setters = new Map<keyof SessionState, unknown>()
  private readonly resources = new Map<string, Cell<unknown>>()
  private readonly views = new Map<ViewName, { source: ControlsSnapshot; values: readonly unknown[]; snapshot: unknown }>()
  private publicationQueued = false
  private publicationDirty = false
  private transactionDepth = 0
  private controlsChanged = false
  private active = false
  private lifecycle = 0
  private retirement: (() => void) | null = null
  private promptAdmission: { readonly isCurrent: () => boolean } | null = null
  private readonly android: boolean
  private modelProjection: {
    readonly startup: StartupState
    readonly models: readonly ModelOption[] | null
    readonly value: ReturnType<SessionAuthority['projectModels']>
  } | null = null
  readonly activeRef: { readonly current: boolean }

  constructor({ snapshotAvailable = true, android = false, audioInputDeviceId = null }: { snapshotAvailable?: boolean; android?: boolean; audioInputDeviceId?: string | null } = {}) {
    this.android = android
    this.state = {
      runtimeProjection: {
        startupState: { kind: 'loading' }, runtimeStatus: 'initializing',
        assistantSettings: DEFAULT_ASSISTANT_SETTINGS, assistantSettingsPending: snapshotAvailable,
        assistantSettingsLoadError: null, assistantSettingsWriteError: null, uiThemeWriteError: null,
        snapshotHydrationState: snapshotAvailable ? 'pending' : 'unavailable',
        snapshotControlsFresh: !snapshotAvailable, snapshotControlsInvalidated: false,
        snapshotModelOptions: null,
        desktopRuntimeReady: false, uiTextSize: 'medium', uiTheme: DEFAULT_UI_THEME, ttsEnabled: false, autoStopOnSilence: true,
        audioInputDeviceId, audioInputDevices: [],
      },
      conversationInteraction: {
        composerValue: '', shortcutStaging: false, androidAssistant: null, androidConversationId: '0', unsavedResult: null,
        conversationPagePending: false, headPagePending: false, androidVoiceActive: false,
        androidVoiceStatus: null, androidSpeechStatusError: null, partialTranscript: '',
        typedCompletionSuffix: '', voiceCompletionSuffix: '', ttsPlaying: false, pendingTtsCommands: 0,
        wakeConfidence: null, wakePeak: null, isSwitchingResponseProfile: false, micStarting: false, micActive: false,
        voiceNotesOpen: false, notices: [],
        noticeInteraction: { focused: false, hovered: false }, messages: getInitialMessages(),
        responseAnnouncement: '', promptActivity: null, promptState: 'idle', resetPending: false,
      },
    }
    this.controls = this.projectControls()
    const isActive = () => this.active
    this.activeRef = { get current() { return isActive() } }
  }

  activate(retirement?: () => void): void {
    this.lifecycle += 1
    this.active = true
    this.retirement = retirement ?? null
  }
  dispose(): void {
    if (!this.active) return
    this.active = false
    this.lifecycle += 1
    const retire = this.retirement
    this.retirement = null
    retire?.()
    this.promptAdmission = null
  }

  /** Capture at operation admission, never re-read the epoch when a callback arrives. */
  captureLifetime(): () => boolean {
    const lifecycle = this.lifecycle
    return () => this.active && this.lifecycle === lifecycle
  }

  /** Attach presentation to work already admitted by the canonical native owner. */
  attachNativePrompt() {
    // Admission already happened under the native canonical fence. Stale renderer
    // capability/startup projections must never reject or re-admit that work.
    if (!this.active || this.read('resetPending') || this.prompt.active.current !== null || this.promptAdmission !== null) return null
    const admission = { isCurrent: this.captureLifetime(), startup: this.read('startupState'), settings: this.read('assistantSettings'), executingStatus: 'executing' as const }
    this.promptAdmission = admission
    return admission
  }

  /** Admission reads the atomic accepted context, not a render's captured props. */
  admitPrompt(prompt: string, source: 'typed' | 'voice', nativeRequestId: string | undefined, updateBlocked: boolean) {
    const runtime = this.state.runtimeProjection
    const interaction = this.state.conversationInteraction
    const startup = runtime.startupState
    const settings = runtime.assistantSettings
    const selected = startup.kind === 'ready' ? applySnapshotModelOptions(
      instantOptions(capabilityMap(startup)), runtime.snapshotModelOptions,
    ).find((option) => option.value === settings.instant) : undefined
    const shortcut = this.selection.shortcutDraft.current
    if (!this.active || this.promptAdmission !== null || prompt.trim().length === 0 || startup.kind !== 'ready' ||
       generationIneligibility({ ...runtime, ...interaction }, selected?.available === true, updateBlocked) !== null ||
      shortcut?.needsNew === true ||
       this.selection.recovery.current !== null ||
      (source === 'typed' && nativeRequestId === undefined && interaction.androidVoiceActive) ||
       this.prompt.active.current !== null) return null
    const executingStatus = transitionRuntimeStatus(runtime.runtimeStatus, 'submit_prompt')
    if (executingStatus === runtime.runtimeStatus) return null
    const admission = {
      isCurrent: this.captureLifetime(), startup, settings, executingStatus,
    }
    this.promptAdmission = admission
    this.transaction(() => {
      this.transition('promptState', 'executing')
      this.transition('promptActivity', { text: 'Executing prompt…', compact: true })
    })
    return admission
  }

  settlePromptAdmission(admission: { readonly isCurrent: () => boolean }): void {
    if (this.promptAdmission === admission) this.promptAdmission = null
  }

  retirePromptAdmission(): void {
    this.promptAdmission = null
  }

  stopPromptPresentation(): { readonly requestId: string; readonly recover: () => void } | null {
    const prompt = this.prompt.active.current
    if (prompt == null || prompt.terminal || prompt.cancelPending) return null
    prompt.cancelPending = true
    prompt.presentationCancelled = true
    cancelPromptProjectionFrame(prompt)
    this.transition('promptState', 'stopping')
    const isCurrent = this.captureLifetime()
    return { requestId: prompt.id, recover: () => {
      if (!isCurrent() || this.prompt.active.current !== prompt || prompt.terminal) return
      prompt.cancelPending = false
      // A rejected command does not revive already-fenced presentation callbacks.
      // The original request still owns native settlement and canonical recovery.
      this.transition('promptState', 'executing')
    } }
  }

  renderPromptProjection(projection: PromptProjection): void {
    if (!this.active || projection.presentationCancelled) return
    const projectedMessage: ChatMessage = {
      id: projection.assistantId, role: 'assistant', content: projection.text,
      observation: { requestId: projection.id, outcome: 'pending', stageStatus: 'running', contentKind: 'text' },
      ...(projection.customDirectTimings === undefined ? {} : { customDirectTimings: projection.customDirectTimings }),
      ...(projection.thinkingStatus === undefined ? {} : { thinkingStatus: projection.thinkingStatus }),
      // The arrays are replaced at their own semantic transitions, never copied per token.
      answerStage: { stages: projection.stages, priorVersions: projection.priorVersions, sources: projection.sources },
    }
    this.transition('messages', (current) => current.some((message) => message.id === projection.assistantId)
      ? current.map((message) => message.id === projection.assistantId ? { ...message, ...projectedMessage } : message)
      : [...current, projectedMessage])
  }

  flushPromptProjection(projection: PromptProjection): void {
    cancelPromptProjectionFrame(projection)
    this.renderPromptProjection(projection)
  }

  schedulePromptProjection(projection: PromptProjection): void {
    this.prompt.schedule(projection, this.captureLifetime(), () => this.renderPromptProjection(projection))
  }

  transaction<T>(intent: () => T): T {
    this.transactionDepth += 1
    try { return intent() } finally {
      this.transactionDepth -= 1
      if (this.transactionDepth === 0) this.publish()
    }
  }

  subscribe = (listener: () => void): (() => void) => {
    this.listeners.add(listener)
    return () => { this.listeners.delete(listener) }
  }
  getControlsSnapshot = (): ControlsSnapshot => this.controls
  getMessagesSnapshot = (): readonly ChatMessage[] => this.messages
  getAnnouncementSnapshot = (): string => this.announcement

  getToolbarSnapshot = () => this.getViewSnapshot('toolbar')
  getComposerSnapshot = () => this.getViewSnapshot('composer')
  getSettingsSnapshot = () => this.getViewSnapshot('settings')
  getIntents<T>(): T {
    const binding = this.resources.get('intentBindings')?.current as { readonly stable: T } | undefined
    if (binding === undefined) throw new Error('Frontend session intents require an attached runtime')
    return binding.stable
  }
  getModelsSnapshot = () => {
    const { startupState: startup, snapshotModelOptions: models } = this.controls
    if (this.modelProjection?.startup === startup && this.modelProjection.models === models) return this.modelProjection.value
    const capabilities = capabilityMap(startup)
    const prior = this.modelProjection
    const value = prior !== null && sameModelProjectionInputs(prior.value.assistantCapabilities, capabilities, prior.models, models)
      ? prior.value : this.projectModels(capabilities, models)
    this.modelProjection = { startup, models, value }
    return value
  }

  private projectModels(assistantCapabilities: AssistantCapabilities, models: readonly ModelOption[] | null): ModelsSnapshot {
    return {
      assistantCapabilities,
      instantAssistantOptions: applySnapshotModelOptions(instantOptions(assistantCapabilities).filter((option) =>
        models === null ? !this.android : models.some((model) => model.id === option.value)), models),
    }
  }

  getViewSnapshot<N extends ViewName>(name: N): ViewSnapshot<N> {
    const prior = this.views.get(name)
    if (prior?.source === this.controls) return prior.snapshot as ViewSnapshot<N>
    const keys = name === 'runtime' && this.android
      ? ([...VIEW_KEYS.runtime, 'composerValue'] as const)
      : VIEW_KEYS[name]
    const values = keys.map((key) => this.controls[key])
    const unchanged = prior !== undefined && keys.every((key, index) => {
      if (Object.is(values[index], prior.values[index])) return true
      if (key === 'startupState') return sameStartupPresentation(
        prior.source.startupState, this.controls.startupState,
      )
      if (key === 'snapshotModelOptions') return sameModelInventory(
        prior.source.snapshotModelOptions, this.controls.snapshotModelOptions,
      )
      return false
    })
    const snapshot = unchanged ? prior.snapshot : Object.fromEntries(keys.map((key, index) => [key, values[index]]))
    this.views.set(name, { source: this.controls, values, snapshot })
    return snapshot as ViewSnapshot<N>
  }

  /** Runtime-only field access; views subscribe to named immutable snapshots. */
  fieldState<K extends keyof SessionState>(key: K): readonly [SessionState[K], Dispatch<SetStateAction<SessionState[K]>>] {
    let setter = this.setters.get(key) as Dispatch<SetStateAction<SessionState[K]>> | undefined
    if (setter === undefined) {
      setter = (value) => this.transition(key, value)
      this.setters.set(key, setter)
    }
    return [this.read(key), setter]
  }

  /** A live accessor, not a second state/ref mirror. Deferred callbacks read this same authority. */
  fieldRef<K extends keyof SessionState>(key: K): Cell<SessionState[K]> {
    let cell = this.fields.get(key)
    if (cell === undefined) {
      const read = () => this.read(key)
      const write = (value: SessionState[K]) => this.transition(key, value)
      cell = {
        get current() { return read() },
        set current(value: unknown) { write(value as SessionState[K]) },
      }
      this.fields.set(key, cell)
    }
    return cell as Cell<SessionState[K]>
  }

  /** Resource identities, pending writes and distinct revisions share the session's lifetime. */
  operationRef<T>(key: string, initial: () => T): Cell<T> {
    let cell = this.resources.get(key)
    if (cell === undefined) {
      cell = { current: initial() }
      this.resources.set(key, cell)
    }
    return cell as Cell<T>
  }

  private read<K extends keyof SessionState>(key: K): SessionState[K] {
    const domain = key in this.state.runtimeProjection ? this.state.runtimeProjection : this.state.conversationInteraction
    return (domain as SessionState)[key]
  }

  private transition<K extends keyof SessionState>(key: K, proposal: SetStateAction<SessionState[K]>): void {
    const current = this.read(key)
    const next = typeof proposal === 'function'
      ? (proposal as (value: SessionState[K]) => SessionState[K])(current)
      : proposal
    if (Object.is(current, next)) return
    this.state = key in this.state.runtimeProjection
      ? { ...this.state, runtimeProjection: { ...this.state.runtimeProjection, [key]: next } }
      : { ...this.state, conversationInteraction: { ...this.state.conversationInteraction, [key]: next } }
    if (key !== 'messages' && key !== 'responseAnnouncement') this.controlsChanged = true
    this.publicationDirty = true
    if (this.publicationQueued) return
    this.publicationQueued = true
    void Promise.resolve().then(() => {
      this.publicationQueued = false
      if (this.transactionDepth === 0) this.publish()
    })
  }

  private publish(): void {
    if (!this.publicationDirty) return
    if (this.controlsChanged) this.controls = this.projectControls()
    this.messages = this.state.conversationInteraction.messages
    this.announcement = this.state.conversationInteraction.responseAnnouncement
    this.controlsChanged = false
    this.publicationDirty = false
    for (const listener of this.listeners) listener()
  }

  private projectControls(): ControlsSnapshot {
    const interaction: MutableProjection<ConversationInteraction> = { ...this.state.conversationInteraction }
    delete interaction.messages
    delete interaction.responseAnnouncement
    return { ...this.state.runtimeProjection, ...interaction } as ControlsSnapshot
  }
}

export function useSessionControls(session: SessionAuthority): ControlsSnapshot {
  return useSyncExternalStore(session.subscribe, session.getControlsSnapshot, session.getControlsSnapshot)
}

export function useSessionView<N extends ViewName>(session: SessionAuthority, name: N): ViewSnapshot<N> {
  const snapshot = useCallback(() => session.getViewSnapshot(name), [name, session])
  return useSyncExternalStore(session.subscribe, snapshot, snapshot)
}

/** Stable intent identities; only committed runtime closures are installed. */
export function useSessionIntents<T extends Record<string, (...args: never[]) => unknown>>(session: SessionAuthority, handlers: T, bindingKey = 'intentBindings'): T {
  const cell = session.operationRef(bindingKey, () => {
    const binding = { handlers, stable: {} as T }
    binding.stable = Object.fromEntries(Object.keys(handlers).map((key) => [key, (...args: unknown[]): unknown =>
      session.transaction(() => Reflect.apply(binding.handlers[key]!, undefined, args)),
    ])) as unknown as T
    return binding
  }).current
  const bindingRef = useRef(cell)
  useLayoutEffect(() => { bindingRef.current.handlers = handlers }, [handlers])
  return cell.stable
}

// The app-facing facade never exposes field writers, resources or pending seeds.
// This capability is confined to the session runtime and its authority tests.
const authorities = new WeakMap<object, SessionAuthority>()
export function sessionAuthority(owner: object, options?: ConstructorParameters<typeof SessionAuthority>[0]): SessionAuthority {
  let authority = authorities.get(owner)
  if (authority === undefined) {
    authority = new SessionAuthority(options)
    authorities.set(owner, authority)
  }
  return authority
}
