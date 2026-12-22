import { cleanup, render, screen, waitFor, within } from '@testing-library/react'
import userEvent from '@testing-library/user-event'
import { afterEach, beforeEach, expect, test, vi } from 'vitest'
import type { FolderState } from '../bindings/FolderState'
import type { Request } from '../bindings/Request'
import type { Snapshot } from '../bindings/Snapshot'
import { StoragePage } from './StoragePage'

const calls = vi.hoisted(
  (): { list: Request[]; answer: (request: Request) => unknown; folder: string | null } => ({
    list: [],
    answer: () => undefined,
    folder: null,
  }),
)
vi.mock('@tauri-apps/api/core', () => ({
  invoke: async (name: string, args?: { request: Request }) => {
    if (name === 'choose_folder') return Promise.resolve(calls.folder)
    const request = args?.request
    if (!request) throw new Error(name)
    calls.list.push(request)
    return Promise.resolve(calls.answer(request) ?? { kind: 'done' })
  },
}))

const archive = { id: 'a1', path: '/home/me/Pictures' }
const copy = { id: 'r1', archive: 'a1', path: '/media/disk/Pictures' }
const idle: FolderState = { task: null, checked: null, synced: null, plan: null, problem: null }

function snapshot(copies: FolderState | null, own: FolderState = idle): Snapshot {
  return {
    revision: 1,
    simulated: false,
    bus: { state: 'ready' },
    connected: [],
    remembered: [],
    imports: { archives: [archive], jobs: [], media: {}, reachable: true },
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
    upkeep: {
      replicas: copies ? [copy] : [],
      folders: { a1: own, ...(copies ? { r1: copies } : {}) },
    },
  } as unknown as Snapshot
}

const totals = {
  new: 2,
  changed: 1,
  replica_only: 1,
  timestamp_only: 0,
  proven_equal: 40,
  assumed_equal: 0,
  unrecorded: 0,
  uncertain: 0,
}

const browse = vi.fn()
const rest = { onBrowse: browse, settings: undefined, saveError: undefined, onSave: vi.fn() }

beforeEach(() => {
  calls.list = []
  calls.answer = () => undefined
  calls.folder = null
  HTMLDialogElement.prototype.showModal = function () {
    this.open = true
  }
  HTMLDialogElement.prototype.close = function () {
    this.open = false
    this.dispatchEvent(new Event('close'))
  }
})
afterEach(cleanup)

test('a folder on the same drive is used only after a second yes', async () => {
  calls.folder = '/home/me/Copy'
  calls.answer = (request) => {
    if (request.method === 'add_replica' && !request.params.confirmed) {
      // eslint-disable-next-line @typescript-eslint/only-throw-error -- what the service sends
      throw { code: 'needs_confirmation', message: 'Both are lost if that drive fails.' }
    }
    return undefined
  }
  render(<StoragePage {...rest} snapshot={snapshot(null)} />)
  await userEvent.click(screen.getByRole('button', { name: 'Choose a folder…' }))
  const dialog = await screen.findByRole('dialog', { name: 'Use this folder anyway?' })
  expect(within(dialog).getByText('Both are lost if that drive fails.')).toBeTruthy()
  const added = () => calls.list.filter((r) => r.method === 'add_replica')
  expect(added()).toHaveLength(1)
  await userEvent.click(within(dialog).getByRole('button', { name: 'Use it' }))
  expect(added()[1]).toEqual({
    method: 'add_replica',
    params: { archive: 'a1', path: '/home/me/Copy', confirmed: true },
  })
})

test('only the plan on the screen is applied, and extra files stay unless asked', async () => {
  const state = { ...idle, plan: { number: 4, contents: true, totals } }
  render(<StoragePage {...rest} snapshot={snapshot(state)} />)
  expect(screen.getByText('Copy 2 new files')).toBeTruthy()
  expect(screen.getByText('Leave 1 file that only the copy has')).toBeTruthy()
  await userEvent.click(screen.getByRole('button', { name: 'Update the copy' }))
  await userEvent.click(screen.getByLabelText('Move files that only the copy has aside'))
  await userEvent.click(screen.getByRole('button', { name: 'Update the copy' }))
  const applied = calls.list.filter((r) => r.method === 'apply_replica').map((r) => r.params)
  expect(applied).toEqual([
    { id: 'r1', plan: 4, displace: false },
    { id: 'r1', plan: 4, displace: true },
  ])
})

