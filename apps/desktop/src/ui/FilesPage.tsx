import {
  ArrowClockwiseIcon,
  ArrowLeftIcon,
  ArrowUpIcon,
  BookmarkSimpleIcon,
  FileIcon,
  FolderIcon,
  LinkSimpleIcon,
  QuestionIcon,
} from '@phosphor-icons/react'
import { useEffect, useId, useMemo, useRef, useState } from 'react'
import type { Entry } from '../bindings/Entry'
import type { FilePlace } from '../bindings/FilePlace'
import type { Request } from '../bindings/Request'
import type { SharingApp } from '../bindings/SharingApp'
import type { Snapshot } from '../bindings/Snapshot'
import { bytes, count, moment } from '../format'
import { t } from '../messages'
import { call, failureText, openFile, useDroppedFiles } from '../service'
import { FileDetailsDialog } from './FileDetailsDialog'

export interface Spot {
  place: FilePlace
  path: string
}
export type Spots = [Spot, Spot]

type Order = 'name' | 'size' | 'modified'
/** What a window is about. It stays the same while the list behind it is read again. */
type Asked = { kind: 'folder' } | { kind: 'rename' | 'remove' | 'details'; rows: Row[] }
type Send = (request: Request) => Promise<boolean>

interface Row {
  path: string
  entry: Entry
}

interface Contents {
  rows: Row[]
  writable: boolean
  leftOut: number
  /** Set while the rows are the result of a search. */
  searched?: { text: string; more: boolean }
}

const names = new Intl.Collator(undefined, { numeric: true })
const same = (a: FilePlace, b: FilePlace) => key(a) === key(b)
const key = (place: FilePlace) =>
  place.kind === 'computer'
    ? ''
    : place.kind === 'media'
      ? `media ${place.udid}`
      : `app ${place.udid} ${place.app}`
export const within = (folder: string, name: string) => `${folder.replace(/\/$/, '')}/${name}`
const above = (path: string) => path.replace(/\/[^/]*\/?$/, '') || '/'
const nameOf = (path: string) => path.split('/').at(-1) ?? path

