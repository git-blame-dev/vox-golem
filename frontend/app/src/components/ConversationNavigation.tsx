import { AndroidVoiceSecondaryControls } from './AndroidVoiceControls'
import { type ReactNode, useLayoutEffect, useRef, useState } from 'react'
import { usePresentation } from '../sessionPolicy'
import type { SessionViewProps } from '../sessionPolicy'
import { Button, IconButton } from '../ui/controls'
import { ControlIcon } from './ControlIcon'
import { CONVERSATIONS_PANEL_ID } from '../lib/conversationNavigation'

export function ConversationNavigation({ session, view, settings, copy }: SessionViewProps & { settings: ReactNode; copy: ReactNode }) {
  const { androidAssistant, androidConversationId, voiceNotesOpen, shortcutStaging, resetPending, promptState, androidVoiceActive,
    headPagePending, conversationPagePending, snapshotControlsFresh } = usePresentation(session, view, 'toolbar')
  const [open, setOpen] = useState(false)
  const traversal = useRef<'idle' | 'closing' | 'reopen'>('idle')
  const dialog = useRef<HTMLDialogElement>(null)
  const trigger = useRef<HTMLButtonElement>(null)
  const visible = open && !view.navigation.settingsOpen
  useLayoutEffect(() => {
    const panel = dialog.current
    if (!visible || !panel) return
    panel.showModal()
    panel.querySelector<HTMLButtonElement>('[data-continuation]:enabled, [aria-current="true"]:enabled')?.focus()
    return () => panel.close()
  }, [visible])
  useLayoutEffect(() => {
    if (!open) return
    const fallback = trigger.current
    // Give WebView Back one local entry, leaving Settings and the chat route intact.
    const token = crypto.randomUUID()
    window.history.pushState({ ...window.history.state, voxgolemChats: token }, '')
    const back = () => { if (window.history.state?.voxgolemChats !== token) setOpen(false) }
    window.addEventListener('popstate', back)
    return () => {
      window.removeEventListener('popstate', back)
      if (window.history.state?.voxgolemChats === token) {
        traversal.current = 'closing'
        window.addEventListener('popstate', () => {
          if (traversal.current === 'reopen') setOpen(true)
          traversal.current = 'idle'
        }, { once: true })
        window.history.back()
      }
      fallback?.focus()
    }
  }, [open])
  const disabled = shortcutStaging || resetPending || promptState !== 'idle' || androidVoiceActive || headPagePending || !snapshotControlsFresh
  const select = (command: 'select_conversation' | 'select_conversation_head', id: string) => {
    setOpen(false)
    if (voiceNotesOpen) view.actions.setVoiceNotesOpen(false)
    if (command === 'select_conversation' && id === androidConversationId) return
    void view.actions.selectAndroidConversation(command, id)
  }
  return <>
    <IconButton ref={trigger} className="navigation-trigger" label="Open navigation" aria-haspopup="dialog"
      aria-controls={CONVERSATIONS_PANEL_ID} aria-expanded={visible} onClick={() => {
        if (traversal.current === 'idle') setOpen(true)
        else traversal.current = 'reopen'
      }}>
      <ControlIcon kind="menu" />
    </IconButton>
    <dialog ref={dialog} id={CONVERSATIONS_PANEL_ID} aria-label="Navigation" className="navigation-drawer"
      onKeyDown={(event) => {
        if (event.key !== 'Escape') return
        event.stopPropagation() // The session also uses Escape to cancel a running prompt.
        event.preventDefault()
        setOpen(false)
      }}
      onCancel={(event) => { event.preventDefault(); setOpen(false) }}
      onClick={(event) => { if (event.target === event.currentTarget) setOpen(false) }}>
      <div className="navigation-drawer__content">
        <div className="navigation-drawer__list">
          <div className="navigation-drawer__actions">
            <IconButton label={voiceNotesOpen ? 'Chat' : 'Voice notes'} onClick={() => {
              setOpen(false)
              view.actions.setVoiceNotesOpen(!voiceNotesOpen)
            }}>
              <ControlIcon kind={voiceNotesOpen ? 'conversation' : 'notes'} />
            </IconButton>
            {!voiceNotesOpen ? <AndroidVoiceSecondaryControls /> : null}
            {copy}
          </div>
          {open && androidAssistant !== null ? <>
            <h3>Chats</h3>
            {androidAssistant.branchCount > 0 ? <section aria-labelledby="continuation-title">
              <h3 id="continuation-title">Choose continuation</h3>
              {androidAssistant.branchChoices.map((head, index) => <Button key={head} data-continuation="" value={head}
                variant="text" className="navigation-drawer__row" disabled={disabled}
                onClick={() => select('select_conversation_head', head)}>Continuation {index + 1}</Button>)}
              {androidAssistant.branchOffset < androidAssistant.branchCount ? <Button disabled={disabled}
                onClick={() => void view.actions.loadMoreAndroidHeads()}>{headPagePending ? 'Loading continuations…' : 'More continuations'}</Button> : null}
            </section> : null}
            {androidAssistant.conversations.length === 0 ? <p>No saved chats yet</p> : null}
            {androidAssistant.conversations.map(({ id, title }) => {
              const current = id === androidConversationId
              return <Button key={id} value={id} className="navigation-drawer__row" variant={current ? 'tonal' : 'text'}
                aria-current={current || undefined} disabled={disabled} onClick={() => select('select_conversation', id)}>
                <span>{title}</span>{current ? <ControlIcon kind="check" /> : null}
              </Button>
            })}
            {androidAssistant.conversationOffset < androidAssistant.conversationCount ? <Button disabled={conversationPagePending || disabled}
              onClick={() => void view.actions.loadMoreAndroidConversations()}>{conversationPagePending ? 'Loading conversations…' : 'More conversations'}</Button> : null}
          </> : null}
        </div>
        {settings}
      </div>
    </dialog>
  </>
}
