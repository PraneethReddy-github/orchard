import { useRef, useState } from 'react'
import type { Failed } from '../bindings/Failed'
import type { JobSummary } from '../bindings/JobSummary'
import type { Request } from '../bindings/Request'
import type { Snapshot } from '../bindings/Snapshot'
import { bytes, count, duration } from '../format'
import { t } from '../messages'
import { call, failureText } from '../service'

const open = ['running', 'queued', 'waiting', 'paused']

/** Stays below every page, because an import goes on whatever is being looked at. */
export function TransferStrip({ snapshot }: { snapshot: Snapshot }) {
  const { jobs, active } = snapshot.imports
  const [closed, setClosed] = useState<number>()
  const [error, setError] = useState<string>()
  const [failed, setFailed] = useState<Failed[]>([])
  const list = useRef<HTMLDialogElement>(null)
  const dialog = useRef<HTMLDialogElement>(null)
  const queue = useRef<HTMLDialogElement>(null)

  const pending = jobs.filter((j) => open.includes(j.state))
  const job =
    [...pending].sort((a, b) => open.indexOf(a.state) - open.indexOf(b.state) || a.id - b.id)[0] ??
    jobs.find((j) => j.id !== closed && j.id === jobs[0]?.id && j.state !== 'cancelled')
  if (!job) return null

  async function send(request: Request) {
    setError(undefined)
    try {
      return await call(request)
    } catch (reason) {
      setError(failureText(reason))
      return undefined
    }
  }

  async function explain(id: number) {
    const reply = await send({ method: 'failures', params: { job: id } })
    if (reply?.kind !== 'failures') return
    setFailed(reply.data)
    list.current?.showModal()
  }

  const current = active.find((a) => a.job === job.id)
  const done = job.settled_bytes + (current?.copied ?? 0)
  const speed = current?.bytes_per_second
  const left = speed ? (job.bytes - done) / speed : undefined
  const device = snapshot.remembered.find((d) => d.udid === job.device)?.name ?? t('unnamed')
  const params = { job: job.id }
  const isOpen = open.includes(job.state)

  return (
    <aside className="strip" aria-label={t('strip.label')}>
      {isOpen && (
        <progress
          aria-label={t('strip.progress')}
          max={Math.max(1, job.bytes)}
          value={Math.min(done, job.bytes)}
        />
      )}
      <div className="strip-text">
        <b aria-live="polite">{headline(job, device)}</b>
        <span className="quiet">
          {isOpen
            ? [
                t('strip.files', { done: count(job.settled_files), total: count(job.files) }),
                t('strip.bytes', { done: bytes(done), total: bytes(job.bytes) }),
                speed && t('strip.speed', { speed: bytes(speed) }),
                left !== undefined && t('strip.left', { time: duration(Math.max(1, left)) }),
                pending.length > 1 && t('strip.more', { count: count(pending.length - 1) }),
              ]
                .filter(Boolean)
                .join(', ')
            : results(job)}
        </span>
        {error && (
          <span role="alert" className="error">
            {error}
          </span>
        )}
      </div>
      <div className="actions">
        {(job.state === 'running' || job.state === 'queued') && (
          <button onClick={() => void send({ method: 'pause_import', params })}>
            {t('strip.pause')}
          </button>
        )}
        {(job.state === 'paused' || job.state === 'waiting') && (
          <button
            className="primary"
            onClick={() => void send({ method: 'resume_import', params })}
          >
            {job.state === 'paused' ? t('strip.resume') : t('strip.check')}
          </button>
        )}
        {pending.length > 1 && (
          <button onClick={() => queue.current?.showModal()}>{t('strip.queue')}</button>
        )}
        {isOpen && <button onClick={() => dialog.current?.showModal()}>{t('strip.cancel')}</button>}
        {job.state === 'incomplete' && (
          <>
            <button onClick={() => void explain(job.id)}>{t('strip.reasons')}</button>
            <button
              className="primary"
              onClick={() => void send({ method: 'retry_failed', params })}
            >
              {t('strip.retry')}
            </button>
          </>
        )}
        {!isOpen && (
          <button
            onClick={() => {
              setClosed(job.id)
            }}
          >
            {t('strip.close')}
          </button>
        )}
      </div>

      <dialog ref={dialog} aria-labelledby="cancel-title">
        <form method="dialog">
          <h2 id="cancel-title">{t('strip.cancel.title')}</h2>
          <p>{t('strip.cancel.help')}</p>
          <div className="actions">
            <button>{t('strip.cancel.no')}</button>
            <button
              className="danger"
              onClick={() => void send({ method: 'cancel_import', params })}
            >
              {t('strip.cancel.yes')}
            </button>
          </div>
        </form>
      </dialog>
      <dialog ref={queue} aria-labelledby="queue-title" className="wide">
        <form method="dialog">
          <h2 id="queue-title">{t('strip.queue')}</h2>
          <ul className="failed">
            {pending
              .filter((other) => other.id !== job.id)
              .map((other) => (
                <li key={other.id}>
                  <b>
                    {headline(
                      other,
                      snapshot.remembered.find((d) => d.udid === other.device)?.name ??
                        t('unnamed'),
                    )}
                  </b>
                  <span className="quiet">
                    {t('strip.files', {
                      done: count(other.settled_files),
                      total: count(other.files),
                    })}
                  </span>
                  <button
                    onClick={() => void send({ method: 'import_first', params: { job: other.id } })}
                  >
                    {t('strip.first')}
                  </button>
                </li>
              ))}
          </ul>
          <div className="actions">
            <button>{t('strip.close')}</button>
          </div>
        </form>
      </dialog>
      <dialog ref={list} aria-labelledby="failed-title" className="wide">
        <form method="dialog">
          <h2 id="failed-title">{t('strip.failed', { count: count(job.failed) })}</h2>
          {failed.length < job.failed && (
            <p className="quiet">{t('strip.failed.first', { count: count(failed.length) })}</p>
          )}
          <ul className="failed">
            {failed.map((f) => (
              <li key={f.path}>
                <b>{f.path}</b>
                <span className="quiet">{f.reason}</span>
              </li>
            ))}
          </ul>
          <div className="actions">
            <button>{t('strip.close')}</button>
          </div>
        </form>
      </dialog>
    </aside>
  )
}

function headline(job: JobSummary, device: string): string {
  if (job.state === 'waiting') return t(`wait.${job.waiting_for ?? 'device'}`, { device })
  return t(`job.${job.state}`, { device })
}

function results(job: JobSummary): string {
  return [
    t('result.imported', { count: count(job.imported) }),
    job.already_present > 0 && t('result.present', { count: count(job.already_present) }),
    job.skipped > 0 && t('result.skipped', { count: count(job.skipped) }),
    job.failed > 0 && t('result.failed', { count: count(job.failed) }),
  ]
    .filter(Boolean)
    .join(', ')
}