/** Two folders side by side: this computer, and what devices let it see. */
export function FilesPage(props: {
  snapshot: Snapshot
  spots: Spots | undefined
  onMove: (spots: Spots) => void
}) {
  const { snapshot, onMove } = props
  const { explorer } = snapshot
  const devices = snapshot.connected.filter((d) => d.trust === 'trusted')
  const home: Spot = { place: { kind: 'computer' }, path: explorer.home || '/' }
  const first = devices[0]
  const spots: Spots = props.spots ?? [
    home,
    first ? { place: { kind: 'media', udid: first.udid }, path: '/' } : home,
  ]
  const [apps, setApps] = useState<Record<string, SharingApp[]>>({})
  const [error, setError] = useState<string>()
  const [drag, setDrag] = useState<{ side: 0 | 1; paths: string[] }>()
  const ghost = useRef<HTMLDivElement>(null)
  const latest = useRef(spots)
  const endDrag = useRef<() => void>(undefined)
  useEffect(() => {
    latest.current = spots
    // From now on a device that leaves does not turn a side into something else.
    if (!props.spots && first) onMove(spots)
  })
  useEffect(() => () => endDrag.current?.(), [])

  const present = devices.map((d) => d.udid).join(' ')
  useEffect(() => {
    let active = true
    for (const udid of present.split(' ').filter(Boolean)) {
      call({ method: 'sharing_apps', params: { udid } })
        .then((reply) => {
          if (active && reply.kind === 'sharing_apps') {
            setApps((before) => ({ ...before, [udid]: reply.data }))
          }
        })
        .catch((reason: unknown) => {
          if (active) setError(failureText(reason))
        })
    }
    return () => {
      active = false
    }
  }, [present])

  const send: Send = async (request) => {
    setError(undefined)
    try {
      await call(request)
      return true
    } catch (reason) {
      setError(failureText(reason))
      return false
    }
  }
  const go = (side: 0 | 1, spot: Spot) => {
    onMove(side === 0 ? [spot, spots[1]] : [spots[0], spot])
  }
  const copy = (from: FilePlace, paths: string[], target: Spot) =>
    send({
      method: 'copy_files',
      params: { from, paths, to: target.place, folder: target.path },
    })

  /** The folder at a point of the window: one in a list, or the one a whole side shows. */
  const targetAt = (x: number, y: number): { side: 0 | 1; spot: Spot } | undefined => {
    if (document.querySelector('dialog[open]')) return undefined
    const at = document.elementFromPoint(x, y)
    const side = at?.closest<HTMLElement>('[data-side]')?.dataset['side'] === '1' ? 1 : 0
    if (!at?.closest('[data-side]')) return undefined
    const folder = at.closest<HTMLElement>('[data-folder]')?.dataset['folder']
    const spot = latest.current[side]
    return { side, spot: folder ? { place: spot.place, path: folder } : spot }
  }
  useDroppedFiles((paths, x, y) => {
    const target = targetAt(x, y)
    if (target) void copy({ kind: 'computer' }, paths, target.spot)
    else setError(t('files.drop.where'))
  })
  /** Follows the pointer from the press of a button on, also outside of the row it started on. */
  function press(side: 0 | 1, paths: string[], at: { clientX: number; clientY: number }) {
    endDrag.current?.()
    const from = spots[side].place
    let moving = false
    const move = (event: PointerEvent) => {
      if ((event.buttons & 1) === 0) {
        end()
        return
      }
      const { clientX: x, clientY: y } = event
      if (!moving && Math.hypot(x - at.clientX, y - at.clientY) < 6) return
      if (!moving) setDrag({ side, paths })
      moving = true
      // Drawing both lists again for every step would be slow.
      if (ghost.current) ghost.current.style.translate = `${x + 14}px ${y + 10}px`
    }
    const up = (event: PointerEvent) => {
      const target = moving ? targetAt(event.clientX, event.clientY) : undefined
      end()
      if (target && target.side !== side) void copy(from, paths, target.spot)
    }
    const key = (event: KeyboardEvent) => {
      if (event.key === 'Escape') end()
    }
    const end = () => {
      window.removeEventListener('pointermove', move)
      window.removeEventListener('pointerup', up)
      window.removeEventListener('pointercancel', end)
      window.removeEventListener('keydown', key)
      endDrag.current = undefined
      setDrag(undefined)
    }
    window.addEventListener('pointermove', move)
    window.addEventListener('pointerup', up)
    window.addEventListener('pointercancel', end)
    window.addEventListener('keydown', key)
    endDrag.current = end
  }

  return (
    <div className="files">
      {error && (
        <p role="alert" className="error">
          {error}
        </p>
      )}
      {explorer.mounts.map((mount) => (
        <p key={mount.path} className="fact">
          <span>
            {t('files.mounted', { path: mount.path })}
            <button
              className="inline"
              onClick={() => {
                go(0, { place: { kind: 'computer' }, path: mount.path })
              }}
            >
              {t('files.mount.show')}
            </button>
            <button
              className="inline"
              onClick={() => void send({ method: 'unmount', params: { path: mount.path } })}
            >
              {t('files.unmount')}
            </button>
          </span>
        </p>
      ))}
      <div className="panes">
        {([0, 1] as const).map((side) => (
          <Pane
            key={side}
            side={side}
            spot={spots[side]}
            other={spots[side === 0 ? 1 : 0]}
            snapshot={snapshot}
            apps={apps}
            send={send}
            onGo={(spot) => {
              go(side, spot)
            }}
            onPress={(paths, at) => {
              press(side, paths, at)
            }}
            isTarget={drag !== undefined && drag.side !== side}
          />
        ))}
      </div>
      {drag && (
        <div ref={ghost} className="dragged" aria-hidden>
          {drag.paths.length === 1
            ? nameOf(drag.paths[0] ?? '')
            : t('files.chosen', { count: count(drag.paths.length) })}
        </div>
      )}
    </div>
  )
}

