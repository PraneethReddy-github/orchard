import { cleanup, fireEvent, render, screen, waitFor } from '@testing-library/react'
import userEvent from '@testing-library/user-event'
import { afterEach, beforeEach, expect, test, vi } from 'vitest'
import type { Clip } from '../bindings/Clip'
import type { ClipboardState } from '../bindings/ClipboardState'
import type { Request } from '../bindings/Request'
import type { Settings } from '../bindings/Settings'
import { ClipboardPage } from './ClipboardPage'

const calls = vi.hoisted(
  (): { list: Request[]; clips: unknown[]; failing: boolean; pictures: [number, number] } => ({
    list: [],
    clips: [],
    failing: false,
    // Pictures being loaded now, and the most there were at once.
    pictures: [0, 0],
  }),
)
vi.mock('@tauri-apps/api/core', () => ({
  invoke: (_: string, { request }: { request: Request }) => {
    calls.list.push(request)
    if (request.method === 'clips' && calls.failing) {
      return Promise.reject(new Error('The list is lost.'))
    }
    if (request.method === 'clips') return Promise.resolve({ kind: 'clips', data: calls.clips })
    if (request.method === 'clip_text') return Promise.resolve({ kind: 'clip_text', data: 'full' })
    if (request.method === 'clip_picture') {
      calls.pictures[0] += 1
      calls.pictures[1] = Math.max(...calls.pictures)
      return new Promise((done) =>
        setTimeout(() => {
          calls.pictures[0] -= 1
          done({ kind: 'clip_picture', data: 'AAAA' })
        }, 5),
      )
    }
    return Promise.resolve({ kind: 'done' })
  },
}))

const clip: Clip = {
  id: 7,
  kind: 'text',
  preview: 'a note',
  bytes: 6,
  origin: null,
  at: 1_760_000_000_000,
  pinned: false,
}
const settings: Settings = {
  theme: 'light',
  accent_hue: 335,
  imports: { max_speed: 0 },
  clipboard: { history: true, persist: false, days: 7, items: 200 },
  desktop: {
    tray: true,
    notifications: true,
    shortcuts: false,
    start_with_session: false,
    file_managers: false,
    lock_with: null,
    lock_after: 30,
  },
  wireless: { on: false, route: { kind: 'tailscale' }, port: 8473, folder: null },
  backups: { keep: null, every_days: null },
}
const state: ClipboardState = {
  access: { state: 'full' },
  private: null,
  entries: 1,
  pinned: 0,
  storage: 'memory',
  revision: 1,
}

beforeEach(() => {
  calls.list = []
  calls.clips = [clip]
  calls.failing = false
  calls.pictures = [0, 0]
  HTMLDialogElement.prototype.showModal = function () {
    this.open = true
  }
})
afterEach(cleanup)

test('nothing is kept before it is asked for', async () => {
  const save = vi.fn()
  const off = { ...settings, clipboard: { ...settings.clipboard, history: false } }
  render(
    <ClipboardPage phones={false} state={{ ...state, entries: 0 }} settings={off} onSave={save} />,
  )
  await userEvent.click(screen.getByRole('button', { name: 'Keep a history' }))
  expect(save).toHaveBeenCalledWith(settings)
})

test('an entry is copied by the service where that is possible', async () => {
  render(<ClipboardPage phones={false} state={state} settings={settings} onSave={vi.fn()} />)
  await userEvent.click(await screen.findByRole('button', { name: 'Copy: a note' }))
  expect(calls.list).toContainEqual({ method: 'copy_clip', params: { id: 7 } })
  expect(await screen.findByRole('status')).toBeTruthy()
})

