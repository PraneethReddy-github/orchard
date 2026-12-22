import { cleanup, render, screen } from '@testing-library/react'
import userEvent from '@testing-library/user-event'
import { afterEach, beforeEach, expect, test, vi } from 'vitest'
import type { Snapshot } from '../bindings/Snapshot'
import { Activity } from './Activity'

vi.mock('@tauri-apps/api/core', () => ({
  invoke: async (_: string, args: { request: { method: string } }) =>
    Promise.resolve(
      args.request.method === 'start_import'
        ? { kind: 'import', data: { state: 'nothing_new' } }
        : { kind: 'done' },
    ),
}))

const snapshot = {
  connected: [{ udid: 'd', trust: 'trusted', facts: { name: 'Mara’s iPhone' } }],
  remembered: [{ udid: 'd', name: 'Mara’s iPhone' }],
  imports: {
    archives: [{ id: 'a', path: '/photos' }],
    jobs: [
      { id: 2, device: 'd', state: 'running', finished: null, imported: 1, failed: 0 },
      { id: 1, device: 'd', state: 'done', finished: 1000, imported: 4, failed: 0 },
    ],
  },
  upkeep: {
    replicas: [],
    folders: {
      a: {
        checked: { at: 3000, files: 4, contents: true, problems: 0, lost_records: 2 },
        synced: null,
      },
    },
  },
  backups: {
    made: [{ id: 'b', udid: 'd', device: 'Mara’s iPhone', finished: 500 }],
    ended: {
      d: {
        work: 'make',
        at: 2000,
        device: 'Mara’s iPhone',
        problem: 'The cable came loose.',
        folder: null,
      },
    },
  },
  rules: {
    rules: [],
    runs: [{ id: 9, name: 'Evening', state: 'stopped', ended: 50, steps: [], problem: null }],
  },
  wireless: {
    phones: [{ id: 'p', name: 'Noor’s iPhone' }],
    exchanges: [
      {
        id: 'e',
        phone: 'p',
        incoming: true,
        state: 'done',
        added: 100,
        files: 1,
        names: ['a.jpg'],
      },
    ],
  },
} as unknown as Snapshot

beforeEach(() => {
  localStorage.clear()
  HTMLDialogElement.prototype.showModal = function () {
    this.open = true
  }
})
afterEach(cleanup)

test('results are newest first, problems stand out, and looking at them counts', async () => {
  render(<Activity snapshot={snapshot} onOpen={vi.fn()} />)
  await userEvent.click(screen.getByRole('button', { name: 'Activity, 2 new problems' }))
  const lines = screen.getAllByRole('listitem').map((line) => line.textContent)
  expect(lines).toHaveLength(6)
  expect(lines[0]).toContain('2 files are missing or damaged')
  expect(lines[1]).toContain('Mara’s iPhone was not backed up')
  expect(lines[2]).toContain('4 files imported from Mara’s iPhone')
  expect(lines[3]).toContain('Mara’s iPhone was backed up')
  expect(lines[4]).toContain('1 file received from Noor’s iPhone')
  expect(screen.getAllByRole('img', { name: 'Problem:' })).toHaveLength(2)
  cleanup()
  render(<Activity snapshot={snapshot} onOpen={vi.fn()} />)
  expect(screen.getByRole('button', { name: 'Activity' })).toBeTruthy()
})

test('what somebody does not want to see stays away', async () => {
  render(<Activity snapshot={snapshot} onOpen={vi.fn()} />)
  await userEvent.click(screen.getByRole('button', { name: /^Activity/ }))
  await userEvent.click(screen.getByLabelText('Checks and second copies'))
  expect(screen.getAllByRole('listitem')).toHaveLength(5)
  cleanup()
  render(<Activity snapshot={snapshot} onOpen={vi.fn()} />)
  await userEvent.click(screen.getByRole('button', { name: 'Activity' }))
  expect(screen.getAllByRole('listitem')).toHaveLength(5)
})

test('a problem that was hidden still counts once it can be seen', async () => {
  localStorage.setItem('activity', JSON.stringify({ hidden: ['backup'] }))
  render(<Activity snapshot={snapshot} onOpen={vi.fn()} />)
  await userEvent.click(screen.getByRole('button', { name: 'Activity, 1 new problem' }))
  await userEvent.click(screen.getByLabelText('Backups'))
  expect(screen.getByRole('button', { name: 'Activity, 1 new problem' })).toBeTruthy()
})

test('a quick action says what came of it', async () => {
  render(<Activity snapshot={snapshot} onOpen={vi.fn()} />)
  await userEvent.click(screen.getByRole('button', { name: /^Activity/ }))
  await userEvent.click(screen.getByRole('button', { name: /^Import what is new/ }))
  expect(await screen.findByText('There is nothing new to import.')).toBeTruthy()
  await userEvent.click(screen.getByRole('button', { name: 'Check every file in photos' }))
  expect(await screen.findByText(/The check has started/)).toBeTruthy()
})
