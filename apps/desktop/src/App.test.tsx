import { act, cleanup, render, screen, waitFor } from '@testing-library/react'
import userEvent from '@testing-library/user-event'
import { afterEach, beforeEach, expect, test, vi } from 'vitest'
import { App } from './App'
import type { ConnectedDevice } from './bindings/ConnectedDevice'
import type { Facts } from './bindings/Facts'
import type { Imports } from './bindings/Imports'
import type { JobSummary } from './bindings/JobSummary'
import type { Library } from './bindings/Library'
import type { Snapshot } from './bindings/Snapshot'
import type { Service } from './service'

interface Bridge {
  first: unknown
  calls: unknown[]
  folder?: string | null
  answers?: Record<string, () => Promise<unknown>>
  emit?: (event: { payload: unknown }) => void
  show?: (event: { payload: unknown }) => void
  page?: string | null
}

const bridge = vi.hoisted((): Bridge => ({ first: null, calls: [] }))

vi.mock('@tauri-apps/api/core', () => ({
  invoke: (command: string, args?: { request: { method: string } }) => {
    if (command === 'current') return Promise.resolve(bridge.first)
    if (command === 'wanted_page') return Promise.resolve(bridge.page)
    if (command === 'choose_folder') return Promise.resolve(bridge.folder)
    bridge.calls.push(args?.request)
    const answer = bridge.answers?.[args?.request.method ?? '']
    if (answer) return answer()
    if (args?.request.method === 'settings') {
      return Promise.resolve({
        kind: 'settings',
        data: {
          theme: 'light',
          accent_hue: 335,
          imports: { max_speed: 0 },
          clipboard: { history: false, persist: false, days: 7, items: 200 },
          desktop: {
            tray: true,
            notifications: true,
            shortcuts: false,
            start_with_session: false,
            file_managers: false,
            lock_with: null,
            lock_after: 30,
          },
        },
      })
    }
    return Promise.resolve({ kind: 'done' })
  },
}))
vi.mock('@tauri-apps/api/event', () => ({
  listen: (name: string, handler: (event: { payload: unknown }) => void) => {
    if (name === 'page') bridge.show = handler
    else bridge.emit = handler
    return Promise.resolve(() => undefined)
  },
}))

beforeEach(() => {
  bridge.calls = []
  bridge.answers = {}
  bridge.page = null
  // jsdom has no modal dialogs.
  HTMLDialogElement.prototype.showModal = function () {
    this.open = true
  }
})
afterEach(cleanup)

const facts: Facts = {
  name: 'Test phone',
  product_type: 'iPhone18,1',
  os_version: '26.1',
  serial: { state: 'known', value: 'SERIAL9876' },
  battery: {
    percent: { state: 'known', value: 0 },
    charging: { state: 'known', value: false },
    health_percent: { state: 'unsupported' },
    cycles: { state: 'unavailable' },
  },
  capacity_bytes: { state: 'known', value: 256e9 },
  free_bytes: { state: 'known', value: 64e9 },
}

const phone: ConnectedDevice = {
  udid: '00008150-000A1111AAAA2222',
  masked_id: '••••2222',
  link: 'usb',
  trust: 'trusted',
  facts,
}

const nothing: Imports = {
  archives: [],
  reachable: true,
  catalog: 1,
  jobs: [],
  media: {},
  active: [],
}

function connected(...devices: ConnectedDevice[]): Service {
  return importing(nothing, ...devices)
}

function importing(imports: Imports, ...devices: ConnectedDevice[]): Service {
  const snapshot: Snapshot = {
    revision: 1,
    simulated: false,
    bus: { state: 'online' },
    connected: devices,
    remembered: [],
    imports,
    clipboard: {
      access: { state: 'full' },
      private: null,
      entries: 0,
      pinned: 0,
      storage: 'memory',
      revision: 0,
    },
    desktop: { no_tray: true, no_shortcuts: false, no_notifications: false },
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
  }
  return { state: 'connected', snapshot }
}

