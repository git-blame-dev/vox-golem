// @vitest-environment jsdom
// happy-dom 16 holds mutation reporters only weakly; GC can silently stop delivery.
// Use jsdom so the live-region observer stays active throughout restoration and submit.
import { act } from 'react'
import { readFileSync } from 'node:fs'
import { createRoot } from 'react-dom/client'
import type { Root } from 'react-dom/client'
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest'
import { installHistoryHarness } from './test/historyHarness'

// Exercise the actual runtime boundary. Partial mocks of the cyclic native/browser
// adapter graph can leave consumers holding the original desktop export.
vi.hoisted(() => { vi.stubEnv('VITE_VOXGOLEM_RUNTIME', 'android') })

import App from './App'
import { SessionAuthority } from './SessionAuthority'
import { sessionAuthority } from './SessionAuthority'
import { FrontendSession } from './FrontendSession'
import { parseUnsavedResult } from './lib/appSnapshot'
import { durableId } from './test/sessionFixtures'
import { getCachedAndroidPreferences, setCachedAndroidPreferences } from './lib/tauri'

let root: Root | null = null
let container: HTMLElement | null = null
const initialTimingEnv = import.meta.env['VITE_VOXGOLEM_TIMING'] ?? ''

function installAppStyles() {
  const style = document.createElement('style')
  style.textContent = readFileSync('src/ui/theme.css', 'utf8') + readFileSync('src/App.css', 'utf8')
  document.head.append(style)
  return style
}

function appStyleRules(): CSSStyleRule[] {
  const style = installAppStyles()
  try {
    return Array.from(style.sheet!.cssRules).filter((rule): rule is CSSStyleRule => rule instanceof CSSStyleRule)
  } finally { style.remove() }
}

// jsdom has no native dialog lifecycle. Exercise the app handlers through DOM events.
HTMLDialogElement.prototype.showModal = function () { this.open = true }
HTMLDialogElement.prototype.close = function () { this.open = false }

async function openChats() {
  const trigger = container!.querySelector<HTMLButtonElement>('button[aria-controls="conversation-navigation"]')!
  await act(async () => { trigger.focus(); trigger.click() })
  return container!.querySelector<HTMLDialogElement>('#conversation-navigation[open]')!
}

async function chooseChat(id: string) {
  const sheet = await openChats()
  await act(async () => { sheet.querySelector<HTMLButtonElement>(`button[value="${id}"]`)!.click() })
  expect(sheet.open).toBe(false)
}

let chatHistory: ReturnType<typeof installHistoryHarness>
beforeEach(() => { chatHistory = installHistoryHarness(null) })

afterEach(() => {
  vi.useRealTimers()
  act(() => root?.unmount())
  container?.remove()
  root = null
  container = null
  delete window.__TAURI_INTERNALS__
  vi.stubEnv('VITE_VOXGOLEM_TIMING', initialTimingEnv)
  vi.restoreAllMocks()
})

