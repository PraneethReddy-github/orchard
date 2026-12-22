import { cleanup, render, screen, waitFor, within } from '@testing-library/react'
import userEvent from '@testing-library/user-event'
import { afterEach, beforeEach, expect, test, vi } from 'vitest'
import type { Backup } from '../bindings/Backup'
import type { BackupEnd } from '../bindings/BackupEnd'
import type { BackupItems } from '../bindings/BackupItems'
import type { Request } from '../bindings/Request'
import { InsideBackup } from './InsideBackup'

const calls = vi.hoisted((): { list: Request[]; answer: (request: Request) => unknown } => ({
  list: [],
  answer: () => undefined,
}))
vi.mock('@tauri-apps/api/core', () => ({
  invoke: async (name: string, args?: { request: Request }) => {
    if (name === 'choose_folder') return Promise.resolve('/home/mara')
    const request = args?.request
    if (!request) throw new Error(name)
    calls.list.push(request)
    const answer = calls.answer(request)
    if (answer instanceof Error) return Promise.reject(answer.cause as Error)
    return Promise.resolve(answer ?? { kind: 'done' })
  },
}))

const udid = '00008110-000A1111'
const id = '20260101T000000000Z'
const backup = { id, udid, device: 'Mara’s iPhone', started: 1_700_000_000_000 } as Backup
const refuse = (code: string, message: string) => new Error(code, { cause: { code, message } })
const sent = (method: string) => calls.list.filter((r) => r.method === method)
const close = vi.fn()

function look(ended?: BackupEnd) {
  return (
    <InsideBackup backup={backup} task={null} ended={ended} isBlocked={false} onClose={close} />
  )
}

const chat = { id: 4, name: '', members: ['+33 6'], messages: 3, last: 1_700_000_000_000 }
const message = (id: number, text: string) => ({
  id,
  at: 1_700_000_000_000,
  from: '+33 6',
  own: false,
  service: 'SMS',
  text,
  attachments: id === 1 ? [{ name: 'pier.jpg', mime: '', path: 'Library/pier.jpg' }] : [],
})

let isOpen = true
function answer(request: Request): unknown {
  if (request.method === 'open_backup') {
    const { password } = request.params
    if (password === 'secret') isOpen = true
    if (password !== null && password !== 'secret')
      return refuse('wrong_password', 'The password is wrong.')
    if (!isOpen) return refuse('needs_password', 'It needs its password.')
    const domains = [{ name: 'AppDomain-org.example', files: 1, bytes: 4 }]
    return {
      kind: 'backup_contents',
      data: { kinds: ['messages'], apps: ['org.example'], domains },
    }
  }
  if (request.method !== 'backup_items') return undefined
  if (!isOpen) return refuse('needs_password', 'It was closed.')
  const { of, offset } = request.params
  const page = (items: unknown, more = false) => ({
    kind: 'backup_items',
    data: { items: items as BackupItems, more },
  })
  if (of.what === 'personal') return page({ kind: 'chats', items: [chat] })
  if (of.what === 'chat')
    return offset === 0
      ? page({ kind: 'messages', items: [message(1, 'At the pier'), message(2, '')] }, true)
      : page({ kind: 'messages', items: [message(3, 'Earlier')] })
  const folder = { name: 'Documents', kind: 'folder', size: 0, modified: 0 }
  const file = { name: 'list.txt', kind: 'file', size: 4, modified: 0 }
  return page({ kind: 'files', items: [of.path === '' ? folder : file] })
}

beforeEach(() => {
  calls.list = []
  calls.answer = answer
  isOpen = true
  close.mockClear()
  HTMLDialogElement.prototype.showModal = function () {
    this.open = true
  }
  HTMLDialogElement.prototype.close = function () {
    this.open = false
    this.dispatchEvent(new Event('close'))
  }
})
afterEach(cleanup)

test('asks for the password, says when it is wrong, and keeps it nowhere', async () => {
  isOpen = false
  render(look())
  const field = await screen.findByLabelText('Password')
  await userEvent.type(field, 'Secret')
  await userEvent.click(screen.getByRole('button', { name: 'Open' }))
  expect((await screen.findByRole('alert')).textContent).toContain('The password is wrong.')
  await userEvent.clear(screen.getByLabelText('Password'))
  await userEvent.type(screen.getByLabelText('Password'), 'secret')
  await userEvent.click(screen.getByRole('button', { name: 'Open' }))
  expect(await screen.findByRole('button', { name: '+33 6' })).toBeTruthy()
  expect(screen.queryByLabelText('Password')).toBeNull()
  await userEvent.click(screen.getByRole('button', { name: 'Close' }))
  expect(sent('close_backup')).toHaveLength(1)
  expect(close).toHaveBeenCalledOnce()
})

