import {
  ArrowCounterClockwiseIcon,
  CheckCircleIcon,
  HardDrivesIcon,
  WarningIcon,
} from '@phosphor-icons/react'
import { useEffect, useRef, useState } from 'react'
import type { ArchiveRecord } from '../bindings/ArchiveRecord'
import type { CheckResult } from '../bindings/CheckResult'
import type { Displaced } from '../bindings/Displaced'
import type { Failure } from '../bindings/Failure'
import type { Filter } from '../bindings/Filter'
import type { FolderState } from '../bindings/FolderState'
import type { PlanSummary } from '../bindings/PlanSummary'
import type { ReplicaRecord } from '../bindings/ReplicaRecord'
import type { Request } from '../bindings/Request'
import type { Snapshot } from '../bindings/Snapshot'
import type { SyncResult } from '../bindings/SyncResult'
import type { Task } from '../bindings/Task'
import type { UpkeepItem } from '../bindings/UpkeepItem'
import { bytes, count, moment } from '../format'
import { t } from '../messages'
import { call, chooseFolder, failureText } from '../service'
import { Usage } from './Usage'

const PAGE = 200
const idle: FolderState = { task: null, checked: null, synced: null, plan: null, problem: null }

/** Every archive beside its second copy, with what is known about both. */
export function StoragePage(props: { snapshot: Snapshot; onBrowse: (filter: Filter) => void }) {
  const { snapshot, onBrowse } = props
  const { imports, upkeep } = snapshot
  const [error, setError] = useState<string>()

  async function addArchive() {
    setError(undefined)
    try {
      const path = await chooseFolder()
      if (path !== null) await call({ method: 'add_archive', params: { path } })
    } catch (reason) {
      setError(failureText(reason))
    }
  }

  if (imports.archives.length === 0) {
    return (
      <div className="empty">
        <HardDrivesIcon aria-hidden weight="light" size={56} />
        <h1>{t('storage.empty')}</h1>
        <p className="quiet">{t('storage.empty.help')}</p>
        {error && (
          <p role="alert" className="error">
            {error}
          </p>
        )}
        <button className="primary" onClick={() => void addArchive()}>
          {t('import.folder')}
        </button>
        {/* A phone can be looked at before anything is saved. */}
        <Usage revision={imports.catalog} drives={snapshot.drives} onBrowse={onBrowse} />
      </div>
    )
  }
  return (
    <div className="storage">
      <h1 className="unseen">{t('nav.storage')}</h1>
      {imports.archives.map((archive) => (
        <Archive
          key={archive.id}
          archive={archive}
          state={upkeep.folders[archive.id] ?? idle}
          replicas={upkeep.replicas.filter((r) => r.archive === archive.id)}
          states={upkeep.folders}
        />
      ))}
      <Usage revision={imports.catalog} drives={snapshot.drives} onBrowse={onBrowse} />
    </div>
  )
}

function Archive(props: {
  archive: ArchiveRecord
  state: FolderState
  replicas: ReplicaRecord[]
  states: Record<string, FolderState | undefined>
}) {
  const { archive, state, replicas, states } = props
  return (
    <article className="pair" aria-label={archive.path}>
      <section aria-label={t('storage.archive')}>
        <FolderHead id={archive.id} path={archive.path} kind={t('storage.archive')} />
        <Health checked={state.checked} />
        {isDamaged(state) && (
          <p>{t(replicas.length > 0 ? 'storage.damaged.archive' : 'storage.damaged.alone')}</p>
        )}
        <Checking id={archive.id} state={state}>
          {replicas.length > 0 && <NewReplica archive={archive} isFirst={false} />}
        </Checking>
      </section>
      {replicas.map((replica) => (
        <Replica key={replica.id} replica={replica} state={states[replica.id] ?? idle} />
      ))}
      {replicas.length === 0 && (
        <section className="missing" aria-label={t('storage.copy')}>
          <NewReplica archive={archive} isFirst />
        </section>
      )}
    </article>
  )
}

/** Many buttons on this page have the same name. This tells which folder they are for. */
const folderOf = (id: string) => ({ 'aria-describedby': `folder-${id}` })

