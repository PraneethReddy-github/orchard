import { CheckCircleIcon, QuestionIcon, WarningIcon } from '@phosphor-icons/react'
import { useState } from 'react'
import type { Check } from '../bindings/Check'
import { t } from '../messages'
import { call, failureText } from '../service'

/** Finds the usual reasons why a device does not show up or import. */
export function CheckPanel() {
  const [checks, setChecks] = useState<Check[]>()
  const [busy, setBusy] = useState(false)
  const [note, setNote] = useState<string>()

  async function run() {
    setBusy(true)
    setNote(undefined)
    try {
      const reply = await call({ method: 'diagnose' })
      if (reply.kind === 'diagnosis') setChecks(reply.data)
    } catch (reason) {
      setNote(failureText(reason))
    } finally {
      setBusy(false)
    }
  }

  async function copy() {
    const text = (checks ?? []).map((c) => `${state(c)}: ${describe(c)}`).join('\n')
    try {
      await navigator.clipboard.writeText(text)
      setNote(t('check.copied'))
    } catch (reason) {
      setNote(failureText(reason))
    }
  }

  return (
    <section className="checks">
      <h2>{t('check.title')}</h2>
      <p className="quiet">{t('check.help')}</p>
      <div aria-live="polite">
        {checks && (
          <ul>
            {checks.map((c, index) => {
              const Icon = c.ok === null ? QuestionIcon : c.ok ? CheckCircleIcon : WarningIcon
              const tone = c.ok === null ? 'quiet' : c.ok ? 'good' : 'warn'
              return (
                <li key={index}>
                  <span className={`badge ${tone}`}>
                    <Icon aria-hidden />
                    {state(c)}
                  </span>
                  <span>{describe(c)}</span>
                </li>
              )
            })}
          </ul>
        )}
        {note && <p>{note}</p>}
      </div>
      <div className="actions start">
        <button disabled={busy} onClick={() => void run()}>
          {busy ? t('check.running') : t('check.run')}
        </button>
        {checks && <button onClick={() => void copy()}>{t('check.copy')}</button>}
      </div>
    </section>
  )
}

function state(check: Check): string {
  if (check.ok === null) return t('check.unknown')
  return check.ok ? t('check.ok') : t('check.look')
}

function describe(check: Check): string {
  const name = t(`check.${check.finding}`)
  return check.detail === null ? name : `${name}: ${check.detail}`
}