test('without access the window copies text and takes pasted text', async () => {
  const user = userEvent.setup()
  const write = vi.spyOn(navigator.clipboard, 'writeText')
  const access = { state: 'unavailable', reason: 'neither WAYLAND_DISPLAY nor DISPLAY' } as const
  calls.clips = [clip, { ...clip, id: 8, kind: 'image', preview: '' }]
  render(
    <ClipboardPage
      phones={false}
      state={{ ...state, access }}
      settings={settings}
      onSave={vi.fn()}
    />,
  )
  expect(screen.getByText(/cannot watch the clipboard on this desktop/)).toBeTruthy()
  expect(screen.queryByText(/WAYLAND_DISPLAY/)).toBeNull()
  await user.click(await screen.findByRole('button', { name: 'Copy: a note' }))
  expect(write).toHaveBeenCalledWith('full')
  const field = screen.getByRole('textbox', { name: 'Paste text here to keep it' })
  fireEvent.paste(field, { clipboardData: { getData: () => 'pasted' } })
  expect(calls.list).toContainEqual({ method: 'add_clip', params: { text: 'pasted' } })
  // Nothing can be read here, so private mode means nothing, and only text can be copied.
  expect(screen.queryByRole('button', { name: 'Private mode' })).toBeNull()
  expect(screen.getAllByRole('button', { name: 'Copy' })).toHaveLength(1)
})

test('clearing needs a confirmation that names the number of entries', async () => {
  const counted = { ...state, entries: 5, pinned: 2 }
  render(<ClipboardPage phones={false} state={counted} settings={settings} onSave={vi.fn()} />)
  await userEvent.click(screen.getByRole('button', { name: 'Clear history…' }))
  expect(calls.list).not.toContainEqual({ method: 'clear_clips' })
  expect(screen.getByText('This removes 3 entries for good. Pinned entries stay.')).toBeTruthy()
  await userEvent.click(screen.getByRole('button', { name: 'Clear history' }))
  expect(calls.list).toContainEqual({ method: 'clear_clips' })
})

test('private mode is chosen from a menu that an arrow key alone does not open', async () => {
  const user = userEvent.setup()
  render(<ClipboardPage phones={false} state={state} settings={settings} onSave={vi.fn()} />)
  const button = screen.getByRole('button', { name: 'Private mode' })
  expect(button.getAttribute('aria-expanded')).toBe('false')
  button.focus()
  await user.keyboard('{ArrowDown}{ArrowDown}')
  expect(calls.list.some((request) => request.method === 'set_private')).toBe(false)
  expect(screen.queryByRole('menu')).toBeNull()
  await user.click(button)
  expect(button.getAttribute('aria-expanded')).toBe('true')
  expect(document.activeElement).toBe(screen.getByRole('menuitem', { name: 'For 15 minutes' }))
  await user.keyboard('{ArrowDown}')
  expect(document.activeElement).toBe(screen.getByRole('menuitem', { name: 'For 60 minutes' }))
  await user.keyboard('{Escape}')
  expect(screen.queryByRole('menu')).toBeNull()
  expect(document.activeElement).toBe(button)
  await user.click(button)
  await user.click(screen.getByRole('menuitem', { name: 'For 60 minutes' }))
  expect(calls.list).toContainEqual({ method: 'set_private', params: { on: true, minutes: 60 } })
})

test('the focus goes to the control that takes the place of the one that was used', async () => {
  const user = userEvent.setup()
  const { rerender } = render(
    <ClipboardPage phones={false} state={state} settings={settings} onSave={vi.fn()} />,
  )
  await user.click(screen.getByRole('button', { name: 'Private mode' }))
  await user.click(screen.getByRole('menuitem', { name: 'Until I end it' }))
  const private_ = { ...state, private: { until: null }, revision: 2 }
  rerender(<ClipboardPage phones={false} state={private_} settings={settings} onSave={vi.fn()} />)
  const end = screen.getByRole('button', { name: 'End private mode' })
  await waitFor(() => {
    expect(document.activeElement).toBe(end)
  })
  await user.click(end)
  expect(calls.list).toContainEqual({ method: 'set_private', params: { on: false, minutes: null } })
  rerender(
    <ClipboardPage
      phones={false}
      state={{ ...state, revision: 3 }}
      settings={settings}
      onSave={vi.fn()}
    />,
  )
  await waitFor(() => {
    expect(document.activeElement).toBe(screen.getByRole('button', { name: 'Private mode' }))
  })
})

