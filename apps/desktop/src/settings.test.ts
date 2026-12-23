import { expect, test } from 'vitest'
import type { Settings } from './bindings/Settings'
import { rebased } from './settings'

const seen: Settings = {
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
  wireless: { on: false, route: { kind: 'tailscale' }, port: 8473, folder: null },
  backups: { keep: null, every_days: null },
}

test('a change here leaves what was changed elsewhere meanwhile', () => {
  const route = { kind: 'own', host: 'a.example', certificate: '/c', key: '/k' } as const
  const stored: Settings = { ...seen, wireless: { ...seen.wireless, on: true, route } }
  expect(rebased(stored, seen, { ...seen, theme: 'dark' })).toEqual({ ...stored, theme: 'dark' })
  const wanted: Settings = { ...seen, wireless: { ...seen.wireless, folder: '/new' } }
  expect(rebased(stored, seen, wanted).wireless).toEqual({ ...stored.wireless, folder: '/new' })
})
