import { CaretLeftIcon, CaretRightIcon, ImageBrokenIcon, XIcon } from '@phosphor-icons/react'
import { useEffect, useRef, useState } from 'react'
import type { Asset } from '../bindings/Asset'
import { count, moment } from '../format'
import { pictureUrl } from '../gallery'
import { t } from '../messages'
import { call, failureText } from '../service'
import { placeOf } from './PhotoGrid'

/** One item as large as the window allows. */
export function Viewer(props: {
  asset: Asset
  at: number
  total: number
  onStep: (by: 1 | -1) => void
  onClose: () => void
}) {
  const { asset, at, total, onStep, onClose } = props
  const dialog = useRef<HTMLDialogElement>(null)
  const name = asset.key.split('/').at(-1)

  useEffect(() => {
    dialog.current?.showModal()
  }, [])

  return (
    <dialog
      ref={dialog}
      className="viewer"
      aria-label={name}
      onClose={onClose}
      onKeyDown={(event) => {
        if (event.key === 'ArrowRight') onStep(1)
        else if (event.key === 'ArrowLeft') onStep(-1)
      }}
    >
      <header>
        <b>{name}</b>
        <span className="quiet">
          {asset.taken === null ? t('photos.undated') : moment(asset.taken)}
        </span>
        <span className="quiet">{t(`place.${placeOf(asset)}`)}</span>
        <span className="quiet" aria-live="polite">
          {t('photos.position', { at: count(at + 1), count: count(total) })}
        </span>
        <button
          className="plain"
          aria-label={t('photos.close')}
          onClick={() => dialog.current?.close()}
        >
          <XIcon aria-hidden />
        </button>
      </header>
      <button
        className="plain"
        aria-label={t('photos.previous')}
        disabled={at === 0}
        onClick={() => {
          onStep(-1)
        }}
      >
        <CaretLeftIcon aria-hidden size={28} />
      </button>
      <LargePicture key={pictureUrl(asset, 'large')} asset={asset} />
      <button
        className="plain"
        aria-label={t('photos.next')}
        disabled={at + 1 >= total}
        onClick={() => {
          onStep(1)
        }}
      >
        <CaretRightIcon aria-hidden size={28} />
      </button>
    </dialog>
  )
}

function LargePicture({ asset }: { asset: Asset }) {
  const [problem, setProblem] = useState<string>()
  const [attempt, setAttempt] = useState(0)
  if (problem)
    return (
      <p role="alert">
        <ImageBrokenIcon aria-hidden weight="light" size={56} />
        {problem}
      </p>
    )
  return (
    <img
      key={attempt}
      src={pictureUrl(asset, 'large')}
      alt={asset.key.split('/').at(-1)}
      onError={() => {
        // An image only says that it failed. The service knows why.
        const params = { udid: asset.device, key: asset.key, size: 'large' as const }
        call({ method: 'picture', params }).then(
          () => {
            // It was made meanwhile, so the image gets one more chance.
            if (attempt === 0) setAttempt(1)
            else setProblem(t('photos.no_preview'))
          },
          (reason: unknown) => {
            setProblem(failureText(reason))
          },
        )
      }}
    />
  )
}
