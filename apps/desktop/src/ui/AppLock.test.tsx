import { act, cleanup, fireEvent, render, screen } from '@testing-library/react'
import { afterEach, beforeEach, expect, test, vi } from 'vitest'
import type { Request } from '../bindings/Request'
import { LockedPage, LockFields, useLock } from './AppLock'

const service = vi.hoisted((): { calls: Request[]; minutes: number | null; password: string } => ({
  calls: [],
  minutes: 5,
  password: 'pear',
}))
vi.mock('@tauri-apps/api/core', () => ({
  invoke: (_: string, { request }: { request: Request }) => {
    service.calls.push(request)
    if (request.method === 'app_lock') {
      return Promise.resolve({ kind: 'app_lock', data: service.minutes })
    }
    if (request.method === 'unlock' && request.params.password !== service.password) {
      // eslint-disable-next-line @typescript-eslint/prefer-promise-reject-errors -- as the bridge does
      return Promise.reject({ code: 'bad_request', message: 'That is not the password.' })
    }
    if (request.method === 'set_app_lock') service.minutes = request.params.minutes
    if (request.method === 'remove_app_lock') service.minutes = null
    return Promise.resolve({ kind: 'done' })
  },
}))

beforeEach(() => {
  vi.useFakeTimers()
  service.calls = []
  service.minutes = 5
})
afterEach(() => {
  cleanup()
  vi.useRealTimers()
})

function Window() {
  const lock = useLock(true)
  if (lock.state !== 'open')
    return lock.state === 'locked' ? <LockedPage onOpen={lock.open} /> : null
  return (
    <>
      <p>private</p>
      <LockFields lock={lock} />
    </>
  )
}
const settle = () => act(() => vi.advanceTimersByTimeAsync(0))
const type = (label: string, value: string) =>
  fireEvent.change(screen.getByLabelText(label), { target: { value } })
async function unlock(password: string) {
  type('Password', password)
  fireEvent.click(screen.getByRole('button', { name: 'Unlock' }))
  await settle()
}

test('nothing is shown before the password, and again after some time without input', async () => {
  render(<Window />)
  expect(screen.queryByText('private')).toBeNull()
  await settle()
  await unlock('guess')
  expect(screen.getByText('That is not the password.')).toBeTruthy()
  expect(screen.queryByText('private')).toBeNull()
  await unlock('pear')
  expect(screen.getByText('private')).toBeTruthy()

  await act(() => vi.advanceTimersByTimeAsync(4 * 60_000))
  fireEvent.keyDown(document.body, { key: 'a' })
  await act(() => vi.advanceTimersByTimeAsync(4 * 60_000))
  expect(screen.getByText('private')).toBeTruthy()
  await act(() => vi.advanceTimersByTimeAsync(61_000))
  expect(screen.queryByText('private')).toBeNull()
})

test('a password can be set, and removed with the present one', async () => {
  service.minutes = null
  render(<Window />)
  await settle()
  type('Password', 'pear')
  type('Password again', 'pears')
  expect(screen.getByRole('button', { name: 'Turn on' })).toHaveProperty('disabled', true)
  type('Password again', 'pear')
  fireEvent.click(screen.getByRole('button', { name: 'Turn on' }))
  await settle()
  // Whoever chose it stays in.
  expect(screen.getByText('private')).toBeTruthy()
  type('Present password', 'guess')
  fireEvent.click(screen.getByRole('button', { name: 'Remove the password' }))
  await settle()
  expect(service.minutes).toBe(5)
  type('Present password', 'pear')
  fireEvent.click(screen.getByRole('button', { name: 'Remove the password' }))
  await settle()
  expect(service.minutes).toBeNull()
  expect(screen.getByRole('button', { name: 'Turn on' })).toBeTruthy()
})