function isDamaged({ checked, synced }: FolderState): boolean {
  return checked !== null && checked.problems > 0 && (synced?.at ?? 0) <= checked.at
}

function FolderHead({ id, path, kind }: { id: string; path: string; kind: string }) {
  return (
    <div>
      <p className="quiet">{kind}</p>
      <h2 className="headline">{path.split('/').at(-1) ?? path}</h2>
      <p id={`folder-${id}`} className="path quiet" title={path}>
        {path}
      </p>
    </div>
  )
}

/** Runs requests one at a time and keeps the reason of a failure. */
function useRequests() {
  const [busy, setBusy] = useState(false)
  const [failure, setFailure] = useState<Failure>()
  async function send(request: Request): Promise<boolean> {
    setBusy(true)
    setFailure(undefined)
    try {
      await call(request)
      return true
    } catch (reason) {
      const code = (reason as Partial<Failure> | null)?.code ?? 'internal'
      setFailure({ code, message: failureText(reason) })
      return false
    } finally {
      setBusy(false)
    }
  }
  return { busy, failure, setFailure, send }
}

function Problem({ text }: { text: string | null | undefined }) {
  if (!text) return null
  return (
    <p role="alert" className="caution">
      <WarningIcon aria-hidden />
      {text}
    </p>
  )
}

/** What the last check proved, and no more than that. */
function Health({ checked }: { checked: CheckResult | null }) {
  if (!checked) return <p className="quiet">{t('storage.unchecked')}</p>
  const when = moment(checked.at)
  const files = count(checked.files)
  if (checked.problems + checked.lost_records > 0) {
    return (
      <p className="caution">
        <WarningIcon aria-hidden />
        <span>
          <b>{t('storage.damaged', { count: count(checked.problems) })}</b>{' '}
          {checked.lost_records > 0 &&
            t('storage.lost_records', { count: count(checked.lost_records) })}{' '}
          {t('storage.checked', { when })}
        </span>
      </p>
    )
  }
  if (checked.files === 0) return <p className="quiet">{t('storage.no_records', { when })}</p>
  return (
    <p className="fact">
      {checked.contents && <CheckCircleIcon aria-hidden className="good" />}
      <span>
        <b>{t(checked.contents ? 'storage.sound' : 'storage.sizes', { count: files })}</b>{' '}
        {t('storage.checked', { when })}
      </span>
    </p>
  )
}

/** What can be done with a folder. The things that matter less stay folded away. */
function Checking(props: {
  id: string
  state: FolderState
  main?: React.ReactNode
  children?: React.ReactNode
}) {
  const { id, state } = props
  const { busy, failure, send } = useRequests()
  const check = (contents: boolean) =>
    void send({ method: 'check_folder', params: { id, contents } })
  return (
    <>
      <Problem text={failure?.message ?? state.problem} />
      {state.task ? (
        <Progress id={id} task={state.task} />
      ) : (
        <div className="actions start">
          {props.main}
          <button
            {...folderOf(id)}
            disabled={busy}
            onClick={() => {
              check(true)
            }}
          >
            {t('storage.check')}
          </button>
        </div>
      )}
      <Items id={id} state={state} />
      {!state.task && (
        <details>
          <summary>{t('storage.more')}</summary>
          <div className="further">
            <button
              {...folderOf(id)}
              className="inline"
              disabled={busy}
              onClick={() => {
                check(false)
              }}
            >
              {t('storage.check.quick')}
            </button>
            {props.children}
          </div>
        </details>
      )}
    </>
  )
}

function Progress({ id, task }: { id: string; task: Task }) {
  const { busy, send } = useRequests()
  return (
    <div className="work">
      <span role="status">{t(`storage.task.${task.kind}`)}</span>
      <progress
        aria-label={t(`storage.task.${task.kind}`)}
        max={task.total ?? undefined}
        value={task.total === null ? undefined : task.files}
      />
      <span className="quiet">
        {task.total === null
          ? t('storage.files', { count: count(task.files) })
          : t('storage.files.of', { count: count(task.files), total: count(task.total) })}
        {task.bytes > 0 && `, ${bytes(task.bytes)}`}
      </span>
      <button
        {...folderOf(id)}
        disabled={busy}
        onClick={() => void send({ method: 'stop_upkeep', params: { id } })}
      >
        {t('storage.stop')}
      </button>
    </div>
  )
}

