import {
  ArchiveIcon,
  CheckIcon,
  FileIcon,
  ImageBrokenIcon,
  PencilSimpleIcon,
  PlayCircleIcon,
  VideoCameraIcon,
} from '@phosphor-icons/react'
import {
  useEffect,
  useLayoutEffect,
  useRef,
  useState,
  type KeyboardEvent,
  type ReactNode,
} from 'react'
import type { Asset } from '../bindings/Asset'
import type { Section } from '../bindings/Section'
import { bytes, day, monthName } from '../format'
import { arrange, idOf, pictureUrl, topOf, visible, type Gallery } from '../gallery'
import { t } from '../messages'

const GAP = 6
const LINE = 52
const HEAD = 52

export interface GridProps {
  gallery: Gallery
  /** Wanted width of a picture. Zero shows a list. */
  size: number
  selected: ReadonlyMap<string, Asset>
  active: number
  onActive: (index: number) => void
  /** `range` extends the selection from the last item, `toggle` adds a single one. */
  onSelect: (index: number, how: 'only' | 'toggle' | 'range') => void
  onSelectAll: () => void
  onClear: () => void
  onOpen: (index: number) => void
}

export function PhotoGrid(props: GridProps) {
  const { gallery, size, selected, active, onActive, onSelect, onOpen } = props
  const box = useRef<HTMLDivElement>(null)
  const [view, setView] = useState({ top: 0, height: 0, width: 0 })
  const { outline } = gallery

  useLayoutEffect(() => {
    const element = box.current
    if (!element) return
    const measure = () => {
      setView({
        top: element.scrollTop,
        height: element.clientHeight,
        width: element.clientWidth,
      })
    }
    measure()
    const observer = new ResizeObserver(measure)
    observer.observe(element)
    return () => {
      observer.disconnect()
    }
  }, [])

  const list = size === 0
  const columns = list ? 1 : Math.max(2, Math.floor((view.width + GAP) / (size + GAP)))
  const side = list ? view.width : (view.width - GAP * (columns - 1)) / columns
  const row = list ? LINE : side + GAP
  const blocks = arrange(outline?.sections ?? [], columns, row, HEAD)
  const total = blocks.reduce((sum, b) => sum + b.height, 0)

  // One screen more in both directions keeps ordinary scrolling free of gaps.
  const from = view.top - view.height
  const to = view.top + 2 * view.height
  const shown = blocks
    .filter((b) => b.top < to && b.top + b.height > from)
    .map((block) => ({ block, range: visible(block, from, to, columns, row, HEAD) }))
  const first = shown[0]?.range[0] ?? 0
  const end = shown.at(-1)?.range[1] ?? 0
  const { load } = gallery
  useEffect(() => {
    if (end <= first) return
    // Fast scrolling passes many pages that nobody looks at.
    const timer = setTimeout(() => {
      load(first, end).catch(() => undefined)
    }, 60)
    return () => {
      clearTimeout(timer)
    }
    // `load` changes with every drawing, but only another outline matters here.
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [first, end, outline])

  function show(index: number) {
    const element = box.current
    if (!element) return
    const top = topOf(blocks, index, columns, row, HEAD)
    if (top - HEAD < element.scrollTop) element.scrollTop = top - HEAD
    else if (top + row > element.scrollTop + element.clientHeight)
      element.scrollTop = top + row - element.clientHeight
  }

  function press(event: KeyboardEvent) {
    const count = outline?.count ?? 0
    if (count === 0) return
    const screen = Math.max(1, Math.floor(view.height / row)) * columns
    const steps: Record<string, number> = {
      ArrowRight: list ? 0 : 1,
      ArrowLeft: list ? 0 : -1,
      ArrowDown: columns,
      ArrowUp: -columns,
      PageDown: screen,
      PageUp: -screen,
      Home: -count,
      End: count,
    }
    const step = steps[event.key]
    if (step !== undefined) {
      const next = Math.min(count - 1, Math.max(0, active + step))
      onActive(next)
      show(next)
      if (event.shiftKey) onSelect(next, 'range')
    } else if (event.key === ' ') onSelect(active, 'toggle')
    else if (event.key === 'Enter') onOpen(active)
    else if (event.key === 'a' && event.ctrlKey) props.onSelectAll()
    else if (event.key === 'Escape') props.onClear()
    else return
    event.preventDefault()
  }

  const isDrawn = shown.some(({ range }) => active >= range[0] && active < range[1])
  const byDate = gallery.order === 'newest' || gallery.order === 'oldest'
  const years = [...new Set(blocks.map((b) => b.section.year))].filter((y) => y !== null)

  return (
    <div className="gallery">
      <div
        ref={box}
        className={list ? 'photos list' : 'photos'}
        role="listbox"
        aria-multiselectable
        aria-label={t('photos.title')}
        aria-activedescendant={isDrawn ? `photo-${active}` : undefined}
        tabIndex={0}
        onKeyDown={press}
        onScroll={(event) => {
          const { scrollTop, clientHeight, clientWidth } = event.currentTarget
          setView({ top: scrollTop, height: clientHeight, width: clientWidth })
        }}
      >
        <svg width="1" height={total} aria-hidden />
        {shown.map(({ block, range }) => (
          <Month
            key={`${block.section.year ?? ''}-${block.section.month ?? ''}-${block.first}`}
            text={byDate ? headOf(block.section) : t(`order.${gallery.order}`)}
            top={block.top}
            list={list}
          >
            {Array.from({ length: range[1] - range[0] }, (_, i) => {
              const index = range[0] + i
              const asset = gallery.at(index)
              const place = index - block.first
              return (
                <Tile
                  key={index}
                  index={index}
                  total={outline?.count ?? 0}
                  asset={asset}
                  revision={outline?.revision ?? 0}
                  list={list}
                  x={(place % columns) * (side + GAP)}
                  y={block.top + HEAD + Math.floor(place / columns) * row}
                  width={side}
                  height={row - (list ? 0 : GAP)}
                  selected={asset !== undefined && selected.has(idOf(asset))}
                  active={index === active}
                  onSelect={(how) => {
                    onActive(index)
                    onSelect(index, how)
                  }}
                  onOpen={() => {
                    onOpen(index)
                  }}
                />
              )
            })}
          </Month>
        ))}
      </div>
      {years.length > 1 && (
        <nav className="years" aria-label={t('photos.years')}>
          {years.map((year) => (
            <button
              key={year}
              className="plain"
              onClick={() => {
                const block = blocks.find((b) => b.section.year === year)
                if (box.current && block) box.current.scrollTop = block.top
              }}
            >
              {year}
            </button>
          ))}
        </nav>
      )}
    </div>
  )
}

const headOf = ({ year, month }: Section) =>
  year !== null && month !== null ? monthName(year, month) : t('photos.undated')

/** A list box may only contain options, so every option names its date itself. */
function Month(props: { text: string; top: number; list: boolean; children: ReactNode }) {
  return (
    <>
      <div aria-hidden className="month" style={{ transform: `translateY(${props.top}px)` }}>
        <b>{props.text}</b>
        {props.list && (
          <>
            <span>{t('photos.column.date')}</span>
            <span>{t('photos.kind')}</span>
            <span>{t('photos.column.size')}</span>
            <span>{t('photos.place')}</span>
          </>
        )}
      </div>
      {props.children}
    </>
  )
}

interface TileProps {
  index: number
  total: number
  asset: Asset | undefined
  revision: number
  list: boolean
  x: number
  y: number
  width: number
  height: number
  selected: boolean
  active: boolean
  onSelect: (how: 'only' | 'toggle' | 'range') => void
  onOpen: () => void
}

function Tile(props: TileProps) {
  const { asset, list, x, y, width, height, selected, active } = props
  const name = asset?.key.split('/').at(-1) ?? ''
  const date = asset?.taken == null ? t('photos.undated') : day(asset.taken)
  return (
    <div
      id={`photo-${props.index}`}
      role="option"
      aria-selected={selected}
      aria-posinset={props.index + 1}
      aria-setsize={props.total}
      aria-label={
        asset && [name, date, t(`kind.${asset.kind}`), t(`place.${placeOf(asset)}`)].join(', ')
      }
      className={active ? 'tile active' : 'tile'}
      style={{ transform: `translate(${x}px, ${y}px)`, width, height }}
      onClick={(event) => {
        props.onSelect(event.shiftKey ? 'range' : event.ctrlKey ? 'toggle' : 'only')
      }}
      onDoubleClick={props.onOpen}
    >
      {asset && (
        <>
          <Picture key={pictureUrl(asset, 'small')} asset={asset} revision={props.revision} />
          {list ? (
            <>
              <b>{name}</b>
              <span>{date}</span>
              <span>
                {t(`kind.${asset.kind}`)}, {asset.format}
              </span>
              <span>{bytes(asset.bytes)}</span>
              <span title={t(`place.${placeOf(asset)}`)}>{t(`place.${placeOf(asset)}`)}</span>
            </>
          ) : (
            <Marks asset={asset} />
          )}
        </>
      )}
    </div>
  )
}

export function placeOf(asset: Asset): 'unsaved' | 'saved' | 'only_saved' {
  if (!asset.on_device) return 'only_saved'
  return asset.saved === asset.files ? 'saved' : 'unsaved'
}

/** Only what sets an item apart is marked. */
function Marks({ asset }: { asset: Asset }) {
  return (
    <span className="marks" aria-hidden>
      {asset.kind === 'video' && <VideoCameraIcon weight="fill" />}
      {asset.kind === 'live' && <PlayCircleIcon weight="bold" />}
      {asset.kind === 'raw' && <b>RAW</b>}
      {asset.edited && <PencilSimpleIcon weight="bold" />}
      {placeOf(asset) === 'saved' && <CheckIcon weight="bold" />}
      {placeOf(asset) === 'only_saved' && <ArchiveIcon weight="bold" />}
    </span>
  )
}

function Picture({ asset, revision }: { asset: Asset; revision: number }) {
  const [shown, setShown] = useState(false)
  // Tried again once something changed, because the device may be back.
  const [failed, setFailed] = useState<number>()
  const Icon =
    asset.kind === 'video' ? VideoCameraIcon : asset.kind === 'other' ? FileIcon : ImageBrokenIcon
  return (
    <span className={shown ? 'picture shown' : 'picture'}>
      {failed === revision || asset.kind === 'other' ? (
        <>
          <Icon aria-hidden weight="light" />
          <small aria-hidden>{t('photos.no_preview')}</small>
        </>
      ) : (
        <img
          src={pictureUrl(asset, 'small')}
          alt=""
          draggable={false}
          onLoad={() => {
            setShown(true)
          }}
          onError={() => {
            setFailed(revision)
          }}
        />
      )}
    </span>
  )
}
