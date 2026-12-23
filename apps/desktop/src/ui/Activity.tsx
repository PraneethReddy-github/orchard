import { BellIcon, CheckCircleIcon, MinusCircleIcon, WarningIcon } from '@phosphor-icons/react'
import { useId, useRef, useState } from 'react'
import type { ImportTotals } from '../bindings/ImportTotals'
import type { Request } from '../bindings/Request'
import type { Snapshot } from '../bindings/Snapshot'
import { bytes, count, moment } from '../format'
import { t, type MessageKey } from '../messages'
import { call, failureText } from '../service'
import { Problem } from './Problem'

const KINDS = ['import', 'check', 'backup', 'rule', 'phone'] as const
type Kind = (typeof KINDS)[number]
export interface Entry {
  key: string
  kind: Kind
  at: number
  text: string
  detail: string | null
  isBad: boolean
  /** Ended, but without having done its work. */
  isIdle?: boolean
}
interface Kept {
  hidden: Kind[]
  /** Problems that were on the screen. */
  seen: string[]
}

const KEY = 'activity'
const SHOWN = 30

/** What ended, newest first. Failed work on backups is only known until the service ends. */
export function entries(snapshot: Snapshot): Entry[] {
  const { imports, upkeep, backups, rules, wireless } = snapshot
  const nameOf = (udid: string) =>
    snapshot.remembered.find((d) => d.udid === udid)?.name ?? t('unnamed')
  const paths = new Map([...imports.archives, ...upkeep.replicas].map((f) => [f.id, f.path]))
  const found: Entry[] = []
  for (const job of imports.jobs) {
    if (job.finished === null || job.state === 'cancelled') continue
    const isBad = job.state === 'incomplete' || job.failed > 0
    found.push({
      key: `import ${String(job.id)}`,
      kind: 'import',
      at: job.finished,
      text: t('activity.import', { count: count(job.imported), device: nameOf(job.device) }),
      detail: isBad ? t('activity.import.failed', { count: count(job.failed) }) : null,
      isBad,
    })
  }
  for (const [id, folder] of Object.entries(upkeep.folders)) {
    const path = paths.get(id)
    if (path === undefined) continue
    const { checked, synced } = folder
    if (checked) {
      const bad = checked.problems + checked.lost_records
      const isBad = bad > 0
      const good = checked.contents ? 'activity.check' : 'activity.check.sizes'
      found.push({
        key: `check ${id}`,
        kind: 'check',
        at: checked.at,
        text: t(isBad ? 'activity.check.bad' : good, {
          count: count(isBad ? bad : checked.files),
        }),
        detail: path,
        isBad,
      })
    }
    if (synced) {
      const isBad = synced.failed + synced.not_reached > 0 || synced.ended !== null
      found.push({
        key: `sync ${id}`,
        kind: 'check',
        at: synced.at,
        text: t(isBad ? 'activity.sync.bad' : 'activity.sync', { count: count(synced.written) }),
        detail: path,
        isBad,
      })
    }
  }
  for (const backup of backups.made) {
    found.push({
      key: `made ${backup.udid} ${backup.id}`,
      kind: 'backup',
      at: backup.finished,
      text: t('activity.backup.make', { device: backup.device }),
      detail: null,
      isBad: false,
    })
  }
  for (const [udid, end] of Object.entries(backups.ended)) {
    const isBad = end.problem !== null
    // Good ones are in the list of backups.
    if (end.work === 'make' && !isBad) continue
    found.push({
      key: `backup ${udid}`,
      kind: 'backup',
      at: end.at,
      text: t(isBad ? `activity.backup.${end.work}.bad` : `activity.backup.${end.work}`, {
        device: end.device,
      }),
      detail: end.problem ?? end.folder,
      isBad,
    })
  }
  for (const run of rules.runs) {
    if (run.ended === null) continue
    found.push({
      key: `rule ${String(run.id)}`,
      kind: 'rule',
      at: run.ended,
      text: `${run.name}: ${t(`rules.state.${run.state}`)}`,
      detail: run.problem ?? run.steps.join(' '),
      isBad: run.state === 'failed' || run.state === 'needs_person',
      isIdle: run.state === 'stopped' || run.state === 'not_now',
    })
  }
  for (const exchange of wireless.exchanges) {
    if (exchange.state !== 'done') continue
    const { files, names } = exchange
    const phone = wireless.phones.find((p) => p.id === exchange.phone)?.name
    found.push({
      key: `phone ${exchange.id}`,
      kind: 'phone',
      at: exchange.added,
      text: t(exchange.incoming ? 'activity.received' : 'activity.sent', {
        count: count(files),
        phone: phone ?? t('activity.phone.gone'),
      }),
      detail: names.join(', '),
      isBad: false,
    })
  }
  return found.sort((a, b) => b.at - a.at)
}

