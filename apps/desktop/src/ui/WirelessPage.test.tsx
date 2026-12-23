import { cleanup, render, screen, within } from '@testing-library/react'
import userEvent from '@testing-library/user-event'
import { afterEach, beforeEach, expect, test, vi } from 'vitest'
import type { ClipboardState } from '../bindings/ClipboardState'
import type { Exchanged } from '../bindings/Exchanged'
import type { Handoff } from '../bindings/Handoff'
import type { Memo } from '../bindings/Memo'
import type { Request } from '../bindings/Request'
import type { Settings } from '../bindings/Settings'
import type { Wireless } from '../bindings/Wireless'
import { recipes, type Step } from '../recipes'
import { LockingStrip, ScreenQuestion } from './Handoff'
import { PairingQuestion, WirelessPage, useSending } from './WirelessPage'

const calls = vi.hoisted(
  (): {
    list: Request[]
    opened: string[]
    files: string[] | null
    packing: Promise<unknown> | undefined
  } => ({
    list: [],
    opened: [],
    files: null,
    packing: undefined,
  }),
)
type Drop = (event: { payload: unknown }) => void
const drops = vi.hoisted((): { tell: Drop | undefined } => ({ tell: undefined }))
vi.mock('@tauri-apps/api/core', () => ({
  invoke: (name: string, args?: { request: Request; id: string }) => {
    if (name === 'open_note' && args) {
      calls.opened.push(args.id)
      return Promise.resolve(null)
    }
    if (name === 'choose_files') return Promise.resolve(calls.files)
    if (args) calls.list.push(args.request)
    if (args?.request.method === 'send_files' && calls.packing) return calls.packing
    if (args?.request.method === 'pairing_code') {
      const data = { code: 'ABCD2345', until: 1_760_000_000_000 }
      return Promise.resolve({ kind: 'pairing_code', data })
    }
    if (args?.request.method === 'note_text') {
      const data = { text: 'https://bank.example.evil.example/login', link: true }
      return Promise.resolve({ kind: 'note_text', data })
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
  imports: { max_speed: 0 },
  clipboard: { history: false, persist: false, days: 7, items: 200 },
  desktop: {
    tray: true,
    notifications: true,
    shortcuts: false,
    start_with_session: false,
    file_managers: false,
    lock_with: null,
    lock_after: 30,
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
  notes: true,
}
const phone = {
  id: 'p1',
  name: 'Mara’s iPhone',
  rights,
  added: 1,
  seen: null,
  control: null,
  summary: null,
}
const address = 'https://desk.example.ts.net:8473'
const ready: Wireless = {
  state: { state: 'on', address, untrusted: null },
  phones: [phone],
  request: null,
  shared: null,
  exchanges: [],
  folder: '/home/me/Downloads/Orchard',
}
const nothing: Handoff = {
  notes: [],
  question: null,
  actions: [],
  locking: null,
  lock_problem: null,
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

function show(
  wireless: Partial<Wireless>,
  saved: Settings = settings,
  save = vi.fn(),
  handoff = nothing,
) {
  render(
    <Page
      wireless={{ ...ready, ...wireless }}
      handoff={handoff}
      clipboard={clipboard}
      settings={saved}
      onSave={save}
    />,
  )
  return save
}

beforeEach(() => {
  calls.list = []
  calls.opened = []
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
  const less = { ...rights, get_files: false }
  const request = { request: 3, name: 'Stranger', from: '100.64.0.7' }
  render(<PairingQuestion request={request} phones={[phone]} />)
  const dialog = screen.getByRole('dialog', { name: 'Allow “Stranger”?' })
  expect(within(dialog).getByText(/100\.64\.0\.7/)).toBeTruthy()
  await userEvent.click(within(dialog).getByLabelText('Fetch files that were sent to it'))
  await userEvent.click(within(dialog).getByRole('button', { name: 'Allow' }))
  await userEvent.selectOptions(within(dialog).getByLabelText('This is'), phone.name)
  await userEvent.click(within(dialog).getByRole('button', { name: 'Allow' }))
  await userEvent.click(within(dialog).getByRole('button', { name: 'Refuse' }))
  expect(calls.list).toEqual([
    { method: 'answer_phone', params: { request: 3, rights: less, replaces: null } },
    { method: 'answer_phone', params: { request: 3, rights: less, replaces: phone.id } },
    { method: 'answer_phone', params: { request: 3, rights: null, replaces: phone.id } },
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
    handoff: nothing,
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

const link: Memo = {
  id: 'n1',
  phone: 'p1',
  incoming: true,
  kind: 'link',
  text: 'https://bank.example…',
  at: 1,
  done: null,
}

test('a link from a phone opens only after its real place was shown', async () => {
  show({}, settings, vi.fn(), { ...nothing, notes: [link] })
  await userEvent.click(screen.getByRole('button', { name: 'Open…' }))
  expect(calls.opened).toEqual([])
  const dialog = await screen.findByRole('dialog', {
    name: 'Open a page of bank.example.evil.example?',
  })
  await userEvent.click(within(dialog).getByRole('button', { name: 'Open in the browser' }))
  expect(calls.opened).toEqual(['n1'])
})

test('a note is sent as what it is', async () => {
  show({})
  await userEvent.selectOptions(screen.getByLabelText('Send as'), 'Reminder')
  await userEvent.type(screen.getByLabelText('What to send'), 'Milk')
  await userEvent.click(screen.getByRole('button', { name: 'Send to Mara’s iPhone' }))
  expect(calls.list).toEqual([
    { method: 'send_note', params: { phone: 'p1', kind: 'task', text: 'Milk' } },
  ])
  expect(screen.getByLabelText<HTMLTextAreaElement>('What to send').value).toBe('')
})

test('control is given for a while, seen and taken back', async () => {
  const acted = { phone: 'p1', action: 'louder', at: 1, problem: 'The computer is locked.' }
  show({ phones: [{ ...phone, summary: 1_760_000_000_000 }] }, settings, vi.fn(), {
    ...nothing,
    actions: [acted],
  })
  expect(screen.getByText(/The computer is locked/)).toBeTruthy()
  const control = screen.getByRole('group', { name: 'Control this computer', hidden: true })
  await userEvent.click(within(control).getByText('For 1 hour'))
  await userEvent.click(screen.getByText('Stop now'))
  expect(calls.list).toEqual([
    { method: 'allow_control', params: { id: 'p1', grant: 'actions', minutes: 60 } },
    { method: 'allow_control', params: { id: 'p1', grant: 'summary', minutes: null } },
  ])
})

test('a picture of the screen needs a yes, and closing the question is a no', async () => {
  const handoff = { ...nothing, question: { id: 4, phone: 'p1' } }
  render(<ScreenQuestion handoff={handoff} phones={[phone]} />)
  const dialog = screen.getByRole('dialog', { name: 'Show this screen to Mara’s iPhone?' })
  dialog.dispatchEvent(new Event('cancel', { cancelable: true }))
  await userEvent.click(within(dialog).getByRole('button', { name: 'Take the picture' }))
  expect(calls.list).toEqual([
    { method: 'answer_screen', params: { id: 4, accept: false } },
    { method: 'answer_screen', params: { id: 4, accept: true } },
  ])
})

test('the screen lock can be stopped while it waits', async () => {
  const handoff = { ...nothing, locking: { device: 'Mara’s iPhone', at: 1 } }
  render(<LockingStrip handoff={handoff} />)
  await userEvent.click(screen.getByRole('button', { name: 'Do not lock' }))
  expect(calls.list).toEqual([{ method: 'stay_unlocked' }])
})