describe('Android App lifecycle', () => {
  it('opens persisted folder access from Tools in Settings', async () => {
    window.__TAURI_INTERNALS__ = { invoke: async (command) => {
      if (command === 'get_app_snapshot') return appSnapshot()
      if (command === 'local_file_settings') return { selected: true, agentsFound: true, recoveryPending: false }
      return null
    } }
    container = document.createElement('div'); document.body.append(container); root = createRoot(container)
    await act(async () => { root?.render(<App />) })
    await act(async () => { container!.querySelector<HTMLButtonElement>('[aria-label="Settings"]')!.click() })
    expect(container.querySelector('[data-settings-page="files"]')?.closest('section')?.textContent).toContain('Tools')
    await navigateSettings(container, 'models')
    expect(container.querySelector('[role="dialog"]')?.textContent).not.toContain('Folder access')
    await backToSettings(container)
    await navigateSettings(container, 'files')
    expect(container.querySelector('[role="dialog"] h2')?.textContent).toBe('Local files')
    expect(container.querySelector('[role="dialog"]')?.textContent).toContain('Found in the approved folder')
    expect(container.querySelector('[role="dialog"] textarea')).toBeNull()
  })
  it('blocks automatic voice-shortcut fresh-context preparation while unsaved output exists without invoking discard or generic reset', async () => {
    const invoke = vi.fn(async (command: string) => command === 'get_app_snapshot' ? appSnapshot() : null)
    window.__TAURI_INTERNALS__ = { invoke }
    const session = new FrontendSession()
    container = document.createElement('div'); document.body.append(container); root = createRoot(container)
    await act(async () => { root?.render(<App session={session} />) })
    const authority = sessionAuthority(session)
    const unsaved = parseUnsavedResult({ request_id: 'synthetic-unsaved', execution_id: { session_id: durableId(1), generation: durableId(20) }, prompt: 'Synthetic pending prompt', answer: { kind: 'text', text: 'Synthetic retained output' }, sources: [], final_stage: 'instant', reason: 'storage_error' })
    // Model an unresolved native projection at the automatic shortcut boundary;
    // current phone producers ordinarily report null here.
    await act(async () => {
      authority.fieldState('unsavedResult')[1](unsaved)
      authority.fieldState('composerValue')[1]('Synthetic shortcut draft')
      authority.selection.shortcutDraft.current = { oldDraft: 'Synthetic previous draft', oldSession: '1', revision: authority.selection.composerRevision.current, needsNew: true, prepare: null }
      container!.querySelector('form')!.dispatchEvent(new Event('submit', { bubbles: true, cancelable: true }))
    })
    expect(invoke.mock.calls.some(([command]) => command === 'reset_session' || command === 'discard_unsaved_and_new_chat' || command === 'submit_prompt')).toBe(false)
    expect(authority.fieldRef('unsavedResult').current).toBe(unsaved)
    expect(authority.fieldRef('composerValue').current).toBe('Synthetic shortcut draft')
  })
  it.each([false, true])('warns only for supported startup failures and clears recovered notices (provider failed: %s)', async (failedInitially) => {
    vi.useFakeTimers()
    let failed = failedInitially
    const snapshot = () => ({ ...appSnapshot(), capabilities: capabilities().map((capability) => ({
      ...capability,
      ...(capability['id'] === 'local_fast' ? { state: 'failed', reason: 'Synthetic unsupported local failure' } : {}),
      ...(capability['id'] === 'custom_provider' && failed ? { state: 'failed', reason: 'Synthetic supported provider failure' } : {}),
    })) })
    window.__TAURI_INTERNALS__ = { invoke: async (command) => command === 'get_app_snapshot' ? snapshot() : null }
    container = document.createElement('div'); document.body.append(container); root = createRoot(container)
    await act(async () => { root?.render(<App />) })
    expect(container.querySelector('.notice-toast')?.textContent ?? '').not.toContain('Synthetic unsupported local failure')
    if (failedInitially) expect(container.querySelector('.notice-toast')?.textContent).toContain('Synthetic supported provider failure')
    else expect(container.querySelector('.notice-toast')).toBeNull()
    failed = false
    await act(async () => { window.dispatchEvent(new Event('focus')) })
    expect(container.querySelector('.notice-toast')).toBeNull()
  })

  it('finishes listening Ask, then uses canonical Send cancellation until native response retirement', async () => {
    vi.useFakeTimers()
    let sessionId = ''
    let input: (value: unknown) => void = () => undefined
    let retire: () => void = () => undefined
    const voice = { kind: 'voice_status', available: true, reason: 'Synthetic local recognizer', mode: 'dictation', dictation: 'idle', loop: 'idle', ttsEnabled: false, ttsAvailable: false, ttsPhase: 'idle', error: null }
    const invoke = vi.fn(async (command: string, args?: unknown) => {
      if (command === 'get_app_snapshot') return appSnapshot()
      if (command === 'assistant_voice_status') return voice
      if (command === 'start_assistant_voice') { sessionId = (args as { sessionId: string }).sessionId; return { ...voice, mode: 'ask', dictation: 'listening', loop: 'listening', readyForSpeech: true } }
      if (command === 'submit_prompt') return new Promise((resolve) => { retire = () => resolve({ kind: 'cancelled' }) })
      return null
    })
    window.__TAURI_INTERNALS__ = { invoke, createChannel: <T,>(handler: (value: T) => void) => { input = handler as (value: unknown) => void; return {} } }
    container = document.createElement('div'); document.body.append(container); root = createRoot(container)
    await act(async () => { root?.render(<App />) })
    await act(async () => { container!.querySelector<HTMLButtonElement>('[aria-label="Ask"]')!.click() })
    expect(container.querySelector('header [aria-label="Cancel voice"]')).toBeNull()
    expect(container.querySelector('.composer__button svg')?.getAttribute('data-icon-kind')).toBe('send')
    await act(async () => { container!.querySelector<HTMLButtonElement>('[aria-label="Finish dictation"]')!.click() })
    expect(invoke).toHaveBeenCalledWith('finish_assistant_dictation', { sessionId })
    expect(invoke.mock.calls.some(([command]) => command === 'stop_assistant_voice')).toBe(false)
    const voiceInput = input
    await act(async () => {
      voiceInput({ sessionId, kind: 'dictation', phase: 'final', draft: 'Synthetic finished Ask' })
      voiceInput({ sessionId, kind: 'submit', requestId: 'synthetic-finished-ask', text: 'Synthetic finished Ask' })
      voiceInput({ ...voice, sessionId, mode: 'ask', dictation: 'final', loop: 'generating' })
    })
    const stop = container.querySelector<HTMLButtonElement>('.composer__button[aria-label="Stop"]')!
    expect(stop).not.toBeNull()
    expect(stop.querySelector('svg')?.getAttribute('data-icon-kind')).toBe('stop')
    expect(container.querySelector('[aria-label="Android voice controls"] svg')?.getAttribute('data-icon-kind')).toBe('mic')
    await act(async () => { stop.click() })
    expect(invoke).toHaveBeenCalledWith('cancel_prompt', { requestId: 'synthetic-finished-ask' })
    expect(stop.getAttribute('aria-label')).toBe('Stopping…')
    expect(stop.disabled).toBe(true)
    expect(stop.querySelector('svg')?.getAttribute('data-icon-kind')).toBe('stop')
    await act(async () => { retire() })
    expect(container.querySelector('.composer__button')?.getAttribute('aria-label')).toBe('Send')
  })
  it.each([false, true])('starts a pending cold Vox Ask entry once without a second tap (TTS ready: %s)', async (ttsAvailable) => {
    vi.useFakeTimers()
    const token = '12345678-1234-4234-8234-123456789abc'
    let pendingLaunch = true
    const voice = { kind: 'voice_status', available: true, reason: 'Synthetic ready speech service', mode: 'dictation', dictation: 'idle', loop: 'idle', ttsEnabled: false, ttsAvailable, ttsPhase: 'idle', error: null }
    const invoke = vi.fn(async (command: string) => {
      if (command === 'get_app_snapshot') return { ...appSnapshot(), assistant: { revision: '1', conversations: [], selected_head: null, branch_choices: [], draft: '', interrupted: false } }
      if (command === 'get_startup_state') return readyStartupState()
      if (command === 'assistant_voice_status') return voice
      if (command === 'consume_new_voice_shortcut') {
        const value = pendingLaunch ? token : null
        pendingLaunch = false
        return { token: value, error: null, mode: 'ask' }
      }
      if (command === 'start_assistant_voice') return { ...voice, mode: 'ask', dictation: 'listening', loop: 'listening' }
      return null
    })
    window.__TAURI_INTERNALS__ = { invoke, createChannel: <T,>(send: (value: T) => void) => ({ send }) }
    container = document.createElement('div'); document.body.append(container); root = createRoot(container)
    await act(async () => { root?.render(<App />) })
    await act(async () => { await vi.advanceTimersByTimeAsync(1) })
    expect(invoke.mock.calls.filter(([command]) => command === 'start_assistant_voice')).toHaveLength(1)
    expect(invoke).toHaveBeenCalledWith('start_assistant_voice', expect.objectContaining({ completionPolicy: 'single_turn', loopMode: false, launchToken: token }))
    expect(invoke.mock.calls.filter(([command]) => command === 'report_startup_stage').map((call) => (call as unknown as [string, { stage: string }])[1].stage)).toEqual(expect.arrayContaining([
      'entry_frontend_ready', 'entry_frontend_claimed', 'entry_draft_requested', 'entry_draft_admitted', 'entry_dispatched', 'entry_resolved',
    ]))
  })

  it.each(['same', 'conversation', 'head', 'background'] as const)('revalidates a claimed Vox Ask across passive snapshot refresh: %s', async (outcome) => {
    vi.useFakeTimers()
    const token = '23456789-2345-4345-8345-23456789abcd'
    let launch = false
    let holdSnapshot = false
    let selected = '1'
    let selectedHead: string | null = null
    let completeConsume: (value: unknown) => void = () => undefined
    let completeSnapshot: () => void = () => undefined
    const voice = { kind: 'voice_status', available: true, reason: 'Synthetic ready speech', mode: 'dictation', dictation: 'idle', loop: 'idle', ttsEnabled: false, ttsAvailable: false, ttsPhase: 'idle', error: null }
    const snapshot = () => ({ ...appSnapshot(selectedHead === null ? [] : [canonicalTurn('2', '3', 'Synthetic imported question', 'Synthetic imported answer', 'synthetic-import')]), session_id: selected, assistant: { revision: '1', conversations: [], selected_head: selectedHead, branch_choices: [], draft: '', interrupted: false } })
    const invoke = vi.fn(async (command: string) => {
      if (command === 'get_app_snapshot') return holdSnapshot ? new Promise((resolve) => { completeSnapshot = () => { holdSnapshot = false; resolve(snapshot()) } }) : snapshot()
      if (command === 'get_startup_state') return readyStartupState()
      if (command === 'assistant_voice_status') return voice
      if (command === 'consume_new_voice_shortcut') {
        if (!launch) return { token: null, error: null }
        launch = false
        return new Promise((resolve) => { completeConsume = resolve })
      }
      if (command === 'start_assistant_voice') return { ...voice, mode: 'ask', dictation: 'listening', loop: 'listening' }
      return null
    })
    window.__TAURI_INTERNALS__ = { invoke, createChannel: <T,>(send: (value: T) => void) => ({ send }) }
    container = document.createElement('div'); document.body.append(container); root = createRoot(container)
    await act(async () => { root?.render(<App />) })
    await act(async () => { await vi.advanceTimersByTimeAsync(1) })
    launch = true
    await act(async () => { window.dispatchEvent(new Event('voxgolem-new-voice-chat')); await vi.advanceTimersByTimeAsync(1) })
    holdSnapshot = true
    await act(async () => { window.dispatchEvent(new Event('focus')) })
    await act(async () => { completeConsume({ token, error: null, mode: 'ask' }) })
    expect(invoke.mock.calls.some(([command]) => command === 'start_assistant_voice')).toBe(false)
    expect(invoke.mock.calls.some(([command]) => command === 'release_new_voice_shortcut')).toBe(false)
    if (outcome === 'conversation') selected = '2'
    if (outcome === 'head') selectedHead = '3'
    if (outcome === 'background') await act(async () => { vi.spyOn(document, 'visibilityState', 'get').mockReturnValue('hidden'); document.dispatchEvent(new Event('visibilitychange')) })
    await act(async () => { completeSnapshot(); await vi.advanceTimersByTimeAsync(1) })
    await act(async () => { await vi.advanceTimersByTimeAsync(1) })
    expect(invoke.mock.calls.filter(([command]) => command === 'start_assistant_voice')).toHaveLength(outcome === 'same' ? 1 : 0)
    expect(invoke.mock.calls.some(([command]) => command === 'release_new_voice_shortcut')).toBe(outcome !== 'same')
  })

  it.each([
    ['hidden-first', 'locked'], ['native-first', 'locked'], ['hidden-first', 'background'], ['native-first', 'background'], ['hidden-first', 'other-retained'], ['native-first', 'other-retained'],
  ] as const)('uses native admission retention after a final utterance (%s, %s)', async (order, disposition) => {
    vi.useFakeTimers()
    const token = '34567890-3456-4456-8456-34567890abcd'
    const requestId = 'voice-synthetic-retained'
    let launch = false
    let holdSnapshot = false
    let completeSnapshot: () => void = () => undefined
    let input: (value: unknown) => void = () => undefined
    let sessionId = ''
    const voice = { kind: 'voice_status', available: true, reason: 'Synthetic ready speech', mode: 'dictation', dictation: 'idle', loop: 'idle', ttsEnabled: false, ttsAvailable: false, ttsPhase: 'idle', error: null, inputForeground: true, retainedSubmissionId: null }
    const snapshot = () => ({ ...appSnapshot(), assistant: { revision: '1', conversations: [], selected_head: null, branch_choices: [], draft: '', interrupted: false } })
    const invoke = vi.fn(async (command: string, args?: unknown) => {
      if (command === 'get_app_snapshot') return holdSnapshot ? new Promise((resolve) => { completeSnapshot = () => { holdSnapshot = false; resolve(snapshot()) } }) : snapshot()
      if (command === 'get_startup_state') return readyStartupState()
      if (command === 'assistant_voice_status') return voice
      if (command === 'consume_new_voice_shortcut') { const value = launch ? token : null; launch = false; return { token: value, error: null, mode: 'ask' } }
      if (command === 'start_assistant_voice') { sessionId = (args as { sessionId: string }).sessionId; return { ...voice, mode: 'ask', dictation: 'listening', loop: 'listening' } }
      if (command === 'submit_prompt') return { kind: 'cancelled' }
      return null
    })
    window.__TAURI_INTERNALS__ = { invoke, createChannel: <T,>(handler: (value: T) => void) => { input = handler as (value: unknown) => void; return {} } }
    container = document.createElement('div'); document.body.append(container); root = createRoot(container)
    await act(async () => { root?.render(<App />) })
    await act(async () => { await vi.advanceTimersByTimeAsync(1) })
    launch = true
    await act(async () => { window.dispatchEvent(new Event('voxgolem-new-voice-chat')); await vi.advanceTimersByTimeAsync(1) })
    holdSnapshot = true
    await act(async () => { window.dispatchEvent(new Event('focus')) })
    await act(async () => {
      input({ sessionId, kind: 'dictation', phase: 'final', draft: 'Synthetic authorized final', utterance: '1', error: null })
      input({ sessionId, kind: 'submit', requestId, text: 'Synthetic authorized final', context: { sessionId: '1', selectedHead: null } })
    })
    const hide = (): void => { vi.spyOn(document, 'visibilityState', 'get').mockReturnValue('hidden'); document.dispatchEvent(new Event('visibilitychange')) }
    const nativePause = (): void => { input({ ...voice, sessionId, mode: 'ask', dictation: 'final', loop: 'paused', inputForeground: false, retainedSubmissionId: disposition === 'locked' ? requestId : disposition === 'other-retained' ? 'voice-synthetic-other' : null }) }
    await act(async () => { if (order === 'hidden-first') { hide(); nativePause() } else { nativePause(); hide() } })
    if (disposition !== 'background') expect(invoke.mock.calls.some(([command]) => command === 'stop_assistant_voice')).toBe(false)
    await act(async () => { completeSnapshot() })
    expect(invoke.mock.calls.filter(([command]) => command === 'submit_prompt')).toHaveLength(disposition === 'locked' ? 1 : 0)
    await act(async () => { input({ sessionId, kind: 'submit', requestId, text: 'Synthetic duplicate', context: { sessionId: '1', selectedHead: null } }) })
    expect(invoke.mock.calls.filter(([command]) => command === 'submit_prompt')).toHaveLength(disposition === 'locked' ? 1 : 0)
  })

  it('blocks Ask when no generation model is available and omits Dictate into draft', async () => {
    const voice = { kind: 'voice_status', available: true, reason: 'Synthetic speech service', mode: 'dictation', dictation: 'idle', loop: 'idle', ttsEnabled: false, ttsAvailable: true, ttsPhase: 'idle', error: null }
    const invoke = vi.fn(async (command: string) => {
      if (command === 'get_app_snapshot') return { ...appSnapshot(), model_options: [{ id: 'custom-sol-high', label: 'Sol High', available: false, unavailable_reason: 'Synthetic provider unavailable' }] }
      if (command === 'assistant_voice_status') return voice
      return null
    })
    window.__TAURI_INTERNALS__ = { invoke, createChannel: <T,>(send: (value: T) => void) => ({ send }) }
    container = document.createElement('div'); document.body.append(container); root = createRoot(container)
    await act(async () => { root?.render(<App />) })
    const ask = container.querySelector<HTMLButtonElement>('[aria-label="Ask"]')!
    expect(ask.disabled).toBe(false)
    await act(async () => { ask.click() })
    expect(invoke.mock.calls.some(([command]) => command === 'start_assistant_voice')).toBe(false)
    expect(container.querySelector('details.shell__overflow')).toBeNull()
    expect(container.querySelector('[aria-label="Dictate into draft"]')).toBeNull()
    expect(invoke.mock.calls.some(([command]) => command === 'submit_prompt')).toBe(false)
  })

  it('still admits a correlated native loop final exactly once while manual Send is blocked by active voice', async () => {
    vi.useFakeTimers()
    let input: (value: unknown) => void = () => undefined
    let sessionId = ''
    let finish: (value: unknown) => void = () => undefined
    let launch = false
    const voice = { kind: 'voice_status', available: true, reason: 'Synthetic speech service', mode: 'loop', dictation: 'idle', loop: 'idle', ttsEnabled: false, ttsAvailable: true, ttsPhase: 'idle', error: null }
    const invoke = vi.fn(async (command: string, args?: unknown) => {
      if (command === 'get_app_snapshot') return { ...appSnapshot(), assistant: { revision: '1', conversations: [], selected_head: null, branch_choices: [], draft: '', interrupted: false } }
      if (command === 'get_startup_state') return readyStartupState()
      if (command === 'assistant_voice_status') return voice
      if (command === 'consume_new_voice_shortcut') { const token = launch ? '33333333-3333-4333-8333-333333333333' : null; launch = false; return { token, error: null, mode: 'talk' } }
      if (command === 'start_assistant_voice') {
        const request = args as { sessionId: string; loopMode: boolean; updates: { send: (value: unknown) => void } }
        expect(request.loopMode).toBe(true)
        sessionId = request.sessionId; input = request.updates.send
        return { ...voice, dictation: 'listening', loop: 'listening' }
      }
      if (command === 'submit_prompt') return new Promise((resolve) => { finish = resolve })
      return null
    })
    window.__TAURI_INTERNALS__ = { invoke, createChannel: <T,>(send: (value: T) => void) => ({ send }) }
    container = document.createElement('div'); document.body.append(container); root = createRoot(container)
    await act(async () => { root?.render(<App />); await vi.advanceTimersByTimeAsync(0) })
    launch = true
    await act(async () => { window.dispatchEvent(new Event('voxgolem-new-voice-chat')); await vi.advanceTimersByTimeAsync(0) })
    expect(invoke).toHaveBeenCalledWith('start_assistant_voice', expect.objectContaining({ loopMode: true }))
    expect(invoke.mock.calls.some(([command]) => command === 'set_search_mode' || command === 'get_search_mode')).toBe(false)
    expect(invoke.mock.calls.find(([command]) => command === 'start_assistant_voice')?.[1]).not.toHaveProperty('searchMode')
    await act(async () => { input({ sessionId, kind: 'dictation', phase: 'final', draft: 'Synthetic authoritative loop final' }); input({ ...voice, sessionId, dictation: 'final', loop: 'generating' }) })
    expect(container.querySelector<HTMLButtonElement>('button[type="submit"]')!.disabled).toBe(true)
    await act(async () => { input({ sessionId, kind: 'submit', requestId: 'synthetic-native-loop-request', text: 'Synthetic authoritative loop final' }); input({ sessionId, kind: 'submit', requestId: 'synthetic-native-loop-request', text: 'Synthetic duplicate' }) })
    expect(invoke.mock.calls.filter(([command]) => command === 'submit_prompt')).toHaveLength(1)
    expect(invoke).toHaveBeenCalledWith('submit_prompt', expect.objectContaining({ requestId: 'synthetic-native-loop-request', prompt: 'Synthetic authoritative loop final' }))
    await act(async () => { finish({ kind: 'cancelled' }) })
  })
  it('blocks every manual submission of a live partial and allows Enter only after native dictation retires', async () => {
    let input: (value: unknown) => void = () => undefined
    let sessionId = ''
    const voice = { kind: 'voice_status', available: true, reason: 'Synthetic speech service', mode: 'dictation', dictation: 'idle', loop: 'idle', ttsEnabled: false, ttsAvailable: true, ttsPhase: 'idle', error: null }
    const submit = vi.fn(async () => ({ kind: 'cancelled' }))
    window.__TAURI_INTERNALS__ = {
      createChannel: <T,>(handler: (value: T) => void) => { input = handler as (value: unknown) => void; return {} },
      invoke: async (command, args) => {
        if (command === 'get_app_snapshot') return appSnapshot()
        if (command === 'get_startup_state') return readyStartupState()
        if (command === 'assistant_voice_status') return voice
        if (command === 'start_assistant_voice') { sessionId = (args as { sessionId: string }).sessionId; return { ...voice, dictation: 'listening' } }
        if (command === 'submit_prompt') return submit()
        return null
      },
    }
    container = document.createElement('div'); document.body.append(container); root = createRoot(container)
    await act(async () => { root?.render(<App />) })
    await act(async () => { container!.querySelector<HTMLButtonElement>('[aria-label="Ask"]')!.click() })
    await act(async () => { input({ sessionId, kind: 'dictation', phase: 'partial', draft: 'Synthetic unfinished words' }) })
    const composer = container.querySelector<HTMLTextAreaElement>('#promptComposer')!
    expect(composer.value).toBe('Synthetic unfinished words')
    expect(container.querySelector<HTMLButtonElement>('button[type="submit"]')!.disabled).toBe(true)
    await act(async () => { composer.dispatchEvent(new KeyboardEvent('keydown', { key: 'Enter', bubbles: true })) })
    expect(submit).not.toHaveBeenCalled()
    await act(async () => { container!.querySelector('form')!.dispatchEvent(new Event('submit', { bubbles: true, cancelable: true })); container!.querySelector<HTMLButtonElement>('button[type="submit"]')!.click() })
    expect(submit).not.toHaveBeenCalled()
    expect(composer.value).toBe('Synthetic unfinished words')
    await act(async () => { input({ ...voice, sessionId, dictation: 'error', diagnosticError: 'recognition_error_7' }) })
    expect(container.querySelector<HTMLButtonElement>('button[type="submit"]')!.disabled).toBe(false)
    await act(async () => { composer.dispatchEvent(new KeyboardEvent('keydown', { key: 'Enter', bubbles: true })) })
    expect(submit).toHaveBeenCalledTimes(1)
  })

  it.each(['close', 'back'] as const)('opens common Settings over Voice notes and restores that screen, focus and scrolling on %s', async (action) => {
    vi.useFakeTimers()
    const originalX = document.body.style.overflowX
    const originalY = document.body.style.overflowY
    const previousState = { syntheticPreviousScreen: 'voice-notes' }
    window.history.replaceState(previousState, '')
    window.__TAURI_INTERNALS__ = { invoke: async (command) => {
      if (command === 'get_app_snapshot') return appSnapshot()
      if (command === 'get_startup_state') return readyStartupState()
      if (command === 'plugin:capture|snapshot') return { available: true, setupRequired: false, notesFolderUri: null, captures: [], error: null }
      return null
    } }
    container = document.createElement('div'); document.body.append(container); root = createRoot(container)
    try {
      document.body.style.overflowX = 'scroll'; document.body.style.overflowY = 'auto'
      await act(async () => { root?.render(<App />) })
      const actions = await openChats()
      expect(container.querySelector('.ui-action-menu')).toBeNull()
      expect(actions.getAttribute('aria-label')).toBe('Navigation')
      expect(actions.querySelector('h2, [aria-label="Close navigation"]')).toBeNull()
      expect(actions.querySelector('.navigation-drawer__content > [aria-label="Settings"] svg')).not.toBeNull()
      const notesButton = actions.querySelector<HTMLButtonElement>('[aria-label="Voice notes"]')!
      await act(async () => { notesButton.click() })
      expect(actions.open).toBe(false)
      expect(document.activeElement?.getAttribute('aria-label')).toBe('Open navigation')
      const notes = container.querySelector('.capture-history')!
      const menu = await openChats()
      const opener = menu.querySelector<HTMLButtonElement>('[aria-label="Settings"]')!
      await act(async () => { opener.focus(); opener.click() })
      expect(container.querySelector('[role="dialog"]')).not.toBeNull()
      expect(menu.open).toBe(false)
      expect(container.querySelector('header')?.hasAttribute('inert')).toBe(true)
      expect(document.activeElement?.getAttribute('aria-label')).toBe('Close settings')
      expect(document.body.style.overflowX).toBe('hidden')
      expect(window.history.state).toMatchObject(previousState)
      await act(async () => { if (action === 'close') container!.querySelector<HTMLButtonElement>('[aria-label="Close settings"]')!.click(); else window.history.back(); await vi.advanceTimersByTimeAsync(0) })
      expect(container.querySelector('[role="dialog"]')).toBeNull()
      expect(container.querySelector('.capture-history')).toBe(notes)
      expect(container.querySelector('form.composer')).toBeNull()
      expect(document.activeElement).toBe(opener)
      expect(container.querySelector('header')?.hasAttribute('inert')).toBe(false)
      expect(menu.open).toBe(true)
      await act(async () => { menu.click() })
      expect(menu.open).toBe(false)
      expect(window.history.state).toEqual(previousState)
      expect(document.body.style.overflowX).toBe('scroll')
      expect(document.body.style.overflowY).toBe('auto')
    } finally { document.body.style.overflowX = originalX; document.body.style.overflowY = originalY; window.history.replaceState(null, '') }
  })
  it('keeps phone controls icon-only, native and accessible with Send beside the prompt and compact canonical answers', async () => {
    window.history.replaceState(null, '')
    const voice = { kind: 'voice_status', available: true, reason: 'Synthetic speech service', mode: 'dictation', dictation: 'idle', loop: 'idle', ttsEnabled: true, ttsAvailable: true, ttsPhase: 'idle', error: null }
    window.__TAURI_INTERNALS__ = { invoke: async (command) => {
      if (command === 'get_app_snapshot') return appSnapshot([canonicalTurn('2', '3', 'Synthetic prompt', 'Synthetic saved answer', 'synthetic-request')])
      if (command === 'get_startup_state') return readyStartupState()
      if (command === 'assistant_voice_status') return voice
      return null
    } }
    container = document.createElement('div'); document.body.append(container); root = createRoot(container)
    await act(async () => { root?.render(<App />) })
    const logo = container.querySelector('img.shell__logo')!
    expect(logo.getAttribute('width')).toBe('40')
    expect(logo.getAttribute('height')).toBe('40')
    expect(container.querySelector('[data-runtime-phase]')).toBeNull()
    expect(container.querySelector('.shell')?.getAttribute('data-platform')).toBe('android')
    for (const name of ['Ask', 'Speak replies']) {
      const button = container.querySelector<HTMLButtonElement>(`button[aria-label="${name}"]`)!
      expect(button.querySelector('svg[aria-hidden="true"]')).toBeTruthy()
      expect(button.textContent).toBe('')
      expect(button.getAttribute('title')).toContain(name)
      const descriptionId = button.getAttribute('aria-describedby')!
      expect(descriptionId).toBeTruthy()
      expect(document.getElementById(descriptionId)?.classList.contains('sr-only')).toBe(true)
      expect(document.getElementById(descriptionId)?.textContent).toBeTruthy()
      expect(button.classList.contains('shell__icon-control')).toBe(true)
      if (name === 'Speak replies') expect(button.getAttribute('aria-pressed')).toBe('true')
    }
    const picker = container.querySelector<HTMLSelectElement>('#composerInstantSelect')!
    expect(picker.value).toBe('custom-sol-high')
    expect(picker.getAttribute('aria-label')).toBe('Instant model')
    expect(picker.closest('.composer__utility-row')).toBeTruthy()
    expect(picker.closest('.native-icon-select')?.querySelector('svg')).toBeTruthy()
    const send = container.querySelector('button[aria-label="Send"]')!
    expect(send.closest('.composer__utility-row')).toBeTruthy()
    expect(container.querySelector('[aria-label="Search mode"]')).toBeNull()
    const toolbar = container.querySelector('.shell__header-actions')!
    expect(toolbar.querySelector('details.shell__overflow')).toBeNull()
    expect(container.querySelector('.composer [aria-label="Ask"]')).not.toBeNull()
    expect(container.querySelector('[aria-label="Talk"]')).toBeNull()
    expect(container.querySelector('[aria-label="Dictate into draft"]')).toBeNull()
    expect(toolbar.querySelector('[aria-label="Speak replies"]')).not.toBeNull()
    expect(container.querySelector('.composer__utility-actions [aria-label="New Chat"]')).not.toBeNull()
    expect(toolbar.querySelector('[aria-label="Voice notes"]')).not.toBeNull()
    expect(toolbar.querySelector('[aria-label="Settings"]')).not.toBeNull()
    expect(picker.closest('.shell__header-actions')).toBeNull()
    expect(container.querySelector('.composer__search')).toBeNull()
    expect(container.querySelector('.composer [aria-label="Android voice controls"]')).not.toBeNull()
    expect(toolbar.querySelector('[aria-label="Switch to light mode"]')).toBeNull()
    expect(toolbar.querySelector('[aria-label="Settings"] svg')).not.toBeNull()
    await act(async () => { toolbar.querySelector<HTMLButtonElement>('[aria-label="Settings"]')!.click() })
    expect(Array.from(container.querySelectorAll<HTMLInputElement>('[role="dialog"] input[name="uiTheme"]')).map((option) => option.value)).toEqual(['dark', 'light'])
    await navigateSettings(container, 'web')
    expect(container.querySelector<HTMLInputElement>('[role="dialog"] [aria-label="Allow web access"]')?.checked).toBe(true)
    await backToSettings(container)
    await act(async () => { container!.querySelector<HTMLButtonElement>('[aria-label="Close settings"]')!.click() })
    expect(container.querySelectorAll('[aria-label="Search mode"]')).toHaveLength(0)
    expect(container.querySelectorAll('button[type="submit"]')).toHaveLength(1)
    expect(container.querySelector('.answer-stage__answer')?.textContent).toBe('Synthetic saved answer')
    expect(container.querySelector('.answer-stage h2')).toBeNull()
    expect(container.querySelector('.answer-stage [data-status="completed"]')).toBeNull()
  })

  it.each(['desktop', 'android'])('centers Jump to latest over the %s composer', (platform) => {
    container = document.createElement('div')
    container.className = 'shell'
    container.dataset['platform'] = platform
    container.innerHTML = '<div class="conversation-region"><button class="conversation__jump">Jump to latest</button></div>'
    document.body.append(container)
    const style = installAppStyles()
    try {
      const jump = getComputedStyle(container.querySelector('button')!)
      expect(jump.left).toBe('50%')
      expect(jump.translate).toBe('-50% 0')
      if (platform === 'android') expect(jump.minHeight).toBe('var(--control-target)')
    } finally { style.remove() }
  })

  it('keeps a 48px primary action in the shared two-row composer and grows long drafts without truncation', async () => {
    window.__TAURI_INTERNALS__ = { invoke: async (command) => {
      if (command === 'get_app_snapshot') return appSnapshot()
      if (command === 'get_startup_state') return readyStartupState()
      return null
    } }
    container = document.createElement('div'); document.body.append(container); root = createRoot(container)
    await act(async () => { root?.render(<App />) })
    const rules = appStyleRules()
    expect(rules.find(rule => rule.selectorText === '.shell')!.style.getPropertyValue('--control-target')).toBe('48px')
    const styleFor = (suffix: string, element: Element): CSSStyleDeclaration => {
      const rule = rules.find((rule) => rule.selectorText === `.shell[data-platform='android'] ${suffix}`)!
      expect(element.matches(rule.selectorText)).toBe(true)
      return rule.style
    }
    const input = container.querySelector<HTMLTextAreaElement>('#promptComposer')!
    const send = container.querySelector('[aria-label="Send"]')!
    const row = input.closest('.composer__prompt-row')!
    const utilityRow = send.closest('.composer__utility-row')!
    expect(row.querySelector('textarea')).toBe(input)
    expect(styleFor('.composer__utility-actions > .composer__button', send).width).toBe('var(--control-target)')
    expect(styleFor('.composer__utility-actions > .composer__button', send).height).toBe('var(--control-target)')
    expect(container.querySelector('.composer__utility-row [aria-label="Instant model"]')).not.toBeNull()
    expect(container.querySelector('.composer__utility-row [aria-label="Ask"]')).not.toBeNull()
    expect(container.querySelector('.composer__utility-actions [aria-label="New Chat"]')).not.toBeNull()
    expect(input.getAttribute('rows')).toBe('1')
    expect(container.querySelector('[aria-label="Search mode"]')).toBeNull()
    expect(styleFor('.shell__header', container.querySelector('.shell__header')!).getPropertyValue('flex-direction')).toBe('row-reverse')
    expect(container.querySelector('.shell__header-actions > button')?.getAttribute('aria-label')).toBe('Open navigation')
    expect(container.querySelectorAll('[aria-label="New Chat"]')).toHaveLength(1)
    const ask = container.querySelector('[aria-label="Ask"]')!
    expect(ask.closest('.composer__utility-row')).not.toBeNull()

    vi.spyOn(window, 'getComputedStyle').mockReturnValue({ lineHeight: '22px', paddingTop: '10px', paddingBottom: '10px', borderTopWidth: '1px', borderBottomWidth: '1px' } as CSSStyleDeclaration)
    Object.defineProperty(input, 'scrollHeight', { configurable: true, value: 104 })
    await act(async () => { window.dispatchEvent(new Event('resize')) })
    expect(input.style.height).toBe('106px')
    expect(input.style.overflowY).toBe('hidden')
    const draft = 'Synthetic long draft\nSynthetic additional line'
    await act(async () => {
      Object.getOwnPropertyDescriptor(HTMLTextAreaElement.prototype, 'value')?.set?.call(input, draft)
      input.dispatchEvent(new Event('input', { bubbles: true }))
    })
    expect(input.value).toBe(draft)
    Object.defineProperty(input, 'scrollHeight', { configurable: true, value: 1000 })
    await act(async () => { window.dispatchEvent(new Event('resize')) })
    expect(input.style.height).toBe('154px')
    expect(input.style.overflowY).toBe('auto')
    Object.defineProperty(input, 'scrollHeight', { configurable: true, value: 42 })
    await act(async () => { window.dispatchEvent(new Event('resize')) })
    expect(input.style.height).toBe('44px')
    expect(input.style.overflowY).toBe('hidden')
    expect(send.closest('.composer__utility-row')).toBe(utilityRow)
  })

  it.each(['completed', 'cancelled', 'error'] as const)('rotates the phone emblem from pending through stream and stage completion until %s retirement', async (outcome) => {
    vi.useFakeTimers()
    let updates: (value: unknown) => void = () => undefined
    let finish: (value: unknown) => void = () => undefined
    let fail: (value: unknown) => void = () => undefined
    let requestId = ''
    let turn: Record<string, unknown> | null = null
    window.__TAURI_INTERNALS__ = {
      createChannel: <T,>(handler: (value: T) => void) => ({ send: handler }),
      invoke: async (command, args) => {
        if (command === 'get_app_snapshot') return appSnapshot(turn === null ? [] : [turn])
        if (command === 'get_startup_state') return readyStartupState()
        if (command === 'submit_prompt') {
          updates = (args as { updates: { send: (value: unknown) => void } }).updates.send
          requestId = (args as { requestId: string }).requestId
          return new Promise((resolve, reject) => { finish = resolve; fail = reject })
        }
        return null
      },
    }
    container = document.createElement('div'); document.body.append(container); root = createRoot(container)
    await act(async () => { root?.render(<App />) })
    const logo = container.querySelector('.shell__logo')!
    expect(logo.getAttribute('data-busy')).toBe('false')
    await act(async () => {
      const composer = container!.querySelector('textarea')!
      Object.getOwnPropertyDescriptor(HTMLTextAreaElement.prototype, 'value')?.set?.call(composer, 'Synthetic pending question')
      composer.dispatchEvent(new Event('input', { bubbles: true }))
    })
    await act(async () => { container!.querySelector<HTMLButtonElement>('button[type="submit"]')!.click() })
    expect(logo.getAttribute('data-busy')).toBe('true')
    const stop = container.querySelector('[aria-label="Stop"]')
    expect(stop).not.toBeNull()
    expect(stop?.closest('details')).toBeNull()
    await act(async () => { updates({ kind: 'delta', text: 'Synthetic streamed answer' }); updates({ kind: 'stage', stage: 'instant', status: 'completed', detail: null }); await vi.advanceTimersByTimeAsync(20) })
    expect(container.querySelector('.answer-stage__answer')?.textContent).toBe('Synthetic streamed answer')
    expect(logo.getAttribute('data-busy')).toBe('true')
    await act(async () => {
      if (outcome === 'error') fail({ code: 'internal', message: 'Synthetic generation failed' })
      else if (outcome === 'completed') { turn = canonicalTurn('2', '3', 'Synthetic pending question', 'Synthetic saved answer', requestId); finish({ kind: 'completed', save_disposition: 'saved', turn }) }
      else finish({ kind: 'cancelled' })
    })
    expect(logo.getAttribute('data-busy')).toBe('false')
  })
  it.each(['completed', 'refused', 'poisoned', 'missing', 'composer', 'executing'] as const)('settles %s terminal evidence without trusting malformed optional metadata', async (mode) => {
    let snapshots = 0
    let turn: Record<string, unknown> | undefined = undefined
    const snapshot = () => ({ ...appSnapshot(turn === undefined ? [] : [turn]), assistant: {
      revision: turn === undefined ? '1' : '2', conversations: [{ id: '1', title: 'Synthetic chat' }],
      selected_head: turn === undefined ? null : '3', branch_choices: [], draft: '', interrupted: false, error: null,
    } })
    window.__TAURI_INTERNALS__ = {
      createChannel: <T,>(handler: (value: T) => void) => ({ send: handler }),
      invoke: async (command, args) => {
        if (command === 'get_app_snapshot') { snapshots += 1; return snapshot() }
        if (command === 'get_startup_state') return readyStartupState()
        if (command === 'submit_prompt') {
          turn = canonicalTurn('2', '3', 'Synthetic inline question', 'Synthetic inline answer', (args as { requestId: string }).requestId)
          if (mode === 'refused') turn['answer'] = { id: '3', role: 'assistant', content: { kind: 'refusal', text: 'Synthetic inline answer' } }
          if (mode === 'composer') {
            const composer = container!.querySelector('textarea')!
            Object.getOwnPropertyDescriptor(HTMLTextAreaElement.prototype, 'value')?.set?.call(composer, 'Synthetic newer draft')
            composer.dispatchEvent(new Event('input', { bubbles: true }))
          }
          return { kind: mode === 'refused' ? 'refused' : 'completed', save_disposition: 'saved', turn,
            ...(mode === 'missing' ? {} : { app_snapshot: mode === 'poisoned' ? { transcript: 'invalid' } : mode === 'executing' ? { ...snapshot(), runtime_phase: 'executing' } : snapshot() }) }
        }
        return null
      },
    }
    container = document.createElement('div'); document.body.append(container); root = createRoot(container)
    await act(async () => { root?.render(<App />) })
    const before = snapshots
    await act(async () => {
      const composer = container!.querySelector('textarea')!
      Object.getOwnPropertyDescriptor(HTMLTextAreaElement.prototype, 'value')?.set?.call(composer, 'Synthetic inline question')
      composer.dispatchEvent(new Event('input', { bubbles: true }))
    })
    await act(async () => { container!.querySelector<HTMLButtonElement>('button[type="submit"]')!.click() })
    expect(container.textContent).toContain('Synthetic inline answer')
    expect(container.querySelector('.shell__logo')?.getAttribute('data-busy')).toBe('false')
    expect(snapshots - before).toBe(mode === 'completed' || mode === 'refused' ? 0 : 1)
  })

  it.each(['preferences', 'controlsRevision', 'contextRevision', 'runtimeRevision', 'lost-result', 'cancelled', 'bounded-retry', 'reset-invalidated'] as const)('recovers deferred inline evidence after %s through fresh canonical snapshots', async (race) => {
    vi.stubEnv('VITE_VOXGOLEM_TIMING', '1')
    const timingLog = vi.spyOn(console, 'info').mockImplementation(() => undefined)
    const operations = vi.spyOn(SessionAuthority.prototype, 'operationRef')
    let snapshots = 0
    let postResultSnapshots = 0
    let cancellationRequests = 0
    let resultReleased = false
    let requestId = ''
    let finish: (value: unknown) => void = () => undefined
    let fail: (value: unknown) => void = () => undefined
    const committed: { turn?: Record<string, unknown> } = {}
    const snapshot = () => ({ ...appSnapshot(committed.turn === undefined ? [] : [committed.turn]), assistant: {
      revision: committed.turn === undefined ? '1' : '2', conversations: [{ id: '1', title: 'Synthetic recovery chat' }],
      selected_head: committed.turn === undefined ? null : '3', branch_choices: [], draft: '', interrupted: false, error: null,
    } })
    window.__TAURI_INTERNALS__ = {
      createChannel: <T,>(handler: (value: T) => void) => ({ send: handler }),
      invoke: async (command, args) => {
        if (command === 'get_app_snapshot') {
          snapshots += 1
          if (resultReleased) postResultSnapshots += 1
          if (race === 'bounded-retry' && resultReleased && postResultSnapshots < 3) {
            throw new Error('Synthetic projection not yet available')
          }
          return snapshot()
        }
        if (command === 'get_startup_state') return readyStartupState()
        if (command === 'cancel_prompt') { cancellationRequests += 1; return null }
        if (command === 'submit_prompt') {
          requestId = (args as { requestId: string }).requestId
          return new Promise((resolve, reject) => { finish = resolve; fail = reject })
        }
        return null
      },
    }
    container = document.createElement('div'); document.body.append(container); root = createRoot(container)
    await act(async () => { root?.render(<App />) })
    await act(async () => {
      const composer = container!.querySelector('textarea')!
      Object.getOwnPropertyDescriptor(HTMLTextAreaElement.prototype, 'value')?.set?.call(composer, 'Synthetic recovery question')
      composer.dispatchEvent(new Event('input', { bubbles: true }))
    })
    await act(async () => { container!.querySelector<HTMLButtonElement>('button[type="submit"]')!.click() })
    expect(requestId).not.toBe('')
    const before = snapshots
    if (race === 'cancelled') {
      await act(async () => { container!.querySelector<HTMLButtonElement>('[aria-label="Stop"]')!.click() })
      expect(cancellationRequests).toBe(1)
    }
    const turn = canonicalTurn('2', '3', 'Synthetic recovery question', 'Synthetic durable answer', requestId)
    committed.turn = turn
    const captured = snapshot()
    // Simulate concurrent owners publishing invalidation while submit_prompt is pending.
    // The production authority, adapter, parser and reconciliation loop remain real.
    if (race === 'preferences') {
      setCachedAndroidPreferences({ ...getCachedAndroidPreferences()!, uiTheme: 'light' })
    } else if (race === 'controlsRevision' || race === 'contextRevision' || race === 'runtimeRevision') {
      const authority = operations.mock.contexts[0] as unknown as SessionAuthority
      if (race === 'contextRevision') authority.selection.contextRevision.current += 1
      else authority.operationRef(race, () => 0).current += 1
    } else if (race === 'reset-invalidated') {
      const authority = operations.mock.contexts[0] as unknown as SessionAuthority
      authority.fieldRef('resetPending').current = true
    }
    if (race === 'bounded-retry') vi.useFakeTimers()
    await act(async () => {
      resultReleased = true
      if (race === 'lost-result') fail(new Error('Synthetic result transport lost after commit'))
      else if (race === 'cancelled') finish({ kind: 'cancelled', app_snapshot: captured })
      else finish({ kind: 'completed', save_disposition: 'saved', turn, ...(race === 'bounded-retry' ? {} : { app_snapshot: captured }) })
      if (race === 'bounded-retry') await vi.advanceTimersByTimeAsync(1000)
    })
    const rpcMarkers = timingLog.mock.calls.filter(([label, value]) => label === '[frontend-timing]' && typeof value === 'string' && JSON.parse(value)['stage'] === 'TERMINAL_SNAPSHOT_RPC_REQUESTED')
    if (race === 'reset-invalidated') {
      expect(snapshots - before).toBe(0)
      expect(rpcMarkers).toHaveLength(0)
      return
    }
    expect(snapshots - before).toBe(race === 'bounded-retry' ? 3 : 1)
    expect(rpcMarkers).toHaveLength(1)
    expect(container.textContent).toContain('Synthetic durable answer')
    expect(container.querySelector('.shell__logo')?.getAttribute('data-busy')).toBe('false')
  })

  it('keeps full synced conversation titles in the accessible Chats navigation', async () => {
    const id = '11111111-1111-4111-8111-111111111111:1'
    const title = `Synthetic offline conversation ${'long native dropdown title '.repeat(8)}`
    window.__TAURI_INTERNALS__ = { invoke: async (command) => {
      if (command === 'get_app_snapshot') return { ...appSnapshot(), session_id: id, assistant: {
        revision: '1', conversations: [{ id, title }], selected_head: null, branch_choices: [], draft: '', interrupted: false,
      } }
      if (command === 'get_startup_state') return readyStartupState()
      return null
    } }
    container = document.createElement('div'); document.body.append(container); root = createRoot(container)
    await act(async () => { root?.render(<App />) })
    const sheet = await openChats()
    const current = sheet.querySelector('[aria-current="true"]')
    expect(current?.textContent).toBe(title)
    expect(document.activeElement).toBe(current)
    expect(sheet.querySelector('select')).toBeNull()
    const trigger = container.querySelector('header button[aria-controls="conversation-navigation"]')!
    expect(trigger.getAttribute('aria-expanded')).toBe('true')
    expect(trigger.querySelector('svg')).not.toBeNull()
    const composer = appStyleRules().find((rule) => rule.selectorText === '.composer')
    expect(composer?.style.getPropertyValue('min-width')).toBe('0')
    for (const name of ['Voice notes', 'New Chat']) {
      const button = container.querySelector<HTMLButtonElement>(`button[aria-label="${name}"]`)!
      expect(button.querySelector('svg')).not.toBeNull()
      expect(button.getAttribute('aria-label')).toBe(name)
    }
    chatHistory.deferBack = true
    await act(async () => { sheet.dispatchEvent(new Event('cancel', { cancelable: true })) })
    expect(document.activeElement).toBe(trigger)
    expect(trigger.getAttribute('aria-expanded')).toBe('false')
    await act(async () => { (trigger as HTMLButtonElement).click() })
    expect(chatHistory.index).toBe(1)
    await act(async () => { chatHistory.settleBack() })
    chatHistory.deferBack = false
    const escapeSheet = container.querySelector<HTMLDialogElement>('dialog[open]')!
    expect(chatHistory.index).toBe(1)
    const onWindowKey = vi.fn()
    window.addEventListener('keydown', onWindowKey)
    try {
      await act(async () => { escapeSheet.dispatchEvent(new KeyboardEvent('keydown', { key: 'Escape', bubbles: true })) })
      expect(escapeSheet.open).toBe(false)
      expect(onWindowKey).not.toHaveBeenCalled()
    } finally { window.removeEventListener('keydown', onWindowKey) }
    const reopened = await openChats()
    await act(async () => { window.history.back() })
    expect(reopened.open).toBe(false)
    expect(document.activeElement).toBe(trigger)
    expect(window.history.state).toBeNull()
  })

  it('shows phone speech routes only in Settings without losing the live Channel or adding a poller', async () => {
    vi.useFakeTimers()
    window.history.replaceState(null, '')
    const voice = { kind: 'voice_status', available: true, reason: 'Synthetic configured recognizer', mode: 'dictation', dictation: 'idle', loop: 'idle', ttsEnabled: false, ttsAvailable: true, ttsPhase: 'idle', error: null,
      recognitionRoute: 'Synthetic STT · requested en-AU · reported en-GB · local preferred · provider-controlled', ttsRoute: 'Synthetic TTS · selected en-GB · installed local voice' }
    let sessionId = ''
    let channel: (value: unknown) => void = () => undefined
    const invoke = vi.fn(async (command: string, args?: unknown) => {
      if (command === 'get_app_snapshot') return appSnapshot()
      if (command === 'get_startup_state') return readyStartupState()
      if (command === 'assistant_voice_status') return voice
      if (command === 'start_assistant_voice') { sessionId = (args as { sessionId: string }).sessionId; return { ...voice, dictation: 'listening' } }
      return null
    })
    window.__TAURI_INTERNALS__ = { invoke, createChannel: <T,>(handler: (value: T) => void) => { channel = handler as (value: unknown) => void; return {} } }
    container = document.createElement('div'); document.body.append(container); root = createRoot(container)
    await act(async () => { root?.render(<App />); await vi.advanceTimersByTimeAsync(0) })
    expect(container.textContent).not.toContain(voice.reason)
    expect(container.textContent).not.toContain(voice.recognitionRoute)
    expect(container.textContent).not.toContain(voice.ttsRoute)
    await act(async () => { container!.querySelector<HTMLButtonElement>('[aria-label="Ask"]')!.click() })
    const polls = invoke.mock.calls.filter(([command]) => command === 'assistant_voice_status').length
    await act(async () => { container!.querySelector<HTMLButtonElement>('[aria-label="Settings"]')!.click() })
    await navigateSettings(container, 'voice')
    const dialog = container.querySelector('[role="dialog"]')!
    expect(dialog.textContent).toContain(voice.reason)
    expect(dialog.textContent).toContain(voice.recognitionRoute)
    expect(dialog.textContent).toContain(voice.ttsRoute)
    expect(invoke.mock.calls.some(([command]) => command === 'stop_assistant_voice')).toBe(false)
    expect(invoke.mock.calls.filter(([command]) => command === 'assistant_voice_status')).toHaveLength(polls)
    await act(async () => { channel({ sessionId, kind: 'dictation', phase: 'partial', draft: 'Synthetic live words in Settings' }); await vi.advanceTimersByTimeAsync(1000) })
    expect(container.querySelector<HTMLTextAreaElement>('#promptComposer')?.value).toBe('Synthetic live words in Settings')
    expect(invoke.mock.calls.filter(([command]) => command === 'assistant_voice_status')).toHaveLength(polls + 1)
    await backToSettings(container)
    await act(async () => { container!.querySelector<HTMLButtonElement>('[aria-label="Close settings"]')!.click() })
    expect(container.querySelector('[role="dialog"]')).toBeNull()
    expect(container.textContent).not.toContain(voice.recognitionRoute)
    expect(invoke.mock.calls.some(([command]) => command === 'stop_assistant_voice')).toBe(false)
    window.history.replaceState(null, '')
  })

  it.each(['natural', 'cancelled', 'background', 'typing', 'different-context', 'different-head'] as const)('handles an authorized shortcut final across deferred canonical freshness: %s', async (settlement) => {
    vi.useFakeTimers()
    const id = (sequence: number): string => `88888888-8888-4888-8888-888888888888:${sequence}`
    const token = '99999999-9999-4999-8999-999999999999'
    let selected = id(1)
    let selectedHead: string | null = null
    let launch = false
    let sessionId = ''
    let holdSnapshot = false
    let settleSnapshot: () => void = () => undefined
    let input: (value: unknown) => void = () => undefined
    const drafts = new Map([[id(1), 'Synthetic old draft'], [id(2), '']])
    const snapshot = () => ({ ...appSnapshot(), session_id: selected, transcript: [], assistant: { revision: '2', conversations: [{ id: id(1), title: 'Synthetic old chat' }, { id: id(2), title: 'Synthetic fresh chat' }], selected_head: selectedHead, branch_choices: [], draft: drafts.get(selected), interrupted: false } })
    const voice = { kind: 'voice_status', available: true, reason: 'Synthetic on-device speech', mode: 'dictation', dictation: 'idle', loop: 'idle', ttsEnabled: false, ttsAvailable: false, ttsPhase: 'idle', error: null }
    const invoke = vi.fn(async (command: string, args?: unknown) => {
      if (command === 'get_app_snapshot') {
        if (holdSnapshot) return new Promise((resolve) => { settleSnapshot = () => { holdSnapshot = false; resolve(snapshot()) } })
        return snapshot()
      }
      if (command === 'get_startup_state') return readyStartupState()
      if (command === 'assistant_voice_status') return voice
      if (command === 'consume_new_voice_shortcut') { const value = launch ? token : null; launch = false; return { token: value, error: null } }
      if (command === 'start_assistant_voice') { sessionId = (args as { sessionId: string }).sessionId; return { ...voice, mode: 'ask', dictation: 'listening', loop: 'listening' } }
      if (command === 'reset_session') { selected = id(2); return snapshot() }
      if (command === 'save_assistant_draft') { drafts.set(selected, (args as { text: string }).text); return null }
      if (command === 'submit_prompt') { expect(selected).toBe(id(1)); return { kind: 'cancelled' } }
      return null
    })
    window.__TAURI_INTERNALS__ = { invoke, createChannel: <T,>(handler: (value: T) => void) => { input = handler as (value: unknown) => void; return {} } }
    container = document.createElement('div'); document.body.append(container); root = createRoot(container)
    await act(async () => { root?.render(<App />); await vi.advanceTimersByTimeAsync(0) })
    launch = true
    await act(async () => { window.dispatchEvent(new Event('voxgolem-new-voice-chat')); await vi.advanceTimersByTimeAsync(0) })
    expect(invoke).toHaveBeenCalledWith('start_assistant_voice', expect.objectContaining({ draft: 'Synthetic old draft', completionPolicy: 'single_turn', launchToken: token }))
    await act(async () => { input({ sessionId, kind: 'dictation', phase: 'partial', draft: 'Synthetic recognized words', utterance: '1', error: null }) })
    expect(invoke.mock.calls.some(([command]) => command === 'reset_session' || command === 'prepare_new_voice_shortcut')).toBe(false)
    expect(invoke.mock.calls.some(([command]) => command === 'submit_prompt')).toBe(false)
    holdSnapshot = true
    await act(async () => {
      input({ sessionId, kind: 'dictation', phase: 'final', draft: 'Synthetic authoritative final', utterance: '1', error: null })
      input({ sessionId, kind: 'submit', requestId: 'synthetic-authorized-final', text: 'Synthetic authoritative final', context: { sessionId: id(1), selectedHead: null } })
      input({ ...voice, sessionId, mode: 'ask', dictation: 'final', loop: 'generating' })
    })
    expect(invoke.mock.calls.some(([command]) => command === 'submit_prompt')).toBe(false)
    expect(container.querySelector<HTMLButtonElement>('button[type="submit"]')?.disabled).toBe(true)
    await act(async () => {
      if (settlement === 'cancelled') container!.querySelector<HTMLButtonElement>('[aria-label="New Chat"]')!.click()
      if (settlement === 'background') { vi.spyOn(document, 'visibilityState', 'get').mockReturnValue('hidden'); document.dispatchEvent(new Event('visibilitychange')) }
      if (settlement === 'typing') {
        const composer = container!.querySelector<HTMLTextAreaElement>('#promptComposer')!
        Object.getOwnPropertyDescriptor(HTMLTextAreaElement.prototype, 'value')?.set?.call(composer, 'Synthetic replacement typing')
        composer.dispatchEvent(new Event('input', { bubbles: true }))
      }
      if (settlement === 'different-context') selected = id(2)
      if (settlement === 'different-head') selectedHead = id(3)
    })
    await act(async () => { settleSnapshot() })
    expect(invoke.mock.calls.filter(([command]) => command === 'submit_prompt')).toHaveLength(settlement === 'natural' ? 1 : 0)
    if (settlement === 'natural') expect(invoke).toHaveBeenCalledWith('submit_prompt', expect.objectContaining({ requestId: 'synthetic-authorized-final', prompt: 'Synthetic authoritative final' }))
    await act(async () => { input({ sessionId, kind: 'submit', requestId: 'synthetic-authorized-final', text: 'Synthetic duplicate' }) })
    expect(invoke.mock.calls.filter(([command]) => command === 'submit_prompt')).toHaveLength(settlement === 'natural' ? 1 : 0)
  })

  it('retains a no-speech Ask draft and permits another deliberate Ask without changing old history', async () => {
    vi.useFakeTimers()
    const oldSession = 'aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa:1'
    const token = 'bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbbb'
    let launch = false
    let sessionId = ''
    let input: (value: unknown) => void = () => undefined
    const oldDraft = 'Synthetic preserved unsent text'
    const snapshot = () => ({ ...appSnapshot(), session_id: oldSession, transcript: [canonicalTurn('2', '3', 'Synthetic preserved question', 'Synthetic preserved answer', 'synthetic-preserved-request')], assistant: { revision: '1', conversations: [{ id: oldSession, title: 'Synthetic preserved conversation' }], selected_head: null, branch_choices: [], draft: oldDraft, interrupted: false } })
    const voice = { kind: 'voice_status', available: true, reason: 'Synthetic on-device speech', mode: 'dictation', dictation: 'idle', loop: 'idle', ttsEnabled: false, ttsAvailable: false, ttsPhase: 'idle', error: null }
    const invoke = vi.fn(async (command: string, args?: unknown) => {
      if (command === 'get_app_snapshot') return snapshot()
      if (command === 'get_startup_state') return readyStartupState()
      if (command === 'assistant_voice_status') return voice
      if (command === 'consume_new_voice_shortcut') { const value = launch ? token : null; launch = false; return { token: value, error: null } }
      if (command === 'start_assistant_voice') { const value = args as { sessionId: string; launchToken?: string }; sessionId = value.sessionId; return { ...voice, mode: 'ask', dictation: 'listening', loop: 'listening' } }
      return null
    })
    window.__TAURI_INTERNALS__ = { invoke, createChannel: <T,>(handler: (value: T) => void) => { input = handler as (value: unknown) => void; return {} } }
    container = document.createElement('div'); document.body.append(container); root = createRoot(container)
    await act(async () => { root?.render(<App />); await vi.advanceTimersByTimeAsync(0) })
    launch = true
    await act(async () => { window.dispatchEvent(new Event('voxgolem-new-voice-chat')); await vi.advanceTimersByTimeAsync(0) })
    expect(container.querySelector('#new-voice-draft-status')).toBeNull()
    expect(container.querySelector<HTMLTextAreaElement>('#promptComposer')?.value).toBe(oldDraft)
    expect(container.querySelector('.composer__utility-row [aria-label="Stop voice"]')).not.toBeNull()
    expect(container.querySelector('header [aria-label="Cancel voice"]')).toBeNull()
    await act(async () => {
      input({ ...voice, sessionId, mode: 'ask', dictation: 'error', loop: 'error', error: 'no_speech' })
    })
    expect(container.querySelector<HTMLTextAreaElement>('#promptComposer')?.value).toBe(oldDraft)
    expect(container.textContent).toContain('Synthetic preserved question')
    expect(container.textContent).toContain('Synthetic preserved answer')
    expect(container.textContent).not.toContain('New voice draft —')
    await act(async () => { container!.querySelector<HTMLButtonElement>('[aria-label="Ask"]')!.click() })
    expect(invoke.mock.calls.filter(([command]) => command === 'start_assistant_voice')).toHaveLength(2)
    expect(invoke).toHaveBeenCalledWith('start_assistant_voice', expect.objectContaining({ draft: oldDraft, loopMode: false }))
    expect(invoke).toHaveBeenCalledWith('release_new_voice_shortcut', { token })
    expect(invoke.mock.calls.some(([command]) => command === 'reset_session' || command === 'submit_prompt')).toBe(false)
  })

  it.each(['stop', 'background', 'new-chat'] as const)('fences late Ask callbacks and preserves owned input across %s', async (outcome) => {
    vi.useFakeTimers()
    const id = (sequence: number): string => `44444444-4444-4444-8444-444444444444:${sequence}`
    const token = '55555555-5555-4555-8555-555555555555'
    let selected = id(1)
    let launch = false
    let sessionId = ''
    let input: (value: unknown) => void = () => undefined
    const snapshot = () => ({ ...appSnapshot(), session_id: selected, transcript: [], assistant: { revision: '2', conversations: [{ id: id(1), title: 'Synthetic old' }, { id: id(2), title: 'Synthetic fresh' }], selected_head: null, branch_choices: [], draft: selected === id(1) ? 'Synthetic preserved old draft' : '', interrupted: false } })
    const voice = { kind: 'voice_status', available: true, reason: 'Synthetic recognizer', mode: 'dictation', dictation: 'idle', loop: 'idle', ttsEnabled: false, ttsAvailable: false, ttsPhase: 'idle', error: null }
    const invoke = vi.fn(async (command: string, args?: unknown) => {
      if (command === 'get_app_snapshot') return snapshot()
      if (command === 'get_startup_state') return readyStartupState()
      if (command === 'assistant_voice_status') return voice
      if (command === 'consume_new_voice_shortcut') { const tokenValue = launch ? token : null; launch = false; return { token: tokenValue, error: null } }
      if (command === 'start_assistant_voice') { sessionId = (args as { sessionId: string }).sessionId; return { ...voice, mode: 'ask', dictation: 'listening', loop: 'listening' } }
      if (command === 'reset_session') { selected = id(2); return snapshot() }
      if (command === 'submit_prompt') return { kind: 'cancelled' }
      return null
    })
    window.__TAURI_INTERNALS__ = { invoke, createChannel: <T,>(handler: (value: T) => void) => { input = handler as (value: unknown) => void; return {} } }
    container = document.createElement('div'); document.body.append(container); root = createRoot(container)
    await act(async () => { root?.render(<App />); await vi.advanceTimersByTimeAsync(0) })
    launch = true
    await act(async () => { window.dispatchEvent(new Event('voxgolem-new-voice-chat')); await vi.advanceTimersByTimeAsync(0) })
    const composer = container.querySelector<HTMLTextAreaElement>('#promptComposer')!
    expect(composer.value).toBe('Synthetic preserved old draft')
    expect(invoke.mock.calls.some(([command]) => command === 'reset_session')).toBe(false)
    await act(async () => { input({ sessionId, kind: 'dictation', phase: 'partial', draft: 'Synthetic voice draft', utterance: '1', error: null }) })
    expect(composer.value).toBe('Synthetic voice draft')
    await act(async () => {
      if (outcome === 'stop') container!.querySelector<HTMLButtonElement>('[aria-label="Stop voice"]')!.click()
      if (outcome === 'new-chat') container!.querySelector<HTMLButtonElement>('[aria-label="New Chat"]')!.click()
      if (outcome === 'background') { vi.spyOn(document, 'visibilityState', 'get').mockReturnValue('hidden'); document.dispatchEvent(new Event('visibilitychange')) }
    })
    const retained = composer.value
    await act(async () => {
      input({ sessionId, kind: 'dictation', phase: 'final', draft: 'Synthetic obsolete final' })
      input({ sessionId, kind: 'submit', requestId: 'synthetic-obsolete-submit', text: 'Synthetic voice draft' })
    })
    expect(composer.value).toBe(retained)
    if (outcome !== 'new-chat') expect(retained).toBe('Synthetic voice draft')
    expect(invoke.mock.calls.some(([command]) => command === 'submit_prompt' || command === 'prepare_new_voice_shortcut')).toBe(false)
    expect(invoke).toHaveBeenCalledWith('stop_assistant_voice', expect.objectContaining({ sessionId: expect.any(String) }))
  })
  it.each([
    ['ask', true], ['ask', false], ['talk', true], ['talk', false],
  ] as const)('%s launcher preserves current context and refuses microphone entry without provider admission: %s', async (entryMode, accessReady) => {
    vi.useFakeTimers()
    const id = (sequence: number): string => `11111111-1111-4111-8111-111111111111:${sequence}`
    const token = '22222222-2222-4222-8222-222222222222'
    const providerReady = accessReady
    let launch = false
    let selected = id(1)
    let sessionId = ''
    let input: (value: unknown) => void = () => undefined
    const drafts = new Map([[id(1), 'Synthetic old unsent draft'], [id(2), '']])
    const snapshot = () => ({ ...appSnapshot(), transcript: selected === id(1) ? [canonicalTurn('2', '3', 'Synthetic old context', 'Synthetic old answer', 'synthetic-old-request')] : [], session_id: selected,
      model_options: [{ id: 'custom-sol-high', label: 'Sol High', available: providerReady, unavailable_reason: providerReady ? null : 'Provider access has expired' }],
      assistant: { revision: '2', conversations: [{ id: id(1), title: 'Synthetic old conversation' }, { id: id(2), title: 'Synthetic new conversation' }], selected_head: null, branch_choices: [], draft: drafts.get(selected), interrupted: false } })
    const voice = { kind: 'voice_status', available: true, reason: 'Synthetic on-device recognizer', mode: 'dictation', dictation: 'idle', loop: 'idle', ttsEnabled: false, ttsAvailable: false, ttsPhase: 'idle', error: null }
    const invoke = vi.fn(async (command: string, args?: unknown) => {
      if (command === 'get_app_snapshot') return snapshot()
      if (command === 'get_startup_state') return readyStartupState()
      if (command === 'assistant_voice_status') return voice
      if (command === 'consume_new_voice_shortcut') { if (!launch) return { token: null, error: null }; launch = false; return { token, error: null, mode: entryMode } }
      if (command === 'start_assistant_voice') { sessionId = (args as { sessionId: string }).sessionId; return { ...voice, mode: entryMode === 'talk' ? 'loop' : 'ask', dictation: 'listening', loop: 'listening' } }
      if (command === 'reset_session') { drafts.set(selected, (args as { draft: string }).draft); selected = id(2); return snapshot() }
      if (command === 'save_assistant_draft') { drafts.set(selected, (args as { text: string }).text); return null }
      if (command === 'submit_prompt') { expect(selected).toBe(id(1)); expect(snapshot().transcript).toHaveLength(1); return { kind: 'cancelled' } }
      if (command === 'select_conversation') { selected = (args as { conversationId: string }).conversationId; return snapshot() }
      return null
    })
    window.__TAURI_INTERNALS__ = { invoke, createChannel: <T,>(handler: (value: T) => void) => { input = handler as (value: unknown) => void; return {} } }
    container = document.createElement('div'); document.body.append(container); root = createRoot(container)
    await act(async () => { root?.render(<App />) })
    await act(async () => { await vi.advanceTimersByTimeAsync(0) })
    launch = true
    await act(async () => { window.dispatchEvent(new Event('voxgolem-new-voice-chat')); await vi.advanceTimersByTimeAsync(0) })
    expect(invoke.mock.calls.some(([command]) => command === 'reset_session')).toBe(false)
    expect(drafts.get(id(1))).toBe('Synthetic old unsent draft')
    expect(container.querySelector<HTMLTextAreaElement>('#promptComposer')?.value).toBe('Synthetic old unsent draft')
    expect(container.textContent).toContain('Synthetic old context')
    expect(container.textContent).toContain('Synthetic old answer')
    expect(invoke.mock.calls.filter(([command]) => command === 'start_assistant_voice')).toHaveLength(accessReady ? 1 : 0)
    if (!accessReady) {
      expect(invoke).toHaveBeenCalledWith('release_new_voice_shortcut', { token })
      expect(invoke.mock.calls.some(([command]) => command === 'submit_prompt')).toBe(false)
      return
    }
    expect(invoke).toHaveBeenCalledWith('start_assistant_voice', expect.objectContaining({ draft: 'Synthetic old unsent draft', loopMode: entryMode === 'talk', completionPolicy: entryMode === 'talk' ? 'repeat_after_reply' : 'single_turn', launchToken: token }))
    await act(async () => { input({ sessionId, kind: 'dictation', phase: 'final', draft: 'Synthetic new voice words', utterance: '1', error: null }) })
    expect(invoke.mock.calls.some(([command]) => command === 'reset_session')).toBe(false)
    expect(container.querySelector<HTMLTextAreaElement>('#promptComposer')?.value).toBe('Synthetic new voice words')
    expect(invoke.mock.calls.some(([command]) => command === 'submit_prompt')).toBe(false)
    await act(async () => { input({ sessionId, kind: 'submit', requestId: 'synthetic-shortcut-execution', text: 'Synthetic new voice words' }); input({ sessionId, kind: 'submit', requestId: 'synthetic-shortcut-execution', text: 'Synthetic duplicate' }) })
    expect(invoke.mock.calls.filter(([command]) => command === 'submit_prompt')).toHaveLength(accessReady ? 1 : 0)
  })
  it.each([
    ['select_conversation', false], ['select_conversation_head', false],
    ['select_conversation', true], ['select_conversation_head', true],
  ] as const)('fences post-mutation rejection of %s until canonical recovery (exhausted: %s)', async (selectionCommand, exhaustRecovery) => {
    vi.useFakeTimers()
    const id = (sequence: number): string => `11111111-1111-4111-8111-111111111111:${sequence}`
    const headSelection = selectionCommand === 'select_conversation_head'
    let selected = id(1)
    let head: string | null = null
    let mutated = false
    let recoveryReads = 0
    let permitResume = false
    let settleCanonical: () => void = () => undefined
    let nativeDraft = 'Stored synthetic draft'
    const saves: Array<{ conversation: string; head: string | null; text: string }> = []
    const snapshot = () => ({ ...appSnapshot(), session_id: selected, assistant: {
      revision: '3', conversations: [{ id: id(1), title: 'Synthetic A' }, { id: id(2), title: 'Synthetic B' }], selected_head: head,
      branch_choices: headSelection && head === null ? [id(3), id(4)] : [], draft: nativeDraft, interrupted: false,
      error: mutated ? 'not_saved' : null,
    } })
    const invoke = vi.fn(async (command: string, args?: unknown) => {
      if (command === 'get_app_snapshot') {
        if (!mutated || permitResume) return snapshot()
        recoveryReads += 1
        if (recoveryReads <= 2 || exhaustRecovery) throw { code: 'internal', message: 'Synthetic snapshot temporarily unavailable' }
        return new Promise((resolve) => { settleCanonical = () => resolve(snapshot()) })
      }
      if (command === 'get_startup_state') return readyStartupState()
      if (command === selectionCommand) {
        if (headSelection) head = (args as { headId: string }).headId
        else selected = (args as { conversationId: string }).conversationId
        mutated = true
        throw { code: 'internal', message: 'Synthetic post-mutation projection failure' }
      }
      if (command === 'save_assistant_draft') { nativeDraft = (args as { text: string }).text; saves.push({ conversation: selected, head, text: nativeDraft }); return null }
      if (command === 'submit_prompt') throw new Error('No provider execution is allowed before canonical recovery')
      return null
    })
    window.__TAURI_INTERNALS__ = { invoke, createChannel: () => ({}) }
    container = document.createElement('div'); document.body.append(container); root = createRoot(container)
    await act(async () => { root?.render(<App />) })
    const composer = container.querySelector<HTMLTextAreaElement>('#promptComposer')!
    const type = (text: string): void => { Object.getOwnPropertyDescriptor(HTMLTextAreaElement.prototype, 'value')?.set?.call(composer, text); composer.dispatchEvent(new Event('input', { bubbles: true })) }
    await chooseChat(headSelection ? id(3) : id(2))
    await act(async () => { type('Synthetic pending selection text') })
    expect(saves).toEqual([])
    expect(container.querySelector<HTMLButtonElement>('.composer__utility-row .composer__button')?.disabled).toBe(true)
    await act(async () => { await vi.advanceTimersByTimeAsync(250); type('Synthetic newer recovery text'); await vi.advanceTimersByTimeAsync(500) })
    expect(recoveryReads).toBe(3)
    expect(saves).toEqual([])
    expect(composer.value).toBe('Synthetic newer recovery text')
    expect(container.querySelector<HTMLButtonElement>('.composer__utility-row .composer__button')?.disabled).toBe(true)
    if (exhaustRecovery) {
      expect(container.textContent).toContain('selection recovery required')
      await act(async () => { type('Synthetic after recovery exhaustion') })
      expect(saves).toEqual([])
      permitResume = true
      await act(async () => { window.dispatchEvent(new Event('focus')) })
    } else await act(async () => { settleCanonical() })
    const text = exhaustRecovery ? 'Synthetic after recovery exhaustion' : 'Synthetic newer recovery text'
    expect(composer.value).toBe(text)
    expect(saves).toEqual([{ conversation: headSelection ? id(1) : id(2), head: headSelection ? id(3) : null, text }])
    expect(container.textContent).toContain('Native conversation status: not saved')
    expect(invoke.mock.calls.filter(([command]) => command === selectionCommand)).toHaveLength(1)
    expect(invoke.mock.calls.some(([command]) => command === 'submit_prompt')).toBe(false)
  })
  it.each([
    ['select_conversation', false], ['select_conversation_head', false],
    ['select_conversation', true], ['select_conversation_head', true],
  ] as const)('preserves and saves typing across deferred %s (native failure: %s)', async (selectionCommand, failSelection) => {
    const id = (sequence: number): string => `11111111-1111-4111-8111-111111111111:${sequence}`
    const headSelection = selectionCommand === 'select_conversation_head'
    let selected = id(1)
    let selectedHead: string | null = null
    const drafts = new Map([[id(1), 'Stored synthetic old draft'], [id(2), 'Stored synthetic destination draft']])
    const saves: Array<{ conversation: string; text: string }> = []
    let completeOldSave: () => void = () => undefined
    let completeSelection: () => void = () => undefined
    let selectionStarted = false
    const snapshot = () => ({ ...appSnapshot(), session_id: selected, assistant: {
      revision: '3', conversations: [{ id: id(1), title: 'Synthetic old conversation' }, { id: id(2), title: 'Synthetic destination conversation' }],
      selected_head: selectedHead, branch_choices: headSelection && selectedHead === null ? [id(3), id(4)] : [], draft: drafts.get(selected), interrupted: false,
    } })
    window.__TAURI_INTERNALS__ = { invoke: async (command, args) => {
      if (command === 'get_app_snapshot') return snapshot()
      if (command === 'get_startup_state') return readyStartupState()
      if (command === 'save_assistant_draft') {
        const save = { conversation: selected, text: (args as { text: string }).text }
        saves.push(save)
        if (saves.length === 1) return new Promise((resolve) => { completeOldSave = () => { drafts.set(save.conversation, save.text); resolve(null) } })
        drafts.set(save.conversation, save.text)
        return null
      }
      if (command === selectionCommand) {
        selectionStarted = true
        return new Promise((resolve, reject) => { completeSelection = () => {
          if (failSelection) { reject({ code: 'busy', message: 'Synthetic selection could not settle' }); return }
          if (headSelection) selectedHead = (args as { headId: string }).headId
          else selected = (args as { conversationId: string }).conversationId
          resolve(snapshot())
        } })
      }
      return null
    } }
    container = document.createElement('div'); document.body.append(container); root = createRoot(container)
    await act(async () => { root?.render(<App />) })
    const composer = container.querySelector<HTMLTextAreaElement>('#promptComposer')!
    const type = (text: string): void => { Object.getOwnPropertyDescriptor(HTMLTextAreaElement.prototype, 'value')?.set?.call(composer, text); composer.dispatchEvent(new Event('input', { bubbles: true })) }
    await act(async () => { type('Synthetic before selection') })
    await chooseChat(headSelection ? id(3) : id(2))
    expect(selectionStarted).toBe(false)
    await act(async () => { type('Synthetic while prior save is pending'); completeOldSave() })
    expect(selectionStarted).toBe(true)
    await act(async () => { type('Synthetic while native selection is pending') })
    await act(async () => { completeSelection() })
    expect(composer.value).toBe('Synthetic while native selection is pending')
    const target = !headSelection && !failSelection ? id(2) : id(1)
    expect(saves).toEqual([
      { conversation: id(1), text: 'Synthetic before selection' },
      { conversation: target, text: 'Synthetic while native selection is pending' },
    ])
    expect(drafts.get(target)).toBe('Synthetic while native selection is pending')
    expect(drafts.get(id(2))).toBe(target === id(2) ? 'Synthetic while native selection is pending' : 'Stored synthetic destination draft')
  })
  it('queues cold-hydration typing for native persistence before switching away and restoring it', async () => {
    const id = (sequence: number): string => `11111111-1111-4111-8111-111111111111:${sequence}`
    const drafts = new Map([[id(1), ''], [id(2), '']])
    let selected = id(1)
    let initial: (value: unknown) => void = () => undefined
    let first = true
    const snapshot = () => ({ ...appSnapshot(), session_id: selected, assistant: {
      revision: '2', conversations: [{ id: id(1), title: 'Synthetic first conversation' }, { id: id(2), title: 'Synthetic second conversation' }],
      selected_head: null, branch_choices: [], draft: drafts.get(selected), interrupted: false,
    } })
    const invoke = vi.fn(async (command: string, args?: unknown) => {
      if (command === 'get_app_snapshot') { if (first) { first = false; return new Promise((resolve) => { initial = resolve }) } return snapshot() }
      if (command === 'save_assistant_draft') { drafts.set(selected, (args as { text: string }).text); return null }
      if (command === 'select_conversation') { selected = (args as { conversationId: string }).conversationId; return snapshot() }
      if (command === 'get_startup_state') return readyStartupState()
      return null
    })
    window.__TAURI_INTERNALS__ = { invoke }
    container = document.createElement('div'); document.body.append(container); root = createRoot(container)
    await act(async () => { root?.render(<App />) })
    const composer = container.querySelector<HTMLTextAreaElement>('#promptComposer')!
    await act(async () => {
      Object.getOwnPropertyDescriptor(HTMLTextAreaElement.prototype, 'value')?.set?.call(composer, 'Synthetic cold typing')
      composer.dispatchEvent(new Event('input', { bubbles: true }))
      initial(snapshot())
    })
    expect(composer.value).toBe('Synthetic cold typing')
    await chooseChat(id(2))
    expect(drafts.get(id(1))).toBe('Synthetic cold typing')
    await chooseChat(id(1))
    expect(composer.value).toBe('Synthetic cold typing')
  })

  it('passes the visible follow-up into callback-settled New while retirement is delayed', async () => {
    const id = (sequence: number): string => `11111111-1111-4111-8111-111111111111:${sequence}`
    let selected = id(1)
    let busy = false
    let finishPrompt: (value: unknown) => void = () => undefined
    let retireAndNew: () => void = () => undefined
    const drafts = new Map([[id(1), ''], [id(2), '']])
    const snapshot = () => ({ ...appSnapshot(), session_id: selected, assistant: {
      revision: '2', conversations: [{ id: id(1), title: 'Synthetic old conversation' }, { id: id(2), title: 'Synthetic new conversation' }],
      selected_head: null, branch_choices: [], draft: drafts.get(selected), interrupted: false,
    } })
    const invoke = vi.fn(async (command: string, args?: unknown) => {
      if (command === 'get_app_snapshot') return snapshot()
      if (command === 'get_startup_state') return readyStartupState()
      if (command === 'submit_prompt') { busy = true; return new Promise((resolve) => { finishPrompt = resolve }) }
      if (command === 'cancel_prompt') return true
      if (command === 'save_assistant_draft') { if (busy) throw { code: 'busy', message: 'Synthetic retirement is pending' }; drafts.set(selected, (args as { text: string }).text); return null }
      if (command === 'reset_session') return new Promise((resolve) => { retireAndNew = () => { busy = false; drafts.set(selected, (args as { draft: string }).draft); selected = id(2); finishPrompt({ kind: 'cancelled' }); resolve(snapshot()) } })
      if (command === 'select_conversation') { selected = (args as { conversationId: string }).conversationId; return snapshot() }
      return null
    })
    window.__TAURI_INTERNALS__ = { invoke, createChannel: () => ({}) }
    container = document.createElement('div'); document.body.append(container); root = createRoot(container)
    await act(async () => { root?.render(<App />) })
    const composer = container.querySelector<HTMLTextAreaElement>('#promptComposer')!
    const type = (text: string): void => { Object.getOwnPropertyDescriptor(HTMLTextAreaElement.prototype, 'value')?.set?.call(composer, text); composer.dispatchEvent(new Event('input', { bubbles: true })) }
    await act(async () => { type('Synthetic first prompt') })
    await act(async () => { container!.querySelector<HTMLButtonElement>('button[type="submit"]')!.click() })
    await act(async () => { type('Synthetic visible follow-up') })
    await act(async () => { container!.querySelector<HTMLButtonElement>('[aria-label="New Chat"]')!.click(); await Promise.resolve(); await Promise.resolve() })
    expect(invoke).toHaveBeenCalledWith('reset_session', { draft: 'Synthetic visible follow-up' })
    expect(busy).toBe(true)
    await act(async () => { retireAndNew() })
    expect(drafts.get(id(1))).toBe('Synthetic visible follow-up')
    await chooseChat(id(1))
    expect(composer.value).toBe('Synthetic visible follow-up')
    expect(container.textContent).not.toContain('New chat failed')
  })
  it('loads another bounded native conversation page without truncating older history', async () => {
    const id = (sequence: number): string => `11111111-1111-4111-8111-111111111111:${sequence}`
    const invoke = vi.fn(async (command: string) => {
      if (command === 'get_app_snapshot') return { ...appSnapshot(), session_id: id(128), assistant: {
        revision: '1', conversations: Array.from({ length: 128 }, (_, index) => ({ id: id(index + 1), title: `Synthetic conversation ${index + 1}` })),
        conversation_count: 129, conversation_offset: 127, selected_head: null, branch_choices: [], draft: '', interrupted: false,
      } }
      if (command === 'list_assistant_conversations') return { revision: '1', conversations: [{ id: id(129), title: 'Synthetic older conversation' }, { id: id(128), title: 'Synthetic conversation 128' }], next_offset: 129 }
      if (command === 'get_startup_state') return readyStartupState()
      return null
    })
    window.__TAURI_INTERNALS__ = { invoke }
    container = document.createElement('div'); document.body.append(container); root = createRoot(container)
    await act(async () => { root?.render(<App />) })
    const sheet = await openChats()
    await act(async () => { Array.from(sheet.querySelectorAll('button')).find((button) => button.textContent === 'More conversations')!.click() })
    expect(invoke).toHaveBeenCalledWith('list_assistant_conversations', { offset: 127, expectedRevision: '1' })
    expect(sheet.querySelector<HTMLButtonElement>(`button[value="${id(129)}"]`)?.textContent).toBe('Synthetic older conversation')
    expect(Array.from(sheet.querySelectorAll<HTMLButtonElement>('button[value]'), button => button.value).slice(-2)).toEqual([id(129), id(128)])
    expect(container.textContent).not.toContain('More conversations')
  })
  it('adopts synchronized canonical history and the saved draft on foreground resume', async () => {
    const id = '11111111-1111-4111-8111-111111111111:1'
    let wire = { ...appSnapshot(), transcript: [] as readonly Record<string, unknown>[], session_id: id, assistant: {
      revision: '1', conversations: [{ id, title: 'Synthetic conversation' }], selected_head: null,
      branch_choices: [], draft: 'Saved synthetic draft', interrupted: true,
    } }
    window.__TAURI_INTERNALS__ = { invoke: async (command) => {
      if (command === 'get_app_snapshot') return wire
      if (command === 'get_startup_state') return readyStartupState()
      return null
    } }
    container = document.createElement('div')
    document.body.append(container)
    root = createRoot(container)
    await act(async () => { root?.render(<App />) })
    expect(container.querySelector<HTMLTextAreaElement>('#promptComposer')?.value).toBe('Saved synthetic draft')
    const turn = canonicalTurn('2', '3', 'Watch synthetic question', 'Watch synthetic answer', 'synthetic-request')
    wire = { ...wire, transcript: [turn], assistant: { ...wire.assistant, revision: '2', draft: 'Restored next draft' } }
    await act(async () => { window.dispatchEvent(new Event('focus')); await Promise.resolve(); await Promise.resolve() })
    expect(container.textContent).toContain('Watch synthetic answer')
    expect(container.querySelector<HTMLTextAreaElement>('#promptComposer')?.value).toBe('Restored next draft')
  })

  it('announces an interrupted restored draft once without moving focus or hiding genuine storage failures', async () => {
    const id = '44444444-4444-4444-8444-444444444444:1'
    const wire = { ...appSnapshot(), session_id: id, assistant: {
      revision: '1', conversations: [{ id, title: 'Synthetic interrupted conversation' }], selected_head: null,
      branch_choices: [], draft: 'Synthetic recovered unsent draft', interrupted: true, error: 'interrupted',
    } }
    let reads = 0
    let hydrate: (value: unknown) => void = () => undefined
    let finish: (value: unknown) => void = () => undefined
    const invoke = vi.fn(async (command: string) => {
      if (command === 'get_app_snapshot') {
        reads += 1
        return reads === 1 ? new Promise((resolve) => { hydrate = resolve }) : structuredClone(wire)
      }
      if (command === 'get_startup_state') return readyStartupState()
      if (command === 'submit_prompt') return new Promise((resolve) => { finish = resolve })
      return null
    })
    window.__TAURI_INTERNALS__ = { invoke }
    container = document.createElement('div'); document.body.append(container); root = createRoot(container)
    await act(async () => { root?.render(<App />) })
    const announcer = container.querySelector<HTMLElement>('[aria-label="Response announcements"]')!
    expect(announcer.textContent).toBe('')
    expect(announcer.classList.contains('sr-only')).toBe(true)
    expect(announcer.getAttribute('role')).toBe('status')
    expect(announcer.getAttribute('aria-live')).toBe('polite')
    expect(announcer.getAttribute('aria-atomic')).toBe('true')
    const announcements: string[] = []
    const observer = new MutationObserver(() => { announcements.push(announcer.textContent ?? '') })
    observer.observe(announcer, { childList: true, characterData: true, subtree: true })
    const settings = container.querySelector<HTMLButtonElement>('[aria-label="Settings"]')!
    settings.focus()
    try {
      await act(async () => { hydrate(wire) })
      expect(container.querySelector<HTMLTextAreaElement>('#promptComposer')?.value).toBe(wire.assistant.draft)
      await vi.waitFor(() => expect(announcements).toEqual(['Draft restored in Prompt']))
      expect(document.activeElement).toBe(settings)
      expect(container.querySelectorAll('[aria-label="Response announcements"]')).toHaveLength(1)
      const expectNoOldRecoveryCopy = (): void => {
        expect(container!.textContent).not.toContain('Interrupted draft restored. Review before sending.')
        expect(container!.textContent).not.toContain('Native conversation status: interrupted')
      }
      expectNoOldRecoveryCopy()

      for (const expectedReads of [2, 3]) {
        await act(async () => { window.dispatchEvent(new Event('focus')) })
        expect(reads).toBe(expectedReads)
        expect(container.querySelector('[aria-label="Response announcements"]')).toBe(announcer)
        expect(announcements).toEqual(['Draft restored in Prompt'])
        expect(document.activeElement).toBe(settings)
        expect(container.querySelector<HTMLTextAreaElement>('#promptComposer')?.value).toBe(wire.assistant.draft)
        expectNoOldRecoveryCopy()
      }

      wire.assistant.error = 'storage_write_failed'
      await act(async () => { window.dispatchEvent(new Event('focus')) })
      expect(reads).toBe(4)
      const storageError = Array.from(container.querySelectorAll<HTMLElement>('[role="status"]'))
        .find((element) => element.textContent === 'Native conversation status: storage write failed')
      expect(storageError).toBeDefined()
      expect(storageError!.closest('.sr-only')).toBeNull()
      expect(announcements).toEqual(['Draft restored in Prompt'])
      expect(document.activeElement).toBe(settings)
      expectNoOldRecoveryCopy()

      // A real prompt admission clears the live region. A later identical snapshot
      // must not restore its announcement merely because the current text is empty.
      await act(async () => { container!.querySelector<HTMLButtonElement>('[aria-label="Send"]')!.click() })
      expect(container.querySelector('[aria-label="Response announcements"]')).toBe(announcer)
      expect(announcer.textContent).toBe('')
      // MutationObserver delivery is asynchronous even after React has committed.
      await vi.waitFor(() => expect(announcements).toEqual(['Draft restored in Prompt', '']))
      await act(async () => { finish({ kind: 'cancelled' }) })
      const readsBeforeRefresh = reads
      settings.focus()
      await act(async () => { window.dispatchEvent(new Event('focus')) })
      expect(reads).toBe(readsBeforeRefresh + 1)
      expect(announcer.textContent).toBe('')
      expect(announcements).toEqual(['Draft restored in Prompt', ''])
      expect(document.activeElement).toBe(settings)
      expectNoOldRecoveryCopy()
    } finally { observer.disconnect() }
  })

  it('keeps the primary Stop action and manual submission guards after cancellation rejects', async () => {
    let finish: (value: unknown) => void = () => undefined
    const invoke = vi.fn(async (command: string) => {
      if (command === 'get_app_snapshot') return appSnapshot()
      if (command === 'get_startup_state') return readyStartupState()
      if (command === 'submit_prompt') return new Promise((resolve) => { finish = resolve })
      if (command === 'cancel_prompt') throw new Error('Synthetic rejected cancellation')
      return null
    })
    window.__TAURI_INTERNALS__ = { invoke, createChannel: () => ({}) }
    container = document.createElement('div'); document.body.append(container); root = createRoot(container)
    await act(async () => { root?.render(<App />) })
    const composer = container.querySelector<HTMLTextAreaElement>('#promptComposer')!
    const primary = container.querySelector<HTMLButtonElement>('.composer__utility-row .composer__button')!
    await act(async () => {
      Object.getOwnPropertyDescriptor(HTMLTextAreaElement.prototype, 'value')?.set?.call(composer, 'Synthetic pending question')
      composer.dispatchEvent(new Event('input', { bubbles: true }))
    })
    await act(async () => { primary.click() })
    await act(async () => { primary.click() })
    expect(primary.type).toBe('button')
    expect(primary.getAttribute('aria-label')).toBe('Stop')
    expect(primary.disabled).toBe(false)
    expect(invoke.mock.calls.filter(([command]) => command === 'cancel_prompt')).toHaveLength(1)
    await act(async () => {
      Object.getOwnPropertyDescriptor(HTMLTextAreaElement.prototype, 'value')?.set?.call(composer, 'Synthetic follow-up must not submit')
      composer.dispatchEvent(new Event('input', { bubbles: true }))
    })
    await act(async () => {
      composer.dispatchEvent(new KeyboardEvent('keydown', { key: 'Enter', bubbles: true }))
      container!.querySelector('form.composer')!.dispatchEvent(new Event('submit', { bubbles: true, cancelable: true }))
    })
    expect(invoke.mock.calls.filter(([command]) => command === 'submit_prompt')).toHaveLength(1)
    await act(async () => { primary.click() })
    expect(invoke.mock.calls.filter(([command]) => command === 'cancel_prompt')).toHaveLength(2)
    expect(invoke.mock.calls.filter(([command]) => command === 'submit_prompt')).toHaveLength(1)
    expect(composer.value).toBe('Synthetic follow-up must not submit')
    await act(async () => { finish({ kind: 'cancelled' }) })
  })

  it('requires explicit continuation selection and never concatenates sibling branches', async () => {
    const id = '11111111-1111-4111-8111-111111111111:1'
    const head = '11111111-1111-4111-8111-111111111111:3'
    const commands: string[] = []
    let wire = { ...appSnapshot(), session_id: id, assistant: {
      revision: '1', conversations: [{ id, title: 'Synthetic fork' }], selected_head: null as string | null,
      branch_choices: [head], draft: 'Continue synthetic branch', interrupted: false,
    } }
    window.__TAURI_INTERNALS__ = { invoke: async (command) => {
      commands.push(command)
      if (command === 'get_app_snapshot') return wire
      if (command === 'select_conversation_head') {
        wire = { ...wire, assistant: { ...wire.assistant, selected_head: head, branch_choices: [] } }
        return wire
      }
      if (command === 'get_startup_state') return readyStartupState()
      return null
    } }
    container = document.createElement('div')
    document.body.append(container)
    root = createRoot(container)
    await act(async () => { root?.render(<App />) })
    expect(container.textContent).toContain('Choose continuation')
    expect(container.querySelector<HTMLButtonElement>('.composer__utility-row .composer__button')?.disabled).toBe(true)
    const shortcut = Array.from(container.querySelectorAll('button')).find((button) => button.textContent === 'Choose continuation in Chats')!
    await act(async () => { shortcut.focus(); shortcut.click() })
    const choice = container.querySelector<HTMLButtonElement>(`dialog[open] button[value="${head}"]`)!
    expect(document.activeElement).toBe(choice)
    await act(async () => { choice.click() })
    expect(container.querySelector('dialog[open]')).toBeNull()
    expect(commands).toContain('select_conversation_head')
    expect(container.querySelector<HTMLButtonElement>('button[type="submit"]')?.disabled).toBe(false)
  })

  it('persists typed drafts and does not overwrite newer typing with a stale resume snapshot', async () => {
    const id = '11111111-1111-4111-8111-111111111111:1'
    const wire = { ...appSnapshot(), session_id: id, assistant: {
      revision: '1', conversations: [{ id, title: 'Synthetic conversation' }], selected_head: null,
      branch_choices: [], draft: 'Saved draft', interrupted: false,
    } }
    let calls = 0
    let resume: (value: unknown) => void = () => undefined
    const saved: string[] = []
    window.__TAURI_INTERNALS__ = { invoke: async (command, args) => {
      if (command === 'get_app_snapshot') {
        calls += 1
        if (calls === 1) return wire
        return new Promise((resolve) => { resume = resolve })
      }
      if (command === 'save_assistant_draft') { saved.push((args as { text: string }).text); return null }
      if (command === 'get_startup_state') return readyStartupState()
      return null
    } }
    container = document.createElement('div')
    document.body.append(container)
    root = createRoot(container)
    await act(async () => { root?.render(<App />) })
    await act(async () => { window.dispatchEvent(new Event('focus')); await Promise.resolve() })
    const composer = container.querySelector<HTMLTextAreaElement>('#promptComposer')!
    await act(async () => {
      Object.getOwnPropertyDescriptor(HTMLTextAreaElement.prototype, 'value')?.set?.call(composer, 'Newer synthetic typing')
      composer.dispatchEvent(new Event('input', { bubbles: true }))
      await Promise.resolve()
    })
    expect(saved).toContain('Newer synthetic typing')
    await act(async () => { resume(wire); await Promise.resolve(); await Promise.resolve() })
    expect(composer.value).toBe('Newer synthetic typing')
  })
  it('uses snapshot membership for both Instant selectors, not the desktop catalog or a fixed Android list', async () => {
    const snapshot = { ...appSnapshot(), model_options: [
      { id: 'custom-sol-high', label: 'Synthetic Sol High', available: true, unavailable_reason: null },
      { id: 'custom-luna-none', label: 'Synthetic Luna None', available: false, unavailable_reason: 'Synthetic model unavailable' },
      { id: 'custom-luna6-low', label: 'Synthetic Luna Low', available: true, unavailable_reason: null },
    ] }
    window.__TAURI_INTERNALS__ = { invoke: async (command) => {
      if (command === 'get_app_snapshot') return snapshot
      if (command === 'get_startup_state') return readyStartupState()
      return null
    } }
    container = document.createElement('div')
    document.body.append(container)
    root = createRoot(container)
    await act(async () => { root?.render(<App />) })
    await act(async () => { container?.querySelector<HTMLButtonElement>('[aria-label="Settings"]')?.click() })
    await navigateSettings(container, 'models')
    for (const id of ['composerInstantSelect', 'assistantInstantSelect']) {
      const select = container.querySelector<HTMLSelectElement>(`#${id}`)!
      expect(select).not.toBeNull()
      expect(Array.from(select.options).map((option) => option.value)).toEqual([
        'custom-sol-high', 'custom-luna-none', 'custom-luna6-low',
      ])
      const unavailable = select.querySelector<HTMLOptionElement>('[value="custom-luna-none"]')!
      expect(unavailable.disabled).toBe(true)
      expect(unavailable.textContent).toContain('Synthetic model unavailable')
    }
    snapshot.model_options = snapshot.model_options.filter((option) => option.id === 'custom-sol-high')
    await act(async () => { window.dispatchEvent(new Event('focus')); await Promise.resolve(); await Promise.resolve() })
    expect(container.querySelector<HTMLSelectElement>('#composerInstantSelect')?.options.length).toBe(1)
  })

  it('adds a separate voice-notes entry without enabling unsupported voice controls', async () => {
    window.__TAURI_INTERNALS__ = {
      invoke: async (command) => {
        if (command === 'get_app_snapshot') return appSnapshot()
        if (command === 'get_startup_state') return readyStartupState()
        return null
      },
    }
    container = document.createElement('div')
    document.body.append(container)
    root = createRoot(container)
    await act(async () => { root?.render(<App />) })

    expect(container.textContent).not.toContain('Start mic')
    expect(container.querySelector('header button[aria-label="Voice notes"]')).not.toBeNull()
    expect(container.querySelector('#promptComposer')).not.toBeNull()
  })

  it.each(['Provider access is not available', 'Provider access has expired', 'Provider rejected access'])('keeps the provider error %s without credential-management instructions', async (reason) => {
    const unavailable = capabilities().map((capability) => capability['id'] === 'custom_provider'
      ? { ...capability, state: 'unavailable', reason }
      : capability)
    window.__TAURI_INTERNALS__ = {
      invoke: async (command) => {
        if (command === 'get_app_snapshot') return { ...appSnapshot(), capabilities: unavailable, model_options: [{ id: 'custom-sol-high', label: 'Sol High', available: false, unavailable_reason: reason }] }
        if (command === 'get_startup_state') return { ...readyStartupState(), capabilities: unavailable }
        return null
      },
    }
    container = document.createElement('div')
    document.body.append(container)
    root = createRoot(container)
    await act(async () => { root?.render(<App />) })
    for (let index = 0; index < 5; index += 1) {
      await act(async () => { await Promise.resolve() })
    }
    expect(container.textContent).toContain(reason)
    expect(container.querySelector('[aria-label="Retry Custom"]')).toBeNull()
    await act(async () => { container!.querySelector<HTMLButtonElement>('[aria-label="Settings"]')!.click() })
    await navigateSettings(container, 'account')
    expect(container.textContent).toContain(reason)
    expect(container.textContent).not.toMatch(/import.*credential|copy.*credential|renew|log in/i)
  })

  it('retains ordinary Android settings without credential controls, identity labels or polling', async () => {
    vi.useFakeTimers()
    const commands: string[] = []
    window.__TAURI_INTERNALS__ = {
      invoke: async (command) => {
        commands.push(command)
        if (command === 'get_app_snapshot') return appSnapshot()
        if (command === 'get_startup_state') return readyStartupState()
        return null
      },
    }
    container = document.createElement('div')
    document.body.append(container)
    root = createRoot(container)
    await act(async () => { root?.render(<App />) })
    for (let index = 0; index < 5; index += 1) {
      await act(async () => { await Promise.resolve() })
    }
    await act(async () => {
      container?.querySelector<HTMLButtonElement>('[aria-label="Settings"]')?.click()
      await Promise.resolve()
    })
    expect(commands).not.toContain('list_audio_input_devices')
    expect(container.querySelector('#audioInputDevice')).toBeNull()
    await navigateSettings(container, 'models')
    expect(container.querySelector('#assistantInstantSelect')).not.toBeNull()
    await backToSettings(container)
    await navigateSettings(container, 'voice')
    expect(container.textContent).toContain('Voice input')
    expect(container.textContent).toContain('Speech output')
    expect(container.querySelector('header button[aria-label="Voice notes"]')).not.toBeNull()
    expect(container.textContent).not.toContain('Add Ask to Home screen')
    expect(container.querySelector('[aria-label="Android access credentials"]')).toBeNull()
    expect(container.textContent).not.toMatch(/access credential|credential sharing|installation id|replica id|association id|automatic watch sharing/i)
    await act(async () => { await vi.advanceTimersByTimeAsync(5000) })
    for (const command of ['credential_status', 'import_access_credential', 'retry_credential_transfer', 'assistant_pairing_status']) expect(commands).not.toContain(command)
  })

  it('recovers initial hydration before loading Android startup state', async () => {
    vi.useFakeTimers()
    let snapshotCalls = 0
    let startupCalls = 0
    let resolveSnapshot: (value: unknown) => void = () => undefined
    window.__TAURI_INTERNALS__ = {
      invoke: async (command) => {
        if (command === 'get_app_snapshot') {
          snapshotCalls += 1
          if (snapshotCalls === 1) throw new Error('transient initial snapshot failure')
          return new Promise((resolve) => { resolveSnapshot = resolve })
        }
        if (command === 'get_startup_state') {
          startupCalls += 1
          return readyStartupState()
        }
        return null
      },
    }

    container = document.createElement('div')
    document.body.append(container)
    root = createRoot(container)
    await act(async () => { root?.render(<App />) })
    for (let index = 0; index < 5; index += 1) {
      await act(async () => { await Promise.resolve() })
    }
    expect(snapshotCalls).toBe(1)
    expect(startupCalls).toBe(0)

    await act(async () => { await vi.advanceTimersByTimeAsync(250) })
    expect(snapshotCalls).toBe(2)
    expect(startupCalls).toBe(0)

    await act(async () => {
      resolveSnapshot(appSnapshot())
      await Promise.resolve()
      await Promise.resolve()
      await Promise.resolve()
    })
    expect(snapshotCalls).toBe(2)
    // Android derives startup from the accepted snapshot without another IPC.
    expect(startupCalls).toBe(0)
    expect(container.querySelector('.shell')?.getAttribute('data-runtime-status')).toBe('sleeping')
    expect(container.querySelector<HTMLSelectElement>('#composerInstantSelect')?.disabled).toBe(false)
  })

  it('restarts hydration after stale initial success and failed reset recovery', async () => {
    vi.useFakeTimers()
    let snapshotCalls = 0
    let resolveInitial: (value: unknown) => void = () => undefined
    window.__TAURI_INTERNALS__ = {
      invoke: async (command) => {
        if (command === 'get_app_snapshot') {
          snapshotCalls += 1
          if (snapshotCalls === 1) return new Promise((resolve) => { resolveInitial = resolve })
          if (snapshotCalls <= 4) throw new Error('reset snapshot unavailable')
          return appSnapshot()
        }
        if (command === 'reset_session') return appSnapshot()
        if (command === 'get_startup_state') return readyStartupState()
        if (command === 'get_assistant_settings') return {
          instant: 'custom-sol-high', deep: 'custom-sol-high', review: 'custom-sol-high',
          deep_enabled: false, review_enabled: false, prefetch: false, completion: false,
        }
        if (command === 'get_ui_theme') return 'dark'
        if (command === 'get_ui_text_size') return 'medium'
        return null
      },
    }

    container = document.createElement('div')
    document.body.append(container)
    root = createRoot(container)
    await act(async () => { root?.render(<App />) })
    await act(async () => {
      container?.querySelector<HTMLButtonElement>('[aria-label="New Chat"]')?.click()
      await Promise.resolve()
      resolveInitial(appSnapshot())
      await Promise.resolve()
      await vi.advanceTimersByTimeAsync(2_000)
    })
    expect(snapshotCalls).toBeGreaterThanOrEqual(5)
    expect(container.textContent).not.toContain('Session recovery required')
    const composer = container.querySelector<HTMLTextAreaElement>('#promptComposer')
    if (composer === null) throw new Error('Missing composer')
    await act(async () => {
      const setter = Object.getOwnPropertyDescriptor(HTMLTextAreaElement.prototype, 'value')?.set
      setter?.call(composer, 'Ready after reset recovery')
      composer.dispatchEvent(new Event('input', { bubbles: true }))
    })
    expect(container.querySelector<HTMLButtonElement>('button[type="submit"]')?.disabled).toBe(false)
  })

  it('stops obsolete hydration retries after reset recovery succeeds', async () => {
    vi.useFakeTimers()
    let snapshotCalls = 0
    let rejectInitial: (reason?: unknown) => void = () => undefined
    window.__TAURI_INTERNALS__ = {
      invoke: async (command) => {
        if (command === 'get_app_snapshot') {
          snapshotCalls += 1
          if (snapshotCalls === 1) {
            return new Promise((_resolve, reject) => { rejectInitial = reject })
          }
          if (snapshotCalls === 2) return appSnapshot()
          throw new Error('obsolete initial hydration must not retry')
        }
        if (command === 'reset_session') return appSnapshot()
        if (command === 'get_startup_state') return readyStartupState()
        return null
      },
    }

    container = document.createElement('div')
    document.body.append(container)
    root = createRoot(container)
    await act(async () => { root?.render(<App />) })
    await act(async () => {
      container?.querySelector<HTMLButtonElement>('[aria-label="New Chat"]')?.click()
      await Promise.resolve()
      await Promise.resolve()
      await Promise.resolve()
    })
    expect(snapshotCalls).toBe(2)
    await act(async () => {
      rejectInitial(new Error('stale initial failure'))
      await Promise.resolve()
      await vi.advanceTimersByTimeAsync(1_000)
    })
    expect(snapshotCalls).toBe(2)
  })

  it('coalesces overlapping foreground control refreshes', async () => {
    let snapshotCalls = 0
    let resolveRefresh: (value: unknown) => void = () => undefined
    window.__TAURI_INTERNALS__ = {
      invoke: async (command) => {
        if (command === 'get_app_snapshot') {
          snapshotCalls += 1
          if (snapshotCalls === 1) return appSnapshot()
          if (snapshotCalls === 2) {
            return new Promise((resolve) => { resolveRefresh = resolve })
          }
          throw new Error('foreground events must share one refresh')
        }
        if (command === 'get_startup_state') return readyStartupState()
        return null
      },
    }

    container = document.createElement('div')
    document.body.append(container)
    root = createRoot(container)
    await act(async () => { root?.render(<App />) })
    for (let index = 0; index < 5; index += 1) {
      await act(async () => { await Promise.resolve() })
    }

    await act(async () => {
      window.dispatchEvent(new Event('focus'))
      window.dispatchEvent(new PageTransitionEvent('pageshow'))
      await Promise.resolve()
    })
    expect(snapshotCalls).toBe(2)

    await act(async () => {
      resolveRefresh(appSnapshot())
      await Promise.resolve()
      await Promise.resolve()
    })
    const composer = container.querySelector<HTMLTextAreaElement>('#promptComposer')
    if (composer === null) throw new Error('Missing composer')
    await act(async () => {
      const setter = Object.getOwnPropertyDescriptor(HTMLTextAreaElement.prototype, 'value')?.set
      setter?.call(composer, 'Ready after foreground refresh')
      composer.dispatchEvent(new Event('input', { bubbles: true }))
    })
    expect(container.querySelector<HTMLButtonElement>('button[type="submit"]')?.disabled).toBe(false)
  })

  it('retries one foreground refresh after failure', async () => {
    let snapshotCalls = 0
    let rejectRefresh: (reason?: unknown) => void = () => undefined
    window.__TAURI_INTERNALS__ = {
      invoke: async (command) => {
        if (command === 'get_app_snapshot') {
          snapshotCalls += 1
          if (snapshotCalls === 1 || snapshotCalls === 3) return appSnapshot()
          if (snapshotCalls === 2) {
            return new Promise((_resolve, reject) => { rejectRefresh = reject })
          }
          throw new Error('foreground retry must remain bounded')
        }
        if (command === 'get_startup_state') return readyStartupState()
        return null
      },
    }

    container = document.createElement('div')
    document.body.append(container)
    root = createRoot(container)
    await act(async () => { root?.render(<App />) })
    for (let index = 0; index < 5; index += 1) {
      await act(async () => { await Promise.resolve() })
    }

    await act(async () => {
      window.dispatchEvent(new Event('focus'))
      rejectRefresh(new Error('transient snapshot failure'))
      await Promise.resolve()
      await Promise.resolve()
      await Promise.resolve()
    })
    expect(snapshotCalls).toBe(3)

    const composer = container.querySelector<HTMLTextAreaElement>('#promptComposer')
    if (composer === null) throw new Error('Missing composer')
    await act(async () => {
      const setter = Object.getOwnPropertyDescriptor(HTMLTextAreaElement.prototype, 'value')?.set
      setter?.call(composer, 'Ready after queued retry')
      composer.dispatchEvent(new Event('input', { bubbles: true }))
    })
    expect(container.querySelector<HTMLButtonElement>('button[type="submit"]')?.disabled).toBe(false)
  })

  it('does not retry a foreground snapshot superseded by terminal reconciliation', async () => {
    let snapshotCalls = 0
    let requestId = ''
    let finishPrompt: (value: unknown) => void = () => undefined
    let resolveForeground: (value: unknown) => void = () => undefined
    window.__TAURI_INTERNALS__ = {
      createChannel: () => ({}),
      invoke: async (command, args) => {
        if (command === 'get_app_snapshot') {
          snapshotCalls += 1
          if (snapshotCalls === 1) return appSnapshot()
          if (snapshotCalls === 2) {
            return new Promise((resolve) => { resolveForeground = resolve })
          }
          if (snapshotCalls === 3) {
            return appSnapshot([canonicalTurn('2', '3', 'First prompt', 'First answer', requestId)])
          }
          throw new Error('a superseded foreground snapshot must not retry')
        }
        if (command === 'get_startup_state') return readyStartupState()
        if (command === 'submit_prompt') {
          requestId = (args as { requestId: string }).requestId
          return new Promise((resolve) => { finishPrompt = resolve })
        }
        return null
      },
    }

    container = document.createElement('div')
    document.body.append(container)
    root = createRoot(container)
    await act(async () => { root?.render(<App />) })
    for (let index = 0; index < 5; index += 1) {
      await act(async () => { await Promise.resolve() })
    }

    const composer = container.querySelector<HTMLTextAreaElement>('#promptComposer')
    if (composer === null) throw new Error('Missing composer')
    await act(async () => {
      const setter = Object.getOwnPropertyDescriptor(HTMLTextAreaElement.prototype, 'value')?.set
      setter?.call(composer, 'First prompt')
      composer.dispatchEvent(new Event('input', { bubbles: true }))
    })
    await act(async () => {
      container?.querySelector<HTMLButtonElement>('button[type="submit"]')?.click()
      await Promise.resolve()
      window.dispatchEvent(new Event('focus'))
      await Promise.resolve()
    })
    expect(snapshotCalls).toBe(2)

    const turn = canonicalTurn('2', '3', 'First prompt', 'First answer', requestId)
    await act(async () => {
      finishPrompt({ kind: 'completed', save_disposition: 'saved', turn })
      await Promise.resolve()
      await Promise.resolve()
      await Promise.resolve()
    })
    expect(snapshotCalls).toBe(3)
    await act(async () => {
      resolveForeground(appSnapshot())
      await Promise.resolve()
      await Promise.resolve()
    })
    expect(snapshotCalls).toBe(3)

    await act(async () => {
      const setter = Object.getOwnPropertyDescriptor(HTMLTextAreaElement.prototype, 'value')?.set
      setter?.call(composer, 'Second prompt')
      composer.dispatchEvent(new Event('input', { bubbles: true }))
    })
    expect(container.querySelector<HTMLButtonElement>('button[type="submit"]')?.disabled).toBe(false)
  })

  it('recovers stale controls when terminal snapshot reconciliation is exhausted', async () => {
    vi.useFakeTimers()
    let snapshotCalls = 0
    let requestId = ''
    let finishPrompt: (value: unknown) => void = () => undefined
    let resolveForeground: (value: unknown) => void = () => undefined
    window.__TAURI_INTERNALS__ = {
      createChannel: () => ({}),
      invoke: async (command, args) => {
        if (command === 'get_app_snapshot') {
          snapshotCalls += 1
          if (snapshotCalls === 1) return appSnapshot()
          if (snapshotCalls === 2) {
            return new Promise((resolve) => { resolveForeground = resolve })
          }
          if (snapshotCalls >= 3 && snapshotCalls <= 5) {
            throw new Error('terminal snapshot unavailable')
          }
          if (snapshotCalls === 6) return appSnapshot()
          throw new Error('control recovery must remain bounded')
        }
        if (command === 'get_startup_state') return readyStartupState()
        if (command === 'submit_prompt') {
          requestId = (args as { requestId: string }).requestId
          return new Promise((resolve) => { finishPrompt = resolve })
        }
        return null
      },
    }

    container = document.createElement('div')
    document.body.append(container)
    root = createRoot(container)
    await act(async () => { root?.render(<App />) })
    for (let index = 0; index < 5; index += 1) {
      await act(async () => { await Promise.resolve() })
    }

    const composer = container.querySelector<HTMLTextAreaElement>('#promptComposer')
    if (composer === null) throw new Error('Missing composer')
    await act(async () => {
      const setter = Object.getOwnPropertyDescriptor(HTMLTextAreaElement.prototype, 'value')?.set
      setter?.call(composer, 'Fallback prompt')
      composer.dispatchEvent(new Event('input', { bubbles: true }))
    })
    await act(async () => {
      container?.querySelector<HTMLButtonElement>('button[type="submit"]')?.click()
      await Promise.resolve()
      window.dispatchEvent(new Event('focus'))
      await Promise.resolve()
    })
    expect(snapshotCalls).toBe(2)

    const turn = canonicalTurn('4', '5', 'Fallback prompt', 'Fallback answer', requestId)
    await act(async () => {
      finishPrompt({ kind: 'completed', save_disposition: 'saved', turn })
      await Promise.resolve()
      await vi.advanceTimersByTimeAsync(750)
    })
    expect(snapshotCalls).toBe(5)

    await act(async () => {
      resolveForeground(appSnapshot())
      await Promise.resolve()
      await Promise.resolve()
      await Promise.resolve()
    })
    expect(snapshotCalls).toBe(6)
    await act(async () => {
      const setter = Object.getOwnPropertyDescriptor(HTMLTextAreaElement.prototype, 'value')?.set
      setter?.call(composer, 'Ready after fallback recovery')
      composer.dispatchEvent(new Event('input', { bubbles: true }))
    })
    expect(container.querySelector<HTMLButtonElement>('button[type="submit"]')?.disabled).toBe(false)
    vi.useRealTimers()
  })
})

