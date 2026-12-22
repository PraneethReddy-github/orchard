import { ArrowLeftIcon, FileIcon, FolderIcon, LinkIcon } from '@phosphor-icons/react'
import { useCallback, useEffect, useId, useRef, useState } from 'react'
import type { ReactNode } from 'react'
import type { Backup } from '../bindings/Backup'
import type { BackupContents } from '../bindings/BackupContents'
import type { BackupEnd } from '../bindings/BackupEnd'
import type { BackupItems } from '../bindings/BackupItems'
import type { BackupTask } from '../bindings/BackupTask'
import type { Chat } from '../bindings/Chat'
import type { Failure } from '../bindings/Failure'
import type { ItemsOf } from '../bindings/ItemsOf'
import type { Wanted } from '../bindings/Wanted'
import { bytes, count, day, duration, moment } from '../format'
import { t } from '../messages'
import { call, chooseFolder, failureText, openFile } from '../service'
import { BackupProgress } from './BackupProgress'
import { Problem } from './Problem'
import { useRequests } from './useRequests'

const PAGE = 200
/** Where messages keep what was sent with them. */
const ATTACHMENTS = 'MediaDomain'

const isClosed = (reason: unknown) => (reason as Partial<Failure> | null)?.code === 'needs_password'

/** Shows what a backup holds, and copies parts of it to this computer. */
export function InsideBackup(props: {
  backup: Backup
  task: BackupTask | null
  ended: BackupEnd | undefined
  isBlocked: boolean
  onClose: () => void
}) {
  const { backup, task, ended, isBlocked, onClose } = props
  const { udid, id } = backup
  const dialog = useRef<HTMLDialogElement>(null)
  const title = useId()
  const [about, setAbout] = useState<BackupContents>()
  /** Counts how often it was opened, because a list starts anew after that. */
  const [opened, setOpened] = useState(0)
  const [isLocked, setIsLocked] = useState(false)
  const [password, setPassword] = useState('')
  const [isOpening, setIsOpening] = useState(true)
  const [error, setError] = useState<string>()
  const [of, setOf] = useState<ItemsOf>()
  const [chat, setChat] = useState<Chat>()
  const { busy, failure, setFailure, send } = useRequests()
  // An earlier extraction is no news.
  const [before] = useState(ended?.at)
  const end = ended?.work === 'extract' && ended.at !== before ? ended : undefined

  const open = useCallback(
    async (password: string | null) => {
      setIsOpening(true)
      setError(undefined)
      try {
        const reply = await call({ method: 'open_backup', params: { udid, id, password } })
        if (reply.kind !== 'backup_contents') return
        setAbout(reply.data)
        setOpened((n) => n + 1)
        setIsLocked(false)
        setPassword('')
        const kind = reply.data.kinds[0]
        setOf((now) => now ?? (kind && { what: 'personal', kind }))
      } catch (reason) {
        setAbout(undefined)
        if (isClosed(reason)) setIsLocked(true)
        else setError(failureText(reason))
      } finally {
        setIsOpening(false)
      }
    },
    [udid, id],
  )

  useEffect(() => {
    dialog.current?.showModal()
    // The state is set after the answer only.
    // eslint-disable-next-line react-hooks/set-state-in-effect
    void open(null)
  }, [open])

  async function extract(wanted: Wanted) {
    try {
      const folder = await chooseFolder()
      if (folder === null) return
      await send({ method: 'extract_backup', params: { udid, id, wanted, folder } })
    } catch (reason) {
      setFailure({ code: 'internal', message: failureText(reason) })
    }
  }

  async function reveal(folder: string) {
    try {
      await openFile({ kind: 'computer' }, folder, true)
    } catch (reason) {
      setFailure({ code: 'internal', message: failureText(reason) })
    }
  }

  const isStopped = busy || isBlocked
  const isPlaces = about !== undefined && (of === undefined || of.what === 'folder')
  return (
    <dialog
      ref={dialog}
      className="inside"
      aria-labelledby={title}
      onClose={() => {
        // Its keys are not kept longer than needed. If that fails, it closes by itself later.
        call({ method: 'close_backup' }).catch(() => undefined)
        onClose()
      }}
    >
      <h2 id={title}>
        {t('inside.title', { device: backup.device, when: moment(backup.started) })}
      </h2>
      {isOpening && !isLocked && (
        <p className="quiet" role="status">
          {t('inside.opening')}
        </p>
      )}
      <Problem text={error} />
      {isLocked && (
        <form
          onSubmit={(event) => {
            event.preventDefault()
            void open(password)
          }}
        >
          <p>{t('inside.locked')}</p>
          <div className="secret-fields">
            <label>
              {t('backups.password')}
              <input
                type="password"
                autoComplete="off"
                autoFocus
                value={password}
                onChange={(event) => {
                  setPassword(event.target.value)
                }}
              />
            </label>
          </div>
          <div className="actions start">
            <button className="primary" disabled={password === '' || isOpening}>
              {t(isOpening ? 'inside.opening' : 'inside.open')}
            </button>
          </div>
        </form>
      )}
      {about && (
        <div className="split-view">
          <nav aria-label={t('inside.parts')}>
            {about.kinds.map((kind) => (
              <button
                key={kind}
                className="plain"
                aria-current={
                  (of?.what === 'personal' && of.kind === kind) ||
                  (of?.what === 'chat' && kind === 'messages')
                }
                onClick={() => {
                  setOf({ what: 'personal', kind })
                }}
              >
                {t(`inside.${kind}`)}
              </button>
            ))}
            <button
              className="plain"
              aria-current={isPlaces}
              onClick={() => {
                setOf(undefined)
              }}
            >
              {t('inside.places')}
            </button>
          </nav>
          <div className="part">
            {of === undefined ? (
              <Places
                about={about}
                onOpen={(domain) => {
                  setOf({ what: 'folder', domain, path: '' })
                }}
              />
            ) : (
              <Items
                key={JSON.stringify([opened, of])}
                udid={udid}
                id={id}
                of={of}
                chat={chat}
                isBlocked={isStopped}
                onGo={(next, chat) => {
                  setChat(chat)
                  setOf(next)
                }}
                onExtract={(wanted) => void extract(wanted)}
                onLost={() => void open(null)}
              />
            )}
          </div>
        </div>
      )}
      <Problem text={failure?.message ?? end?.problem} />
      {task?.work === 'extract' && <BackupProgress task={task} />}
      {end?.folder && (
        <p className="path" role="status">
          {t('inside.saved', { folder: end.folder })}{' '}
          <button className="inline" onClick={() => void reveal(end.folder ?? '')}>
            {t('details.reveal')}
          </button>
        </p>
      )}
      <div className="actions">
        <button onClick={() => dialog.current?.close()}>{t('strip.close')}</button>
      </div>
    </dialog>
  )
}

