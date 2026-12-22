import { useEffect, useId, useRef, useState } from 'react'
import type { CrashReport } from '../bindings/CrashReport'
import type { Inspected } from '../bindings/Inspected'
import type { InstalledApp } from '../bindings/InstalledApp'
import type { LeftOut } from '../bindings/LeftOut'
import type { LogPage } from '../bindings/LogPage'
import type { Reply } from '../bindings/Reply'
import type { Request } from '../bindings/Request'
import { bytes, count, moment } from '../format'
import { t } from '../messages'
import { call, chooseFolder, failureText } from '../service'
import { Problem } from './Problem'

const SECONDS = 10
const SHOWN = 50

function forget(id: number) {
  call({ method: 'forget_log', params: { id } }).catch(() => undefined)
}

/** For when something is wrong with a device. Nothing here changes it. */
export function DeviceTools({ udid }: { udid: string }) {
  const [busy, setBusy] = useState(false)
  const [problem, setProblem] = useState<string>()
  const [saved, setSaved] = useState<{ path: string; left_out: LeftOut[] }>()
  const [developer, setDeveloper] = useState<boolean | null>()
  const [apps, setApps] = useState<InstalledApp[]>()
  const [crashes, setCrashes] = useState<CrashReport[]>()
  const [chosen, setChosen] = useState<string[]>([])
  const [log, setLog] = useState<LogPage>()
  const [plain, setPlain] = useState(false)
  const confirm = useRef<HTMLDialogElement>(null)
  const title = useId()

  // What was read stays private: it goes when nobody looks at it any more.
  const kept = useRef<number>(undefined)
  const isLeft = useRef(false)
  useEffect(() => {
    isLeft.current = false
    return () => {
      isLeft.current = true
      if (kept.current !== undefined) forget(kept.current)
    }
  }, [])

  async function ask(request: Request): Promise<Reply | undefined> {
    setBusy(true)
    setProblem(undefined)
    setSaved(undefined)
    try {
      return await call(request)
    } catch (reason) {
      setProblem(failureText(reason))
      return undefined
    } finally {
      setBusy(false)
    }
  }
  async function readApps() {
    const reply = await ask({ method: 'installed_apps', params: { udid } })
    if (reply?.kind === 'installed_apps') setApps(reply.data)
  }
  async function readCrashes() {
    const reply = await ask({ method: 'crash_reports', params: { udid } })
    if (reply?.kind !== 'crash_reports') return
    setCrashes(reply.data)
    setChosen(reply.data.slice(0, 1).map((report) => report.path))
  }
  async function readLog() {
    setLog(undefined)
    if (kept.current !== undefined) forget(kept.current)
    kept.current = undefined
    const params = { udid, seconds: SECONDS, confirmed: true }
    const reply = await ask({ method: 'read_log', params })
    if (reply?.kind !== 'log') return
    if (isLeft.current) {
      forget(reply.data.id)
      return
    }
    kept.current = reply.data.id
    setLog(reply.data)
  }
  async function save(what: Inspected) {
    try {
      const folder = await chooseFolder()
      if (folder === null) return
      const params = { udid, what, folder, plain }
      const reply = await ask({ method: 'save_inspected', params })
      if (reply?.kind === 'saved') setSaved(reply.data)
    } catch (reason) {
      setProblem(failureText(reason))
    }
  }

  return (
    <details
      className="tools"
      onToggle={(event) => {
        if (!event.currentTarget.open || developer !== undefined) return
        call({ method: 'developer_mode', params: { udid } }).then(
          (reply) => {
            if (reply.kind === 'developer_mode') setDeveloper(reply.data)
          },
          () => undefined,
        )
      }}
    >
      <summary>{t('tools.title')}</summary>
      <p className="quiet">{t('tools.help')}</p>
      {developer !== undefined && (
        <p>
          {t(
            developer === null
              ? 'tools.developer.none'
              : developer
                ? 'tools.developer.on'
                : 'tools.developer.off',
          )}
        </p>
      )}
      <label className="check">
        <input
          type="checkbox"
          checked={!plain}
          onChange={(event) => {
            setPlain(!event.target.checked)
          }}
        />
        {t('tools.clean')}
      </label>
      <p className="quiet">{t(plain ? 'tools.clean.off' : 'tools.clean.help')}</p>
      <div className="actions start">
        <button disabled={busy} onClick={() => void readApps()}>
          {t('tools.apps')}
        </button>
        <button disabled={busy} onClick={() => void readCrashes()}>
          {t('tools.crashes')}
        </button>
        <button disabled={busy} onClick={() => confirm.current?.showModal()}>
          {t('tools.log')}
        </button>
        <button disabled={busy} onClick={() => void save({ kind: 'screenshot' })}>
          {t('tools.screenshot')}
        </button>
        <button disabled={busy} onClick={() => void save({ kind: 'summary' })}>
          {t('tools.summary')}
        </button>
      </div>
      <div role="status">
        {busy && <p>{t('tools.busy')}</p>}
        {saved && <p>{t('tools.saved', { path: saved.path })}</p>}
        {saved && saved.left_out.length > 0 && (
          <ul>
            {saved.left_out.map(({ path, reason }) => (
              <li key={path}>{t('tools.left', { path, reason })}</li>
            ))}
          </ul>
        )}
      </div>
      <Problem text={problem} />
      {log && (
        <section aria-label={t('tools.log')}>
          <p>
            {t('tools.log.lines', { count: count(log.total) })}
            {log.lines.length < log.total &&
              ` ${t('tools.log.last', { count: count(log.lines.length) })}`}
            {log.is_cut && ` ${t('tools.log.cut')}`}
          </p>
          <pre tabIndex={0}>{log.lines.join('\n')}</pre>
          <button
            disabled={busy || log.total === 0}
            onClick={() => void save({ kind: 'log', id: log.id })}
          >
            {t('tools.log.save')}
          </button>
        </section>
      )}
      {crashes && (
        <section aria-label={t('tools.crashes')}>
          {crashes.length === 0 && <p>{t('tools.crashes.none')}</p>}
          <ul className="made">
            {crashes.slice(0, SHOWN).map(({ path, bytes: size, at }) => (
              <li key={path}>
                <label className="check">
                  <input
                    type="checkbox"
                    checked={chosen.includes(path)}
                    onChange={(event) => {
                      const others = chosen.filter((one) => one !== path)
                      setChosen(event.target.checked ? [...others, path] : others)
                    }}
                  />
                  <span>
                    {path}{' '}
                    <span className="quiet">
                      {moment(at)}, {bytes(size)}
                    </span>
                  </span>
                </label>
              </li>
            ))}
          </ul>
          {crashes.length > SHOWN && (
            <p className="quiet">{t('tools.more', { count: count(crashes.length - SHOWN) })}</p>
          )}
          {crashes.length > 0 && (
            <button
              disabled={busy || chosen.length === 0}
              onClick={() => void save({ kind: 'crashes', paths: chosen })}
            >
              {t('tools.crashes.save', { count: count(chosen.length) })}
            </button>
          )}
        </section>
      )}
      {apps && (
        <section aria-label={t('tools.apps')}>
          <ul className="made">
            {apps
              .filter((app) => !app.is_system)
              .map((app) => (
                <li key={app.id}>
                  {app.name}
                  <span className="quiet">
                    {app.version ?? ''} {app.id}
                    {app.shares_documents && `, ${t('tools.apps.shares')}`}
                  </span>
                </li>
              ))}
          </ul>
          <p className="quiet">
            {t('tools.apps.system', { count: count(apps.filter((app) => app.is_system).length) })}
          </p>
        </section>
      )}
      <dialog ref={confirm} aria-labelledby={title}>
        <form method="dialog">
          <h2 id={title}>{t('tools.log.title')}</h2>
          <p>{t('tools.log.help', { seconds: String(SECONDS) })}</p>
          <div className="actions">
            <button>{t('action.cancel')}</button>
            <button className="primary" onClick={() => void readLog()}>
              {t('tools.log.start')}
            </button>
          </div>
        </form>
      </dialog>
    </details>
  )
}