test('zero, unsupported and unreadable values look different', async () => {
  bridge.first = connected(phone)
  render(<App />)
  expect(await screen.findByText('0%')).toBeTruthy()
  expect(screen.getByText('Not offered by this device')).toBeTruthy()
  expect(screen.getByText('Could not be read')).toBeTruthy()
})

test('identifiers stay hidden until asked for', async () => {
  bridge.first = connected(phone)
  render(<App />)
  const show = await screen.findByRole('button', { name: 'Show: Identifier' })
  expect(document.body.textContent).not.toContain(phone.udid)
  expect(document.body.textContent).not.toContain('SERIAL9876')
  await userEvent.click(show)
  expect(screen.getByText(phone.udid)).toBeTruthy()
  expect(screen.queryByText('SERIAL9876')).toBeNull()
})

test('an untrusted device offers one action that targets it', async () => {
  bridge.first = connected({ ...phone, trust: 'untrusted', facts: null })
  render(<App />)
  await userEvent.click(await screen.findByRole('button', { name: 'Ask to trust this computer' }))
  expect(bridge.calls).toContainEqual({ method: 'request_trust', params: { udid: phone.udid } })
})

test('removing trust needs a confirmation', async () => {
  bridge.first = connected(phone)
  render(<App />)
  await userEvent.click(await screen.findByRole('button', { name: 'Remove trust' }))
  expect(bridge.calls).not.toContainEqual(expect.objectContaining({ method: 'forget' }))
  expect(screen.getByRole('dialog').textContent).toContain('Remove trust from Test phone?')
})

test('unplugging the shown device falls back and coming back restores it', async () => {
  const other = { ...phone, udid: 'b', facts: { ...facts, name: 'Second' } }
  bridge.first = connected(phone, other)
  render(<App />)
  await userEvent.click(await screen.findByRole('button', { name: /Second/ }))
  expect(screen.getByRole('heading', { name: 'Second' })).toBeTruthy()
  bridge.emit?.({ payload: connected(phone) })
  await waitFor(() => screen.getByRole('heading', { name: 'Test phone' }))
  bridge.emit?.({ payload: connected(phone, other) })
  await waitFor(() => screen.getByRole('heading', { name: 'Second' }))
})

test('a lost service explains that work is safe', async () => {
  bridge.first = { state: 'lost', message: 'It stopped.' } satisfies Service
  render(<App />)
  expect(await screen.findByText(/Saved work is not affected/)).toBeTruthy()
})

test('quick changes are saved in order and the last one wins', async () => {
  bridge.first = connected(phone)
  const finish: (() => void)[] = []
  bridge.answers = {
    save_settings: () =>
      new Promise((resolve) => {
        finish.push(() => {
          resolve({ kind: 'done' })
        })
      }),
  }
  render(<App />)
  await userEvent.click(await screen.findByRole('button', { name: 'Settings' }))
  await userEvent.click(await screen.findByLabelText('Dark'))
  await userEvent.click(screen.getByLabelText('Same as system'))
  await userEvent.click(screen.getByLabelText('Dark'))
  const saved = () =>
    bridge.calls.filter((c) => (c as { method: string }).method === 'save_settings')
  expect(saved()).toHaveLength(1)
  finish[0]?.()
  await waitFor(() => {
    expect(saved()).toHaveLength(2)
  })
  expect(JSON.stringify(saved()[1])).toContain('"theme":"dark"')
})

test('a failed save says so and shows what is stored', async () => {
  bridge.first = connected(phone)
  bridge.answers = {
    save_settings: () => Promise.reject(new Error('The disk is full.')),
  }
  render(<App />)
  await userEvent.click(await screen.findByRole('button', { name: 'Settings' }))
  await userEvent.click(await screen.findByLabelText('Dark'))
  expect((await screen.findByRole('alert')).textContent).toBe('The disk is full.')
  await waitFor(() => {
    expect(screen.getByLabelText<HTMLInputElement>('Light').checked).toBe(true)
  })
})

