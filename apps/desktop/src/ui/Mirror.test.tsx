import { cleanup, render, screen } from '@testing-library/react'
import userEvent from '@testing-library/user-event'
import { afterEach, beforeEach, expect, test, vi } from 'vitest'
import type { MirrorState } from '../bindings/MirrorState'
import type { Request } from '../bindings/Request'
import { Mirror } from './Mirror'

const calls = vi.hoisted((): { list: Request[] } => ({ list: [] }))
vi.mock('@tauri-apps/api/core', () => ({
  invoke: (_: string, args: { request: Request }) => {
    calls.list.push(args.request)
    if (args.request.method === 'mirror_outputs') {
      return Promise.resolve({ kind: 'mirror_outputs', data: [{ id: 'hdmi', name: 'Television' }] })
    }
    return Promise.resolve({ kind: 'done' })
  },
}))

const off: MirrorState = {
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
}

beforeEach(() => {
  calls.list = []
})
afterEach(cleanup)

test('it starts by hand, and shows the code that the phone needs', async () => {
  const { rerender } = render(<Mirror state={off} />)
  await userEvent.click(screen.getByRole('button', { name: 'Make visible' }))
  expect(calls.list).toEqual([{ method: 'switch_mirror', params: { on: true } }])
  rerender(<Mirror state={{ ...off, stage: { stage: 'code', pin: '0427' } }} />)
  expect(screen.getByText('0427')).toBeTruthy()
  await userEvent.click(screen.getByRole('button', { name: 'Stop' }))
  expect(calls.list.at(-1)).toEqual({ method: 'switch_mirror', params: { on: false } })
})

test('a receiver without a code stays off, and that is explained', () => {
  const stage = { stage: 'problem', reason: 'old_receiver', detail: null } as const
  render(<Mirror state={{ ...off, stage }} />)
  expect(screen.getByText(/so it stays off/)).toBeTruthy()
  expect(screen.getByRole('button', { name: 'Make visible' })).toBeTruthy()
})

test('its sound goes where the person wants it', async () => {
  render(<Mirror state={{ ...off, stage: { stage: 'showing', phone: 'iPad' } }} />)
  await userEvent.click(screen.getByLabelText('Mute'))
  await userEvent.click(screen.getByRole('button', { name: /Choose where/ }))
  await userEvent.selectOptions(await screen.findByLabelText('Sound goes to'), 'Television')
  expect(calls.list).toEqual([
    { method: 'mirror_sound', params: { sound: { ...off.sound, muted: true } } },
    { method: 'mirror_outputs' },
    { method: 'mirror_sound', params: { sound: { ...off.sound, output: 'hdmi' } } },
  ])
})
