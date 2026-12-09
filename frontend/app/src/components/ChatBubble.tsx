import { useSyncExternalStore } from 'react'
import { formatTextWithSources, useClipboardFeedback } from '../lib/useClipboardFeedback'
import type { JSX } from 'react'
import type { FrontendSession } from '../FrontendSession'
import type { TranscriptMessage } from '../types/chat'
import { isTranscriptMessage } from '../types/chat'
import { duration } from '../lib/duration'
import { turnObservationAttributes } from '../turnObservation'
import { ControlIcon } from './ControlIcon'
import { isCoreWhitespaceOnly } from '../lib/wire'
import { CopyableMessageText } from './CopyableMessageText'

interface ChatBubbleProps {
  readonly message: TranscriptMessage
}

export function MessageFooter({ timingLabel }: { readonly timingLabel: string | null }): JSX.Element | null {
  if (timingLabel === null) return null
  return <footer className="message__footer">
    <small className="conversation__timings" data-custom-direct-timings="true">{timingLabel}</small>
  </footer>
}

export function CopyConversationButton({ session, disabled = false }: { readonly session: FrontendSession; readonly disabled?: boolean }): JSX.Element {
  const messages = useSyncExternalStore(session.subscribe, session.getMessagesSnapshot, session.getMessagesSnapshot)
  const { copied, copy } = useClipboardFeedback()
  const exportable = messages.filter(
    (m) => isTranscriptMessage(m) && (m.role === 'user' || m.role === 'assistant') && m.content.trim().length > 0,
  )
  const canExport = !disabled && exportable.length > 0
  const label = copied ? 'Copied conversation' : 'Copy conversation'
  return (
    <button
      type="button"
      className="shell__control shell__icon-control shell__export-conversation"
      aria-label={label}
      title={label}
      disabled={!canExport}
      data-copied={copied ? 'true' : undefined}
      onClick={() => {
        if (!canExport) return
        const formatted = exportable
          .map((m) => `${m.role === 'user' ? 'User' : 'Assistant'}:\n${formatTextWithSources(m.content.trim(), m.answerStage?.sources)}`)
          .join('\n\n')
        void copy(formatted)
      }}
    >
      <ControlIcon kind={copied ? 'check' : 'copy'} />
    </button>
  )
}

export function ChatBubble({ message }: ChatBubbleProps): JSX.Element {
  const isAssistantWaiting = message.role === 'assistant' && message.content.length === 0
  const timings = message.role === 'assistant' ? message.customDirectTimings : undefined
  const timingLabel = timings === undefined
    ? null
    : duration(timings.firstTextMs)
  const canCopy = (message.role === 'user' || message.role === 'assistant') && !isCoreWhitespaceOnly(message.content)
  return (
    <article className={`message message--${message.role}`} {...turnObservationAttributes(message)}>
      {canCopy
        ? <CopyableMessageText className="message__content" text={message.content} label={message.role === 'user' ? 'Copy prompt' : 'Copy response'} sources={message.answerStage?.sources} />
        : <p className="message__content">
          {isAssistantWaiting ? <span className="message__thinking message__status-pill">{message.thinkingStatus ?? 'Thinking…'}</span> : message.content}
        </p>}
      <MessageFooter timingLabel={timingLabel} />
    </article>
  )
}
