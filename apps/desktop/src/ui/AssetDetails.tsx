import { CheckCircleIcon, DeviceMobileIcon, WarningIcon } from '@phosphor-icons/react'
import { useEffect, useState } from 'react'
import type { Asset } from '../bindings/Asset'
import type { Piece } from '../bindings/Piece'
import type { SavedCopy } from '../bindings/SavedCopy'
import type { Snapshot } from '../bindings/Snapshot'
import { bytes, moment } from '../format'
import { t } from '../messages'
import { call, failureText, openSaved } from '../service'

/** Every file of one item, with separate evidence for each place it is in. */
export function AssetDetails({ asset, snapshot }: { asset: Asset; snapshot: Snapshot }) {
  const [pieces, setPieces] = useState<Piece[]>([])
  const [error, setError] = useState<string>()
  const { device: udid, key } = asset
  const { catalog } = snapshot.imports

  useEffect(() => {
    let active = true
    call({ method: 'pieces', params: { udid, key } })
      .then((reply) => {
        if (active && reply.kind === 'pieces') setPieces(reply.data)
      })
      .catch((reason: unknown) => {
        if (active) setError(failureText(reason))
      })
    return () => {
      active = false
    }
  }, [udid, key, catalog])

  const open = (copy: SavedCopy, reveal: boolean) => {
    setError(undefined)
    openSaved(copy.archive, copy.path, reveal).catch((reason: unknown) => {
      setError(failureText(reason))
    })
  }
  const device = snapshot.remembered.find((d) => d.udid === udid)?.name ?? t('unnamed')

  return (
    <section className="details" aria-label={t('details.title')}>
      <h2>{key.split('/').at(-1)}</h2>
      <p className="quiet">
        {[
          t(`kind.${asset.kind}`),
          bytes(asset.bytes),
          asset.taken === null ? t('photos.undated') : moment(asset.taken),
          t('details.from', { device }),
        ].map((line) => (
          <span key={line}>{line}</span>
        ))}
      </p>
      {error && (
        <p role="alert" className="error">
          {error}
        </p>
      )}
      <ul>
        {pieces.map((piece) => (
          <li key={`${piece.path} ${piece.size} ${piece.modified ?? ''}`}>
            <b>
              {t(`part.${piece.part}`)}, {bytes(piece.size)}
            </b>
            <span className="path quiet" title={piece.path}>
              {piece.path.split('/').at(-1)}
            </span>
            <Presence piece={piece} asset={asset} />
            {piece.copies.length === 0 && (
              <span className="caution">
                <WarningIcon aria-hidden />
                {t('details.no_copy')}
              </span>
            )}
            {piece.copies.map((copy) => (
              <Copy
                key={`${copy.archive} ${copy.path}`}
                copy={copy}
                folder={snapshot.imports.archives.find((a) => a.id === copy.archive)?.path}
                viewable={piece.part !== 'sidecar'}
                onOpen={open}
              />
            ))}
          </li>
        ))}
      </ul>
    </section>
  )
}

function Presence({ piece, asset }: { piece: Piece; asset: Asset }) {
  return (
    <span className={piece.on_device ? 'fact' : 'fact quiet'}>
      <DeviceMobileIcon aria-hidden />
      {piece.on_device
        ? t('details.phone')
        : asset.on_device
          ? t('details.phone.old')
          : t('details.phone.gone')}
    </span>
  )
}

function Copy(props: {
  copy: SavedCopy
  folder: string | undefined
  viewable: boolean
  onOpen: (copy: SavedCopy, reveal: boolean) => void
}) {
  const { copy, folder, viewable, onOpen } = props
  const slash = copy.path.lastIndexOf('/')
  const place = `${folder ?? ''}/${copy.path.slice(0, Math.max(0, slash))}`
  return (
    <div className="copy">
      <span className={copy.in_place ? 'fact' : 'caution'}>
        {copy.in_place ? (
          <CheckCircleIcon aria-hidden className="good" />
        ) : (
          <WarningIcon aria-hidden />
        )}
        {t(copy.in_place ? 'details.copy' : 'details.copy.away', { when: moment(copy.verified) })}
      </span>
      <span className="path quiet">{copy.path.slice(slash + 1)}</span>
      <span className="folder quiet" title={place}>
        {place}
      </span>
      {viewable && copy.in_place && (
        <span>
          <button
            className="inline"
            onClick={() => {
              onOpen(copy, false)
            }}
          >
            {t('details.open')}
          </button>
          <button
            className="inline"
            onClick={() => {
              onOpen(copy, true)
            }}
          >
            {t('details.reveal')}
          </button>
        </span>
      )}
    </div>
  )
}
