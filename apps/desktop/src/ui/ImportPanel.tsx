import {
  ArrowsClockwiseIcon,
  CheckCircleIcon,
  FolderOpenIcon,
  WarningIcon,
} from '@phosphor-icons/react'
import { useRef, useState } from 'react'
import type { Library } from '../bindings/Library'
import type { OnConflict } from '../bindings/OnConflict'
import type { Request } from '../bindings/Request'
import type { Snapshot } from '../bindings/Snapshot'
import { bytes, count, span } from '../format'
import { t } from '../messages'
import { call, chooseFolder, failureText } from '../service'

/** What a device holds, what is new, and the one button that saves it. */
export function ImportPanel(props: {
  udid: string
  snapshot: Snapshot
  /** Shows the photos of this device. */
  onBrowse: () => void
}) {
  const { udid, snapshot } = props
  const { imports } = snapshot
  const automatic = snapshot.remembered.find((d) => d.udid === udid)?.import_on_connect
  const media = imports.media[udid]
  const archive = imports.archives[0]
  const [conflict, setConflict] = useState<OnConflict>('keep_both')
  const confirm = useRef<HTMLDialogElement>(null)
  const [busy, setBusy] = useState(false)
  const [error, setError] = useState<string>()
  const pending = imports.jobs.some(
    (j) => j.device === udid && ['queued', 'running', 'waiting', 'paused'].includes(j.state),
  )

  async function attempt(work: () => Promise<unknown>) {
    setBusy(true)
    setError(undefined)
    try {
      await work()
    } catch (reason) {
      setError(failureText(reason))
    } finally {
      setBusy(false)
    }
  }

  async function pick() {
    const path = await chooseFolder()
    if (path !== null) await call({ method: 'add_archive', params: { path } })
  }

  const send = (request: Request) => void attempt(() => call(request))
  const start = (to: string) => {
    send({
      method: 'start_import',
      params: { udid, archive: to, selection: { kind: 'new' }, on_conflict: conflict },
    })
  }
  const library = media?.library
  const reading = typeof media?.scanning === 'number'

  return (
    <div className="import">
      <div aria-live="polite">
        {library ? (
          <Summary library={library} saved={archive !== undefined} reachable={imports.reachable} />
        ) : media?.problem ? null : (
          <h2>{t('media.first')}</h2>
        )}
        {media?.problem && (
          <p className="caution">
            <WarningIcon aria-hidden />
            {t('media.problem', { reason: media.problem })}
          </p>
        )}
        {error && (
          <p role="alert" className="error">
            {error}
          </p>
        )}
      </div>
      {reading && (
        <p className="quiet">{t('media.reading', { count: count(media.scanning ?? 0) })}</p>
      )}

      {archive ? (
        <p className="target">
          <FolderOpenIcon aria-hidden />
          <span className="path" title={archive.path}>
            {archive.path}
          </span>
          <button className="inline" disabled={busy} onClick={() => void attempt(pick)}>
            {t('import.change')}
          </button>
        </p>
      ) : (
        <p className="quiet">{t('import.folder.help')}</p>
      )}

      {archive && automatic !== undefined && (
        <label>
          <input
            type="checkbox"
            checked={automatic}
            disabled={busy}
            onChange={() => {
              send({ method: 'import_on_connect', params: { udid, on: !automatic } })
            }}
          />
          {t('import.automatic')}
        </label>
      )}

      {archive && library && library.new_files > 0 && !pending && (
        <>
          <label>
            {t('import.taken')}{' '}
            <select
              value={conflict}
              onChange={(event) => {
                setConflict(event.target.value as OnConflict)
              }}
            >
              {(['keep_both', 'skip', 'replace'] as const).map((way) => (
                <option key={way} value={way}>
                  {t(`import.taken.${way}`)}
                </option>
              ))}
            </select>
          </label>
          <dialog ref={confirm} aria-labelledby="replace-title">
            <h2 id="replace-title">{t('import.replace.title')}</h2>
            <p>{t('import.replace.help')}</p>
            <form method="dialog" className="actions">
              <button>{t('action.cancel')}</button>
              <button
                className="danger"
                onClick={() => {
                  start(archive.id)
                }}
              >
                {t('import.replace.yes')}
              </button>
            </form>
          </dialog>
        </>
      )}
      {pending && <p className="quiet">{t('import.pending')}</p>}
      <div className="actions start">
        {archive && library && library.new_files > 0 && !pending && (
          <button
            className="primary"
            disabled={busy}
            onClick={() => {
              if (conflict === 'replace') confirm.current?.showModal()
              else start(archive.id)
            }}
          >
            {t('import.start', { count: count(library.new_assets) })}
          </button>
        )}
        {!archive && (
          <button className="primary" disabled={busy} onClick={() => void attempt(pick)}>
            {t('import.folder')}
          </button>
        )}
        {library && library.files > 0 && (
          <button onClick={props.onBrowse}>{t('media.browse')}</button>
        )}
        <button
          disabled={busy || reading}
          onClick={() => {
            send({ method: 'scan', params: { udid } })
          }}
        >
          <ArrowsClockwiseIcon aria-hidden />
          {t('media.again')}
        </button>
      </div>
    </div>
  )
}

function Summary(props: { library: Library; saved: boolean; reachable: boolean }) {
  const { library, saved, reachable } = props
  const all = saved && library.new_files === 0 && library.files > 0
  const { oldest, newest } = library
  return (
    <>
      <h2 className="headline">
        {library.files === 0
          ? t('media.none')
          : all
            ? t(reachable ? 'media.saved' : 'media.saved.before')
            : t('media.new', { count: count(library.new_assets), size: bytes(library.new_bytes) })}
        {all && reachable && library.unread === 0 && (
          <CheckCircleIcon aria-hidden className="good" />
        )}
      </h2>
      {all && !reachable && <p className="caution">{t('media.saved.away')}</p>}
      <p className="quiet">
        {t('media.total', { count: count(library.assets), size: bytes(library.bytes) })}
        {oldest !== null && newest !== null && `, ${span(oldest, newest)}`}
      </p>
      {library.hints !== null && library.unread === 0 && library.hints.possibly_missing > 0 && (
        <p className="quiet">
          {t('media.missing', { count: count(library.hints.possibly_missing) })}
        </p>
      )}
      {library.hints !== null && library.hints.possibly_optimized > 0 && (
        <p className="quiet">
          {t('media.optimized', { count: count(library.hints.possibly_optimized) })}
        </p>
      )}
      {library.unread > 0 && (
        <p className="caution">
          <WarningIcon aria-hidden />
          {t('media.unread', { count: count(library.unread) })}
        </p>
      )}
    </>
  )
}
