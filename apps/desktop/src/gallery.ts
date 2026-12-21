import { useEffect, useRef, useState } from 'react'
import type { Asset } from './bindings/Asset'
import type { Filter } from './bindings/Filter'
import type { Outline } from './bindings/Outline'
import type { Section } from './bindings/Section'
import { t } from './messages'
import { call, failureText } from './service'

const PAGE = 200
/** An import changes the catalog several times a second. */
const PAUSE = 1500

export const everything: Filter = {
  device: null,
  kind: null,
  place: null,
  text: '',
  format: null,
  from: null,
  until: null,
  order: 'newest',
}

export const idOf = (asset: Asset): string => `${asset.device}\n${asset.key}`

export function pictureUrl(asset: Asset, size: 'small' | 'large'): string {
  // The size stands for the version, so that a changed photo is fetched again.
  const query = new URLSearchParams({
    udid: asset.device,
    key: asset.key,
    v: String(asset.bytes),
  })
  return `picture://localhost/${size}?${query}`
}

export interface Gallery {
  outline: Outline | undefined
  error: string | undefined
  order: Filter['order']
  /** What is shown at a position. Undefined until its page arrived. */
  at: (index: number) => Asset | undefined
  /**
   * Fetches the pages that cover a range. The end is not included.
   * Fails if the list changed meanwhile, because positions then mean other items.
   */
  load: (from: number, to: number) => Promise<Asset[]>
}

interface Loaded {
  filter: Filter
  outline: Outline
  pages: Map<number, Asset[]>
  /** From before the last change, shown until the new ones are there. */
  old: Map<number, Asset[]>
}

/** Keeps the last result while a new one is on its way, so nothing flickers. */
export function useGallery(filter: Filter, revision: number): Gallery {
  const [loaded, setLoaded] = useState<Loaded>()
  const [error, setError] = useState<string>()
  const [, redraw] = useState(0)
  const waiting = useRef(new Map<string, Promise<Asset[]>>())
  const last = useRef({ filter, at: 0 })

  useEffect(() => {
    let active = true
    const sameFilter = last.current.filter === filter
    const delay = sameFilter ? Math.max(0, last.current.at + PAUSE - Date.now()) : 0
    const timer = setTimeout(() => {
      last.current = { filter, at: Date.now() }
      call({ method: 'browse', params: { filter } })
        .then((reply) => {
          if (!active || reply.kind !== 'outline') return
          setError(undefined)
          setLoaded((before) => ({
            filter,
            outline: reply.data,
            pages: new Map(),
            old:
              before?.filter === filter
                ? new Map([...before.old, ...before.pages])
                : new Map<number, Asset[]>(),
          }))
        })
        .catch((reason: unknown) => {
          if (active) setError(failureText(reason))
        })
    }, delay)
    return () => {
      active = false
      clearTimeout(timer)
    }
  }, [filter, revision])

  async function page(from: Loaded, index: number): Promise<Asset[]> {
    const known = from.pages.get(index)
    if (known) return known
    const name = `${from.outline.revision} ${JSON.stringify(from.filter)} ${index}`
    const running = waiting.current.get(name)
    if (running) return running
    const request = call({
      method: 'assets',
      params: { filter: from.filter, offset: index * PAGE, limit: PAGE },
    }).then((reply) => {
      if (reply.kind !== 'assets') return []
      // A new outline is on its way then.
      if (reply.data.revision !== from.outline.revision) throw new Error(t('photos.moved'))
      from.pages.set(index, reply.data.assets)
      redraw((n) => n + 1)
      return reply.data.assets
    })
    waiting.current.set(name, request)
    try {
      return await request
    } finally {
      waiting.current.delete(name)
    }
  }

  return {
    outline: loaded?.outline,
    error,
    order: loaded?.filter.order ?? 'newest',
    at: (index) => {
      const page = Math.floor(index / PAGE)
      return (loaded?.pages.get(page) ?? loaded?.old.get(page))?.[index % PAGE]
    },
    load: async (from, to) => {
      if (!loaded) return []
      const end = Math.min(to, loaded.outline.count)
      if (from >= end) return []
      const first = Math.floor(from / PAGE)
      const pages = Array.from({ length: Math.floor((end - 1) / PAGE) - first + 1 }, (_, i) =>
        page(loaded, first + i),
      )
      const assets = (await Promise.all(pages)).flat()
      return assets.slice(from - first * PAGE, end - first * PAGE)
    },
  }
}

export interface Block {
  section: Section
  /** Position of its first item in the whole view. */
  first: number
  top: number
  height: number
}

/** Places every month below the previous one. Only what is visible is ever drawn. */
export function arrange(sections: Section[], columns: number, row: number, head: number): Block[] {
  let first = 0
  let top = 0
  return sections.map((section) => {
    const height = head + Math.ceil(section.count / columns) * row
    const block = { section, first, top, height }
    first += section.count
    top += height
    return block
  })
}

/** The items between two heights, as a range whose end is not included. */
export function visible(
  block: Block,
  from: number,
  to: number,
  columns: number,
  row: number,
  head: number,
): [number, number] {
  const line = (y: number) => Math.floor((y - block.top - head) / row)
  const start = Math.max(0, line(from)) * columns
  const end = Math.min(block.section.count, (line(to) + 1) * columns)
  return [block.first + start, block.first + Math.max(start, end)]
}

/** Where an item starts, measured from the top of the view. */
export function topOf(
  blocks: Block[],
  index: number,
  columns: number,
  row: number,
  head: number,
): number {
  const block = blocks.find((b) => index < b.first + b.section.count)
  if (!block) return 0
  return block.top + head + Math.floor((index - block.first) / columns) * row
}
