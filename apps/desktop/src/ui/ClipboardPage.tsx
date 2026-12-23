import {
  CopyIcon,
  DeviceMobileIcon,
  EyeSlashIcon,
  FilesIcon,
  LinkIcon,
  PushPinIcon,
  TextAlignLeftIcon,
  TrashIcon,
  WarningIcon,
} from '@phosphor-icons/react'
import { useEffect, useRef, useState, type ReactNode } from 'react'
import type { Clip } from '../bindings/Clip'
import type { ClipboardState } from '../bindings/ClipboardState'
import type { Request } from '../bindings/Request'
import type { Settings } from '../bindings/Settings'
import { bytes, count, day, moment, time } from '../format'
import { t } from '../messages'
import { call, failureText } from '../service'

const PAGE = 100
const periods = [15, 60, null] as const
/** Pictures are asked for a few at a time, so that a long list does not flood the service. */
const PICTURES_AT_ONCE = 4

const waiting: (() => void)[] = []
let loading = 0

function limited<T>(job: () => Promise<T>): Promise<T> {
  return new Promise((resolve, reject) => {
    const start = () => {
      loading += 1
      job()
        .then(resolve, reject)
        .finally(() => {
          loading -= 1
          waiting.shift()?.()
        })
    }
    if (loading < PICTURES_AT_ONCE) start()
    else waiting.push(start)
  })
}

/** The time of day for today, the date for any other day. */
function short(at: number): string {
  return new Date(at).toDateString() === new Date().toDateString() ? time(at) : day(at)
}

type Target = () => HTMLElement | null | undefined

