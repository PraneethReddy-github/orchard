import { cleanup, render, screen } from '@testing-library/react'
import userEvent from '@testing-library/user-event'
import { afterEach, beforeEach, expect, test, vi } from 'vitest'
import type { Request } from '../bindings/Request'
import { DeviceTools } from './DeviceTools'

const bridge = vi.hoisted((): { calls: Request[] } => ({ calls: [] }))
const answers: Record<string, unknown> = {
  read_log: { kind: 'log', data: { id: 7, total: 2000, is_cut: false, lines: ['one', 'two'] } },
  crash_reports: {
    kind: 'crash_reports',
    data: [
      { path: 'new.ips', bytes: 10, at: 2 },
      { path: 'old.ips', bytes: 10, at: 1 },
    ],
  },
  save_inspected: {
    kind: 'saved',
    data: { path: '/out/file', left_out: [{ path: 'x.bin', reason: 'it is no text' }] },
  },
}
vi.mock('@tauri-apps/api/core', () => ({
  invoke: async (command: string, args: { request: Request }) => {
    if (command === 'choose_folder') return Promise.resolve('/out')
    bridge.calls.push(args.request)
    return Promise.resolve(answers[args.request.method] ?? { kind: 'done' })
  },
}))

beforeEach(() => {
  bridge.calls = []
  HTMLDialogElement.prototype.showModal = function () {
    this.open = true
  }
})
afterEach(cleanup)
const sent = (method: string) => bridge.calls.filter((c) => c.method === method)

test('a log is only read after somebody agreed, and goes when it is left', async () => {
  const page = render(<DeviceTools udid="d" />)
  await userEvent.click(screen.getByText('Tools for problems'))
  await userEvent.click(screen.getByRole('button', { name: 'Read the log…' }))
  expect(sent('read_log')).toHaveLength(0)
  await userEvent.click(screen.getByRole('button', { name: 'Read it' }))
  expect(await screen.findByText(/^one/)).toBeTruthy()
  expect(screen.getByText(/The last 2 are shown/)).toBeTruthy()
  await userEvent.click(screen.getByRole('button', { name: 'Save this log…' }))
  expect(await screen.findByText('Saved: /out/file')).toBeTruthy()
  expect(screen.getByText('Left out: x.bin, because it is no text.')).toBeTruthy()
  expect(sent('save_inspected')[0]).toMatchObject({ params: { plain: false } })
  page.unmount()
  expect(sent('forget_log')).toEqual([{ method: 'forget_log', params: { id: 7 } }])
})

test('only chosen reports are saved, as they are if somebody wants that', async () => {
  render(<DeviceTools udid="d" />)
  await userEvent.click(screen.getByText('Tools for problems'))
  await userEvent.click(screen.getByRole('button', { name: 'Crash reports' }))
  await userEvent.click(await screen.findByLabelText(/old.ips/))
  await userEvent.click(screen.getByLabelText(/new.ips/))
  await userEvent.click(screen.getByLabelText(/^Remove names/))
  await userEvent.click(screen.getByRole('button', { name: 'Save 1 report…' }))
  expect(sent('save_inspected')).toEqual([
    {
      method: 'save_inspected',
      params: {
        udid: 'd',
        what: { kind: 'crashes', paths: ['old.ips'] },
        folder: '/out',
        plain: true,
      },
    },
  ])
})
