import { cleanup, render, screen } from '@testing-library/react'
import userEvent from '@testing-library/user-event'
import { afterEach, beforeEach, expect, test, vi } from 'vitest'
import type { Integrations as State } from '../bindings/Integrations'
import type { Request } from '../bindings/Request'
import { Integrations } from './Integrations'

const bridge = vi.hoisted((): { calls: Request[]; state: unknown } => ({ calls: [], state: null }))
vi.mock('@tauri-apps/api/core', () => ({
  invoke: (command: string, args: { request: Request }) => {
    if (command === 'choose_folder') return Promise.resolve('/from')
    bridge.calls.push(args.request)
    const { method } = args.request
    if (method === 'integrations') {
      return Promise.resolve({ kind: 'integrations', data: bridge.state })
    }
    if (method === 'add_token') return Promise.resolve({ kind: 'secret', data: 'orchard_abc' })
    return Promise.resolve({ kind: 'done' })
  },
}))
const state: State = {
  api: { on: false, port: 8474 },
  api_problem: null,
  tokens: [],
  hooks: [{ id: 'h', url: 'https://example.org/', events: ['import_finished'] }],
  addons: [
    {
      id: 'log',
      manifest: {
        api: 1,
        id: 'log',
        name: 'Log',
        version: '1',
        description: 'Writes.',
        run: 'log.py',
        events: ['import_finished'],
        permissions: ['network'],
      },
      digest: 'd1',
      allowed: false,
      problem: null,
    },
  ],
  deliveries: [],
}

beforeEach(() => {
  bridge.calls = []
  bridge.state = state
  HTMLDialogElement.prototype.showModal = function () {
    this.open = true
  }
})
afterEach(cleanup)
const sent = (method: string) => bridge.calls.filter((c) => c.method === method)
async function open() {
  render(<Integrations />)
  await userEvent.click(screen.getByText('Other programs'))
  await screen.findByText('Add-ons')
}

test('a token is shown once and may only read unless somebody wants more', async () => {
  await open()
  await userEvent.type(screen.getByLabelText('Name of the program'), 'script')
  await userEvent.click(screen.getByRole('button', { name: 'Make a token' }))
  expect(sent('add_token')).toEqual([
    { method: 'add_token', params: { name: 'script', can_act: false } },
  ])
  expect(screen.getByText('orchard_abc')).toBeTruthy()
  await userEvent.click(screen.getByRole('checkbox', { name: 'Answer programs on this computer' }))
  expect(screen.queryByText('orchard_abc')).toBeNull()
  expect(sent('set_api')).toHaveLength(1)
})

test('an add-on is only allowed after its permissions were shown', async () => {
  await open()
  await userEvent.click(screen.getByRole('button', { name: 'Allow Log…' }))
  expect(sent('allow_addon')).toHaveLength(0)
  expect(screen.getByText('It may use the network.')).toBeTruthy()
  await userEvent.click(screen.getByRole('button', { name: 'Allow' }))
  expect(sent('allow_addon')).toEqual([
    { method: 'allow_addon', params: { id: 'log', digest: 'd1' } },
  ])
})