export function ClipboardPage(props: {
  state: ClipboardState
  settings: Settings | undefined
  /** Whether a phone may fetch from the clipboard. */
  phones: boolean
  onSave: (settings: Settings) => void
}) {
  const { state, settings, onSave } = props
  const [typed, setTyped] = useState('')
  const [search, setSearch] = useState('')
  const [shown, setShown] = useState(PAGE)
  const [clips, setClips] = useState<Clip[]>()
  const [error, setError] = useState<string>()
  const [copied, setCopied] = useState<number>()
  const [shared, setShared] = useState(false)
  const confirm = useRef<HTMLDialogElement>(null)
  const list = useRef<HTMLDivElement>(null)
  const root = useRef<HTMLDivElement>(null)
  const end = useRef<HTMLButtonElement>(null)
  // Where the focus goes once the page shows the result of what was just asked for.
  const later = useRef<Target>(undefined)
  const { access, revision } = state
  const history = settings?.clipboard.history ?? false
  const reading = access.state === 'full'
  const removable = state.entries - state.pinned

  useEffect(() => {
    const timer = setTimeout(() => {
      setSearch(typed)
      setShown(PAGE)
    }, 200)
    return () => {
      clearTimeout(timer)
    }
  }, [typed])

  useEffect(() => {
    let active = true
    const pages = Array.from({ length: shown / PAGE }, (_, i) =>
      call({ method: 'clips', params: { search, offset: i * PAGE, limit: PAGE } }),
    )
    Promise.all(pages)
      .then((replies) => {
        if (!active) return
        setError(undefined)
        setClips(replies.flatMap((r) => (r.kind === 'clips' ? r.data : [])))
      })
      .catch((reason: unknown) => {
        if (active) setError(failureText(reason))
      })
    return () => {
      active = false
    }
  }, [search, shown, revision])

  useEffect(() => {
    const target = later.current?.()
    if (!target) return
    target.focus()
    later.current = undefined
  }, [clips, state.private])

  useEffect(() => {
    if (copied === undefined) return
    const timer = setTimeout(() => {
      setCopied(undefined)
    }, 2000)
    return () => {
      clearTimeout(timer)
    }
  }, [copied])

  function send(request: Request, focus?: Target) {
    later.current = focus
    call(request).then(
      () => {
        setError(undefined)
      },
      (reason: unknown) => {
        later.current = undefined
        setError(failureText(reason))
      },
    )
  }

  async function copy(id: number) {
    try {
      if (reading) await call({ method: 'copy_clip', params: { id } })
      else {
        // Here only a window can copy, and this one has the focus.
        const reply = await call({ method: 'clip_text', params: { id } })
        if (reply.kind === 'clip_text') await navigator.clipboard.writeText(reply.data)
      }
      setError(undefined)
      setCopied(id)
    } catch (reason) {
      setError(failureText(reason))
    }
  }

  function share(id: number) {
    call({ method: 'share_clip', params: { id } }).then(
      () => {
        setError(undefined)
        setShared(true)
      },
      (reason: unknown) => {
        setShared(false)
        setError(failureText(reason))
      },
    )
  }

  function remove(clip: Clip) {
    const all = clips ?? []
    const at = all.indexOf(clip)
    const near = all[at + 1] ?? all[at - 1]
    send({ method: 'remove_clip', params: { id: clip.id } }, () =>
      near
        ? list.current?.querySelector<HTMLElement>(`[data-clip="${String(near.id)}"] button`)
        : list.current,
    )
  }

  if (!history) {
    return (
      <div className="empty">
        <h1>{t('clips.off')}</h1>
        <p className="quiet">{t('clips.off.help')}</p>
        <button
          className="primary"
          disabled={!settings}
          onClick={() => {
            if (settings)
              onSave({ ...settings, clipboard: { ...settings.clipboard, history: true } })
          }}
        >
          {t('clips.start')}
        </button>
        {access.state === 'unavailable' && <p className="quiet">{t('clips.window_only')}</p>}
      </div>
    )
  }

  const pinned = clips?.filter((clip) => clip.pinned) ?? []
  const groups = [
    [t('clips.pinned'), pinned],
    [t('clips.recent'), clips?.filter((clip) => !clip.pinned) ?? []],
  ] as const

  return (
    <div className="clips" ref={root}>
      <div className="tools">
        <input
          type="search"
          placeholder={t('clips.search')}
          aria-label={t('clips.search')}
          value={typed}
          onChange={(event) => {
            setTyped(event.target.value)
          }}
        />
        {reading && !state.private && (
          <PrivateMenu
            onChoose={(minutes) => {
              send({ method: 'set_private', params: { on: true, minutes } }, () => end.current)
            }}
          />
        )}
        <button disabled={removable === 0} onClick={() => confirm.current?.showModal()}>
          {t('clips.clear')}
        </button>
      </div>

      <div className="notices" aria-live="polite">
        {state.private && (
          <p className="notice-line">
            <EyeSlashIcon aria-hidden size={20} />
            <span>
              {state.private.until === null
                ? t('clips.private.now')
                : t('clips.private.until', { time: time(state.private.until) })}
            </span>
            <button
              ref={end}
              onClick={() => {
                send({ method: 'set_private', params: { on: false, minutes: null } }, () =>
                  reading
                    ? root.current?.querySelector<HTMLElement>('.menu > button')
                    : list.current,
                )
              }}
            >
              {t('clips.private.end')}
            </button>
          </p>
        )}
        {state.storage === 'failed' && (
          <p className="notice-line">
            <WarningIcon aria-hidden size={20} />
            <span>{t('clips.unsaved')}</span>
          </p>
        )}
        {shared && !error && <p>{t('clips.shared')}</p>}
        {error && (
          <p role="alert" className="error">
            {error}
          </p>
        )}
        {access.state === 'unavailable' && (
          <div className="by-hand">
            <p>{t('clips.window_only')}</p>
            <input
              aria-label={t('clips.paste')}
              placeholder={t('clips.paste')}
              value=""
              onChange={() => undefined}
              onPaste={(event) => {
                event.preventDefault()
                const text = event.clipboardData.getData('text/plain')
                if (text) send({ method: 'add_clip', params: { text } })
              }}
            />
          </div>
        )}
      </div>

      {clips?.length === 0 ? (
        <div className="empty" tabIndex={-1} ref={list}>
          <h1>{search ? t('clips.nothing') : t('clips.empty')}</h1>
          {!search && <p className="quiet">{t('clips.empty.help')}</p>}
        </div>
      ) : (
        <div className="entries" tabIndex={-1} ref={list}>
          {groups.map(([title, entries]) =>
            entries.length > 0 ? (
              <section key={title}>
                {pinned.length > 0 && <h2>{title}</h2>}
                <ul>
                  {entries.map((clip) => (
                    <Entry
                      key={clip.id}
                      clip={clip}
                      reading={reading}
                      copied={copied === clip.id}
                      onCopy={() => void copy(clip.id)}
                      onShare={
                        props.phones && !state.private && clip.kind !== 'files'
                          ? () => {
                              share(clip.id)
                            }
                          : undefined
                      }
                      onPin={() => {
                        send({ method: 'pin_clip', params: { id: clip.id, on: !clip.pinned } })
                      }}
                      onRemove={() => {
                        remove(clip)
                      }}
                    />
                  ))}
                </ul>
              </section>
            ) : null,
          )}
          {clips && clips.length >= shown && (
            <button
              onClick={() => {
                setShown(shown + PAGE)
              }}
            >
              {t('clips.more')}
            </button>
          )}
        </div>
      )}

      <dialog ref={confirm} aria-labelledby="clear-title">
        <h2 id="clear-title">{t('clips.clear.title')}</h2>
        <p>
          {t('clips.clear.help', { count: count(removable) })}
          {state.pinned > 0 && ` ${t('clips.clear.pinned')}`}
        </p>
        <form method="dialog" className="actions">
          <button>{t('action.cancel')}</button>
          <button
            className="danger"
            onClick={() => {
              send({ method: 'clear_clips' })
            }}
          >
            {t('clips.clear.confirm')}
          </button>
        </form>
      </dialog>
    </div>
  )
}

