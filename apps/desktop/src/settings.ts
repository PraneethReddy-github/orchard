import { useCallback, useEffect, useRef, useState } from 'react'
import type { Settings } from './bindings/Settings'
import { call, failureText } from './service'

export interface SettingsState {
  settings: Settings | undefined
  error: string | undefined
  save: (next: Settings) => void
}

type Group = Record<string, unknown>
const isGroup = (value: unknown): value is Group => typeof value === 'object' && value !== null

/** Applies only what differs between two states, so that changes made elsewhere stay. */
export function rebased(stored: Settings, before: Settings, after: Settings): Settings {
  const apply = (onto: Group, from: Group, to: Group, depth: number): Group => {
    const result = { ...onto }
    for (const [key, value] of Object.entries(to)) {
      const [old, kept] = [from[key], onto[key]]
      if (old === value) continue
      result[key] =
        depth > 0 && isGroup(value) && isGroup(old) && isGroup(kept)
          ? apply(kept, old, value, depth - 1)
          : value
    }
    return result
  }
  return apply(stored, before, after, 1) as unknown as Settings
}

/** Shows a change at once and saves changes strictly one after another. */
export function useSettings(connected: boolean): SettingsState {
  const [settings, setSettings] = useState<Settings>()
  const [error, setError] = useState<string>()
  const shown = useRef<Settings>(undefined)
  const waiting = useRef<[before: Settings, after: Settings][]>([])
  const saving = useRef(false)

  const show = useCallback((next: Settings) => {
    shown.current = next
    setSettings(next)
  }, [])

  const load = useCallback(
    async (saveFailed = false) => {
      try {
        const reply = await call({ method: 'settings' })
        if (!saveFailed) setError(undefined)
        // A change made meanwhile is newer than this answer.
        if (reply.kind === 'settings' && !saving.current) show(reply.data)
      } catch (reason) {
        setError(failureText(reason))
      }
    },
    [show],
  )

  useEffect(() => {
    // eslint-disable-next-line react-hooks/set-state-in-effect -- the state is set after the service answers
    if (connected) void load()
    // The command line changes settings as well, and a person comes back from there.
    const again = () => {
      if (connected) void load()
    }
    window.addEventListener('focus', again)
    return () => {
      window.removeEventListener('focus', again)
    }
  }, [connected, load])

  async function drain() {
    if (saving.current) return
    saving.current = true
    let failed = false
    while (waiting.current.length > 0) {
      const changes = waiting.current
      waiting.current = []
      try {
        const reply = await call({ method: 'settings' })
        if (reply.kind !== 'settings') throw new Error(reply.kind)
        const next = changes.reduce((stored, change) => rebased(stored, ...change), reply.data)
        await call({ method: 'save_settings', params: { settings: next } })
        if (waiting.current.length === 0) show(next)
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
    if (!shown.current) return
    waiting.current.push([shown.current, next])
    show(next)
    void drain()
  }

  return { settings, error, save }
}
