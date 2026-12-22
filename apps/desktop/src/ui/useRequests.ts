import { useState } from 'react'
import type { Failure } from '../bindings/Failure'
import type { Request } from '../bindings/Request'
import { call, failureText } from '../service'

/** Runs requests one at a time and keeps the reason of a failure. */
export function useRequests() {
  const [busy, setBusy] = useState(false)
  const [failure, setFailure] = useState<Failure>()
  async function send(request: Request): Promise<boolean> {
    setBusy(true)
    setFailure(undefined)
    try {
      await call(request)
      return true
    } catch (reason) {
      const code = (reason as Partial<Failure> | null)?.code ?? 'internal'
      setFailure({ code, message: failureText(reason) })
      return false
    } finally {
      setBusy(false)
    }
  }
  return { busy, failure, setFailure, send }
}
