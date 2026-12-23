import { cleanup, render, screen, waitFor, within } from '@testing-library/react'
import userEvent from '@testing-library/user-event'
import { afterEach, beforeEach, expect, test, vi } from 'vitest'
import type { Backup } from '../bindings/Backup'
import type { BackupsState } from '../bindings/BackupsState'
import type { Request } from '../bindings/Request'
import type { Settings } from '../bindings/Settings'
import type { Snapshot } from '../bindings/Snapshot'
import { Backups } from './Backups'

const calls = vi.hoisted((): { list: Request[]; answer: (request: Request) => unknown } => ({
  list: [],
  answer: () => undefined,
}))
vi.mock('@tauri-apps/api/core', () => ({
  invoke: async (name: string, args?: { request: Request }) => {
    if (name === 'choose_folder') return Promise.resolve('/media/disk')
    const request = args?.request
    if (!request) throw new Error(name)
    calls.list.push(request)
    const answer = calls.answer(request)
    if (answer instanceof Error) return Promise.reject(answer.cause as Error)
    return Promise.resolve(answer ?? { kind: 'done' })
  },
}))

const udid = '00008110-000A1111'
const settings = { backups: { keep: null, every_days: null } } as unknown as Settings
const save = vi.fn()

function backup(id: string, started: number, damaged?: number): Backup {
  return {
    id,
    udid,
    device: 'Old name',
    os_version: '26.1',
    started,
    finished: started,
    encrypted: false,
    files: 5,
    bytes: 4e9,
    new_bytes: 1e6,
    absent: 0,
    checked: damaged === undefined ? null : { at: started, damaged },
    computer: null,
  }
}

function page(state: Partial<BackupsState>, connected = true) {
  const snapshot = {
    connected: connected
      ? [
          {
            udid,
            masked_id: '••••1111',
            trust: 'trusted',
            facts: { name: 'Mara’s iPhone', product_type: 'iPhone17,1' },
          },
        ]
      : [],
    backups: {
      folder: { path: '/media/disk/Backups', free: 5e11, problem: null },
      made: [],
      task: null,
      ended: {},
      ...state,
    },
  } as unknown as Snapshot
  return <Backups snapshot={snapshot} settings={settings} saveError={undefined} onSave={save} />
}
const show = (state: Partial<BackupsState>, connected = true) => render(page(state, connected))

const sent = (method: string) => calls.list.filter((r) => r.method === method)

beforeEach(() => {
  calls.list = []
  calls.answer = (request) =>
    request.method === 'backup_encryption' ? { kind: 'backup_encryption', data: false } : undefined
  save.mockClear()
  HTMLDialogElement.prototype.showModal = function () {
    this.open = true
  }
  HTMLDialogElement.prototype.close = function () {
    this.open = false
    this.dispatchEvent(new Event('close'))
  }
})
afterEach(cleanup)

test('asks for a folder before anything else', async () => {
  show({ folder: null })
  expect(screen.queryByRole('button', { name: 'Back up now' })).toBeNull()
  await userEvent.click(screen.getByRole('button', { name: 'Choose a folder for backups…' }))
  expect(sent('choose_backup_folder')).toEqual([
    { method: 'choose_backup_folder', params: { path: '/media/disk' } },
  ])
})

test('goes on with a small drive only after a question', async () => {
  const cause = { code: 'needs_confirmation', message: 'Up to 90 GB can be needed.' }
  calls.answer = (request) =>
    request.method === 'start_backup' && !request.params.confirmed
      ? new Error('refused', { cause })
      : undefined
  show({})
  await userEvent.click(screen.getByRole('button', { name: 'Back up now' }))
  const dialog = await screen.findByRole('dialog', { name: 'The drive may be too small' })
  expect(within(dialog).getByText(cause.message)).toBeTruthy()
  await userEvent.click(within(dialog).getByRole('button', { name: 'Back up anyway' }))
  expect(sent('start_backup').at(-1)).toEqual({
    method: 'start_backup',
    params: { udid, confirmed: true },
  })
})

test('offers to delete every backup but the newest that is not damaged', async () => {
  const made = [backup('c', 3e12, 2), backup('b', 2e12), backup('a', 1e12)]
  show({ made }, false)
  expect(screen.getByText('Not connected.')).toBeTruthy()
  expect(screen.getByText(/2 files are missing or damaged/)).toBeTruthy()
  const items = screen.getAllByRole('listitem')
  const can = items.map((item) => within(item).queryByRole('button', { name: /^Delete/ }) !== null)
  expect(can).toEqual([true, false, true])
  const last = within(items[2] as HTMLElement)
  await userEvent.click(last.getByRole('button', { name: /^Delete/ }))
  expect(sent('remove_backup')).toEqual([])
  const dialog = await screen.findByRole('dialog', { name: /^Delete the backup of/ })
  await userEvent.click(within(dialog).getByRole('button', { name: 'Delete' }))
  expect(sent('remove_backup')).toEqual([{ method: 'remove_backup', params: { udid, id: 'a' } }])
})

test('compares a backup with the one before it', async () => {
  const data = {
    added: 3,
    added_bytes: 3e6,
    changed: 1,
    changed_bytes: 1e6,
    removed: 2,
    removed_bytes: 1,
    same: 9,
  }
  calls.answer = (request) =>
    request.method === 'compare_backups' ? { kind: 'backup_difference', data } : undefined
  show({ made: [backup('b', 2e12), backup('a', 1e12)] })
  await userEvent.click(screen.getByRole('button', { name: /^Compare/ }))
  expect(await screen.findByText(/3 files new \(3 MB\), 1 changed \(1 MB\), 2 gone/)).toBeTruthy()
  expect(sent('compare_backups')).toEqual([
    { method: 'compare_backups', params: { udid, old: 'a', new: 'b' } },
  ])
})

