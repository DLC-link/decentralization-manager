// Small shared pieces for the pages.
import { useState, type ReactNode } from 'react'

import { shortHex } from './format'

/** Shows a long hex string shortened, with the full value on hover. */
export function Hex({ value }: { value: string }) {
  return (
    <code title={value} className="hex">
      {shortHex(value)}
    </code>
  )
}

/** Shows a participant id as its name plus a shortened namespace. */
export function Uid({ value }: { value: string }) {
  const [name, namespace] = value.split('::')
  if (namespace === undefined) return <Hex value={value} />
  return (
    <span title={value} className="uid">
      <span>
        {name}
        <span className="muted">::</span>
      </span>
      <Hex value={namespace} />
    </span>
  )
}

/** Shows a party id as its name plus a shortened namespace. */
export function PartyId({ value }: { value: string }) {
  const [hint, namespace] = value.split('::')
  return (
    <span title={value}>
      <strong>{hint}</strong>::<Hex value={namespace ?? ''} />
    </span>
  )
}

/**
 * Runs an action and shows its error under the children. Each action button
 * on a page goes through this, so a failed check always shows its reason.
 */
export function useAction(): [string | null, (action: () => unknown) => Promise<void>] {
  const [error, setError] = useState<string | null>(null)
  const run = async (action: () => unknown) => {
    setError(null)
    try {
      await action()
    } catch (e) {
      setError(e instanceof Error ? e.message : String(e))
    }
  }
  return [error, run]
}

export function ErrorText({ error }: { error: string | null }) {
  return error ? <Notice kind="failed">{error}</Notice> : null
}

export function Section({ title, children }: { title: string; children: ReactNode }) {
  return (
    <section>
      <h2>{title}</h2>
      {children}
    </section>
  )
}

/**
 * What a status square says. A lime check means success, a red cross a
 * failure, a yellow exclamation mark a warning and a dash a stop. A solid
 * square is in progress or done, and an outline is not yet. The shapes differ
 * too, so colour is never the only sign.
 */
export type StatusKind = 'ok' | 'failed' | 'warning' | 'stopped' | 'solid' | 'pending'

const GLYPH: Partial<Record<StatusKind, string>> = {
  ok: 'M5.5 10.5 8.5 13.5 14.5 7',
  failed: 'M7 7 13 13 M13 7 7 13',
  warning: 'M10 5.5 V11 M10 13 V15',
  stopped: 'M6.5 10 H13.5',
}

/** A status square. Without a label it is decoration, and the text beside it says the status. */
export function StatusMark({ kind, label }: { kind: StatusKind; label?: string }) {
  return (
    <svg
      className="mark"
      viewBox="0 0 20 20"
      data-status-mark={kind}
      role={label ? 'img' : undefined}
      aria-label={label}
      aria-hidden={label ? undefined : true}
    >
      <rect x={1} y={1} width={18} height={18} />
      {GLYPH[kind] && <path d={GLYPH[kind]} />}
    </svg>
  )
}

/** A status square with its label. */
export function Status({ kind, children }: { kind: StatusKind; children: ReactNode }) {
  return (
    <span className="status">
      <StatusMark kind={kind} />
      <span>{children}</span>
    </span>
  )
}

/**
 * A warning, an error or a stop, after its status square. Inside a label it
 * is a span, since a label holds no paragraph.
 */
export function Notice({ kind, inline, children }: { kind: StatusKind; inline?: boolean; children: ReactNode }) {
  const Tag = inline ? 'span' : 'p'
  return (
    <Tag className="notice">
      <StatusMark kind={kind} />
      <span>{children}</span>
    </Tag>
  )
}

type Member = { key: string; name: string; done: boolean }

/**
 * Signatures or approvals, one square per member, as in the DecMan frontend.
 * A solid square is a member who has signed or approved, and an outline is
 * one still to come. A check follows once `threshold` of them have. `verb`
 * says what they do, such as "signed".
 */