test('reads a conversation page by page and extracts it or one attachment', async () => {
  render(look())
  await userEvent.click(await screen.findByRole('button', { name: '+33 6' }))
  expect(await screen.findByText('At the pier')).toBeTruthy()
  await userEvent.click(screen.getByRole('button', { name: 'Show more' }))
  expect(await screen.findByText('Earlier')).toBeTruthy()
  expect(screen.getByText('At the pier')).toBeTruthy()
  expect(screen.queryByRole('button', { name: 'Show more' })).toBeNull()
  await userEvent.click(screen.getByRole('button', { name: 'Extract pier.jpg' }))
  await userEvent.click(screen.getByRole('button', { name: 'Extract all…' }))
  const about = { udid, id, folder: '/home/mara' }
  await waitFor(() => {
    expect(sent('extract_backup').map((r) => 'params' in r && r.params)).toEqual([
      { ...about, wanted: { what: 'files', domain: 'MediaDomain', path: 'Library/pier.jpg' } },
      { ...about, wanted: { what: 'chat', chat: 4 } },
    ])
  })
  await userEvent.click(screen.getByRole('button', { name: 'Back' }))
  expect(await screen.findByText('3 messages')).toBeTruthy()
})

test('goes into the files of an app and back', async () => {
  render(look())
  await userEvent.click(await screen.findByRole('button', { name: 'Apps and files' }))
  await userEvent.click(screen.getByRole('button', { name: 'org.example' }))
  await userEvent.click(await screen.findByRole('button', { name: 'Documents' }))
  expect(await screen.findByText('list.txt')).toBeTruthy()
  const list = sent('backup_items').at(-1)
  expect(list && 'params' in list && list.params).toMatchObject({
    of: { what: 'folder', domain: 'AppDomain-org.example', path: 'Documents' },
  })
  expect(screen.getByRole('heading', { level: 3 }).textContent).toBe('Documents')
  await userEvent.click(screen.getByRole('button', { name: 'Back' }))
  await userEvent.click(await screen.findByRole('button', { name: 'Back' }))
  expect(await screen.findByText('1 app was installed.')).toBeTruthy()
})

test('asks again after the backup was closed', async () => {
  render(look())
  await screen.findByRole('button', { name: '+33 6' })
  isOpen = false
  await userEvent.click(screen.getByRole('button', { name: '+33 6' }))
  expect(await screen.findByLabelText('Password')).toBeTruthy()
})

test('goes on by itself when another window had closed the backup', async () => {
  render(look())
  await userEvent.click(await screen.findByRole('button', { name: '+33 6' }))
  await screen.findByText('At the pier')
  let isLost = true
  calls.answer = (request) => {
    if (request.method === 'open_backup') isLost = false
    return isLost ? refuse('needs_password', 'It was closed.') : answer(request)
  }
  await userEvent.click(screen.getByRole('button', { name: 'Show more' }))
  await waitFor(() => {
    expect(sent('open_backup')).toHaveLength(2)
  })
  await waitFor(() => {
    const button = screen.getByRole<HTMLButtonElement>('button', { name: 'Show more' })
    expect(button.disabled).toBe(false)
  })
  await userEvent.click(await screen.findByRole('button', { name: 'Show more' }))
  expect(await screen.findByText('Earlier')).toBeTruthy()
})

test('tells where an extraction went, but not an earlier one', async () => {
  const end = (at: number, folder: string): BackupEnd => ({
    work: 'extract',
    at,
    device: '',
    problem: null,
    folder,
  })
  const { rerender } = render(look(end(1, '/old')))
  const dialog = await screen.findByRole('dialog')
  expect(within(dialog).queryByText(/old/)).toBeNull()
  rerender(look(end(2, '/home/mara/new')))
  expect(within(dialog).getByText(/Saved in \/home\/mara\/new/)).toBeTruthy()
})
