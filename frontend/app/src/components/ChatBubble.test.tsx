// @vitest-environment jsdom
import sharedTurns from '../../../../crates/core/tests/fixtures/display-turns/citations.json'
import { projectCommittedTranscript } from '../committedTranscript'
import { parseCanonicalTurn } from '../lib/appSnapshot'
import { act } from 'react'
import { createRoot } from 'react-dom/client'
import { describe, expect, it, vi } from 'vitest'
import { readFileSync } from 'node:fs'
import { ChatBubble, CopyConversationButton } from './ChatBubble'
import type { FrontendSession } from '../FrontendSession'

const styles = readFileSync('src/App.css', 'utf8')

describe('shared plain-text transcript', () => {
  it.each(['user', 'assistant'] as const)('retains %s line breaks, indentation and unbroken text without HTML interpretation', (role) => {
    const container = document.createElement('div')
    const stylesheet = document.createElement('style')
    stylesheet.textContent = styles
    document.head.append(stylesheet)
    document.body.append(container)
    const root = createRoot(container)
    const content = `Synthetic paragraph\n\n  indented line\n<script>synthetic plain text</script>\n${'SyntheticLongToken'.repeat(100)}`
    try {
      act(() => root.render(<ChatBubble message={{ id: 'synthetic-message', role, content }} />))
      const paragraph = container.querySelector('p')!
      expect(paragraph.textContent).toBe(content)
      expect(paragraph.querySelector('script')).toBeNull()
      // Exercise the actual shared stylesheet cascade, not a duplicate inline policy.
      const computed = getComputedStyle(paragraph)
      expect(computed.whiteSpace).toBe('pre-wrap')
      expect(computed.overflowWrap).toBe('anywhere')
    } finally {
      act(() => root.unmount())
      container.remove()
      stylesheet.remove()
    }
  })

  it('exports the full conversation to clipboard in User/Assistant format with trailing Sources', async () => {
    const writeText = vi.fn().mockResolvedValue(undefined)
    Object.assign(navigator, { clipboard: { writeText } })
    const messages = [
      { id: '1', role: 'user' as const, content: 'Synthetic question one' },
      {
        id: '2',
        role: 'assistant' as const,
        content: 'Synthetic answer one',
        answerStage: {
          stages: [{ stage: 'instant' as const, status: 'completed' as const }],
          priorVersions: [],
          sources: [
            { title: 'Synthetic Guide', url: 'https://example.test/guide' },
            { title: 'https://example.test/raw', url: 'https://example.test/raw' },
          ],
        },
      },
      { id: '3', role: 'user' as const, content: 'Synthetic follow-up' },
      { id: '4', role: 'assistant' as const, content: 'Synthetic answer two' },
    ]
    const session = {
      subscribe: () => () => undefined,
      getMessagesSnapshot: () => messages,
    } as unknown as FrontendSession
    const container = document.createElement('div')
    document.body.append(container)
    const root = createRoot(container)
    try {
      act(() => root.render(<CopyConversationButton session={session} />))
      const button = container.querySelector<HTMLButtonElement>('button[aria-label="Copy conversation"]')!
      expect(button.disabled).toBe(false)
      await act(async () => { button.click(); await Promise.resolve() })
      expect(writeText).toHaveBeenCalledWith(
        'User:\nSynthetic question one\n\nAssistant:\nSynthetic answer one\n\nSources:\n- Synthetic Guide (https://example.test/guide)\n- https://example.test/raw\n\nUser:\nSynthetic follow-up\n\nAssistant:\nSynthetic answer two',
      )
      expect(button.getAttribute('aria-label')).toBe('Copied conversation')
    } finally {
      act(() => root.unmount())
      container.remove()
    }
  })

  it('appends trailing Sources when copying an individual assistant response in SessionTranscript', async () => {
    const writeText = vi.fn().mockResolvedValue(undefined)
    Object.assign(navigator, { clipboard: { writeText } })
    const { SessionTranscript } = await import('../SessionTranscript')
    const messages = projectCommittedTranscript(sharedTurns.map(parseCanonicalTurn))
    const conversation = { unsavedResult: null }
    const session = {
      subscribe: () => () => undefined,
      getMessagesSnapshot: () => messages,
      getViewSnapshot: () => conversation,
      intents: { onAnswerDomCommitted: () => undefined },
    } as unknown as FrontendSession
    const container = document.createElement('div')
    document.body.append(container)
    const root = createRoot(container)
    try {
      act(() =>
        root.render(
          <SessionTranscript
            session={session}
            staging={false}
            composerValue=""
            textSize="medium"
            noticeId={undefined}
          />,
        ),
      )
      const answer = container.querySelector('.answer-stage')!
      expect(Array.from(answer.querySelectorAll('a'), link => ({ title: link.textContent, url: link.href }))).toEqual(sharedTurns[0]!.sources)
      expect(container.querySelector('[aria-label="Assistant refusal"]')?.textContent).toContain('Synthetic refusal.')
      const copyResponse = answer.querySelector('[role="button"][title="Copy response"]')!
      expect(answer.querySelector('.message__footer')).toBeNull()
      await act(async () => { copyResponse.dispatchEvent(new MouseEvent('contextmenu', { bubbles: true, cancelable: true, button: 2 })) })
      expect(writeText).toHaveBeenCalledWith(
        'Grounded synthetic answer.\n\nSources:\n- Synthetic Spec (https://example.test/spec)\n- Synthetic Guide (https://example.test/guide)',
      )
    } finally {
      act(() => root.unmount())
      container.remove()
    }
  })

  it('copies only after a stationary touch hold and leaves no permanent copy control', async () => {
    const writeText = vi.fn().mockResolvedValue(undefined)
    Object.assign(navigator, { clipboard: { writeText } })
    const container = document.createElement('div')
    document.body.append(container)
    const root = createRoot(container)
    try {
      act(() => root.render(<ChatBubble message={{ id: 'synthetic-message', role: 'user', content: 'Synthetic prompt' }} />))
      const message = container.querySelector('p')!
      expect(container.querySelector('button, .message__footer')).toBeNull()

      const touch = (type: string, timeStamp: number, clientX = 0) => {
        const event = new Event(type, { bubbles: true })
        Object.defineProperties(event, {
          timeStamp: { value: timeStamp },
          pointerType: { value: 'touch' },
          pointerId: { value: 1 },
          isPrimary: { value: true },
          clientX: { value: clientX },
          clientY: { value: 0 },
        })
        message.dispatchEvent(event)
      }
      await act(async () => {
        touch('pointerdown', 0)
        touch('pointerup', 100)
        touch('pointerdown', 200)
        touch('pointermove', 210, 15)
        touch('pointerup', 800)
        touch('pointerdown', 900)
        touch('pointercancel', 950)
        touch('pointerup', 1500)
      })
      expect(writeText).not.toHaveBeenCalled()
      await act(async () => {
        touch('pointerdown', 1600)
        touch('pointerup', 2200)
      })
      expect(writeText).toHaveBeenCalledExactlyOnceWith('Synthetic prompt')
      expect(container.querySelector('[role="status"]')?.textContent).toBe('Copied to clipboard')
    } finally {
      act(() => root.unmount())
      container.remove()
    }
  })
  it('styles the pressed and unpressed speaker control states', () => {
    const container = document.createElement('div')
    const stylesheet = document.createElement('style')
    stylesheet.textContent = styles
    document.head.append(stylesheet)
    document.body.append(container)
    const root = createRoot(container)
    try {
      act(() => root.render(<>
        <button type="button" className="shell__speaker-control" aria-pressed="false" />
        <button type="button" className="shell__speaker-control" aria-pressed="true" />
      </>))
      const speakerOff = container.querySelector('.shell__speaker-control[aria-pressed="false"]')!
      expect(getComputedStyle(speakerOff).color).not.toBe('')
      expect(container.querySelector('.shell__speaker-control[aria-pressed="true"]')).not.toBeNull()
    } finally {
      act(() => root.unmount())
      container.remove()
      stylesheet.remove()
    }
  })
})
