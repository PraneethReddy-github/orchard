import { cleanup, fireEvent, render, screen, waitFor, within } from '@testing-library/react'
import userEvent from '@testing-library/user-event'
import { useState } from 'react'
import { afterEach, beforeEach, expect, test, vi } from 'vitest'
import type { Entry } from '../bindings/Entry'
import type { Request } from '../bindings/Request'
import type { Snapshot } from '../bindings/Snapshot'
import { FilesPage, type Spots } from './FilesPage'

const bridge = vi.hoisted((): { calls: Request[]; refuse: boolean; more: string[] } => ({
  more: [],
  calls: [],
  refuse: false,
}))

const file = (name: string, size: number, modified: number): Entry => ({
  name,
  kind: 'file',
  size,
  modified,
  link: false,
})
const folder = (name: string): Entry => ({ ...file(name, 4096, 5), kind: 'folder' })

vi.mock('@tauri-apps/api/core', () => ({
  invoke: (_: string, { request }: { request: Request }) => {
    bridge.calls.push(request)
    if (request.method === 'sharing_apps') {
      return Promise.resolve({ kind: 'sharing_apps', data: [{ id: 'org.notes', name: 'Notes' }] })
    }
    if (request.method === 'list_files') {
      const { place } = request.params
      const entries = [file('b10.txt', 5, 1), file('b9.txt', 900, 2), folder('z'), file('.x', 1, 1)]
      entries.push(...bridge.more.map((name) => file(name, 1, 1)))
      return Promise.resolve({
        kind: 'files',
        data: { entries, left_out: 0, writable: place.kind !== 'media' },
      })
    }
    if (bridge.refuse) return Promise.reject(new Error('This name is taken.'))
    return Promise.resolve({ kind: 'done' })
  },
}))
vi.mock('@tauri-apps/api/event', () => ({
  listen: () => Promise.resolve(() => undefined),
}))

beforeEach(() => {
  bridge.calls = []
  bridge.refuse = false
  bridge.more = []
  HTMLDialogElement.prototype.showModal = function () {
    this.open = true
  }
  HTMLDialogElement.prototype.close = function () {
    this.open = false
    this.dispatchEvent(new Event('close'))
  }
  Element.prototype.scrollIntoView = () => undefined
})
afterEach(cleanup)

const snapshot = {
  connected: [{ udid: 'one', trust: 'trusted', facts: { name: 'Phone' } }],
  remembered: [],
  explorer: { home: '/home/me', changes: 0, copy: null, mounts: [], bookmarks: [] },
} as unknown as Snapshot

function Page({ changes = 0 }) {
  const [spots, setSpots] = useState<Spots>()
  const now = { ...snapshot, explorer: { ...snapshot.explorer, changes } }
  return <FilesPage snapshot={now} spots={spots} onMove={setSpots} />
}

async function sides() {
  render(<Page />)
  await screen.findAllByRole('option', { name: /b9/ })
  return [
    within(screen.getByRole('region', { name: 'Left side' })),
    within(screen.getByRole('region', { name: 'Right side' })),
  ] as const
}
const names = (side: Awaited<ReturnType<typeof sides>>[0]) =>
  within(side.getByRole('listbox'))
    .getAllByRole('option')
    .map((o) => o.querySelector('.name')?.textContent)
const last = (method: string) => bridge.calls.filter((c) => c.method === method).at(-1)

test('sorts like a person expects and hides what is hidden', async () => {
  const [left] = await sides()
  expect(names(left)).toEqual(['z', 'b9.txt', 'b10.txt'])
  await userEvent.click(left.getByRole('button', { name: 'Sort by Size' }))
  expect(names(left)).toEqual(['z', 'b10.txt', 'b9.txt'])
  await userEvent.click(left.getByRole('button', { name: 'Show 1 hidden' }))
  expect(names(left)).toEqual(['z', '.x', 'b10.txt', 'b9.txt'])
})

test('photos on a device offer nothing that changes them', async () => {
  const [left, right] = await sides()
  expect(left.getByRole('button', { name: 'Delete…' })).toBeTruthy()
  for (const name of ['Delete…', 'Rename…', 'New folder…']) {
    expect(right.queryByRole('button', { name })).toBeNull()
  }
  const list = right.getByRole('listbox')
  await userEvent.click(right.getByRole('option', { name: /b9/ }))
  fireEvent.keyDown(list, { key: 'Delete' })
  expect(screen.queryByRole('dialog')).toBeNull()
})