/** A button that opens a few choices. Unlike a list, it never acts on an arrow key alone. */
function PrivateMenu(props: { onChoose: (minutes: number | null) => void }) {
  const [open, setOpen] = useState(false)
  const box = useRef<HTMLDivElement>(null)

  useEffect(() => {
    if (open) box.current?.querySelector<HTMLElement>('[role=menuitem]')?.focus()
  }, [open])

  return (
    <div
      className="menu"
      ref={box}
      onKeyDown={(event) => {
        if (!open) return
        if (event.key === 'Escape') {
          setOpen(false)
          box.current?.querySelector('button')?.focus()
        } else if (event.key === 'ArrowDown' || event.key === 'ArrowUp') {
          event.preventDefault()
          const items = [...(box.current?.querySelectorAll<HTMLElement>('[role=menuitem]') ?? [])]
          const at = items.findIndex((item) => item === document.activeElement)
          items[(at + (event.key === 'ArrowDown' ? 1 : items.length - 1)) % items.length]?.focus()
        }
      }}
      onBlur={(event) => {
        if (!box.current?.contains(event.relatedTarget)) setOpen(false)
      }}
    >
      <button
        aria-haspopup="menu"
        aria-expanded={open}
        onClick={() => {
          setOpen(!open)
        }}
      >
        <EyeSlashIcon aria-hidden size={18} />
        {t('clips.private')}
      </button>
      {open && (
        <div role="menu" aria-label={t('clips.private')}>
          {periods.map((minutes) => (
            <button
              key={minutes}
              role="menuitem"
              onClick={() => {
                setOpen(false)
                props.onChoose(minutes)
              }}
            >
              {minutes === null
                ? t('clips.private.open')
                : t('clips.private.for', { minutes: count(minutes) })}
            </button>
          ))}
        </div>
      )}
    </div>
  )
}

function Entry(props: {
  clip: Clip
  reading: boolean
  copied: boolean
  onCopy: () => void
  onShare: (() => void) | undefined
  onPin: () => void
  onRemove: () => void
}) {
  const { clip, copied } = props
  const Icon =
    clip.kind === 'link' ? LinkIcon : clip.kind === 'files' ? FilesIcon : TextAlignLeftIcon
  const picture = clip.kind === 'image'
  const name = picture ? t('clips.picture') : clip.preview.trim().slice(0, 60)
  // Only the service can put a picture on the clipboard.
  const canCopy = props.reading || !picture
  const inside = picture ? (
    <ClipPicture id={clip.id} />
  ) : (
    <>
      <Icon aria-hidden size={18} />
      <span className="text">{clip.preview.trim()}</span>
    </>
  )
  return (
    <li className={clip.pinned ? 'entry pinned' : 'entry'} data-clip={clip.id}>
      {canCopy ? (
        <button className="body" aria-label={t('clips.copy.name', { name })} onClick={props.onCopy}>
          {inside}
        </button>
      ) : (
        <div className="body">{inside}</div>
      )}
      <span className="quiet" title={moment(clip.at)}>
        {copied ? (
          <b role="status">{t('clips.copied')}</b>
        ) : (
          [clip.origin, short(clip.at), picture ? bytes(clip.bytes) : undefined]
            .filter(Boolean)
            .join(', ')
        )}
      </span>
      {canCopy ? (
        <Action label={t('clips.copy')} onClick={props.onCopy}>
          <CopyIcon aria-hidden size={18} />
        </Action>
      ) : (
        <span />
      )}
      {props.onShare ? (
        <Action label={t('clips.share')} onClick={props.onShare}>
          <DeviceMobileIcon aria-hidden size={18} />
        </Action>
      ) : (
        <span />
      )}
      <Action label={t('clips.pin')} pressed={clip.pinned} onClick={props.onPin}>
        <PushPinIcon aria-hidden size={18} weight={clip.pinned ? 'fill' : 'regular'} />
      </Action>
      <Action label={t('clips.remove')} onClick={props.onRemove}>
        <TrashIcon aria-hidden size={18} />
      </Action>
    </li>
  )
}

function Action(props: {
  label: string
  pressed?: boolean
  onClick: () => void
  children: ReactNode
}) {
  return (
    <button
      className="icon"
      aria-label={props.label}
      title={props.label}
      aria-pressed={props.pressed}
      onClick={props.onClick}
    >
      {props.children}
    </button>
  )
}

function ClipPicture({ id }: { id: number }) {
  const [data, setData] = useState<string>()
  const [problem, setProblem] = useState<string>()
  useEffect(() => {
    let active = true
    limited(() => call({ method: 'clip_picture', params: { id } }))
      .then((reply) => {
        if (active && reply.kind === 'clip_picture') setData(reply.data)
      })
      .catch((reason: unknown) => {
        if (active) setProblem(failureText(reason))
      })
    return () => {
      active = false
    }
  }, [id])
  if (problem) return <span className="text">{problem}</span>
  return data ? <img src={`data:image/jpeg;base64,${data}`} alt="" /> : <span className="text" />
}
