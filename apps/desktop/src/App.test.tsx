import { cleanup, render, screen, waitFor } from '@testing-library/react'
import userEvent from '@testing-library/user-event'
import { afterEach, beforeEach, expect, test, vi } from 'vitest'
import { App } from './App'
import type { ConnectedDevice } from './bindings/ConnectedDevice'
import type { Facts } from './bindings/Facts'
import type { Snapshot } from './bindings/Snapshot'
import type { Service } from './service'

interface Bridge {
  first: unknown
  calls: unknown[]
  answers?: Record<string, () => Promise<unknown>>
  emit?: (event: { payload: unknown }) => void
}

const bridge = vi.hoisted((): Bridge => ({ first: null, calls: [] }))

vi.mock('@tauri-apps/api/core', () => ({
  invoke: (command: string, args?: { request: { method: string } }) => {
    if (command === 'current') return Promise.resolve(bridge.first)
    bridge.calls.push(args?.request)
    const answer = bridge.answers?.[args?.request.method ?? '']
    if (answer) return answer()
    if (args?.request.method === 'settings') {
      return Promise.resolve({ kind: 'settings', data: { theme: 'light', accent_hue: 335 } })
    }
    return Promise.resolve({ kind: 'done' })
  },
}))
vi.mock('@tauri-apps/api/event', () => ({
  listen: (_: string, handler: (event: { payload: unknown }) => void) => {
    bridge.emit = handler
    return Promise.resolve(() => undefined)
  },
}))

beforeEach(() => {
  bridge.calls = []
  bridge.answers = {}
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

function connected(...devices: ConnectedDevice[]): Service {
  const snapshot: Snapshot = {
    revision: 1,
    simulated: false,
    bus: { state: 'online' },
    connected: devices,
    remembered: [],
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
