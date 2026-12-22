import { cleanup, render, screen, within } from '@testing-library/react'
import userEvent from '@testing-library/user-event'
import { afterEach, beforeEach, expect, test, vi } from 'vitest'
import type { Request } from '../bindings/Request'
import type { Rule } from '../bindings/Rule'
import type { RulesState } from '../bindings/RulesState'
import type { Snapshot } from '../bindings/Snapshot'
import { Rules } from './Rules'

const calls = vi.hoisted((): { list: Request[] } => ({ list: [] }))
vi.mock('@tauri-apps/api/core', () => ({
  invoke: async (_: string, args: { request: Request }) => {
    calls.list.push(args.request)
    return Promise.resolve(
      args.request.method === 'preview_rule'
        ? { kind: 'rule_preview', data: ['Imports 3 new files.'] }
        : { kind: 'done' },
    )
  },
}))

function show(rules: RulesState = { rules: [], runs: [] }, connected: string[] = []) {
  const snapshot = {
    connected: connected.map((udid) => ({ udid, facts: { name: `Phone ${udid}` } })),
    remembered: [{ udid: 'd', name: 'Mara’s iPhone' }],
    imports: { archives: [{ id: 'a', path: '/photos' }] },
    upkeep: {
      replicas: [
        { id: 'q', archive: 'other', path: '/other' },
        { id: 'r', archive: 'a', path: '/copy' },
      ],
    },
    rules,
  } as unknown as Snapshot
  render(<Rules snapshot={snapshot} />)
}
const saved = () =>
  calls.list.flatMap((r) => (r.method === 'save_rule' ? [r.params.rule] : [])).at(-1)

beforeEach(() => {
  calls.list = []
  HTMLDialogElement.prototype.showModal = function () {
    this.open = true
  }
  HTMLDialogElement.prototype.close = function () {
    this.open = false
    this.dispatchEvent(new Event('close'))
  }
})
afterEach(cleanup)

test('a new rule is the whole routine, and can be changed by keyboard alone', async () => {
  show()
  await userEvent.click(screen.getByRole('button', { name: 'New rule…' }))
  await userEvent.click(screen.getByRole('button', { name: 'What it would do now' }))
  expect(await screen.findByText('Imports 3 new files.')).toBeTruthy()
  await userEvent.click(screen.getByRole('button', { name: /^Move step 5 up/ }))
  expect(screen.queryByText('Imports 3 new files.')).toBeNull()
  await userEvent.click(screen.getByRole('checkbox', { name: 'The device is charging' }))
  await userEvent.click(screen.getByRole('button', { name: 'Save' }))
  expect(saved()?.actions).toEqual([
    { kind: 'import', archive: 'a' },
    { kind: 'check', folder: 'a' },
    { kind: 'replicate', replica: 'r' },
    { kind: 'notify' },
    { kind: 'check', folder: 'r' },
  ])
  expect(saved()?.conditions).toEqual([{ kind: 'charging' }])
  expect(screen.queryByRole('dialog')).toBeNull()
})

test('a rule without a device offers nothing that needs one', async () => {
  show()
  await userEvent.click(screen.getByRole('button', { name: 'New rule…' }))
  await userEvent.click(screen.getByRole('checkbox', { name: 'The device is charging' }))
  await userEvent.selectOptions(screen.getByLabelText('When'), 'daily')
  expect(screen.queryByRole('checkbox', { name: 'The device is charging' })).toBeNull()
  const steps = within(screen.getByLabelText('Add a step…')).getAllByRole('option')
  expect(steps.map((o) => o.textContent)).not.toContain('Back up the device')
  await userEvent.click(screen.getByRole('button', { name: 'Save' }))
  expect(saved()?.conditions).toEqual([])
  expect(saved()?.trigger).toEqual({ when: 'daily', minute: 1200 })
})

test('a rule says how it ended and can be switched off', async () => {
  const rule: Rule = {
    id: 'x',
    name: 'Evening',
    on: true,
    trigger: { when: 'connected', device: 'd' },
    conditions: [],
    actions: [{ kind: 'notify' }],
  }
  const run = {
    id: 1,
    rule: 'x',
    name: 'Evening',
    device: null,
    began: 1,
    ended: 2,
    state: 'needs_person' as const,
    steps: ['4 files imported and verified.'],
    problem: 'Compare this second copy.',
    tell: true,
  }
  show({ rules: [rule], runs: [run] })
  expect(screen.getAllByText(/Waits for you.*Compare this second copy/).length).toBe(2)
  expect(screen.getByText(/A device is connected, Mara’s iPhone/)).toBeTruthy()
  await userEvent.click(screen.getByRole('checkbox', { name: 'Evening' }))
  expect(saved()).toEqual({ ...rule, on: false })
  await userEvent.click(screen.getByRole('button', { name: 'Run Evening now' }))
  expect(calls.list.at(-1)).toEqual({ method: 'run_rule', params: { id: 'x', device: null } })
})

test('with several devices a rule runs for the one that is chosen', async () => {
  const rule: Rule = {
    id: 'x',
    name: 'Evening',
    on: true,
    trigger: { when: 'connected', device: null },
    conditions: [],
    actions: [{ kind: 'notify' }],
  }
  show({ rules: [rule], runs: [] }, ['1', '2'])
  await userEvent.selectOptions(screen.getByLabelText('For'), 'Phone 2')
  await userEvent.click(screen.getByRole('button', { name: 'Run Evening now' }))
  expect(calls.list.at(-1)).toEqual({ method: 'run_rule', params: { id: 'x', device: '2' } })
})