function capabilities(): Array<Record<string, unknown>> {
  return ['custom_provider', 'opencode', 'local_fast', 'local_quality', 'qwen_prediction', 'wake_word', 'vad', 'parakeet', 'tts', 'deep', 'review']
    .map((id) => ({
      id,
      state: id === 'custom_provider' ? 'available' : 'not_configured',
      reason: id === 'custom_provider' ? 'Ready' : 'Unavailable on Android',
      actual_provider: null,
    }))
}

function appSnapshot(transcript: readonly Record<string, unknown>[] = []): Record<string, unknown> {
  return {
    session_id: '1',
    unsaved_result: null,
    runtime_phase: 'sleeping',
    transcript,
    active_request: null,
    capabilities: capabilities(),
    model_options: [
      { id: 'custom-sol-high', label: 'Sol High', available: true, unavailable_reason: null },
      { id: 'custom-luna6-low', label: 'Luna Low', available: true, unavailable_reason: null },
    ],
    preferences: {
      instant: 'custom-sol-high',
      deep: 'custom-sol-high',
      review: 'custom-sol-high',
      deep_enabled: false,
      review_enabled: false,
      prefetch: false,
      completion: false,
      response_profile: 'fast',
      tts_enabled: false,
      ui_theme: 'dark',
      ui_text_size: 'medium',
    },
  }
}

