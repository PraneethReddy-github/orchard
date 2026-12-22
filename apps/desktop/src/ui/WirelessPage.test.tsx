import { cleanup, render, screen, within } from '@testing-library/react'
import userEvent from '@testing-library/user-event'
import { afterEach, beforeEach, expect, test, vi } from 'vitest'
import type { ClipboardState } from '../bindings/ClipboardState'
import type { Exchanged } from '../bindings/Exchanged'
import type { Request } from '../bindings/Request'
import type { Settings } from '../bindings/Settings'
import type { Wireless } from '../bindings/Wireless'
import { recipes, type Step } from '../recipes'
import { PairingQuestion, WirelessPage, useSending } from './WirelessPage'

const calls = vi.hoisted(
  (): { list: Request[]; files: string[] | null; packing: Promise<unknown> | undefined } => ({
    list: [],
    files: null,
    packing: undefined,
  }),
)
type Drop = (event: { payload: unknown }) => void
const drops = vi.hoisted((): { tell: Drop | undefined } => ({ tell: undefined }))
vi.mock('@tauri-apps/api/core', () => ({
  invoke: (name: string, args?: { request: Request }) => {
    if (name === 'choose_files') return Promise.resolve(calls.files)
    if (args) calls.list.push(args.request)
    if (args?.request.method === 'send_files' && calls.packing) return calls.packing
    if (args?.request.method === 'pairing_code') {
      const data = { code: 'ABCD2345', until: 1_760_000_000_000 }
      return Promise.resolve({ kind: 'pairing_code', data })
    }
    return Promise.resolve({ kind: 'done' })
  },
}))
vi.mock('@tauri-apps/api/event', () => ({
  listen: (_: string, tell: Drop) => {
    drops.tell = tell
    return Promise.resolve(() => undefined)
  },
}))

const settings: Settings = {
  theme: 'light',
  accent_hue: 335,
  clipboard: { history: false, persist: false, days: 7, items: 200 },
  desktop: {
    tray: true,
    notifications: true,
    shortcuts: false,
    start_with_session: false,
    file_managers: false,
  },
  wireless: { on: true, route: { kind: 'tailscale' }, port: 8473, folder: null },
  backups: { keep: null, every_days: null },
}
const clipboard: ClipboardState = {
  access: { state: 'full' },
  private: null,
  entries: 0,
  pinned: 0,
  storage: 'memory',
  revision: 0,
}
const rights = {
  send_clipboard: true,
  get_clipboard: true,
  send_files: true,
  get_files: true,
  without_asking: false,
}
const phone = { id: 'p1', name: 'Mara’s iPhone', rights, added: 1, seen: null }
const address = 'https://desk.example.ts.net:8473'
const ready: Wireless = {
  state: { state: 'on', address, untrusted: null },
  phones: [phone],
  request: null,
  shared: null,
  exchanges: [],
  folder: '/home/me/Downloads/Orchard',
}
const offer: Exchanged = {
  id: 'e1',
  phone: 'p1',
  incoming: true,
  state: 'waiting',
  added: 1,
  until: 2,
  names: ['a.jpg'],
  files: 3,
  bytes: 0,
  done_files: 0,
  done_bytes: 0,
}

function Page(props: Omit<Parameters<typeof WirelessPage>[0], 'sending'> & { away?: boolean }) {
  const sending = useSending()
  return props.away ? null : <WirelessPage {...props} sending={sending} />
}

function show(wireless: Partial<Wireless>, saved: Settings = settings, save = vi.fn()) {
  render(
    <Page
      wireless={{ ...ready, ...wireless }}
      clipboard={clipboard}
      settings={saved}
      onSave={save}
    />,
  )
  return save
}

beforeEach(() => {
  calls.list = []
  calls.files = null
  calls.packing = undefined
  HTMLDialogElement.prototype.showModal = function () {
    this.open = true
  }
  HTMLDialogElement.prototype.close = function () {
    this.open = false
    this.dispatchEvent(new Event('close'))
  }
  document.elementFromPoint = () => null
})
afterEach(cleanup)

test('it is switched on only by hand, and says what becomes public', async () => {
  const off = { ...settings, wireless: { ...settings.wireless, on: false } }
  const save = show({ state: { state: 'off' } }, off)
  expect(screen.getByText(/public register of certificates/)).toBeTruthy()
  await userEvent.click(screen.getByLabelText(/With my own name/))
  const button = screen.getByRole<HTMLButtonElement>('button', { name: 'Switch on' })
  expect(button.disabled).toBe(true)
  await userEvent.type(screen.getByRole('textbox', { name: 'Name' }), 'desk.example.org')
  calls.files = ['/etc/a.pem']
  await userEvent.click(screen.getByRole('button', { name: 'Choose the certificate…' }))
  await userEvent.click(screen.getByRole('button', { name: 'Choose its key…' }))
  await userEvent.click(button)
  const route = {
    kind: 'own',
    host: 'desk.example.org',
    certificate: '/etc/a.pem',
    key: '/etc/a.pem',
  }
  expect(save).toHaveBeenCalledWith({
    ...off,
    wireless: { ...off.wireless, on: true, route },
  })
})