function Replica({ replica, state }: { replica: ReplicaRecord; state: FolderState }) {
  const { id } = replica
  const { busy, failure, send } = useRequests()
  const { plan, synced, checked } = state
  const compare = (contents: boolean) =>
    void send({ method: 'preview_replica', params: { id, contents } })
  return (
    <section aria-label={t('storage.copy')}>
      <FolderHead id={id} path={replica.path} kind={t('storage.copy')} />
      {synced && checked && synced.at > checked.at ? (
        <p className="quiet">{t('storage.unchecked.since')}</p>
      ) : (
        <Health checked={checked} />
      )}
      {isDamaged(state) && !plan && <p>{t('storage.damaged.copy')}</p>}
      {synced && !state.task && <Synced synced={synced} />}
      {plan && !state.task && (
        <Plan
          key={plan.number}
          id={id}
          plan={plan}
          busy={busy}
          onApply={(displace) =>
            void send({ method: 'apply_replica', params: { id, plan: plan.number, displace } })
          }
        />
      )}
      <Problem text={failure?.message} />
      <Checking
        id={id}
        state={state}
        main={
          <button
            {...folderOf(id)}
            className={plan ? undefined : 'primary'}
            disabled={busy}
            onClick={() => {
              compare(true)
            }}
          >
            {t(plan ? 'storage.compare.again' : 'storage.compare')}
          </button>
        }
      >
        <button
          {...folderOf(id)}
          className="inline"
          disabled={busy}
          onClick={() => {
            compare(false)
          }}
        >
          {t('storage.compare.quick')}
        </button>
        <button
          {...folderOf(id)}
          className="inline"
          disabled={busy}
          onClick={() => void send({ method: 'remove_replica', params: { id } })}
        >
          {t('storage.copy.remove')}
        </button>
      </Checking>
      <Aside id={id} changed={synced?.at ?? 0} />
    </section>
  )
}

function Synced({ synced }: { synced: SyncResult }) {
  const isComplete = synced.failed + synced.not_reached === 0 && synced.ended === null
  const facts = [
    synced.written > 0 && t('storage.written', { count: count(synced.written) }),
    synced.moved_aside > 0 && t('storage.moved', { count: count(synced.moved_aside) }),
    synced.left > 0 && t('storage.left', { count: count(synced.left) }),
    synced.failed > 0 && t('storage.failed', { count: count(synced.failed) }),
    synced.not_reached > 0 && t('storage.not_reached', { count: count(synced.not_reached) }),
    synced.ended && t(`storage.ended.${synced.ended}`),
  ].filter((fact) => typeof fact === 'string')
  return (
    <p className={isComplete ? 'quiet' : 'caution'}>
      {!isComplete && <WarningIcon aria-hidden />}
      <span>
        {t('storage.synced', { when: moment(synced.at) })} {facts.join(' ')}
      </span>
    </p>
  )
}