test('a check claims only what it proved', () => {
  const checked = { at: 1_760_000_000_000, contents: false, files: 9, bytes: 1, problems: 0 }
  const own = { ...idle, checked: { ...checked, lost_records: 0 } }
  const { rerender } = render(<StoragePage {...rest} snapshot={snapshot(null, own)} />)
  expect(screen.getByText(/Their contents were not read/)).toBeTruthy()
  const none = { ...idle, checked: { ...checked, files: 0, contents: true, lost_records: 0 } }
  rerender(<StoragePage {...rest} snapshot={snapshot(null, none)} />)
  expect(screen.getByText(/nothing was proven/)).toBeTruthy()
  const lost = { ...idle, checked: { ...checked, problems: 2, lost_records: 1 } }
  rerender(<StoragePage {...rest} snapshot={snapshot(null, lost)} />)
  expect(screen.getByText('2 files are missing or damaged.')).toBeTruthy()
  expect(screen.getByText(/1 damaged record says nothing/)).toBeTruthy()
})

test('running work can be stopped and offers nothing else', async () => {
  const state = { ...idle, task: { kind: 'apply', files: 3, total: 12, bytes: 5e6 } as const }
  render(<StoragePage {...rest} snapshot={snapshot(state)} />)
  expect(screen.getByText(/3 of 12 files, 5 MB/)).toBeTruthy()
  expect(screen.queryByRole('button', { name: 'Compare with the archive' })).toBeNull()
  await userEvent.click(screen.getByRole('button', { name: 'Stop' }))
  expect(calls.list).toContainEqual({ method: 'stop_upkeep', params: { id: 'r1' } })
})

test('permission to move files belongs to one comparison only', async () => {
  const plan = { number: 4, contents: true, totals }
  const { rerender } = render(<StoragePage {...rest} snapshot={snapshot({ ...idle, plan })} />)
  const box = () =>
    screen.getByRole<HTMLInputElement>('checkbox', {
      name: 'Move files that only the copy has aside',
    })
  await userEvent.click(box())
  expect(box().checked).toBe(true)
  rerender(<StoragePage {...rest} snapshot={snapshot({ ...idle, plan: { ...plan, number: 5 } })} />)
  expect(box().checked).toBe(false)
})

test('a long list is read piece by piece', async () => {
  calls.answer = (request) => {
    if (request.method !== 'upkeep_items' || request.params.id !== 'r1') return undefined
    const { offset } = request.params
    const items = [{ path: `file-${offset}`, what: 'damaged', detail: null }]
    return { kind: 'upkeep_items', data: { items, more: offset === 0 } }
  }
  render(<StoragePage {...rest} snapshot={snapshot(idle)} />)
  await userEvent.click(await screen.findByText('Show files'))
  expect(screen.getByText('file-0')).toBeTruthy()
  await userEvent.click(screen.getByRole('button', { name: 'Show more' }))
  expect(await screen.findByText('file-1')).toBeTruthy()
  expect(screen.getByText('file-0')).toBeTruthy()
  expect(screen.queryByRole('button', { name: 'Show more' })).toBeNull()
})

test('files moved aside are reachable without an update, and put back once', async () => {
  let finish: (reply: unknown) => void = () => undefined
  calls.answer = (request) => {
    if (request.method === 'displaced')
      return { kind: 'displaced', data: { files: [{ run: 'x', path: 'a.jpg' }], more: false } }
    if (request.method === 'restore') return new Promise((resolve) => (finish = resolve))
    return undefined
  }
  render(<StoragePage {...rest} snapshot={snapshot(idle)} />)
  await userEvent.click(screen.getByText('Files moved aside'))
  const button = await screen.findByRole<HTMLButtonElement>('button', { name: 'Put back a.jpg' })
  await userEvent.click(button)
  await userEvent.click(button)
  expect(calls.list.filter((r) => r.method === 'restore')).toHaveLength(1)
  finish({ kind: 'done' })
  await waitFor(() => {
    expect(button.disabled).toBe(false)
  })
})

test('damage comes with the right advice for each side', () => {
  const damage = { at: 5, contents: true, files: 9, bytes: 1, problems: 1, lost_records: 0 }
  const damaged = { ...idle, checked: damage }
  const { rerender } = render(<StoragePage {...rest} snapshot={snapshot(damaged)} />)
  expect(screen.getByText(/update it to repair this/)).toBeTruthy()
  rerender(<StoragePage {...rest} snapshot={snapshot(idle, damaged)} />)
  expect(screen.getByText(/second copy may still have good files/)).toBeTruthy()
  rerender(<StoragePage {...rest} snapshot={snapshot(null, damaged)} />)
  expect(screen.getByText('Nothing is repaired by itself.')).toBeTruthy()
})