test('a route that phones do not trust is an unfinished setup', async () => {
  show({ state: { state: 'on', address, untrusted: 'UnknownIssuer' } })
  expect(screen.getByText(/iPhones will refuse this certificate/)).toBeTruthy()
  expect(screen.queryByText(/Ready for phones/)).toBeNull()
  await userEvent.click(screen.getByRole('button', { name: 'Try again' }))
  expect(calls.list).toEqual([{ method: 'retry_wireless' }])
})

test('an offer is answered, and files go to the phone under the pointer', async () => {
  show({ exchanges: [offer], phones: [phone, { ...phone, id: 'p2', name: 'iPad' }] })
  expect(screen.getByText('and 2 more')).toBeTruthy()
  await userEvent.click(screen.getByRole('button', { name: 'Accept' }))
  expect(calls.list).toEqual([{ method: 'answer_offer', params: { id: 'e1', accept: true } }])
  const payload = { paths: ['/tmp/x'], position: { x: 1, y: 1 } }
  drops.tell?.({ payload })
  expect(await screen.findByText(/Drop the files on the phone/)).toBeTruthy()
  document.elementFromPoint = () => screen.getByRole('article', { name: 'iPad' })
  drops.tell?.({ payload })
  expect(calls.list.at(-1)).toEqual({
    method: 'send_files',
    params: { phone: 'p2', paths: ['/tmp/x'] },
  })
})

test('a phone gets only what the person leaves switched on', async () => {
  render(<PairingQuestion request={{ request: 3, name: 'Stranger', from: '100.64.0.7' }} />)
  const dialog = screen.getByRole('dialog', { name: 'Allow “Stranger”?' })
  expect(within(dialog).getByText(/100\.64\.0\.7/)).toBeTruthy()
  await userEvent.click(within(dialog).getByLabelText('Fetch files that were sent to it'))
  await userEvent.click(within(dialog).getByRole('button', { name: 'Allow' }))
  await userEvent.click(within(dialog).getByRole('button', { name: 'Refuse' }))
  expect(calls.list).toEqual([
    { method: 'answer_phone', params: { request: 3, rights: { ...rights, get_files: false } } },
    { method: 'answer_phone', params: { request: 3, rights: null } },
  ])
})

test('the guide gives a code but keeps it out of the recipes', async () => {
  show({ phones: [] })
  await userEvent.click(screen.getByRole('button', { name: 'Connect a phone…' }))
  await userEvent.click(screen.getByRole('button', { name: 'Make a code' }))
  expect(await screen.findByText('ABCD 2345')).toBeTruthy()
  const text = JSON.stringify(recipes(address))
  expect(text).not.toContain('ABCD')
  expect(text).toContain(address)
})

test('every recipe that connects sends its key', () => {
  const flat = (steps: Step[]): string[] =>
    steps.flatMap((s) =>
      typeof s === 'string' ? [s] : [s.when, ...flat(s.then), ...flat(s.otherwise ?? [])],
    )
  for (const recipe of recipes(address).filter((r) => r.id !== 'pair')) {
    for (const step of flat(recipe.steps).filter((s) => s.startsWith('Get Contents of URL'))) {
      expect(step).toContain('Authorization = Orchard ▸ access')
    }
  }
})

test('a folder that is packed is still reported after leaving the page', async () => {
  let fail: (reason: unknown) => void = () => undefined
  calls.packing = new Promise((_, reject) => {
    fail = reject
  })
  const props = {
    wireless: { ...ready, phones: [phone] },
    clipboard,
    settings,
    onSave: vi.fn(),
  }
  const { rerender } = render(<Page {...props} />)
  drops.tell?.({ payload: { paths: ['/home/me/Trip'], position: { x: 1, y: 1 } } })
  expect(await screen.findByText(/^Preparing/)).toBeTruthy()
  rerender(<Page {...props} away />)
  rerender(<Page {...props} />)
  expect(screen.getByText(/^Preparing/)).toBeTruthy()
  rerender(<Page {...props} away />)
  fail({ code: 'bad_request', message: 'No room.' })
  rerender(<Page {...props} />)
  expect(await screen.findByText('No room.')).toBeTruthy()
  expect(screen.queryByText(/^Preparing/)).toBeNull()
})