function Plan(props: {
  id: string
  plan: PlanSummary
  busy: boolean
  onApply: (moves: boolean) => void
}) {
  // Kept here, so that a new comparison starts without it.
  const [moves, setMoves] = useState(false)
  const { contents, totals } = props.plan
  const lines = [
    [totals.new, 'storage.plan.new'],
    [totals.changed, 'storage.plan.changed'],
    [totals.unrecorded, 'storage.plan.unrecorded'],
    [totals.replica_only, 'storage.plan.replica_only'],
    [totals.timestamp_only, 'storage.plan.timestamp_only'],
    [totals.uncertain, 'storage.plan.uncertain'],
  ] as const
  const equal = contents ? totals.proven_equal : totals.assumed_equal
  const found = lines.filter(([number]) => number > 0)
  const isUseful = totals.new + totals.changed + totals.unrecorded + totals.replica_only > 0
  return (
    <div className="plan">
      <h3>{t(found.length === 0 ? 'storage.plan.none' : 'storage.plan')}</h3>
      <ul>
        {found.map(([number, text]) => (
          <li key={text}>{t(text, { count: count(number) })}</li>
        ))}
        {equal > 0 && (
          <li className="quiet">
            {t(contents ? 'storage.plan.equal' : 'storage.plan.assumed', { count: count(equal) })}
          </li>
        )}
      </ul>
      {totals.replica_only > 0 && (
        <label>
          <input
            type="checkbox"
            checked={moves}
            onChange={(event) => {
              setMoves(event.target.checked)
            }}
          />
          {t('storage.plan.move')}
        </label>
      )}
      {isUseful && (
        <>
          <p className="quiet">{t('storage.apply.help')}</p>
          <div className="actions start">
            <button
              {...folderOf(props.id)}
              className="primary"
              disabled={props.busy}
              onClick={() => {
                props.onApply(moves)
              }}
            >
              {t('storage.apply')}
            </button>
          </div>
        </>
      )}
    </div>
  )
}

interface Page<T> {
  entries: T[]
  more: boolean
}

async function itemsOf(id: string, offset: number): Promise<Page<UpkeepItem>> {
  const reply = await call({ method: 'upkeep_items', params: { id, offset, limit: PAGE } })
  if (reply.kind !== 'upkeep_items') return { entries: [], more: false }
  return { entries: reply.data.items, more: reply.data.more }
}

async function displacedOf(id: string, offset: number): Promise<Page<Displaced>> {
  const reply = await call({ method: 'displaced', params: { id, offset, limit: PAGE } })
  if (reply.kind !== 'displaced') return { entries: [], more: false }
  return { entries: reply.data.files, more: reply.data.more }
}

/** Reads a long list piece by piece, and from the start for each new version of it. */
function usePages<T>(
  load: (id: string, offset: number) => Promise<Page<T>>,
  id: string,
  version: string | null,
) {
  const [page, setPage] = useState<Page<T>>()
  const [error, setError] = useState<string>()
  // As many as were read before come back after a change, so the list keeps its place.
  const wanted = useRef(0)

  useEffect(() => {
    if (version === null) return
    let active = true
    async function start() {
      let { entries, more } = await load(id, 0)
      while (active && more && entries.length < wanted.current) {
        const next = await load(id, entries.length)
        entries = [...entries, ...next.entries]
        more = next.more && next.entries.length > 0
      }
      return { entries, more }
    }
    start().then(
      (first) => {
        if (!active) return
        setPage(first)
        setError(undefined)
      },
      (reason: unknown) => {
        if (active) setError(failureText(reason))
      },
    )
    return () => {
      active = false
    }
  }, [load, id, version])

  async function more() {
    if (!page) return
    try {
      const next = await load(id, page.entries.length)
      const entries = [...page.entries, ...next.entries]
      wanted.current = entries.length
      setError(undefined)
      // Another list, or a second click, may have been quicker.
      setPage((now) => (now === page ? { entries, more: next.more } : now))
    } catch (reason) {
      setError(failureText(reason))
    }
  }
  return { page, error, setError, more }
}

function ShowMore({ id, onClick }: { id: string; onClick: () => Promise<void> }) {
  return (
    <button {...folderOf(id)} className="inline" onClick={() => void onClick()}>
      {t('storage.show_more')}
    </button>
  )
}

/** The files behind the last result. */
function Items({ id, state }: { id: string; state: FolderState }) {
  const { task, checked, synced, plan } = state
  const version = `${checked?.at ?? 0} ${synced?.at ?? 0} ${plan?.number ?? 0} ${task?.kind ?? ''}`
  const { page, error, more } = usePages(itemsOf, id, version)

  if (!page?.entries.length) return <Problem text={error} />
  return (
    <details>
      <summary {...folderOf(id)}>{t('storage.items')}</summary>
      <Problem text={error} />
      <ul className="found">
        {page.entries.map((item) => (
          <li key={`${item.what} ${item.path}`}>
            <span className="path" title={item.path}>
              {item.path}
            </span>
            <span className="quiet" title={item.detail ?? undefined}>
              {t(`what.${item.what}`)}
            </span>
          </li>
        ))}
      </ul>
      {page.more && <ShowMore id={id} onClick={more} />}
    </details>
  )
}

