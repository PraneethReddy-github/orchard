import {
  ArrowDownIcon,
  ArrowUpIcon,
  CheckSquareIcon,
  LinkIcon,
  LockKeyIcon,
  NoteIcon,
} from '@phosphor-icons/react'
import { useEffect, useRef, useState } from 'react'
import type { Acted } from '../bindings/Acted'
import type { Grant } from '../bindings/Grant'
import type { Handoff } from '../bindings/Handoff'
import type { Memo } from '../bindings/Memo'
import type { NoteKind } from '../bindings/NoteKind'
import type { Phone } from '../bindings/Phone'
import type { Request } from '../bindings/Request'
import { moment, time } from '../format'
import { t } from '../messages'
import { call, failureText, openNote } from '../service'

type Send = (request: Request) => Promise<boolean>

const icons = { text: NoteIcon, task: CheckSquareIcon, link: LinkIcon }

/** Short texts, tasks and links between this computer and phones. */
export function Notes(props: {
  notes: Memo[]
  phones: Phone[]
  send: Send
  onError: (text: string) => void
}) {
  const { notes, phones, send, onError } = props
  const possible = phones.filter((phone) => phone.rights.notes)
  const [kind, setKind] = useState<NoteKind>('text')
  const [text, setText] = useState('')
  const [chosen, setChosen] = useState<string>()
  const phone = possible.find((p) => p.id === chosen) ?? possible[0]
  if (!phone && notes.length === 0) return null
  return (
    <section aria-labelledby="notes" className="notes">
      <h2 id="notes">{t('notes.title')}</h2>
      {phone && (
        <form
          onSubmit={(event) => {
            event.preventDefault()
            void send({ method: 'send_note', params: { phone: phone.id, kind, text } }).then(
              (sent) => {
                if (sent) setText('')
              },
            )
          }}
        >
          <textarea
            aria-label={t('notes.text')}
            placeholder={t(`notes.hint.${kind}`)}
            rows={2}
            value={text}
            onChange={(event) => {
              setText(event.target.value)
            }}
          />
          <div className="actions start">
            <select
              aria-label={t('notes.kind')}
              value={kind}
              onChange={(event) => {
                setKind(event.target.value as NoteKind)
              }}
            >
              {(['text', 'task', 'link'] as const).map((each) => (
                <option key={each} value={each}>
                  {t(`notes.kind.${each}`)}
                </option>
              ))}
            </select>
            {possible.length > 1 && (
              <select
                aria-label={t('notes.phone')}
                value={phone.id}
                onChange={(event) => {
                  setChosen(event.target.value)
                }}
              >
                {possible.map((each) => (
                  <option key={each.id} value={each.id}>
                    {each.name}
                  </option>
                ))}
              </select>
            )}
            <button disabled={text.trim() === ''}>{t('notes.send', { phone: phone.name })}</button>
          </div>
        </form>
      )}
      <ul className="exchanges">
        {notes.map((note) => (
          <NoteRow
            key={note.id}
            note={note}
            phone={phones.find((p) => p.id === note.phone)?.name ?? ''}
            send={send}
            onError={onError}
          />
        ))}
      </ul>
    </section>
  )
}

function NoteRow(props: {
  note: Memo
  phone: string
  send: Send
  onError: (text: string) => void
}) {
  const { note, phone, send, onError } = props
  const { id, incoming, kind } = note
  const [copied, setCopied] = useState(false)
  // All of it, because the state has only the beginning of a long one.
  const [link, setLink] = useState('')
  const question = useRef<HTMLDialogElement>(null)
  const Icon = icons[kind]
  const Way = incoming ? ArrowDownIcon : ArrowUpIcon
  const isOpen = note.done === null

  async function withText(then: (text: string) => void | Promise<void>) {
    try {
      const reply = await call({ method: 'note_text', params: { id } })
      if (reply.kind === 'note_text') await then(reply.data.text)
    } catch (reason) {
      onError(failureText(reason))
    }
  }
  const copy = () =>
    withText(async (text) => {
      await navigator.clipboard.writeText(text)
      setCopied(true)
    })
  const ask = () =>
    withText((text) => {
      setLink(text)
      question.current?.showModal()
    })

  return (
    <li>
      <Way aria-hidden size={20} />
      <div>
        <p className="note">
          <Icon aria-hidden size={16} /> {note.text}
        </p>
        <p className="quiet">
          {t(incoming ? 'phones.from' : 'phones.to', { phone })}
          {` · ${moment(note.at)}`}
          {!incoming && ` · ${t(isOpen ? 'notes.waits' : 'notes.fetched')}`}
          {incoming && !isOpen && ` · ${t('notes.done')}`}
        </p>
      </div>
      <div className="actions">
        {incoming && kind === 'link' && (
          <button onClick={() => void ask()}>{t('notes.open')}</button>
        )}
        {incoming && (
          <button className="inline" onClick={() => void copy()}>
            {t(copied ? 'notes.copied' : 'notes.copy')}
          </button>
        )}
        {incoming && isOpen && (
          <button
            className="inline"
            onClick={() => void send({ method: 'finish_note', params: { id } })}
          >
            {t('notes.finish')}
          </button>
        )}
        <button
          className="inline"
          aria-label={t(incoming || !isOpen ? 'phones.remove.one' : 'phones.cancel.one', {
            name: note.text.slice(0, 40),
          })}
          onClick={() => void send({ method: 'remove_note', params: { id } })}
        >
          {t(incoming || !isOpen ? 'phones.remove' : 'action.cancel')}
        </button>
      </div>
      <dialog ref={question} aria-labelledby={`open-${id}`}>
        <h2 id={`open-${id}`}>{t('notes.open.question', { host: hostOf(link) })}</h2>
        <p className="address">{link}</p>
        <div className="actions">
          <button onClick={() => question.current?.close()}>{t('action.cancel')}</button>
          <button
            className="primary"
            onClick={() => {
              question.current?.close()
              openNote(id).catch((reason: unknown) => {
                onError(failureText(reason))
              })
            }}
          >
            {t('notes.open.yes')}
          </button>
        </div>
      </dialog>
    </li>
  )
}

