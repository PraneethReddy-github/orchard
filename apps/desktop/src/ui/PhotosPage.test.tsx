import { act, cleanup, render, screen, waitFor } from '@testing-library/react'
import userEvent from '@testing-library/user-event'
import { useState } from 'react'
import { afterEach, beforeEach, expect, test, vi } from 'vitest'
import type { Asset } from '../bindings/Asset'
import type { Request } from '../bindings/Request'
import type { Snapshot } from '../bindings/Snapshot'
import { firstPhotos, PhotosPage } from './PhotosPage'

const calls = vi.hoisted((): { list: Request[]; answer: (request: Request) => unknown } => ({
  list: [],
  answer: () => ({ kind: 'done' }),
}))
/** What the service would tell at the moment. */
let revision = 1
let listed: Asset[] = []
vi.mock('@tauri-apps/api/core', () => ({
  invoke: (_: string, { request }: { request: Request }) => {
    calls.list.push(request)
    return Promise.resolve(calls.answer(request))
  },
}))

const photo = (n: number, change: Partial<Asset> = {}): Asset => ({
  device: 'phone',
  key: `DCIM/100APPLE/IMG_000${n}`,
  kind: 'photo',
  format: 'JPG',
  taken: 1_760_000_000_000 - n,
  bytes: 1000,
  files: 1,
  saved: 0,
  on_device: true,
  edited: false,
  ...change,
})
const items = [photo(1), photo(2), photo(3), photo(4, { saved: 1 }), photo(5, { device: 'tablet' })]

const snapshot: Snapshot = {
  revision: 1,
  simulated: true,
  bus: { state: 'online' },
  connected: [],
  remembered: [],
  clipboard: {
    access: { state: 'full' },
    private: null,
    entries: 0,
    pinned: 0,
    storage: 'memory',
    revision: 0,
  },
  desktop: { no_tray: false, no_shortcuts: false, no_notifications: false },
  drives: [],
  backups: { folder: null, made: [], task: null, ended: {} },
  rules: { rules: [], runs: [] },
  explorer: { home: '/home/me', changes: 0, copy: null, mounts: [], bookmarks: [] },
  export: { folder: '', task: null, plan: null, result: null, problem: null },
  upkeep: { replicas: [], folders: {} },
  mirror: {
    settings: {
      name: 'Orchard',
      port: 7100,
      full_screen: false,
      rotate: 'none',
      visible_minutes: 10,
    },
    stage: { stage: 'off' },
    sound: { volume: 100, muted: false, output: null },
    known: 0,
  },
  handoff: { notes: [], question: null, actions: [], locking: null, lock_problem: null },
  wireless: {
    state: { state: 'off' },
    phones: [],
    request: null,
    shared: null,
    exchanges: [],
    folder: '/home/me/Downloads/Orchard',
  },
  imports: {
    archives: [{ id: 'archive', path: '/archive' }],
    reachable: true,
    media: {},
    jobs: [],
    active: [],
    catalog: 1,
  },
}

function Page({ start = snapshot }: { start?: Snapshot }) {
  const [state, setState] = useState(firstPhotos)
  return (
    <PhotosPage
      snapshot={start}
      state={state}
      onChange={(change) => {
        setState((before) => ({ ...before, ...change }))
      }}
    />
  )
}

beforeEach(() => {
  calls.list = []
  revision = 1
  listed = items
  calls.answer = (request) => {
    if (request.method === 'browse') {
      const count = request.params.filter.text === 'none' ? 0 : listed.length
      const sections = count > 0 ? [{ year: 2025, month: 10, count }] : []
      return { kind: 'outline', data: { revision, count, bytes: 5000, sections, formats: [] } }
    }
    if (request.method === 'assets') {
      const { offset, limit } = request.params
      const assets = listed.slice(offset, offset + limit)
      return { kind: 'assets', data: { revision, assets } }
    }
    if (request.method === 'pieces') return { kind: 'pieces', data: [] }
    return { kind: 'import', data: { state: 'queued', job: 1 } }
  }
  // jsdom has no dialogs and measures nothing.
  HTMLDialogElement.prototype.showModal = function () {
    this.open = true
  }
  vi.stubGlobal(
    'ResizeObserver',
    class {
      observe = vi.fn()
      disconnect = vi.fn()
    },
  )
  vi.spyOn(HTMLElement.prototype, 'clientHeight', 'get').mockReturnValue(600)
  vi.spyOn(HTMLElement.prototype, 'clientWidth', 'get').mockReturnValue(800)
})
afterEach(() => {
  cleanup()
  vi.restoreAllMocks()
  vi.unstubAllGlobals()
})

const tile = (n: number) => screen.findByRole('option', { name: new RegExp(`IMG_000${n}`) })

test('a range is selected and only what is missing is imported, per device', async () => {
  const user = userEvent.setup()
  render(<Page />)
  await user.click(await tile(2))
  await user.keyboard('{Shift>}')
  await user.click(await tile(5))
  await user.keyboard('{/Shift}')
  await user.click(await screen.findByRole('button', { name: 'Import 3' }))
  const started = calls.list.filter((c) => c.method === 'start_import')
  const wanted = (udid: string, assets: string[]) => ({
    method: 'start_import',
    params: {
      udid,
      archive: 'archive',
      selection: { kind: 'assets', assets },
      on_conflict: 'keep_both',
    },
  })
  expect(started).toEqual([
    wanted('phone', ['DCIM/100APPLE/IMG_0002', 'DCIM/100APPLE/IMG_0003']),
    wanted('tablet', ['DCIM/100APPLE/IMG_0005']),
  ])
})