function Pane(props: {
  side: 0 | 1
  spot: Spot
  other: Spot
  snapshot: Snapshot
  apps: Record<string, SharingApp[]>
  send: Send
  onGo: (spot: Spot) => void
  onPress: (paths: string[], at: { clientX: number; clientY: number }) => void
  isTarget: boolean
}) {
  const { side, spot, other, snapshot, apps, send, onGo } = props
  const { place, path } = spot
  const { explorer } = snapshot
  const id = useId()
  const [contents, setContents] = useState<Contents>()
  const [problem, setProblem] = useState<string>()
  const [typed, setTyped] = useState(path)
  const [text, setText] = useState('')
  const [order, setOrder] = useState<Order>('name')
  const [reversed, setReversed] = useState(false)
  const [hidden, setHidden] = useState(false)
  const [chosen, setChosen] = useState<ReadonlySet<string>>(new Set())
  // Paths, because the rows move when the list is read again or sorted.
  const [active, setActive] = useState<string>()
  const [anchor, setAnchor] = useState<string>()
  const [again, setAgain] = useState(0)
  const [search, setSearch] = useState('')
  const [busy, setBusy] = useState(false)
  const [came, setCame] = useState<Spot[]>([])
  const [asked, setAsked] = useState<Asked>()
  const list = useRef<HTMLUListElement>(null)

  const where = `${key(place)} ${path}`
  const [shown, setShown] = useState(where)
  if (shown !== where) {
    setShown(where)
    setTyped(path)
    setContents(undefined)
    setProblem(undefined)
    setChosen(new Set())
    setActive(undefined)
    setAnchor(undefined)
    setAsked(undefined)
    setText('')
    setSearch('')
  }
  // A device that left and came back is read again.
  const udid = place.kind === 'computer' ? undefined : place.udid
  const here = !udid || snapshot.connected.some((d) => d.udid === udid && d.trust === 'trusted')

  useEffect(() => {
    let isActive = true
    const target: FilePlace = place
    async function read() {
      setBusy(true)
      try {
        if (search) {
          const params = { place: target, folder: path, text: search }
          const reply = await call({ method: 'find_files', params })
          if (!isActive || reply.kind !== 'matches') return
          setContents((before) => ({
            rows: reply.data.matches,
            writable: before?.writable ?? false,
            leftOut: 0,
            searched: { text: search, more: reply.data.more },
          }))
        } else {
          const params = { place: target, folder: path }
          const reply = await call({ method: 'list_files', params })
          if (!isActive || reply.kind !== 'files') return
          const { entries, writable, left_out } = reply.data
          setContents({
            rows: entries.map((entry) => ({ path: within(path, entry.name), entry })),
            writable,
            leftOut: left_out,
          })
        }
        setProblem(undefined)
      } catch (reason) {
        if (!isActive) return
        setContents(undefined)
        setProblem(failureText(reason))
      } finally {
        if (isActive) setBusy(false)
      }
    }
    void read()
    return () => {
      isActive = false
    }
    // `where` stands for the place and the path, whose objects are new in every snapshot.
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [where, here, search, again, explorer.changes])

  const rows = useMemo(
    () =>
      (contents?.rows ?? [])
        .filter((row) => hidden || !row.entry.name.startsWith('.'))
        .sort((a, b) => {
          const folders = Number(b.entry.kind === 'folder') - Number(a.entry.kind === 'folder')
          if (folders !== 0) return folders
          const by =
            order === 'name'
              ? 0
              : order === 'size'
                ? a.entry.size - b.entry.size
                : (a.entry.modified ?? 0) - (b.entry.modified ?? 0)
          return (by || names.compare(a.entry.name, b.entry.name)) * (reversed ? -1 : 1)
        }),
    [contents, hidden, order, reversed],
  )
  const covered = (contents?.rows.length ?? 0) - rows.length
  const picked = rows.filter((row) => chosen.has(row.path))
  const at = Math.max(
    0,
    rows.findIndex((row) => row.path === active),
  )
  const writable = (contents?.writable ?? false) && !search
  const marked = explorer.bookmarks.some((b) => same(b.place, place) && b.path === path)

  const move = (to: Spot) => {
    if (same(to.place, place) && to.path === path) return
    setCame((before) => [...before.slice(-49), spot])
    onGo(to)
  }
  const choose = (index: number, how: 'only' | 'add' | 'range') => {
    const row = rows[index]
    if (!row) return
    setActive(row.path)
    document.getElementById(`${id}-${index}`)?.scrollIntoView({ block: 'nearest' })
    if (how === 'range') {
      const start = rows.findIndex((r) => r.path === anchor)
      const other = start < 0 ? index : start
      const [from, to] = [Math.min(other, index), Math.max(other, index)]
      setChosen(new Set(rows.slice(from, to + 1).map((r) => r.path)))
      return
    }
    setAnchor(row.path)
    setChosen((before) => {
      if (how === 'only') return new Set([row.path])
      const next = new Set(before)
      if (!next.delete(row.path)) next.add(row.path)
      return next
    })
  }
  const open = (row: Row | undefined) => {
    if (!row) return
    if (row.entry.kind === 'folder') move({ place, path: row.path })
    else {
      setChosen(new Set([row.path]))
      setAsked({ kind: 'details', rows: [row] })
    }
  }
  const closed = () => {
    setAsked(undefined)
    list.current?.focus()
  }
  const copy = () => {
    if (picked.length === 0) return
    void send({
      method: 'copy_files',
      params: {
        from: place,
        paths: picked.map((r) => r.path),
        to: other.place,
        folder: other.path,
      },
    })
  }

  return (
    <section
      className={props.isTarget ? 'pane target' : 'pane'}
      data-side={side}
      aria-label={t(side === 0 ? 'files.left' : 'files.right')}
    >
      <div className="where">
        <button
          className="plain icon"
          aria-label={t('files.back')}
          disabled={came.length === 0}
          onClick={() => {
            const last = came.at(-1)
            if (!last) return
            setCame(came.slice(0, -1))
            onGo(last)
          }}
        >
          <ArrowLeftIcon aria-hidden />
        </button>
        <button
          className="plain icon"
          aria-label={t('files.up')}
          disabled={path === '/'}
          onClick={() => {
            move({ place, path: above(path) })
          }}
        >
          <ArrowUpIcon aria-hidden />
        </button>
        <Places
          spot={spot}
          home={explorer.home}
          snapshot={snapshot}
          apps={apps}
          label={t(side === 0 ? 'files.place.left' : 'files.place.right')}
          onChoose={move}
        />
        <button
          className="plain icon"
          aria-label={t('files.again')}
          onClick={() => {
            setAgain((n) => n + 1)
          }}
        >
          <ArrowClockwiseIcon aria-hidden />
        </button>
        <button
          className="plain icon"
          aria-label={t('files.bookmark')}
          aria-pressed={marked}
          onClick={() =>
            void send(
              marked
                ? { method: 'remove_bookmark', params: { place, path } }
                : {
                    method: 'add_bookmark',
                    params: { place, path, label: labelOf(spot, snapshot, apps) },
                  },
            )
          }
        >
          <BookmarkSimpleIcon aria-hidden weight={marked ? 'fill' : 'regular'} />
        </button>
      </div>
      <form
        className="where"
        onSubmit={(event) => {
          event.preventDefault()
          const wanted = `/${typed.trim().replace(/^\/+|\/+$/g, '')}`.replace(/\/{2,}/g, '/')
          setTyped(wanted)
          move({ place, path: wanted })
        }}
      >
        <input
          type="text"
          aria-label={t('files.path')}
          spellCheck={false}
          value={typed}
          onChange={(event) => {
            setTyped(event.target.value)
          }}
        />
      </form>
      <form
        className="where"
        role="search"
        onSubmit={(event) => {
          event.preventDefault()
          setChosen(new Set())
          setSearch(text.trim())
        }}
      >
        <input
          type="search"
          aria-label={t('files.search')}
          placeholder={t('files.search')}
          value={text}
          onChange={(event) => {
            setText(event.target.value)
            if (event.target.value === '') setSearch('')
          }}
        />
        <button disabled={text.trim() === ''}>{t('files.search.go')}</button>
      </form>
      <div className="columns">
        {(['name', 'size', 'modified'] as const).map((each) => (
          <button
            key={each}
            className="plain"
            aria-label={[
              t('files.sort', { by: t(`files.${each}`) }),
              order === each && t(reversed ? 'files.sort.down' : 'files.sort.up'),
            ]
              .filter(Boolean)
              .join(', ')}
            aria-pressed={order === each}
            onClick={() => {
              if (order === each) setReversed(!reversed)
              else {
                setOrder(each)
                setReversed(false)
              }
            }}
          >
            {t(`files.${each}`)}
            {order === each && <span aria-hidden>{reversed ? '↓' : '↑'}</span>}
          </button>
        ))}
      </div>
      <ul
        ref={list}
        role="listbox"
        aria-multiselectable
        aria-label={t('files.in', { folder: path })}
        aria-busy={busy}
        aria-activedescendant={rows[at] ? `${id}-${at}` : undefined}
        tabIndex={0}
        onKeyDown={(event) => {
          const step = { ArrowDown: 1, ArrowUp: -1, PageDown: 15, PageUp: -15 }[event.key]
          const edge = event.key === 'Home' ? 0 : event.key === 'End' ? rows.length - 1 : undefined
          if (step !== undefined || edge !== undefined) {
            const to = edge ?? Math.max(0, Math.min(rows.length - 1, at + (step ?? 0)))
            choose(to, event.shiftKey ? 'range' : 'only')
          } else if (event.key === ' ') choose(at, 'add')
          else if (event.key === 'Enter') open(rows[at])
          else if (event.key === 'Backspace' && path !== '/') move({ place, path: above(path) })
          else if (event.key.toLowerCase() === 'a' && event.ctrlKey)
            setChosen(new Set(rows.map((r) => r.path)))
          else if (event.key === 'F5') copy()
          else if (event.key === 'F2' && writable && picked.length === 1)
            setAsked({ kind: 'rename', rows: picked })
          else if (event.key === 'Delete' && writable && picked.length > 0)
            setAsked({ kind: 'remove', rows: picked })
          else return
          event.preventDefault()
        }}
      >
        {rows.map((row, index) => (
          <li
            key={row.path}
            id={`${id}-${index}`}
            role="option"
            aria-selected={chosen.has(row.path)}
            className={index === at ? 'active' : undefined}
            data-folder={row.entry.kind === 'folder' && contents?.writable ? row.path : undefined}
            onClick={(event) => {
              choose(index, event.shiftKey ? 'range' : event.ctrlKey ? 'add' : 'only')
            }}
            onDoubleClick={() => {
              open(row)
            }}
            onMouseDown={(event) => {
              // Otherwise dragging selects the text of the page.
              event.preventDefault()
              list.current?.focus()
            }}
            onPointerDown={(event) => {
              if (event.button !== 0 || event.pointerType === 'touch') return
              const isChosen = chosen.has(row.path)
              if (!isChosen && !event.shiftKey && !event.ctrlKey) choose(index, 'only')
              props.onPress(isChosen ? picked.map((r) => r.path) : [row.path], event)
            }}
          >
            <KindIcon entry={row.entry} />
            <span className="name" title={search ? row.path : row.entry.name}>
              {row.entry.name}
              {search !== '' && <span className="quiet">{above(row.path)}</span>}
            </span>
            <span className="quiet">
              {row.entry.kind === 'file' ? bytes(row.entry.size) : ''}
              {row.entry.kind === 'other' && t('files.other')}
            </span>
            <span className="quiet">
              {row.entry.modified === null ? '' : moment(row.entry.modified)}
            </span>
          </li>
        ))}
      </ul>
      {problem && (
        <p role="alert" className="error">
          {problem}
        </p>
      )}
      <p className="quiet" aria-live="polite">
        {[
          !contents && !problem && t('files.reading'),
          contents?.searched && busy && t('files.searching'),
          contents && picked.length === 0 && t('files.count', { count: count(rows.length) }),
          picked.length > 0 && t('files.chosen', { count: count(picked.length) }),
          contents?.searched?.more && t('files.search.more'),
          contents !== undefined &&
            contents.leftOut > 0 &&
            t('files.left_out', { count: count(contents.leftOut) }),
          contents && !contents.writable && t('files.read_only'),
        ]
          .filter(Boolean)
          .join(' ')}
        {(covered > 0 || hidden) && (
          <button
            className="inline"
            onClick={() => {
              setHidden(!hidden)
            }}
          >
            {hidden ? t('files.hidden.hide') : t('files.hidden.show', { count: count(covered) })}
          </button>
        )}
      </p>
      <div className="actions start">
        <button disabled={picked.length === 0} onClick={copy}>
          {t(side === 0 ? 'files.copy.right' : 'files.copy.left')}
        </button>
        <button
          disabled={picked.length !== 1}
          onClick={() => {
            setAsked({ kind: 'details', rows: picked })
          }}
        >
          {t('files.details')}
        </button>
        {contents?.writable && (
          <>
            <button
              disabled={!writable}
              onClick={() => {
                setAsked({ kind: 'folder' })
              }}
            >
              {t('files.folder')}
            </button>
            <button
              disabled={!writable || picked.length !== 1}
              onClick={() => {
                setAsked({ kind: 'rename', rows: picked })
              }}
            >
              {t('files.rename')}
            </button>
            <button
              disabled={!writable || picked.length === 0}
              onClick={() => {
                setAsked({ kind: 'remove', rows: picked })
              }}
            >
              {t('files.remove')}
            </button>
          </>
        )}
        {place.kind !== 'computer' && !explorer.mounts.some((m) => same(m.place, place)) && (
          <button onClick={() => void send({ method: 'mount', params: { place } })}>
            {t('files.mount')}
          </button>
        )}
      </div>
      {asked?.kind === 'folder' && (
        <NameDialog
          title={t('files.folder.title')}
          name=""
          onClose={closed}
          onName={(name) =>
            call({ method: 'make_folder', params: { place, path: within(path, name) } })
          }
        />
      )}
      {asked?.kind === 'rename' && asked.rows[0] && (
        <NameDialog
          title={t('files.rename.title')}
          name={asked.rows[0].entry.name}
          onClose={closed}
          onName={(name) =>
            call({
              method: 'rename_file',
              params: { place, path: asked.rows[0]?.path ?? '', name },
            })
          }
        />
      )}
      {asked?.kind === 'remove' && (
        <RemoveDialog place={place} paths={asked.rows.map((r) => r.path)} onClose={closed} />
      )}
      {asked?.kind === 'details' && asked.rows[0] && (
        <FileDetailsDialog
          place={place}
          path={asked.rows[0].path}
          snapshot={snapshot}
          onOpen={(reveal) => openFile(place, asked.rows[0]?.path ?? '', reveal)}
          onClose={closed}
        />
      )}
    </section>
  )
}

function KindIcon({ entry }: { entry: Entry }) {
  const Icon =
    entry.kind === 'folder' ? FolderIcon : entry.kind === 'file' ? FileIcon : QuestionIcon
  return (
    <span className="kind">
      <Icon
        aria-label={entry.kind === 'folder' ? t('files.kind.folder') : undefined}
        aria-hidden={entry.kind !== 'folder'}
        weight={entry.kind === 'folder' ? 'fill' : 'regular'}
      />
      {entry.link && <LinkSimpleIcon aria-label={t('files.kind.link')} />}
    </span>
  )
}

function deviceName(snapshot: Snapshot, udid: string): string {
  const { connected, remembered } = snapshot
  return (
    connected.find((d) => d.udid === udid)?.facts?.name ??
    remembered.find((d) => d.udid === udid)?.name ??
    t('unnamed')
  )
}

export function placeName(
  place: FilePlace,
  snapshot: Snapshot,
  apps: Record<string, SharingApp[]>,
): string {
  if (place.kind === 'computer') return t('files.computer')
  const device = deviceName(snapshot, place.udid)
  if (place.kind === 'media') return t('files.media', { device })
  const app = apps[place.udid]?.find((a) => a.id === place.app)?.name ?? place.app
  return t('files.app', { app, device })
}

function labelOf(spot: Spot, snapshot: Snapshot, apps: Record<string, SharingApp[]>): string {
  const place = placeName(spot.place, snapshot, apps)
  return spot.path === '/' ? place : `${nameOf(spot.path)} (${place})`
}

function Places(props: {
  spot: Spot
  home: string
  snapshot: Snapshot
  apps: Record<string, SharingApp[]>
  label: string
  onChoose: (spot: Spot) => void
}) {
  const { spot, snapshot, apps } = props
  const { bookmarks } = snapshot.explorer
  const devices = snapshot.connected.filter((d) => d.trust === 'trusted')
  const places: { place: FilePlace; path: string }[] = [
    { place: { kind: 'computer' }, path: props.home || '/' },
    ...devices.flatMap(({ udid }) => [
      { place: { kind: 'media', udid } as const, path: '/' },
      ...(apps[udid] ?? []).map((app) => ({
        place: { kind: 'app', udid, app: app.id } as const,
        path: '/',
      })),
    ]),
  ]
  // A device that left stays readable as the choice that it was.
  if (!places.some((p) => same(p.place, spot.place))) places.push({ place: spot.place, path: '/' })
  return (
    <select
      aria-label={props.label}
      value={key(spot.place)}
      onChange={(event) => {
        const { value } = event.target
        const target = value.startsWith('bookmark ')
          ? bookmarks[Number(value.slice(9))]
          : places.find((p) => key(p.place) === value)
        if (target) props.onChoose({ place: target.place, path: target.path })
      }}
    >
      {places.map(({ place }) => (
        <option key={key(place)} value={key(place)}>
          {placeName(place, snapshot, apps)}
        </option>
      ))}
      {bookmarks.length > 0 && (
        <optgroup label={t('files.bookmarks')}>
          {bookmarks.map((bookmark, index) => (
            <option key={`${key(bookmark.place)} ${bookmark.path}`} value={`bookmark ${index}`}>
              {bookmark.label}
            </option>
          ))}
        </optgroup>
      )}
    </select>
  )
}

function NameDialog(props: {
  title: string
  name: string
  onName: (name: string) => Promise<unknown>
  onClose: () => void
}) {
  const dialog = useRef<HTMLDialogElement>(null)
  const [name, setName] = useState(props.name)
  const [error, setError] = useState<string>()
  const id = useId()
  useEffect(() => {
    dialog.current?.showModal()
    const input = dialog.current?.querySelector('input')
    // The ending usually stays.
    if (!input) return
    const dot = input.value.lastIndexOf('.')
    input.setSelectionRange(0, dot > 0 ? dot : input.value.length)
  }, [])
  return (
    <dialog ref={dialog} aria-labelledby={id} onClose={props.onClose}>
      <form
        onSubmit={(event) => {
          event.preventDefault()
          setError(undefined)
          props.onName(name).then(
            () => dialog.current?.close(),
            (reason: unknown) => {
              setError(failureText(reason))
            },
          )
        }}
      >
        <h2 id={id}>{props.title}</h2>
        <label className="stacked">
          {t('files.name')}
          <input
            type="text"
            autoFocus
            spellCheck={false}
            value={name}
            onChange={(event) => {
              setName(event.target.value)
            }}
          />
        </label>
        {error && (
          <p role="alert" className="error">
            {error}
          </p>
        )}
        <div className="actions">
          <button type="button" onClick={() => dialog.current?.close()}>
            {t('action.cancel')}
          </button>
          <button className="primary" disabled={name.trim() === ''}>
            {t('files.name.save')}
          </button>
        </div>
      </form>
    </dialog>
  )
}

function RemoveDialog(props: { place: FilePlace; paths: string[]; onClose: () => void }) {
  const { place, paths } = props
  const dialog = useRef<HTMLDialogElement>(null)
  const [error, setError] = useState<string>()
  const [busy, setBusy] = useState(false)
  const id = useId()
  const forever = place.kind !== 'computer'
  useEffect(() => {
    dialog.current?.showModal()
  }, [])
  const what =
    paths.length === 1 ? nameOf(paths[0] ?? '') : t('files.these', { count: count(paths.length) })
  return (
    <dialog ref={dialog} aria-labelledby={id} onClose={props.onClose}>
      <h2 id={id}>{t(forever ? 'files.forever.title' : 'files.trash.title', { what })}</h2>
      <p>{t(forever ? 'files.forever.help' : 'files.trash.help')}</p>
      {error && (
        <p role="alert" className="error">
          {error}
        </p>
      )}
      <div className="actions">
        <button autoFocus onClick={() => dialog.current?.close()}>
          {t('action.cancel')}
        </button>
        <button
          className="danger"
          disabled={busy}
          onClick={() => {
            setBusy(true)
            setError(undefined)
            call({ method: 'remove_files', params: { place, paths, forever } }).then(
              () => dialog.current?.close(),
              (reason: unknown) => {
                setError(failureText(reason))
                setBusy(false)
              },
            )
          }}
        >
          {t(forever ? 'files.forever' : 'files.trash')}
        </button>
      </div>
    </dialog>
  )
}