function placeName(domain: string): string {
  switch (domain) {
    case 'CameraRollDomain':
      return t('inside.place.photos')
    case 'MediaDomain':
      return t('inside.place.media')
    case 'HomeDomain':
      return t('inside.place.home')
    default:
      return domain.replace(/^AppDomain(Group|Plugin)?-/, '')
  }
}

function Places(props: { about: BackupContents; onOpen: (domain: string) => void }) {
  const { about, onOpen } = props
  return (
    <>
      <p className="quiet">{t('inside.apps', { count: count(about.apps.length) })}</p>
      <ul>
        {about.domains.map((domain) => (
          <li key={domain.name} className="row">
            <button
              className="plain"
              title={domain.name}
              onClick={() => {
                onOpen(domain.name)
              }}
            >
              <FolderIcon aria-hidden />
              {placeName(domain.name)}
            </button>
            <span className="quiet">{t('inside.files', { count: count(domain.files) })}</span>
            <span className="quiet">{bytes(domain.bytes)}</span>
          </li>
        ))}
      </ul>
    </>
  )
}

function joined(old: BackupItems | undefined, next: BackupItems): BackupItems {
  if (old?.kind !== next.kind) return next
  // Both are lists of the same kind, which the types cannot say.
  return { kind: next.kind, items: [...old.items, ...next.items] } as BackupItems
}