test('the keyboard moves, selects one by one and selects everything', async () => {
  const user = userEvent.setup()
  render(<Page />)
  await tile(1)
  act(() => {
    screen.getByRole('listbox').focus()
  })
  await user.keyboard('{ArrowRight} ')
  expect((await tile(2)).getAttribute('aria-selected')).toBe('true')
  await user.keyboard('{ArrowRight} ')
  expect(screen.getByText('2 selected, 2 kB')).toBeTruthy()
  await user.keyboard('{Control>}a{/Control}')
  expect(await screen.findByText('5 selected, 5 kB')).toBeTruthy()
})

test('a saved item cannot be imported again', async () => {
  render(<Page />)
  await userEvent.click(await tile(4))
  expect(await screen.findByText('Everything selected is saved.')).toBeTruthy()
  expect(screen.queryByRole('button', { name: /Import/ })).toBeNull()
})

test('without a folder the page says what to do instead of importing', async () => {
  const imports = { ...snapshot.imports, archives: [] }
  render(<Page start={{ ...snapshot, imports }} />)
  await userEvent.click(await tile(1))
  await userEvent.click(await screen.findByRole('button', { name: 'Import 1' }))
  expect(screen.getByRole('alert').textContent).toContain('Choose a folder')
  expect(calls.list.some((c) => c.method === 'start_import')).toBe(false)
})

test('a search without a result can be undone', async () => {
  render(<Page />)
  await tile(1)
  await userEvent.type(screen.getByRole('searchbox'), 'none')
  await userEvent.click(await screen.findByRole('button', { name: 'Show everything' }))
  expect(await tile(1)).toBeTruthy()
})

const changed = (catalog: number): Snapshot => ({
  ...snapshot,
  imports: { ...snapshot.imports, catalog },
})

test('a change keeps the pictures, the selection and the open item', async () => {
  const user = userEvent.setup()
  const { rerender } = render(<Page />)
  await user.dblClick(await tile(2))
  expect(await screen.findByText('2 of 5')).toBeTruthy()
  // Another item came first meanwhile, so every position means something else.
  revision = 2
  listed = [photo(9), ...items]
  const answer = calls.answer
  let release: (value: unknown) => void = () => undefined
  calls.answer = (request) =>
    request.method === 'assets'
      ? new Promise((resolve) => {
          release = () => {
            resolve(answer(request))
          }
        })
      : answer(request)
  rerender(<Page start={changed(2)} />)
  await screen.findByText('6 items, 5 kB', undefined, { timeout: 3000 })
  // The new page is still on its way, and nothing went blank.
  expect(await tile(1)).toBeTruthy()
  expect(screen.getByRole('dialog', { name: 'IMG_0002', hidden: true })).toBeTruthy()
  await waitFor(() => {
    release(undefined)
    expect(screen.getByRole('option', { name: /IMG_0009/, hidden: true })).toBeTruthy()
  })
  expect((await tile(2)).getAttribute('aria-selected')).toBe('true')
})

test('a range from an item that moved starts anew instead of taking others', async () => {
  const user = userEvent.setup()
  const { rerender } = render(<Page />)
  await user.click(await tile(1))
  revision = 2
  listed = items.slice(1)
  rerender(<Page start={changed(2)} />)
  await screen.findByText('4 items, 5 kB', undefined, { timeout: 3000 })
  await waitFor(() => {
    expect(screen.queryByRole('option', { name: /IMG_0001/ })).toBeNull()
  })
  await user.keyboard('{Shift>}')
  await user.click(await tile(4))
  await user.keyboard('{/Shift}')
  expect((await tile(4)).getAttribute('aria-selected')).toBe('true')
  expect((await tile(3)).getAttribute('aria-selected')).toBe('false')
})

test('positions from an outdated list select nothing', async () => {
  const user = userEvent.setup()
  render(<Page />)
  await tile(1)
  const answer = calls.answer
  calls.answer = (request) => {
    revision = 7
    return answer(request)
  }
  listed = Array.from({ length: 900 }, (_, i) => photo(i))
  await user.click(await tile(2))
  await user.selectOptions(screen.getByLabelText('Order'), 'name')
  await screen.findByText(/900 items/)
  calls.answer = (request) => {
    revision = 8
    return answer(request)
  }
  await user.keyboard('{Tab}{Tab}{Control>}a{/Control}')
  expect(await screen.findByText('The list changed. Please select again.')).toBeTruthy()
  expect(screen.getByText('Nothing selected')).toBeTruthy()
})

test('a saved item is exported to the folder that was used last', async () => {
  const start = { ...snapshot, export: { ...snapshot.export, folder: '/exports' } }
  render(<Page start={start} />)
  await userEvent.click(await tile(4))
  await userEvent.click(await screen.findByRole('button', { name: 'Export…' }))
  await userEvent.click(screen.getByRole('radio', { name: /^JPEG pictures/ }))
  await userEvent.selectOptions(screen.getByLabelText('Longest side'), '1920')
  await userEvent.click(screen.getByRole('button', { name: 'Export' }))
  const sent = calls.list.find((c) => c.method === 'export')
  expect(sent?.params).toMatchObject({
    output: '/exports',
    what: { kind: 'jpeg', longest_side: 1920 },
  })
})
