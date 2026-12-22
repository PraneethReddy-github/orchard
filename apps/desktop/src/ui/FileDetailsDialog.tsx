import { useEffect, useId, useRef, useState } from 'react'
import type { FileDetails } from '../bindings/FileDetails'
import type { FilePlace } from '../bindings/FilePlace'
import type { Snapshot } from '../bindings/Snapshot'
import { bytes, count, day, moment } from '../format'
import { t } from '../messages'
import { call, failureText } from '../service'
import { AssetDetails } from './AssetDetails'

/** What is known about one file or folder, with a look at it. */
export function FileDetailsDialog(props: {
  place: FilePlace
  path: string
  snapshot: Snapshot
  onOpen: (reveal: boolean) => Promise<unknown>
  onClose: () => void
}) {
  const { place, path, snapshot, onOpen } = props
  const dialog = useRef<HTMLDialogElement>(null)
  const [details, setDetails] = useState<FileDetails>()
  const [error, setError] = useState<string>()
  const [busy, setBusy] = useState(false)
  const id = useId()

  useEffect(() => {
    dialog.current?.showModal()
    let active = true
    call({ method: 'file_details', params: { place, path } }).then(
      (reply) => {
        if (active && reply.kind === 'file_details') setDetails(reply.data)
      },
      (reason: unknown) => {
        if (active) setError(failureText(reason))
      },
    )
    return () => {
      active = false
    }
    // It shows one file for as long as it is open.
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [])

  async function open(reveal: boolean) {
    setBusy(true)
    setError(undefined)
    try {
      await onOpen(reveal)
    } catch (reason) {
      setError(failureText(reason))
    }
    setBusy(false)
  }

  const entry = details?.entry
  const contents = details?.contents
  const asset = details?.asset
  return (
    <dialog ref={dialog} className="wide look" aria-labelledby={id} onClose={props.onClose}>
      <h2 id={id}>{path.split('/').at(-1)}</h2>
      {!details && !error && <p className="quiet">{t('files.reading')}</p>}
      {details?.picture && (
        <img src={`data:image/jpeg;base64,${details.picture}`} alt={details.entry.name} />
      )}
      {details?.text && (
        <pre tabIndex={0} aria-label={t('files.text')}>
          {details.text}
        </pre>
      )}
      {entry && !asset && (
        <dl>
          <div>
            <dt>{t('files.size')}</dt>
            <dd>
              {contents
                ? t(contents.complete ? 'files.contents' : 'files.contents.more', {
                    count: count(contents.files),
                    size: bytes(contents.bytes),
                  })
                : bytes(entry.size)}
            </dd>
          </div>
          {entry.modified !== null && (
            <div>
              <dt>{t('files.modified')}</dt>
              <dd>{moment(entry.modified)}</dd>
            </div>
          )}
          <div>
            <dt>{t('files.path')}</dt>
            <dd className="secret">{path}</dd>
          </div>
        </dl>
      )}
      {asset && (
        <>
          <AssetDetails asset={asset} snapshot={snapshot} />
          <h3>{t('files.photo.title')}</h3>
          {asset.saved < asset.files && <p className="caution">{t('files.photo.save')}</p>}
          <ol className="steps">
            <li>
              {asset.taken === null
                ? t('files.photo.open')
                : t('files.photo.open.day', { day: day(asset.taken) })}
            </li>
            <li>{t('files.photo.delete')}</li>
          </ol>
          <p className="quiet">{t('files.photo.icloud')}</p>
        </>
      )}
      {error && (
        <p role="alert" className="error">
          {error}
        </p>
      )}
      <div className="actions">
        {place.kind === 'computer' && (
          <button disabled={busy} onClick={() => void open(true)}>
            {t('details.reveal')}
          </button>
        )}
        {entry?.kind === 'file' && (
          <button disabled={busy} onClick={() => void open(false)}>
            {t(place.kind === 'computer' ? 'details.open' : 'files.open.copy')}
          </button>
        )}
        <button className="primary" onClick={() => dialog.current?.close()}>
          {t('strip.close')}
        </button>
      </div>
    </dialog>
  )
}
