import { cleanup, render, screen } from '@testing-library/react'
import userEvent from '@testing-library/user-event'
import { afterEach, beforeEach, expect, test, vi } from 'vitest'
import type { ClipboardState } from '../bindings/ClipboardState'
import type { Settings } from '../bindings/Settings'
import type { Lock } from './AppLock'
import { SettingsPage } from './SettingsPage'

vi.mock('@tauri-apps/api/core', () => ({ invoke: () => Promise.resolve({ kind: 'done' }) }))

const lock: Lock = {
  state: 'open',
  minutes: null,
  failure: undefined,
  lock: vi.fn(),
  open: vi.fn(),
  reload: vi.fn(),
}
const settings: Settings = {
  theme: 'light',
  accent_hue: 335,
  imports: { max_speed: 0 },
  clipboard: { history: true, persist: true, days: 7, items: 200 },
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
const desktop = { no_tray: false, no_shortcuts: false, no_notifications: false }
const state: ClipboardState = {
  access: { state: 'full' },
  private: null,
  entries: 3,
  pinned: 1,
  storage: 'disk',
  revision: 1,
}

beforeEach(() => {
  HTMLDialogElement.prototype.showModal = function () {
    this.open = true
  }
})
afterEach(cleanup)

test('turning the history off says what is removed, and only then does it', async () => {
  const save = vi.fn()
  render(
    <SettingsPage
      settings={settings}
      error={undefined}
      desktop={desktop}
      clipboard={state}
      lock={lock}
      devices={[]}
      onSave={save}
    />,
  )
  await userEvent.click(screen.getByRole('checkbox', { name: 'Keep what I copy' }))
  expect(save).not.toHaveBeenCalled()
  expect(screen.getByText(/removes all 3 entries for good, pinned ones too/)).toBeTruthy()
  await userEvent.click(screen.getByRole('button', { name: 'Stop and remove' }))
  expect(save).toHaveBeenCalledWith({
    ...settings,
    clipboard: { ...settings.clipboard, history: false },
  })
})

test('with nothing to lose the history is turned off at once', async () => {
  const save = vi.fn()
  const empty = { ...state, entries: 0, pinned: 0 }
  render(
    <SettingsPage
      settings={settings}
      error={undefined}
      desktop={desktop}
      clipboard={empty}
      lock={lock}
      devices={[]}
      onSave={save}
    />,
  )
  await userEvent.click(screen.getByRole('checkbox', { name: 'Keep what I copy' }))
  expect(save).toHaveBeenCalledOnce()
})

test('a saved history that cannot be opened is reported', () => {
  const failed = { ...state, storage: 'failed' } as const
  render(
    <SettingsPage
      settings={settings}
      error={undefined}
      desktop={desktop}
      clipboard={failed}
      lock={lock}
      devices={[]}
      onSave={vi.fn()}
    />,
  )
  expect(screen.getByRole('alert').textContent).toMatch(/could not be opened/)
  expect(screen.getByText(/deletes the file, but its contents may stay on the disk/)).toBeTruthy()
})
