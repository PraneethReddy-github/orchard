import { CheckCircleIcon } from '@phosphor-icons/react'
import { useEffect, useRef, useState, type ReactNode } from 'react'
import type { Asset } from '../bindings/Asset'
import type { Filter } from '../bindings/Filter'
import type { Kind } from '../bindings/Kind'
import type { Order } from '../bindings/Order'
import type { Place } from '../bindings/Place'
import type { Snapshot } from '../bindings/Snapshot'
import { bytes, count } from '../format'
import { everything, idOf, useGallery } from '../gallery'
import { t } from '../messages'
import { call, failureText } from '../service'
import { AssetDetails } from './AssetDetails'
import { ExportDialog } from './Export'
import { PhotoGrid, placeOf } from './PhotoGrid'
import { Viewer } from './Viewer'

const kinds: Kind[] = ['photo', 'live', 'raw', 'video', 'other']
const places: Place[] = ['on_device', 'unsaved', 'saved', 'only_saved']
const orders: Order[] = ['newest', 'oldest', 'largest', 'name']
const sizes = [0, 120, 180, 280] as const
/** One request names every selected item, so there is an end to it. */
const MOST = 10_000

export type Size = (typeof sizes)[number]

/** Kept by the window, so that another page and back loses nothing. */
export interface PhotosState {
  filter: Filter
  size: Size
  active: number
  selected: ReadonlyMap<string, Asset>
}

export const firstPhotos: PhotosState = {
  filter: everything,
  size: 180,
  active: 0,
  selected: new Map(),
}

