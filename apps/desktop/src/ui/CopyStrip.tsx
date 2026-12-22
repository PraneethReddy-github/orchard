import { useRef, useState } from 'react'
import type { Request } from '../bindings/Request'
import type { Snapshot } from '../bindings/Snapshot'
import { bytes, count } from '../format'
import { t } from '../messages'
import { call, failureText } from '../service'
import { placeName } from './FilesPage'

/** The copy between two folders that runs now or ran last. */
export function CopyStrip({ snapshot }: { snapshot: Snapshot }) {
  const list = useRef<HTMLDialogElement>(null)
  const [error, setError] = useState<string>()
  const { copy } = snapshot.explorer
  if (!copy) return null

  const send = (request: Request) => {
    setError(undefined)
    call(request).catch((reason: unknown) => {
      setError(failureText(reason))
    })
  }
  const isWhole = !copy.running && !copy.problem && copy.failures === 0
  const title = copy.running
    ? 'files.strip.running'
    : isWhole
      ? 'files.strip.done'
      : 'files.strip.partly'
  return (
    <aside className="strip" aria-label={t('files.strip.label')}>
      {copy.running && (
        <progress
          aria-label={t('files.strip.progress')}
          max={copy.total_bytes || 1}
          value={copy.total > 0 ? copy.bytes : undefined}
        />
      )}
      <div className="strip-text">
        <b aria-live="polite">{t(title)}</b>
        <span className="quiet">
          {[
            t('strip.files', { done: count(copy.files), total: count(copy.total) }),
            copy.running &&
              t('strip.bytes', { done: bytes(copy.bytes), total: bytes(copy.total_bytes) }),
            copy.failures > 0 && t('files.strip.failed', { count: count(copy.failures) }),
          ]
            .filter(Boolean)
            .join(', ')}
        </span>
        {copy.problem && <span>{copy.problem}</span>}
        <span className="quiet path" title={copy.folder}>
          {t('files.strip.to', { folder: copy.folder, place: placeName(copy.to, snapshot, {}) })}
        </span>
        {error && (
          <span role="alert" className="error">
            {error}
          </span>
        )}
      </div>
      <div className="actions">
        {copy.failures > 0 && (
          <button onClick={() => list.current?.showModal()}>{t('strip.reasons')}</button>
        )}
        <button
          onClick={() => {
            send({ method: copy.running ? 'stop_copy' : 'dismiss_copy' })
          }}
        >
          {t(copy.running ? 'storage.stop' : 'strip.close')}
        </button>
      </div>
      <dialog ref={list} aria-labelledby="copy-list" className="wide">
        <form method="dialog">
          <h2 id="copy-list">{t('files.strip.failed', { count: count(copy.failures) })}</h2>
          <ul className="failed">
            {copy.failed.map((left, index) => (
              <li key={index}>
                <b>{left.path}</b>
                <span className="quiet">{left.reason}</span>
              </li>
            ))}
          </ul>
          {copy.failures > copy.failed.length && (
            <p className="quiet">{t('strip.failed.first', { count: count(copy.failed.length) })}</p>
          )}
          <div className="actions">
            <button>{t('strip.close')}</button>
          </div>
        </form>
      </dialog>
    </aside>
  )
}