test('copies what was chosen with the keyboard to the other side', async () => {
  const [left, right] = await sides()
  const list = right.getByRole('listbox')
  list.focus()
  await userEvent.keyboard('{End}{Shift>}{ArrowUp}{/Shift}{F5}')
  await waitFor(() => {
    expect(last('copy_files')).toEqual({
      method: 'copy_files',
      params: {
        from: { kind: 'media', udid: 'one' },
        paths: ['/b9.txt', '/b10.txt'],
        to: { kind: 'computer' },
        folder: '/home/me',
      },
    })
  })
  left.getByRole('listbox').focus()
  await userEvent.keyboard('{Home}{Enter}')
  await waitFor(() => {
    expect(last('list_files')).toMatchObject({ params: { folder: '/home/me/z' } })
  })
})

test('deleting in an app says that it is for good, and asks first', async () => {
  const [, right] = await sides()
  await screen.findAllByRole('option', { name: 'Notes on Phone' })
  await userEvent.selectOptions(right.getByRole('combobox'), 'Notes on Phone')
  await userEvent.click(await right.findByRole('option', { name: /b9/ }))
  await userEvent.click(right.getByRole('button', { name: 'Delete…' }))
  expect(last('remove_files')).toBeUndefined()
  screen.getByText('Delete b9.txt for good?')
  await userEvent.click(screen.getByRole('button', { name: 'Delete for good' }))
  expect(last('remove_files')).toEqual({
    method: 'remove_files',
    params: {
      place: { kind: 'app', udid: 'one', app: 'org.notes' },
      paths: ['/b9.txt'],
      forever: true,
    },
  })
})

test('a refused name stays in its window with the reason', async () => {
  const [left] = await sides()
  bridge.refuse = true
  await userEvent.click(left.getByRole('option', { name: /b9/ }))
  await userEvent.click(left.getByRole('button', { name: 'Rename…' }))
  const input = screen.getByRole('textbox', { name: 'Name' })
  await userEvent.clear(input)
  await userEvent.type(input, 'z')
  await userEvent.click(screen.getByRole('button', { name: 'Save' }))
  expect((await screen.findByRole('alert')).textContent).toBe('This name is taken.')
  expect(last('rename_file')).toMatchObject({ params: { path: '/home/me/b9.txt', name: 'z' } })
})

test('new files in the list never change what was chosen or asked about', async () => {
  const { rerender } = render(<Page />)
  await screen.findAllByRole('option', { name: /b9/ })
  const left = within(screen.getByRole('region', { name: 'Left side' }))
  await userEvent.click(left.getByRole('option', { name: /b9/ }))
  bridge.more = ['a1.txt', 'a2.txt']
  rerender(<Page changes={1} />)
  await left.findByRole('option', { name: /a1/ })
  left.getByRole('listbox').focus()
  await userEvent.keyboard('{Shift>}{ArrowDown}{/Shift}{Delete}')
  screen.getByText('Move 2 items to the trash?')
  bridge.more = []
  rerender(<Page changes={2} />)
  await waitFor(() => {
    expect(left.queryByRole('option', { name: /a1/ })).toBeNull()
  })
  await userEvent.click(screen.getByRole('button', { name: 'Move to trash' }))
  expect(last('remove_files')).toMatchObject({
    params: { paths: ['/home/me/b9.txt', '/home/me/b10.txt'], forever: false },
  })
})

test('a press that leaves its row starts no copy later', async () => {
  const [left, right] = await sides()
  const row = right.getByRole('option', { name: /b9/ })
  const target = left.getByRole('listbox')
  document.elementFromPoint = () => target
  fireEvent.pointerDown(row, { button: 0, clientX: 5, clientY: 5 })
  fireEvent.pointerMove(target, { buttons: 0, clientX: 90, clientY: 5 })
  fireEvent.pointerUp(target, { clientX: 90, clientY: 5 })
  expect(last('copy_files')).toBeUndefined()
  fireEvent.pointerDown(row, { button: 0, clientX: 5, clientY: 5 })
  fireEvent.pointerMove(target, { buttons: 1, clientX: 90, clientY: 5 })
  fireEvent.pointerUp(target, { clientX: 90, clientY: 5 })
  expect(last('copy_files')).toMatchObject({ params: { paths: ['/b9.txt'], folder: '/home/me' } })
})