test('sets a password only when it was typed twice, and forgets it', async () => {
  show({})
  await userEvent.click(await screen.findByRole('button', { name: 'Set a password…' }))
  const dialog = await screen.findByRole('dialog', { name: /^Encrypt all backups/ })
  const button = within(dialog).getByRole('button', { name: 'Encrypt' })
  await userEvent.type(within(dialog).getByLabelText('Password'), 'secret')
  await userEvent.type(within(dialog).getByLabelText('Password again'), 'secre')
  expect(button).toHaveProperty('disabled', true)
  expect(within(dialog).getByRole('alert').textContent).toMatch(/not the same/)
  await userEvent.type(within(dialog).getByLabelText('Password again'), 't')
  await userEvent.click(button)
  expect(sent('protect_backups')).toEqual([
    { method: 'protect_backups', params: { udid, password: 'secret', on: true } },
  ])
  await waitFor(() => {
    expect(within(dialog).getByLabelText('Password')).toHaveProperty('value', '')
  })
})

test('asks the device again after a task that was too quick to be seen', async () => {
  const { rerender } = show({})
  await screen.findByRole('button', { name: 'Set a password…' })
  calls.answer = () => ({ kind: 'backup_encryption', data: true })
  const end = { work: 'protect', at: 5, device: 'x', problem: null, folder: null } as const
  rerender(page({ ended: { [udid]: end } }))
  expect(await screen.findByText('New backups of this device are encrypted.')).toBeTruthy()
})

test('shows a running backup with a way to stop it, and why the last one failed', async () => {
  const task = {
    udid,
    work: 'make',
    backup: null,
    step: 'receiving',
    bytes: 2e9,
    percent: 40,
  } as const
  const { unmount } = show({ task })
  expect(screen.getByRole('progressbar')).toHaveProperty('value', 40)
  expect(screen.queryByRole('button', { name: 'Back up now' })).toBeNull()
  await userEvent.click(screen.getByRole('button', { name: 'Stop' }))
  expect(sent('stop_backup')).toHaveLength(1)
  unmount()
  const end = {
    work: 'make',
    at: 1,
    device: 'x',
    problem: 'The device is no longer connected.',
    folder: null,
  }
  show({ ended: { [udid]: end } } as Partial<BackupsState>)
  expect(screen.getByRole('alert').textContent).toBe('The device is no longer connected.')
})

test('saves the rules without touching other settings', async () => {
  show({})
  await userEvent.selectOptions(screen.getByLabelText('Keep of each device'), '3')
  expect(save).toHaveBeenCalledWith({ backups: { keep: 3, every_days: null } })
  await userEvent.selectOptions(screen.getByLabelText('Back up by itself'), 'Every week')
  expect(save).toHaveBeenLastCalledWith({ backups: { keep: null, every_days: 7 } })
})

test('a restore begins only after its plan was shown and the name was typed', async () => {
  const [made] = [backup('b', 2_000)]
  const plan = {
    token: 'once',
    device: 'Mara’s iPhone',
    model: 'iPhone17,1',
    masked_id: '••••1111',
    backup: made,
    problems: [],
    warnings: ['The backup is not encrypted.'],
  }
  let problems: string[] = ['The battery is at 5 %.']
  calls.answer = (request) => {
    if (request.method !== 'plan_restore') return undefined
    const token = problems.length > 0 ? null : plan.token
    return { kind: 'restore_plan', data: { ...plan, token, problems } }
  }
  show({ made: [made] })
  const open = async () => {
    await userEvent.click(screen.getByRole('button', { name: /^Restore the backup of/ }))
    await userEvent.click(screen.getByRole('button', { name: 'Look what happens' }))
  }
  await open()
  expect(await screen.findByText('The battery is at 5 %.')).toBeTruthy()
  expect(screen.queryByRole('button', { name: 'Replace and restore' })).toBeNull()
  await userEvent.click(screen.getByRole('button', { name: 'Cancel' }))

  problems = []
  await open()
  const go = await screen.findByRole<HTMLButtonElement>('button', { name: 'Replace and restore' })
  expect(screen.getByText('The backup is not encrypted.')).toBeTruthy()
  expect(screen.getByText(/iPhone17,1, ••••1111/)).toBeTruthy()
  await userEvent.type(screen.getByLabelText(/^Type/), 'Mara')
  expect(go.disabled).toBe(true)
  await userEvent.type(screen.getByLabelText(/^Type/), '’s iPhone')
  await userEvent.click(go)
  expect(sent('restore_backup')).toEqual([
    { method: 'restore_backup', params: { token: 'once', name: 'Mara’s iPhone' } },
  ])
})

test('the end of a restore is told also while the device is away', () => {
  const end = { work: 'restore', at: 1, device: 'New phone', folder: null } as const
  const { rerender } = show({ ended: { [udid]: { ...end, problem: null } } }, false)
  expect(screen.getByRole('status').textContent).toMatch('The backup was sent.')
  rerender(page({ ended: { [udid]: { ...end, problem: 'It did not finish.' } } }, false))
  expect(screen.getByText('It did not finish.')).toBeTruthy()
  expect(screen.queryByRole('status')).toBeNull()
})