/** The bell beside the settings: what happened, and what is done most often. */
export function Activity(props: {
  snapshot: Snapshot
  onOpen: (page: 'storage' | 'phones') => void
}) {
  const { snapshot, onOpen } = props
  const dialog = useRef<HTMLDialogElement>(null)
  const title = useId()
  const [kept, setKept] = useState(restore)
  const [busy, setBusy] = useState(false)
  const [said, setSaid] = useState<string>()
  const [error, setError] = useState<string>()
  const all = entries(snapshot)
  const shown = all.filter((entry) => !kept.hidden.includes(entry.kind)).slice(0, SHOWN)
  const problems = shown.filter((entry) => entry.isBad).map(mark)
  const unseen = problems.filter((problem) => !kept.seen.includes(problem)).length
  const archive = snapshot.imports.archives[0]
  const devices = snapshot.connected.filter((d) => d.trust === 'trusted')

  const [totals, setTotals] = useState<ImportTotals>()

  function keep(next: Kept) {
    setKept(next)
    try {
      localStorage.setItem(KEY, JSON.stringify(next))
    } catch {
      // It counts until the window closes.
    }
  }
  async function ask(request: Request) {
    setBusy(true)
    setSaid(undefined)
    setError(undefined)
    try {
      const reply = await call(request)
      setSaid(
        t(reply.kind === 'import' ? `activity.said.${reply.data.state}` : 'activity.said.check'),
      )
    } catch (reason) {
      setError(failureText(reason))
    } finally {
      setBusy(false)
    }
  }
  function leave(page: 'storage' | 'phones') {
    dialog.current?.close()
    onOpen(page)
  }

  return (
    <>
      <button
        className="icon bell"
        aria-label={unseen > 0 ? t('activity.unseen', { count: count(unseen) }) : t('activity')}
        title={t('activity')}
        onClick={() => {
          setSaid(undefined)
          setError(undefined)
          call({ method: 'import_totals' }).then(
            (reply) => {
              if (reply.kind === 'import_totals') setTotals(reply.data)
            },
            // The list is still useful without the sum.
            () => undefined,
          )
          keep({ ...kept, seen: problems })
          dialog.current?.showModal()
        }}
      >
        <BellIcon aria-hidden size={22} weight={unseen > 0 ? 'fill' : 'regular'} />
      </button>
      <dialog ref={dialog} className="wide activity" aria-labelledby={title}>
        <h2 id={title}>{t('activity')}</h2>
        <div className="quick">
          {archive &&
            devices.map(({ udid, facts }) => (
              <button
                key={udid}
                disabled={busy}
                onClick={() =>
                  void ask({
                    method: 'start_import',
                    params: {
                      udid,
                      archive: archive.id,
                      selection: { kind: 'new' },
                      on_conflict: 'keep_both',
                    },
                  })
                }
              >
                {t('activity.do.import', { device: facts?.name ?? t('unnamed') })}
              </button>
            ))}
          {archive && (
            <button
              disabled={busy}
              onClick={() =>
                void ask({
                  method: 'check_folder',
                  params: { id: archive.id, contents: true },
                })
              }
            >
              {t('activity.do.check', { folder: archive.path.split('/').at(-1) ?? archive.path })}
            </button>
          )}
          <button
            onClick={() => {
              leave('phones')
            }}
          >
            {t('activity.do.send')}
          </button>
          <button
            onClick={() => {
              leave('storage')
            }}
          >
            {t('activity.do.rules')}
          </button>
        </div>
        <p role="status" className="fact">
          {said}
        </p>
        <Problem text={error} />
        {shown.length === 0 && <p className="quiet">{t('activity.none')}</p>}
        <ul className="made">
          {shown.map((entry) => (
            <li key={entry.key}>
              <span className={entry.isBad ? 'caution' : 'fact'}>
                {entry.isBad ? (
                  <WarningIcon role="img" aria-label={t('activity.problem')} />
                ) : entry.isIdle ? (
                  <MinusCircleIcon aria-hidden />
                ) : (
                  <CheckCircleIcon aria-hidden className="good" />
                )}
                {entry.text}
              </span>
              <span className="quiet">
                {moment(entry.at)}
                {entry.detail && ` · ${entry.detail}`}
              </span>
            </li>
          ))}
        </ul>
        {totals && (
          <p className="quiet">
            {t('activity.totals', { count: count(totals.files), size: bytes(totals.bytes) })}
          </p>
        )}
        <details>
          <summary>{t('activity.show')}</summary>
          {KINDS.map((kind) => (
            <label key={kind} className="check">
              <input
                type="checkbox"
                checked={!kept.hidden.includes(kind)}
                onChange={(event) => {
                  const others = kept.hidden.filter((k) => k !== kind)
                  keep({ ...kept, hidden: event.target.checked ? others : [...others, kind] })
                }}
              />
              {t(`activity.kind.${kind}` satisfies MessageKey)}
            </label>
          ))}
        </details>
        <form method="dialog" className="actions">
          <button>{t('photos.close')}</button>
        </form>
      </dialog>
    </>
  )
}

const mark = (entry: Entry) => `${entry.key}@${String(entry.at)}`

function restore(): Kept {
  try {
    const found = JSON.parse(localStorage.getItem(KEY) ?? '{}') as Partial<Kept>
    return {
      hidden: KINDS.filter((kind) => found.hidden?.includes(kind)),
      seen: Array.isArray(found.seen) ? found.seen.map(String) : [],
    }
  } catch {
    return { hidden: [], seen: [] }
  }
}