function Items(props: {
  udid: string
  id: string
  of: ItemsOf
  chat: Chat | undefined
  isBlocked: boolean
  onGo: (of: ItemsOf | undefined, chat?: Chat) => void
  onExtract: (wanted: Wanted) => void
  /** The backup was closed meanwhile. */
  onLost: () => void
}) {
  const { udid, id, of, chat, isBlocked, onGo, onExtract, onLost } = props
  const [found, setFound] = useState<BackupItems>()
  const [more, setMore] = useState(true)
  const [from, setFrom] = useState(0)
  const [error, setError] = useState<string>()

  useEffect(() => {
    let isCurrent = true
    const params = { udid, id, of, offset: from, limit: PAGE }
    call({ method: 'backup_items', params }).then(
      (reply) => {
        if (!isCurrent || reply.kind !== 'backup_items') return
        const { items, more } = reply.data
        setFound((old) => (from === 0 ? items : joined(old, items)))
        setMore(more && items.items.length > 0)
      },
      (reason: unknown) => {
        if (!isCurrent) return
        if (isClosed(reason)) onLost()
        else setError(failureText(reason))
      },
    )
    return () => {
      isCurrent = false
    }
    // It is mounted anew for another list.
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [from])

  const size = found?.items.length ?? 0
  const up = above(of)
  const wanted: Wanted =
    of.what === 'folder' ? { what: 'files', domain: of.domain, path: of.path } : of
  return (
    <>
      <div className="part-head">
        {up && (
          <button
            className="plain icon"
            aria-label={t('inside.back')}
            onClick={() => {
              onGo(up.of)
            }}
          >
            <ArrowLeftIcon aria-hidden />
          </button>
        )}
        <h3>{titleOf(of, chat)}</h3>
        <button
          disabled={isBlocked || size === 0}
          onClick={() => {
            onExtract(wanted)
          }}
        >
          {t('inside.extract')}
        </button>
      </div>
      {of.what === 'personal' && of.kind === 'contacts' && (
        <p className="quiet">{t('inside.contacts.help')}</p>
      )}
      <Problem text={error} />
      {found && size === 0 && <p className="quiet">{t('inside.empty')}</p>}
      {found && (
        <ul>
          <Rows found={found} of={of} isBlocked={isBlocked} onGo={onGo} onExtract={onExtract} />
        </ul>
      )}
      {!found && !error && <p className="quiet">{t('files.reading')}</p>}
      {found && more && (
        <button
          className="inline"
          disabled={from === size}
          onClick={() => {
            setFrom(size)
          }}
        >
          {t('inside.more')}
        </button>
      )}
    </>
  )
}

/** Where the way back leads, if this is not the top. */
function above(of: ItemsOf): { of: ItemsOf | undefined } | null {
  if (of.what === 'personal') return null
  if (of.what === 'chat') return { of: { what: 'personal', kind: 'messages' } }
  if (of.path === '') return { of: undefined }
  return { of: { ...of, path: of.path.split('/').slice(0, -1).join('/') } }
}

function titleOf(of: ItemsOf, chat: Chat | undefined): string {
  if (of.what === 'personal') return t(`inside.${of.kind}`)
  if (of.what === 'chat') return chat ? chatName(chat) : ''
  return of.path.split('/').at(-1) || placeName(of.domain)
}

const chatName = (chat: Chat) => chat.name || chat.members.join(', ')

function Rows(props: {
  found: BackupItems
  of: ItemsOf
  isBlocked: boolean
  onGo: (of: ItemsOf, chat?: Chat) => void
  onExtract: (wanted: Wanted) => void
}): ReactNode {
  const { found, of, isBlocked, onGo, onExtract } = props
  // Nothing in a backup changes, so the place in the list is a safe key.
  switch (found.kind) {
    case 'contacts':
      return found.items.map((contact, index) => (
        <li key={index}>
          <b>
            {[contact.first, contact.middle, contact.last].filter(Boolean).join(' ') ||
              contact.nickname ||
              contact.organization ||
              t('inside.unnamed')}
          </b>
          <span className="quiet">
            {[...contact.phones, ...contact.emails].map((v) => v.value).join(' · ')}
          </span>
        </li>
      ))
    case 'events':
      return found.items.map((event, index) => (
        <li key={index}>
          <b>{event.title || t('inside.unnamed')}</b>
          <span className="quiet">
            {[
              // Such dates are kept as midnight in UTC.
              event.all_day
                ? day(event.start + new Date(event.start).getTimezoneOffset() * 60_000)
                : moment(event.start),
              event.place,
              (event.repeats !== null || event.irregular) && t('inside.repeats'),
              event.calendar,
            ]
              .filter(Boolean)
              .join(' · ')}
          </span>
        </li>
      ))
    case 'calls':
      return found.items.map((call, index) => (
        <li key={index}>
          <b>{call.name || call.number || t('inside.unnamed')}</b>
          <span className="quiet">
            {[
              t(
                call.outgoing
                  ? 'inside.call.out'
                  : call.answered
                    ? 'inside.call.in'
                    : 'inside.call.missed',
              ),
              moment(call.at),
              call.seconds > 0 && duration(call.seconds),
            ]
              .filter(Boolean)
              .join(' · ')}
          </span>
        </li>
      ))
    case 'chats':
      return found.items.map((chat) => (
        <li key={chat.id} className="row">
          <button
            className="plain"
            onClick={() => {
              onGo({ what: 'chat', chat: chat.id }, chat)
            }}
          >
            {chatName(chat)}
          </button>
          <span className="quiet">
            {t('inside.messages.count', { count: count(chat.messages) })}
          </span>
          <span className="quiet">{day(chat.last)}</span>
        </li>
      ))
    case 'messages':
      return found.items.map((message) => (
        <li key={message.id} className={message.own ? 'own' : undefined}>
          <span className="quiet">
            {[message.own ? t('inside.me') : message.from, moment(message.at)].join(' · ')}
          </span>
          {message.text && <p className="written">{message.text}</p>}
          {message.attachments.map((file, index) => (
            <span key={index} className="fact">
              <FileIcon aria-hidden />
              {file.name}
              {file.path !== null && (
                <button
                  className="inline"
                  aria-label={t('inside.extract.of', { name: file.name })}
                  disabled={isBlocked}
                  onClick={() => {
                    const path = file.path ?? ''
                    onExtract({ what: 'files', domain: ATTACHMENTS, path })
                  }}
                >
                  {t('inside.extract.one')}
                </button>
              )}
            </span>
          ))}
        </li>
      ))
    case 'memos':
      return found.items.map((memo, index) => (
        <li key={index} className="row">
          <b>{memo.title}</b>
          <span className="quiet">{[moment(memo.at), duration(memo.seconds)].join(' · ')}</span>
          <button
            className="inline"
            aria-label={t('inside.extract.of', { name: memo.title })}
            disabled={isBlocked}
            onClick={() => {
              onExtract({ what: 'files', domain: memo.domain, path: memo.path })
            }}
          >
            {t('inside.extract.one')}
          </button>
        </li>
      ))
    case 'notes':
      return found.items.map((note, index) => {
        const about = [note.folder, moment(note.changed)].filter(Boolean).join(' · ')
        return (
          <li key={index}>
            {note.text === null ? (
              <>
                <b>{note.title || t('inside.unnamed')}</b>
                <span className="quiet">{about}</span>
                <span className="quiet">
                  {t(note.locked ? 'inside.note.locked' : 'inside.note.unreadable')}
                </span>
              </>
            ) : (
              <details>
                <summary>
                  <b>{note.title || t('inside.unnamed')}</b> <span className="quiet">{about}</span>
                </summary>
                <p className="written">{note.text}</p>
              </details>
            )}
          </li>
        )
      })
    case 'files': {
      if (of.what !== 'folder') return null
      return found.items.map((file) => {
        const path = of.path === '' ? file.name : `${of.path}/${file.name}`
        return (
          <li key={file.name} className="row">
            {file.kind === 'folder' ? (
              <button
                className="plain"
                onClick={() => {
                  onGo({ ...of, path })
                }}
              >
                <FolderIcon aria-hidden />
                {file.name}
              </button>
            ) : (
              <span className="fact">
                {file.kind === 'link' ? <LinkIcon aria-hidden /> : <FileIcon aria-hidden />}
                {file.name}
              </span>
            )}
            <span className="quiet">{file.kind === 'file' && bytes(file.size)}</span>
            {file.kind !== 'link' && (
              <button
                className="inline"
                aria-label={t('inside.extract.of', { name: file.name })}
                disabled={isBlocked}
                onClick={() => {
                  onExtract({ what: 'files', domain: of.domain, path })
                }}
              >
                {t('inside.extract.one')}
              </button>
            )}
          </li>
        )
      })
    }
  }
}