export function PhotosPage(props: {
  snapshot: Snapshot
  state: PhotosState
  onChange: (change: Partial<PhotosState>) => void
}) {
  const { snapshot, state, onChange } = props
  const { filter, size, active, selected } = state
  const { imports, remembered } = snapshot
  const gallery = useGallery(filter, imports.catalog)
  /** Where a range starts. Its item tells whether the position still means the same. */
  const [anchor, setAnchor] = useState({ index: 0, id: '' })
  const [viewed, setViewed] = useState<Asset>()
  const [error, setError] = useState<string>()
  const { outline } = gallery

  // Answers arrive later, when the person may have gone on.
  const latest = useRef(state)
  useEffect(() => {
    latest.current = state
  })

  const narrow = (change: Partial<Filter>) => {
    onChange({ filter: { ...filter, ...change }, active: 0, selected: new Map() })
  }

  async function select(index: number, how: 'only' | 'toggle' | 'range') {
    setError(undefined)
    const start = gallery.at(anchor.index)
    if (how === 'range' && (!start || idOf(start) === anchor.id)) {
      const [from, to] = [Math.min(anchor.index, index), Math.max(anchor.index, index) + 1]
      onChange({ active: index })
      await selectRange(from, to)
      return
    }
    const asset = await itemAt(index)
    if (!asset) return
    const id = idOf(asset)
    setAnchor({ index, id })
    const next = new Map(how === 'toggle' ? latest.current.selected : [])
    if (how === 'toggle' && next.has(id)) next.delete(id)
    else next.set(id, asset)
    onChange({ selected: next, active: index })
  }

  /** What is seen at a position, or what belongs there once it arrives. */
  async function itemAt(index: number): Promise<Asset | undefined> {
    const seen = gallery.at(index)
    if (seen) return seen
    try {
      const [asset] = await gallery.load(index, index + 1)
      return latest.current.filter === filter ? asset : undefined
    } catch (reason) {
      setError(failureText(reason))
      return undefined
    }
  }

  async function view(index: number) {
    if (!outline || index < 0 || index >= outline.count) return
    const asset = await itemAt(index)
    if (!asset) return
    onChange({ active: index })
    setViewed(asset)
  }

  async function selectRange(from: number, to: number) {
    if (to - from > MOST) {
      setError(t('photos.too_many', { count: count(MOST) }))
      return
    }
    try {
      const assets = await gallery.load(from, to)
      if (latest.current.filter !== filter) return
      onChange({ selected: new Map(assets.map((a) => [idOf(a), a])) })
    } catch (reason) {
      setError(failureText(reason))
    }
  }

  const shown = [...selected.values()]
  const single = shown.length === 1 ? shown[0] : undefined
  const isFiltered = JSON.stringify({ ...filter, order: 'newest' }) !== JSON.stringify(everything)

  return (
    <div className="library">
      <div className="tools" role="search">
        <input
          type="search"
          placeholder={t('photos.search')}
          aria-label={t('photos.search')}
          value={filter.text}
          onChange={(event) => {
            narrow({ text: event.target.value })
          }}
        />
        <Choice
          label={t('photos.place')}
          value={filter.place}
          any={t('photos.place.any')}
          options={places.map((p) => [p, t(`place.${p}`)])}
          onChange={(place) => {
            narrow({ place })
          }}
        />
        <Choice
          label={t('photos.kind')}
          value={filter.kind}
          any={t('photos.kind.any')}
          options={kinds.map((k) => [k, t(`kind.${k}`)])}
          onChange={(kind) => {
            narrow({ kind })
          }}
        />
        {outline && outline.formats.length > 1 && (
          <Choice
            label={t('photos.format')}
            value={filter.format}
            any={t('photos.format.any')}
            options={outline.formats.map((f) => [f, f])}
            onChange={(format) => {
              narrow({ format })
            }}
          />
        )}
        {(remembered.length > 1 || filter.device) && (
          <Choice
            label={t('photos.device')}
            value={filter.device}
            any={t('photos.device.any')}
            options={remembered.map((d) => [d.udid, d.name])}
            onChange={(device) => {
              narrow({ device })
            }}
          />
        )}
        <Choice
          label={t('photos.order')}
          value={filter.order}
          options={orders.map((o) => [o, t(`order.${o}`)])}
          onChange={(order) => {
            narrow({ order: order ?? 'newest' })
          }}
        />
        <Choice
          label={t('photos.size')}
          value={String(size)}
          options={sizes.map((s) => [String(s), t(`photos.size.${s}`)])}
          onChange={(value) => {
            onChange({ size: sizes.find((s) => String(s) === value) ?? 180 })
          }}
        />
      </div>

      {gallery.error ? (
        <p role="alert" className="error empty">
          {gallery.error}
        </p>
      ) : outline?.count === 0 ? (
        <div className="empty">
          <h1>
            {!isFiltered
              ? t('photos.empty')
              : filter.text.trim()
                ? t('photos.nothing.text', { text: filter.text.trim() })
                : t('photos.nothing')}
          </h1>
          {isFiltered ? (
            <button
              onClick={() => {
                narrow(everything)
              }}
            >
              {t('photos.reset')}
            </button>
          ) : (
            <p className="quiet">{t('photos.empty.help')}</p>
          )}
        </div>
      ) : (
        <div className="split">
          <PhotoGrid
            gallery={gallery}
            size={size}
            selected={selected}
            active={active}
            onActive={(index) => {
              onChange({ active: index })
            }}
            onSelect={(index, how) => void select(index, how)}
            onSelectAll={() => void selectRange(0, outline?.count ?? 0)}
            onClear={() => {
              onChange({ selected: new Map() })
            }}
            onOpen={(index) => void view(index)}
          />
          <aside aria-label={t('details.title')} data-empty={shown.length === 0}>
            {single ? (
              <AssetDetails key={idOf(single)} asset={single} snapshot={snapshot} />
            ) : (
              <p className="quiet">
                {shown.length === 0
                  ? t('photos.selected.none')
                  : t('photos.selected', {
                      count: count(shown.length),
                      size: bytes(shown.reduce((sum, a) => sum + a.bytes, 0)),
                    })}
              </p>
            )}
            <SelectionActions
              snapshot={snapshot}
              assets={shown}
              onView={() => {
                setViewed(single)
              }}
              onClear={() => {
                onChange({ selected: new Map() })
              }}
            />
          </aside>
        </div>
      )}

      <footer className="quiet" aria-live="polite">
        {error ? (
          <span className="error">{error}</span>
        ) : (
          outline &&
          outline.count > 0 &&
          t('photos.count', { count: count(outline.count), size: bytes(outline.bytes) })
        )}
      </footer>

      {viewed && (
        <Viewer
          asset={viewed}
          at={active}
          total={outline?.count ?? 0}
          onStep={(by) => void view(active + by)}
          onClose={() => {
            setViewed(undefined)
          }}
        />
      )}
    </div>
  )
}

