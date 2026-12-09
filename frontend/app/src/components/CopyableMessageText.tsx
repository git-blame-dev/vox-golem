import { useRef } from 'react'
import { formatTextWithSources, useClipboardFeedback } from '../lib/useClipboardFeedback'

const holdMs = 500
const movementLimit = 10

export function CopyableMessageText({ className, text, label, sources }: {
  readonly className: string
  readonly text: string
  readonly label: string
  readonly sources?: readonly { readonly url: string; readonly title: string }[] | undefined
}) {
  const { copied, copy } = useClipboardFeedback()
  const hold = useRef<{ id: number; x: number; y: number; startedAt: number } | null>(null)
  const copyMessage = () => { void copy(formatTextWithSources(text, sources)) }
  return <>
    <p className={`${className} message__copyable`} role="button" tabIndex={0}
      aria-label={`${label}. ${text}`}
      title={label}
      onPointerDown={(event) => {
        if (event.pointerType !== 'touch' || !event.isPrimary) {
          hold.current = null
          return
        }
        hold.current = { id: event.pointerId, x: event.clientX, y: event.clientY, startedAt: event.timeStamp }
      }}
      onPointerMove={(event) => {
        const start = hold.current
        if (start?.id === event.pointerId && Math.hypot(event.clientX - start.x, event.clientY - start.y) > movementLimit) hold.current = null
      }}
      onPointerCancel={() => { hold.current = null }}
      onLostPointerCapture={() => { hold.current = null }}
      onPointerUp={(event) => {
        const start = hold.current
        hold.current = null
        if (start?.id === event.pointerId && event.timeStamp - start.startedAt >= holdMs
          && Math.hypot(event.clientX - start.x, event.clientY - start.y) <= movementLimit) copyMessage()
      }}
      onContextMenu={(event) => {
        if (hold.current !== null || (event.nativeEvent as PointerEvent).pointerType === 'touch') {
          event.preventDefault()
          return
        }
        if (window.getSelection()?.toString()) return
        event.preventDefault()
        copyMessage()
      }}
      onClick={(event) => { if (event.detail === 0) copyMessage() }}
      onKeyDown={(event) => {
        if (event.key === 'Enter' || event.key === ' ') {
          event.preventDefault()
          if (!event.repeat) copyMessage()
        }
      }}
    >{text}</p>
    <span className={copied ? 'message__copy-status' : 'sr-only'} role="status">{copied ? 'Copied to clipboard' : ''}</span>
  </>
}