test('a longer list keeps its length after a file was put back', async () => {
  let names = ['a', 'b', 'c']
  calls.answer = (request) => {
    if (request.method === 'restore') names = names.filter((n) => n !== request.params.path)
    if (request.method !== 'displaced') return undefined
    const { offset } = request.params
    const files = names.slice(offset, offset + 1).map((path) => ({ run: 'x', path }))
    return { kind: 'displaced', data: { files, more: offset + 1 < names.length } }
  }
  render(<StoragePage {...rest} snapshot={snapshot(idle)} />)
  await userEvent.click(screen.getByText('Files moved aside'))
  await userEvent.click(await screen.findByRole('button', { name: 'Show more' }))
  await userEvent.click(await screen.findByRole('button', { name: 'Put back a' }))
  await waitFor(() => {
    expect(screen.queryByText('a')).toBeNull()
  })
  expect(screen.getByText('b')).toBeTruthy()
  expect(screen.getByText('c')).toBeTruthy()
  expect(document.activeElement?.textContent).toBe('Files moved aside')
})

test('the use of space leads to the photos it is about', async () => {
  const share = (items: number, bytes: number) => ({ items, bytes })
  const usage = {
    all: share(12, 9e9),
    kinds: [['video', share(2, 8e9)]],
    formats: [['MOV', share(2, 8e9)]],
    largest: [],
    old_videos: share(1, 5e9),
    old_until: 1000,
    screenshots: share(0, 0),
    saved: share(3, 1e9),
    same: [],
    repeated: share(0, 0),
  }
  const history = [
    { at: 1_760_000_000_000, total: 128e9, free: 20e9 },
    { at: 1_760_200_000_000, total: 128e9, free: 5e9 },
  ]
  const phone = {
    id: 'p1',
    name: 'Mara’s iPhone',
    usage,
    history,
    scan: { at: 1_760_200_000_000, complete: true },
  }
  const tablet = { ...phone, id: 'p2', name: 'Tablet', scan: null }
  calls.answer = (request) =>
    request.method === 'usage'
      ? { kind: 'usage', data: { devices: [phone, tablet], archives: [] } }
      : undefined
  render(<StoragePage {...rest} snapshot={snapshot(null)} />)
  const place = within(await screen.findByRole('article', { name: 'Mara’s iPhone' }))
  expect(place.getByText(/5 GB free of 128 GB/)).toBeTruthy()
  expect(place.getByText(/Almost full/)).toBeTruthy()
  expect(place.getByText(/15 GB more/)).toBeTruthy()
  await userEvent.click(place.getByRole('button', { name: 'Videos older than a year' }))
  expect(browse.mock.lastCall?.[0]).toMatchObject({
    device: 'p1',
    kind: 'video',
    until: 1000,
    place: 'on_device',
    order: 'largest',
  })
  // Not read is not empty.
  const unread = within(screen.getByRole('article', { name: 'Tablet' }))
  expect(unread.getByText(/were not read yet/)).toBeTruthy()
  expect(unread.queryByText('12 items')).toBeNull()
  // Saying what was saved comes with what to do before deleting.
  expect(place.getByText(/Before you delete anything/)).toBeTruthy()
  // Nothing to show, so nothing to press.
  expect(place.queryByRole('button', { name: /screenshots/ })).toBeNull()
})

test('files that could not be read keep the page from calling anything saved', async () => {
  const share = { items: 3, bytes: 9e9 }
  const usage = {
    all: share,
    kinds: [],
    formats: [],
    largest: [],
    old_videos: share,
    old_until: 1000,
    screenshots: share,
    saved: share,
    same: [],
    repeated: share,
  }
  const scan = { at: 1_760_200_000_000, complete: false }
  const phone = { id: 'p1', name: 'Phone', usage, history: [], scan }
  calls.answer = (request) =>
    request.method === 'usage'
      ? { kind: 'usage', data: { devices: [phone], archives: [] } }
      : undefined
  render(<StoragePage {...rest} snapshot={snapshot(null)} />)
  expect(await screen.findByText(/this list is not complete/)).toBeTruthy()
  expect(screen.queryByText(/Every file saved/)).toBeNull()
})
