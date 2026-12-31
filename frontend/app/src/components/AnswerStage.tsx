import { CopyableMessageText } from './CopyableMessageText'
import { Disclosure } from '../ui/controls'
import type { ReactNode } from 'react'
import { isCoreWhitespaceOnly } from '../lib/wire'
import { answerBody, type SourceLink as AnswerSource } from '../lib/answerSources'
export type { SourceLink as AnswerSource } from '../lib/answerSources'

export type AnswerStageName = 'instant' | 'deep' | 'review'
export type AnswerStageStatus =
  | 'queued'
  | 'running'
  | 'completed'
  | 'kept'
  | 'corrected'
  | 'cancelled'
  | 'failed'
  | 'stale'

export interface AnswerStageStatusEntry {
  readonly stage: AnswerStageName
  readonly status: AnswerStageStatus
  readonly detail?: string
}

export interface AnswerPriorVersion {
  readonly id: string
  readonly text: string
  readonly label?: string
}

export interface AnswerStageProps {
  readonly answer: string
  readonly contentKind?: import('../types/chat').MessageContentKind
  readonly stages: readonly AnswerStageStatusEntry[]
  readonly priorVersions?: readonly AnswerPriorVersion[]
  readonly sources?: readonly AnswerSource[]
  readonly className?: string
  readonly compact?: boolean
  readonly thinkingStatus?: string
  readonly copyLabel?: string
  readonly footer?: ReactNode
}

const stageLabels: Record<AnswerStageName, string> = {
  instant: 'Instant',
  deep: 'Deep',
  review: 'Review',
}

const statusLabels: Record<AnswerStageStatus, string> = {
  queued: 'queued',
  running: 'running',
  completed: 'completed',
  kept: 'kept',
  corrected: 'corrected',
  cancelled: 'cancelled',
  failed: 'failed',
  stale: 'stale',
}

export function AnswerStage({ answer, contentKind = 'text', stages, priorVersions = [], sources = [], className, compact = false, thinkingStatus, copyLabel, footer }: AnswerStageProps) {
  const rootClassName = className === undefined ? 'answer-stage' : `answer-stage ${className}`
  const stageDetails = stages.filter(({ detail }) => typeof detail === 'string' && detail.trim() !== '')
  const hasDetails = sources.length > 0 || stageDetails.length > 0 || priorVersions.length > 0
  const visibleStages = compact ? stages.filter(({ stage }) => stage !== 'instant') : stages
  const pending = stages.some(({ status }) => status === 'queued' || status === 'running')
  const body = pending ? answer : answerBody(answer, sources)

  return (
    <section className={rootClassName} aria-label={contentKind === 'refusal' ? 'Assistant refusal' : compact ? 'Assistant answer' : 'Current answer'} data-content-kind={contentKind}>
      {!compact || contentKind === 'refusal' ? <h2>{contentKind === 'refusal' ? 'Assistant refusal' : 'Current answer'}</h2> : null}
      {copyLabel && !isCoreWhitespaceOnly(answer)
        ? <CopyableMessageText className="answer-stage__answer" text={body} label={copyLabel} sources={sources} />
        : <p className="answer-stage__answer">{isCoreWhitespaceOnly(answer) ? pending ? <span className="message__thinking message__status-pill">{thinkingStatus ?? 'Thinking…'}</span> : 'No response was returned.' : body}</p>}
      {footer}
      {!compact || visibleStages.length > 0 ? <ul className="answer-stage__statuses" aria-label="Answer stage status">
         {visibleStages.map(({ stage, status }, index) => (
          <li key={`${stage}-${status}-${index}`} data-stage={stage} data-status={status}>
            <span>{stageLabels[stage]}</span>
            <span aria-label={`${stageLabels[stage]} status: ${statusLabels[status]}`}>
              {statusLabels[status]}
            </span>
          </li>
        ))}
      </ul> : null}

      {hasDetails ? <Disclosure className="answer-stage__details" title={sources.length > 0 ? `Sources (${sources.length})` : 'Answer details'}>
        {sources.length === 0 ? null : <ul className="answer-stage__sources" aria-label="Sources">
          {sources.map((source, index) => <li key={`${source.url}-${index}`}><a href={source.url} target="_blank" rel="noreferrer">{source.title}</a></li>)}
        </ul>}
         {stageDetails.length === 0 ? null : <section aria-label="Stage details">
           {stageDetails.map(({ stage, status, detail }, index) => <p key={`${stage}-${status}-${index}`}><strong>{stageLabels[stage]} ({statusLabels[status]}):</strong> {detail ?? ''}</p>)}
        </section>}
        {priorVersions.length === 0 ? null : <section aria-label="Prior answer versions">
          <ol>
            {priorVersions.map(({ id, text, label }) => (
              <li key={id}>
                <h3>{label ?? `Version ${id}`}</h3>
                <p>{text}</p>
              </li>
            ))}
          </ol>
        </section>}
      </Disclosure> : null}
    </section>
  )
}
