import { useCallback, useEffect, useRef, useState } from 'react'
import type { Settings } from './bindings/Settings'
import { call, failureText } from './service'

export interface SettingsState {
  settings: Settings | undefined
  error: string | undefined
  save: (next: Settings) => void
}

/** Shows a change at once and saves changes strictly one after another. */
export function useSettings(connected: boolean): SettingsState {
  const [settings, setSettings] = useState<Settings>()
  const [error, setError] = useState<string>()
  const waiting = useRef<Settings>(undefined)
  const saving = useRef(false)

  const load = useCallback(async (saveFailed = false) => {
    try {
      const reply = await call({ method: 'settings' })
      if (!saveFailed) setError(undefined)
      // A change made meanwhile is newer than this answer.
      if (reply.kind === 'settings' && !saving.current) setSettings(reply.data)
    } catch (reason) {
      setError(failureText(reason))
    }
  }, [])

  useEffect(() => {
    // eslint-disable-next-line react-hooks/set-state-in-effect -- the state is set after the service answers
    if (connected) void load()
  }, [connected, load])

  async function drain() {
    if (saving.current) return
    saving.current = true
    let failed = false
    while (waiting.current) {
      const next = waiting.current
      waiting.current = undefined
      try {
        await call({ method: 'save_settings', params: { settings: next } })
        failed = false
        setError(undefined)
      } catch (reason) {
        failed = true
        setError(failureText(reason))
      }
    }
    saving.current = false
    // Show what is really stored instead of guessing what to go back to.
    if (failed) await load(true)
  }

  function save(next: Settings) {
    setSettings(next)
    waiting.current = next
    void drain()
  }

  return { settings, error, save }
}