test('an old reading error goes away once the settings were read', async () => {
  bridge.first = connected(phone)
  bridge.answers = { settings: () => Promise.reject(new Error('Not readable.')) }
  render(<App />)
  await userEvent.click(await screen.findByRole('button', { name: 'Settings' }))
  await screen.findByRole('alert')
  bridge.answers = {}
  bridge.emit?.({ payload: { state: 'connecting' } })
  expect(await screen.findByRole('alert')).toBeTruthy()
  bridge.emit?.({ payload: connected(phone) })
  await waitFor(() => {
    expect(screen.queryByRole('alert')).toBeNull()
  })
})

test('settings that cannot be read are reported on their page', async () => {
  bridge.first = connected(phone)
  bridge.answers = { settings: () => Promise.reject(new Error('Not readable.')) }
  render(<App />)
  await userEvent.click(await screen.findByRole('button', { name: 'Settings' }))
  expect((await screen.findByRole('alert')).textContent).toBe('Not readable.')
})

const library: Library = {
  scanned: 1,
  unread: 0,
  assets: 10,
  files: 14,
  bytes: 5e9,
  new_assets: 3,
  new_files: 4,
  new_bytes: 2e9,
  oldest: 1.5e12,
  newest: 1.7e12,
  hints: null,
}
const archive = { id: 'archive-1', path: '/media/photos' }
const job: JobSummary = {
  id: 7,
  device: phone.udid,
  archive: archive.id,
  state: 'running',
  waiting_for: null,
  created: 1,
  finished: null,
  files: 4,
  bytes: 2e9,
  settled_files: 1,
  settled_bytes: 5e8,
  imported: 1,
  already_present: 0,
  skipped: 0,
  failed: 0,
}

function withLibrary(change: Partial<Library>, more: Partial<Imports> = {}): Service {
  const media = {
    [phone.udid]: { scanning: null, problem: null, library: { ...library, ...change } },
  }
  return importing({ ...nothing, media, ...more }, phone)
}

test('an import asks for a folder first and closing the dialog changes nothing', async () => {
  bridge.first = withLibrary({})
  bridge.folder = null
  render(<App />)
  const choose = await screen.findByRole('button', { name: 'Choose a folder' })
  await userEvent.click(choose)
  expect(bridge.calls).not.toContainEqual(expect.objectContaining({ method: 'add_archive' }))
  bridge.folder = '/media/photos'
  await userEvent.click(choose)
  await waitFor(() => {
    expect(bridge.calls).toContainEqual({
      method: 'add_archive',
      params: { path: '/media/photos' },
    })
  })
})

test('existing files are replaced only after that was confirmed', async () => {
  HTMLDialogElement.prototype.showModal = function () {
    this.open = true
  }
  bridge.first = withLibrary({}, { archives: [archive] })
  render(<App />)
  const choice = await screen.findByLabelText('If another file has the name')
  await userEvent.selectOptions(choice, 'Replace the existing one')
  await userEvent.click(screen.getByRole('button', { name: 'Import 3 new' }))
  expect(bridge.calls).not.toContainEqual(expect.objectContaining({ method: 'start_import' }))
  await userEvent.click(screen.getByRole('button', { name: 'Import and replace' }))
  expect(bridge.calls).toContainEqual({
    method: 'start_import',
    params: {
      udid: phone.udid,
      archive: archive.id,
      selection: { kind: 'new' },
      on_conflict: 'replace',
    },
  })
})

test('importing never asks to replace existing files', async () => {
  bridge.first = withLibrary({}, { archives: [archive] })
  render(<App />)
  await userEvent.click(await screen.findByRole('button', { name: 'Import 3 new' }))
  expect(bridge.calls).toContainEqual({
    method: 'start_import',
    params: {
      udid: phone.udid,
      archive: archive.id,
      selection: { kind: 'new' },
      on_conflict: 'keep_both',
    },
  })
})