test('after an entry is removed the focus goes to the next, the previous or the list', async () => {
  const user = userEvent.setup()
  const [a, b, c] = [7, 8, 9].map((id) => ({ ...clip, id, preview: `note ${String(id)}` }))
  calls.clips = [a, b, c]
  const page = (revision: number) => (
    <ClipboardPage
      phones={false}
      state={{ ...state, entries: 3, revision }}
      settings={settings}
      onSave={vi.fn()}
    />
  )
  const { rerender } = render(page(1))
  const removeFrom = async (name: string) => {
    const row = (await screen.findByRole('button', { name })).closest('li') as HTMLElement
    await user.click(row.querySelector('[aria-label=Remove]') as HTMLElement)
  }
  const focused = () => document.activeElement?.closest('li')?.getAttribute('data-clip')
  await removeFrom('Copy: note 8')
  calls.clips = [a, c]
  rerender(page(2))
  await waitFor(() => {
    expect(focused()).toBe('9')
  })
  await removeFrom('Copy: note 9')
  calls.clips = [a]
  rerender(page(3))
  await waitFor(() => {
    expect(focused()).toBe('7')
  })
  await removeFrom('Copy: note 7')
  calls.clips = []
  rerender(page(4))
  const empty = await screen.findByText('Nothing copied yet')
  await waitFor(() => {
    expect(document.activeElement).toBe(empty.parentElement)
  })
})

test('typing in the search field asks once it has stopped', async () => {
  render(<ClipboardPage phones={false} state={state} settings={settings} onSave={vi.fn()} />)
  await userEvent.type(screen.getByRole('searchbox'), 'grü')
  const searches = () => calls.list.flatMap((r) => (r.method === 'clips' ? [r.params.search] : []))
  expect(searches()).toEqual([''])
  await waitFor(() => {
    expect(searches()).toEqual(['', 'grü'])
  })
})

test('pictures are loaded four at a time', async () => {
  calls.clips = Array.from({ length: 12 }, (_, i) => ({ ...clip, id: i + 1, kind: 'image' }))
  const { container } = render(
    <ClipboardPage
      phones={false}
      state={{ ...state, entries: 12 }}
      settings={settings}
      onSave={vi.fn()}
    />,
  )
  await waitFor(() => {
    expect(container.querySelectorAll('img')).toHaveLength(12)
  })
  expect(calls.pictures[1]).toBe(4)
})

test('pinned entries have a heading, times a full time as title, and errors go away', async () => {
  calls.clips = [
    { ...clip, id: 1, pinned: true },
    { ...clip, id: 2, preview: 'today', at: Date.now() },
  ]
  const counted = { ...state, entries: 2, pinned: 1 }
  const page = (revision: number) => (
    <ClipboardPage
      phones={false}
      state={{ ...counted, revision }}
      settings={settings}
      onSave={vi.fn()}
    />
  )
  const { rerender, container } = render(page(1))
  expect(await screen.findByRole('heading', { name: 'Pinned' })).toBeTruthy()
  expect(screen.getByRole('heading', { name: 'Recent' })).toBeTruthy()
  const times = [...container.querySelectorAll('.entry > .quiet')]
  expect(times[0]?.getAttribute('title')).toMatch(/2025/)
  expect(times[0]?.textContent).toMatch(/2025/)
  expect(times[1]?.textContent).not.toMatch(/20\d\d/)
  calls.failing = true
  rerender(page(2))
  expect(await screen.findByRole('alert')).toBeTruthy()
  calls.failing = false
  rerender(page(3))
  await waitFor(() => {
    expect(screen.queryByRole('alert')).toBeNull()
  })
})

test('a history that cannot be saved says so', async () => {
  const failed = { ...state, storage: 'failed' } as const
  render(<ClipboardPage phones={false} state={failed} settings={settings} onSave={vi.fn()} />)
  expect(await screen.findByText(/saved history could not be opened/)).toBeTruthy()
})

test('an entry is offered to a phone only if one may fetch it', async () => {
  const { rerender } = render(
    <ClipboardPage phones={false} state={state} settings={settings} onSave={vi.fn()} />,
  )
  await screen.findAllByRole('button', { name: 'Remove' })
  expect(screen.queryByRole('button', { name: 'Let a phone fetch it' })).toBeNull()
  rerender(<ClipboardPage phones state={state} settings={settings} onSave={vi.fn()} />)
  const [first] = screen.getAllByRole('button', { name: 'Let a phone fetch it' })
  await userEvent.click(first as HTMLElement)
  expect(calls.list.filter((request) => request.method === 'share_clip')).toHaveLength(1)
  expect(
    await screen.findByText('A phone can fetch this entry once in the next 10 minutes.'),
  ).toBeTruthy()
})