function SelectionActions(props: {
  snapshot: Snapshot
  assets: Asset[]
  onView: () => void
  onClear: () => void
}) {
  const { snapshot, assets } = props
  const [busy, setBusy] = useState(false)
  const [exporting, setExporting] = useState(false)
  const [message, setMessage] = useState<string>()
  const archive = snapshot.imports.archives[0]
  const wanted = assets.filter((a) => placeOf(a) === 'unsaved')
  if (assets.length === 0) return null

  async function start() {
    if (!archive) {
      setMessage(t('photos.import.folder'))
      return
    }
    setBusy(true)
    setMessage(undefined)
    try {
      for (const udid of new Set(wanted.map((a) => a.device))) {
        const keys = wanted.filter((a) => a.device === udid).map((a) => a.key)
        const reply = await call({
          method: 'start_import',
          params: {
            udid,
            archive: archive.id,
            selection: { kind: 'assets', assets: keys },
            on_conflict: 'keep_both',
          },
        })
        if (reply.kind === 'import' && reply.data.state !== 'queued') {
          setMessage(t('photos.import.none'))
        }
      }
    } catch (reason) {
      setMessage(failureText(reason))
    } finally {
      setBusy(false)
    }
  }

  return (
    <div className="selection">
      {message && <p role="alert">{message}</p>}
      {wanted.length === 0 ? (
        <p className="fact">
          <CheckCircleIcon aria-hidden className="good" />
          {t('photos.import.saved')}
        </p>
      ) : (
        archive && (
          <p className="folder quiet" title={archive.path}>
            {t('photos.import.to', { folder: archive.path })}
          </p>
        )
      )}
      <div className="actions start">
        {wanted.length > 0 && (
          <button className="primary" disabled={busy} onClick={() => void start()}>
            {t('photos.import', { count: count(wanted.length) })}
          </button>
        )}
        {assets.length === 1 && <button onClick={props.onView}>{t('photos.open')}</button>}
        {assets.some((a) => a.saved > 0) && (
          <button
            disabled={snapshot.export.task !== null}
            onClick={() => {
              setExporting(true)
            }}
          >
            {t('photos.export')}
          </button>
        )}
        <button onClick={props.onClear}>{t('photos.clear')}</button>
      </div>
      {exporting && (
        <ExportDialog
          assets={assets}
          folder={snapshot.export.folder}
          onClose={() => {
            setExporting(false)
          }}
        />
      )}
    </div>
  )
}

function Choice<T extends string>(props: {
  label: string
  value: T | null
  /** The entry for no choice. Without it, one of the options always applies. */
  any?: string
  options: [T, string][]
  onChange: (value: T | null) => void
}): ReactNode {
  const { label, value, any, options, onChange } = props
  return (
    <label className="choice">
      <span>{label}</span>
      <select
        value={value ?? ''}
        onChange={(event) => {
          onChange(options.find(([key]) => key === event.target.value)?.[0] ?? null)
        }}
      >
        {any !== undefined && <option value="">{any}</option>}
        {options.map(([key, text]) => (
          <option key={key} value={key}>
            {text}
          </option>
        ))}
      </select>
    </label>
  )
}