test('unread entries are never presented as a complete result', async () => {
  bridge.first = withLibrary({ new_files: 0, new_assets: 0, unread: 2 }, { archives: [archive] })
  render(<App />)
  expect(await screen.findByText(/2 entries could not be read/)).toBeTruthy()
})

test('never calls photos saved without a warning while their drive is away', async () => {
  const change = { new_files: 0, new_assets: 0 }
  bridge.first = withLibrary(change, { archives: [archive], reachable: false })
  render(<App />)
  expect(await screen.findByText(/folder with the copies cannot be read/)).toBeTruthy()
})

test('what the Photos library claims is worded as a possibility', async () => {
  const hints = {
    possibly_missing: 1,
    possibly_optimized: 20,
    library_says_trashed: 0,
    library_says_hidden: 0,
    library_says_edited: 0,
  }
  bridge.first = withLibrary({ hints }, { archives: [archive] })
  render(<App />)
  expect(await screen.findByText(/1 more that may not .* may be in iCloud/)).toBeTruthy()
  expect(screen.getByText(/20 files look like reduced copies/)).toBeTruthy()
})

test('a running import can be paused and shows real progress', async () => {
  const active = [{ job: 7, path: 'DCIM/a.MOV', size: 1e9, copied: 5e8, bytes_per_second: 1e8 }]
  bridge.first = withLibrary({}, { archives: [archive], jobs: [job], active })
  render(<App />)
  expect(await screen.findByText(/1 of 4 files, 1 GB of 2 GB/)).toBeTruthy()
  await userEvent.click(screen.getByRole('button', { name: 'Pause' }))
  expect(bridge.calls).toContainEqual({ method: 'pause_import', params: { job: 7 } })
})

test('a finished import with failures explains them and retries only those', async () => {
  const state = 'incomplete' as const
  const ended = { ...job, state, settled_files: 4, imported: 3, failed: 1 }
  bridge.first = withLibrary({}, { archives: [archive], jobs: [ended] })
  const failed = [{ path: 'DCIM/a.MOV', reason: 'the drive returned different data' }]
  bridge.answers = { failures: () => Promise.resolve({ kind: 'failures', data: failed }) }
  render(<App />)
  await userEvent.click(await screen.findByRole('button', { name: 'Show reasons' }))
  expect(await screen.findByText('the drive returned different data')).toBeTruthy()
  await userEvent.click(screen.getByRole('button', { name: 'Try these again' }))
  expect(bridge.calls).toContainEqual({ method: 'retry_failed', params: { job: 7 } })
})

test('the tray and a shortcut open the clipboard, at the start and later', async () => {
  bridge.first = connected()
  bridge.page = 'clipboard'
  render(<App />)
  const tab = await screen.findByRole('button', { name: 'Clipboard' })
  await waitFor(() => {
    expect(tab.getAttribute('aria-current')).toBe('true')
  })
  await userEvent.click(screen.getByRole('button', { name: 'Settings' }))
  expect(tab.getAttribute('aria-current')).toBe('false')
  act(() => bridge.show?.({ payload: 'clipboard' }))
  expect(tab.getAttribute('aria-current')).toBe('true')
})

test('a missing part of the desktop is only mentioned while it is wanted', async () => {
  bridge.first = connected()
  render(<App />)
  await userEvent.click(await screen.findByRole('button', { name: 'Settings' }))
  expect(await screen.findByText(/no place for such icons/)).toBeTruthy()
  await userEvent.click(screen.getByRole('checkbox', { name: 'Show an icon in the panel' }))
  expect(screen.queryByText(/no place for such icons/)).toBeNull()
  const saved = bridge.calls.at(-1) as { params: { settings: { desktop: unknown } } }
  expect(saved.params.settings.desktop).toMatchObject({ tray: false, notifications: true })
})
