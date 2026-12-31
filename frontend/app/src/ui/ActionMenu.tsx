import { useRef } from 'react'
import type { ReactNode } from 'react'
import { ControlIcon } from '../components/ControlIcon'

/** A disclosure of ordinary actions, preserving native Tab navigation. */
export function ActionMenu({ children }: {
  readonly children: ReactNode
}) {
  const details = useRef<HTMLDetailsElement>(null)
  const close = () => { if (details.current) details.current.open = false }
  return <details className="ui-action-menu" ref={details} onBlur={(event) => {
    // A child dialog restores focus to its invoker; keep that invoker visible.
    const childDialogOpen = event.currentTarget.querySelector('[aria-haspopup="dialog"][aria-expanded="true"]') !== null
    if (!childDialogOpen && event.relatedTarget instanceof Node && !event.currentTarget.contains(event.relatedTarget)) close()
  }} onKeyDown={(event) => {
    if (event.key !== 'Escape' || !details.current?.open) return
    event.preventDefault()
    event.stopPropagation()
    close()
    details.current.querySelector('summary')?.focus()
  }}>
    <summary role="button" aria-label="More actions" className="ui-button ui-button--text ui-icon-button">
      <ControlIcon kind="more" />
    </summary>
    <div className="ui-action-menu__panel" role="group" aria-label="Additional actions">{children}</div>
  </details>
}
