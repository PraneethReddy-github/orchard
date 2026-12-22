import { useEffect, useId, useState } from 'react'
import { t } from '../messages'
import { call, failureText } from '../service'
import { Problem } from './Problem'

const CHOICES = [0, 1, 5, 15, 60] as const

export interface Lock {
  /** Unknown until the service answered. */
  state: 'unknown' | 'locked' | 'open'
  /** `null` without a password. */
  minutes: number | null
  failure: string | undefined
  lock: () => void
  open: () => void
  reload: () => void
}

/** Locks the window at its start and after some time without input. */
export function useLock(connected: boolean): Lock {
  const [minutes, setMinutes] = useState<number | null>()
  const [isOpen, setIsOpen] = useState(false)
  const [failure, setFailure] = useState<string>()
  const [asked, setAsked] = useState(0)

  useEffect(() => {
    if (!connected) return
    call({ method: 'app_lock' }).then(
      (reply) => {
        setFailure(undefined)
        setMinutes(reply.kind === 'app_lock' ? reply.data : null)
      },
      (reason: unknown) => {
        setFailure(failureText(reason))
      },
    )
  }, [connected, asked])

  useEffect(() => {
    if (!isOpen || !minutes) return
    // By the clock, so that time in which the computer slept counts too.
    let last = Date.now()
    const used = () => {
      if (Date.now() - last < minutes * 60_000) last = Date.now()
    }
    const events = ['pointermove', 'pointerdown', 'keydown', 'wheel'] as const
    for (const event of events) addEventListener(event, used, { capture: true, passive: true })
    const timer = setInterval(() => {
      if (Date.now() - last >= minutes * 60_000) setIsOpen(false)
    }, 1000)
    return () => {
      clearInterval(timer)
      for (const event of events) removeEventListener(event, used, { capture: true })
    }
  }, [isOpen, minutes])

  return {
    state: minutes === undefined ? 'unknown' : minutes === null || isOpen ? 'open' : 'locked',
    minutes: minutes ?? null,
    failure,
    lock: () => {
      setIsOpen(false)
    },
    open: () => {
      setIsOpen(true)
    },
    reload: () => {
      setAsked((before) => before + 1)
    },
  }
}

export function LockedPage({ onOpen }: { onOpen: () => void }) {
  const [password, setPassword] = useState('')
  const [busy, setBusy] = useState(false)
  const [problem, setProblem] = useState<string>()
  const title = useId()

  async function unlock() {
    setBusy(true)
    setProblem(undefined)
    try {
      await call({ method: 'unlock', params: { password } })
      onOpen()
    } catch (reason) {
      setProblem(failureText(reason))
      setPassword('')
    } finally {
      setBusy(false)
    }
  }

  return (
    <main className="notice">
      <h1 id={title}>{t('lock.title')}</h1>
      <form
        className="lock"
        aria-labelledby={title}
        onSubmit={(event) => {
          event.preventDefault()
          void unlock()
        }}
      >
        <label>
          {t('backups.password')}
          <input
            type="password"
            autoComplete="off"
            autoFocus
            value={password}
            onChange={(event) => {
              setPassword(event.target.value)
            }}
          />
        </label>
        <button className="primary" disabled={busy || password === ''}>
          {t('lock.open')}
        </button>
      </form>
      <Problem text={problem} />
      <p className="quiet">{t('lock.forgotten')}</p>
    </main>
  )
}

export function LockFields({ lock }: { lock: Lock }) {
  const isOn = lock.minutes !== null
  const [present, setPresent] = useState('')
  const [next, setNext] = useState('')
  const [again, setAgain] = useState('')
  const [minutes, setMinutes] = useState<number>()
  const [busy, setBusy] = useState(false)
  const [problem, setProblem] = useState<string>()
  const chosen = minutes ?? lock.minutes ?? 5

  async function change(work: () => Promise<unknown>) {
    setBusy(true)
    setProblem(undefined)
    try {
      await work()
      // Whoever just chose the password does not have to type it again.
      lock.open()
      lock.reload()
      setPresent('')
      setNext('')
      setAgain('')
    } catch (reason) {
      setProblem(failureText(reason))
    } finally {
      setBusy(false)
    }
  }
  const save = () =>
    change(() => {
      const params = { present: present || null, new: next || null, minutes: chosen }
      return call({ method: 'set_app_lock', params })
    })
  const remove = () =>
    change(async () => {
      await call({ method: 'unlock', params: { password: present } })
      await call({ method: 'remove_app_lock' })
    })
  const secrets = [
    ...(isOn ? [['lock.present', present, setPresent] as const] : []),
    [isOn ? 'lock.new' : 'backups.password', next, setNext] as const,
    ['backups.password.again', again, setAgain] as const,
  ]

  return (
    <fieldset className="stacked">
      <legend>{t('lock.settings')}</legend>
      <p className="quiet">{t('lock.help')}</p>
      <form
        className="secret-fields"
        onSubmit={(event) => {
          event.preventDefault()
          void save()
        }}
      >
        {secrets.map(([label, value, set]) => (
          <label key={label}>
            {t(label)}
            <input
              type="password"
              autoComplete="off"
              value={value}
              onChange={(event) => {
                set(event.target.value)
              }}
            />
          </label>
        ))}
        <label>
          {t('lock.after')}
          <select
            value={chosen}
            onChange={(event) => {
              setMinutes(Number(event.target.value))
            }}
          >
            {CHOICES.map((choice) => (
              <option key={choice} value={choice}>
                {choice === 0
                  ? t('lock.after.start')
                  : t('lock.after.minutes', { count: String(choice) })}
              </option>
            ))}
          </select>
        </label>
        {again !== '' && next !== again && (
          <span role="alert" className="caution">
            {t('backups.password.differ')}
          </span>
        )}
        <Problem text={problem} />
        <div className="actions start">
          <button disabled={busy || next !== again || (isOn ? present === '' : next === '')}>
            {t(isOn ? 'lock.change' : 'lock.turn_on')}
          </button>
          {isOn && (
            <>
              <button type="button" disabled={busy || present === ''} onClick={() => void remove()}>
                {t('lock.remove')}
              </button>
              <button type="button" onClick={lock.lock}>
                {t('lock.now')}
              </button>
            </>
          )}
        </div>
      </form>
    </fieldset>
  )
}