/** Files that updates replaced or moved. Nothing of them is ever deleted here. */
function Aside({ id, changed }: { id: string; changed: number }) {
  const [open, setOpen] = useState(false)
  const [restored, setRestored] = useState(0)
  const [busy, setBusy] = useState(false)
  const summary = useRef<HTMLElement>(null)
  const version = open ? `${changed} ${restored}` : null
  const { page, error, setError, more } = usePages(displacedOf, id, version)

  async function restore(file: Displaced) {
    setError(undefined)
    setBusy(true)
    try {
      await call({ method: 'restore', params: { id, run: file.run, path: file.path } })
      setRestored((n) => n + 1)
      // The button that was pressed goes away with its file.
      summary.current?.focus()
    } catch (reason) {
      setError(failureText(reason))
    } finally {
      setBusy(false)
    }
  }

  return (
    <details
      onToggle={(event) => {
        setOpen(event.currentTarget.open)
      }}
    >
      <summary ref={summary} {...folderOf(id)}>
        {t('storage.aside')}
      </summary>
      <Problem text={error} />
      {page?.entries.length === 0 && <p className="quiet">{t('storage.aside.none')}</p>}
      <ul className="found">
        {page?.entries.map((file) => (
          <li key={`${file.run} ${file.path}`}>
            <span className="path" title={file.path}>
              {file.path}
            </span>
            <button
              className="inline"
              aria-label={t('storage.aside.restore.file', { path: file.path })}
              disabled={busy}
              onClick={() => void restore(file)}
            >
              <ArrowCounterClockwiseIcon aria-hidden />
              {t('storage.aside.restore')}
            </button>
          </li>
        ))}
      </ul>
      {page?.more && <ShowMore id={id} onClick={more} />}
    </details>
  )
}

function NewReplica({ archive, isFirst }: { archive: ArchiveRecord; isFirst: boolean }) {
  const { busy, failure, setFailure, send } = useRequests()
  const [path, setPath] = useState<string>()
  const confirm = useRef<HTMLDialogElement>(null)
  const isQuestion = failure?.code === 'needs_confirmation'

  useEffect(() => {
    if (isQuestion) confirm.current?.showModal()
  }, [isQuestion])

  const add = (folder: string, confirmed: boolean) =>
    send({ method: 'add_replica', params: { archive: archive.id, path: folder, confirmed } })

  async function choose() {
    try {
      const folder = await chooseFolder()
      if (folder === null) return
      setPath(folder)
      await add(folder, false)
    } catch (reason) {
      setFailure({ code: 'internal', message: failureText(reason) })
    }
  }

  return (
    <>
      {isFirst && (
        <>
          <h2>{t('storage.copy.none')}</h2>
          <p className="quiet">{t('storage.copy.help')}</p>
        </>
      )}
      {!isQuestion && <Problem text={failure?.message} />}
      <button
        {...folderOf(archive.id)}
        className={isFirst ? undefined : 'inline'}
        disabled={busy}
        onClick={() => void choose()}
      >
        {t(isFirst ? 'storage.copy.add' : 'storage.copy.another')}
      </button>
      <dialog
        ref={confirm}
        aria-labelledby="same-drive"
        onClose={() => {
          setFailure(undefined)
        }}
      >
        <h2 id="same-drive">{t('storage.copy.anyway')}</h2>
        <p>{failure?.message}</p>
        <div className="actions">
          <button onClick={() => confirm.current?.close()}>{t('action.cancel')}</button>
          <button
            className="primary"
            onClick={() => {
              confirm.current?.close()
              if (path) void add(path, true)
            }}
          >
            {t('storage.copy.use')}
          </button>
        </div>
      </dialog>
    </>
  )
}