function canonicalTurn(
  userId: string,
  answerId: string,
  prompt: string,
  answer: string,
  requestId: string,
): Record<string, unknown> {
  return {
    request_id: requestId,
    execution_id: { session_id: '1', generation: answerId },
    user: { id: userId, role: 'user', content: { kind: 'text', text: prompt } },
    answer: { id: answerId, role: 'assistant', content: { kind: 'text', text: answer } },
    final_stage: 'instant',
  }
}

function readyStartupState(): Record<string, unknown> {
  return {
    kind: 'ready',
    cue_asset_paths: { start_listening: 'start.wav', stop_listening: 'stop.wav' },
    runtime_phase: 'sleeping',
    voice_input_available: false,
    voice_input_error: 'Voice input is unavailable on Android',
    silence_timeout_ms: 1500,
    selected_response_profile: 'fast',
    supported_response_profiles: [],
    prompt_cancellation_available: true,
    tts_enabled: false,
    tts_output_gain_db: 3,
    capabilities: capabilities(),
  }
}

async function navigateSettings(container: HTMLElement, page: string): Promise<void> {
  const row = container.querySelector<HTMLButtonElement>(`[data-settings-page="${page}"]`)
  if (row === null) throw new Error(`Missing Settings row: ${page}`)
  await act(async () => { row.click() })
}

async function backToSettings(container: HTMLElement): Promise<void> {
  await act(async () => {
    container.querySelector<HTMLButtonElement>('[aria-label="Back to settings"]')!.click()
    if (vi.isFakeTimers()) await vi.advanceTimersByTimeAsync(0)
    else await Promise.resolve()
  })
}