/** The part of a link that says whose page it is, which can be hard to see in a long one. */
export function hostOf(link: string): string {
  return URL.parse(link)?.host ?? link
}

const spans = [15, 60, 480] as const

/** What a phone gets only for a while. */
export function Grants({ phone, send }: { phone: Phone; send: Send }) {
  const allow = (grant: Grant, minutes: number | null) =>
    void send({ method: 'allow_control', params: { id: phone.id, grant, minutes } })
  const parts = [
    ['actions', phone.control],
    ['summary', phone.summary],
  ] as const
  return (
    <div className="grants">
      {parts.map(([grant, until]) => (
        <div key={grant} className={until === null ? undefined : 'on'}>
          <p>
            <b>{t(`grant.${grant}`)}</b>
          </p>
          <p className="quiet">{t(`grant.${grant}.help`)}</p>
          {until === null ? (
            <div className="actions start" role="group" aria-label={t(`grant.${grant}`)}>
              {spans.map((minutes) => (
                <button
                  key={minutes}
                  className="inline"
                  onClick={() => {
                    allow(grant, minutes)
                  }}
                >
                  {t(`grant.for.${minutes}`)}
                </button>
              ))}
            </div>
          ) : (
            <p role="status">
              {t('grant.until', { time: time(until) })}{' '}
              <button
                className="inline"
                aria-label={t('grant.stop.one', { what: t(`grant.${grant}`) })}
                onClick={() => {
                  allow(grant, null)
                }}
              >
                {t('grant.stop')}
              </button>
            </p>
          )}
        </div>
      ))}
    </div>
  )
}

/** What phones did here, so that nothing happens unseen. */
export function Actions({ actions, phones }: { actions: Acted[]; phones: Phone[] }) {
  if (actions.length === 0) return null
  return (
    <section aria-labelledby="acted">
      <h2 id="acted">{t('acted.title')}</h2>
      <ul className="acted">
        {actions.map((done, index) => (
          <li key={`${String(done.at)}-${String(index)}`}>
            <span>{done.action}</span>
            <span className="quiet">
              {phones.find((p) => p.id === done.phone)?.name} · {time(done.at)}
              {done.problem !== null && ` · ${done.problem}`}
            </span>
          </li>
        ))}
      </ul>
    </section>
  )
}

/** Shown on every page, because the phone waits only for a short time. */
export function ScreenQuestion({ handoff, phones }: { handoff: Handoff; phones: Phone[] }) {
  const { question } = handoff
  const dialog = useRef<HTMLDialogElement>(null)
  const [error, setError] = useState<string>()
  useEffect(() => {
    dialog.current?.showModal()
  }, [])
  if (!question) return null
  const answer = (accept: boolean) => {
    call({ method: 'answer_screen', params: { id: question.id, accept } }).catch(
      (reason: unknown) => {
        setError(failureText(reason))
      },
    )
  }
  const name = phones.find((p) => p.id === question.phone)?.name ?? t('unnamed')
  return (
    <dialog
      ref={dialog}
      aria-labelledby="screen-question"
      onCancel={(event) => {
        event.preventDefault()
        answer(false)
      }}
    >
      <h2 id="screen-question">{t('screen.question', { name })}</h2>
      <p>{t('screen.help')}</p>
      {error && (
        <p role="alert" className="error">
          {error}
        </p>
      )}
      <div className="actions">
        <button
          onClick={() => {
            answer(false)
          }}
        >
          {t('pairing.refuse')}
        </button>
        <button
          className="primary"
          onClick={() => {
            answer(true)
          }}
        >
          {t('screen.take')}
        </button>
      </div>
    </dialog>
  )
}

/** The wait before the screen is locked, on every page. */
export function LockingStrip({ handoff }: { handoff: Handoff }) {
  const { locking, lock_problem } = handoff
  const [error, setError] = useState<string>()
  if (!locking && lock_problem === null) return null
  return (
    <aside className="strip locking" aria-label={t('locking.title')} role="alert">
      <LockKeyIcon aria-hidden size={24} />
      <p>{locking ? t('locking.soon', { device: locking.device }) : lock_problem}</p>
      {error && <p className="error">{error}</p>}
      {locking && (
        <button
          onClick={() => {
            call({ method: 'stay_unlocked' }).catch((reason: unknown) => {
              setError(failureText(reason))
            })
          }}
        >
          {t('locking.stay')}
        </button>
      )}
    </aside>
  )
}