export function Confirmations({
  label,
  members,
  threshold,
  verb,
}: {
  label?: string
  members: Member[]
  threshold: number
  verb: string
}) {
  const count = members.filter((m) => m.done).length
  const met = count >= threshold
  // The members who are in come first, so the squares fill up from the left.
  const ordered = [...members.filter((m) => m.done), ...members.filter((m) => !m.done)]
  return (
    <div className="confirmations">
      {label && <span className="muted">{label}</span>}
      <span className="squares">
        {ordered.map((m) => {
          const text = m.done ? `${m.name} ${verb}` : `${m.name} has not ${verb}`
          return (
            <span key={m.key} title={text}>
              <StatusMark kind={m.done ? 'solid' : 'pending'} label={text} />
            </span>
          )
        })}
      </span>
      <span className="status">
        {met && <StatusMark kind="ok" />}
        <span>{met ? `Enough ${verb} (${threshold} of ${threshold})` : `${count} of ${threshold} ${verb}`}</span>
      </span>
    </div>
  )
}

const ICON_PATHS = {
  wallet: 'M2 6.5H18V17H2Z M3.5 6.5 14.5 3V6.5 M13 11.75H15.5',
  plus: 'M10 3V17 M3 10H17',
  signature: 'M4.5 15.5V12.5L13 4 16 7 7.5 15.5Z M2.5 18H17.5',
  party: 'M4 4H9V9H4Z M13 6H17V10H13Z M2 16V13H11V16 M14 13H18V16',
  request: 'M5 15V4H15V15 M3 15H17 M8.5 18H11.5',
  clock: 'M17.5 10A7.5 7.5 0 1 1 2.5 10 7.5 7.5 0 1 1 17.5 10Z M10 5.5V10H13.5',
  key: 'M2.5 7H8.5V13H2.5Z M8.5 10H17.5 M14.5 10V13 M17.5 10V13',
  gear: 'M2 6H11 M15 6H18 M11 4H15V8H11Z M2 14H5 M9 14H18 M5 12H9V16H5Z',
} as const

export type IconName = keyof typeof ICON_PATHS

/** A line icon on a 20px grid with square corners, as in the DecMan frontend. */
export function Icon({ name }: { name: IconName }) {
  return (
    <svg className="icon" viewBox="0 0 20 20" aria-hidden="true">
      <path d={ICON_PATHS[name]} />
    </svg>
  )
}

/** A square with a name's first letter. */
export function Avatar({ name }: { name: string }) {
  return (
    <span className="avatar" aria-hidden="true">
      {name.trim().charAt(0).toUpperCase() || '?'}
    </span>
  )
}

/** A name with its avatar in front, and `title` on hover. */
export function Person({ name, title }: { name: string; title?: string }) {
  return (
    <span className="person" title={title}>
      <Avatar name={name} />
      {name}
    </span>
  )
}

const STEP: Record<'done' | 'current' | 'failed' | 'todo', [StatusKind, string]> = {
  done: ['ok', 'Done'],
  current: ['solid', 'Current step'],
  failed: ['failed', 'Failed'],
  todo: ['pending', 'Not yet'],
}

/** Steps as squares. Steps before `current` are done; `failed` marks the current one as failed. */
export function Stepper({ steps, current, failed }: { steps: string[]; current: number; failed?: boolean }) {
  return (
    <ol className="stepper">
      {steps.map((step, index) => {
        const state = index < current ? 'done' : index === current ? (failed ? 'failed' : 'current') : 'todo'
        const [kind, label] = STEP[state]
        return (
          <li key={step} className={state}>
            <StatusMark kind={kind} label={label} />
            {step}
          </li>
        )
      })}
    </ol>
  )
}

export function EmptyState({ icon, children }: { icon: IconName; children: ReactNode }) {
  return (
    <div className="empty">
      <Icon name={icon} />
      <p>{children}</p>
    </div>
  )
}
