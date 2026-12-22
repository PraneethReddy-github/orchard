import { WarningIcon } from '@phosphor-icons/react'
import { useEffect, useId, useRef, useState } from 'react'
import type { Backup } from '../bindings/Backup'
import type { RestorePlan } from '../bindings/RestorePlan'
import { bytes, moment } from '../format'
import { t } from '../messages'
import { call, failureText } from '../service'
import { Problem } from './Problem'
import { useRequests } from './useRequests'

/** Says what a restore does and lets it begin only after the name of the device was typed. */
export function RestoreDialog(props: {
  backup: Backup
  devices: { udid: string; name: string; about: string }[]
  onClose: () => void
}) {
  const { backup, devices, onClose } = props
  const { udid, id } = backup
  const dialog = useRef<HTMLDialogElement>(null)
  const title = useId()
  const [chosen, setTarget] = useState(
    () => (devices.find((d) => d.udid === udid) ?? devices[0])?.udid ?? '',
  )
  // It can have been unplugged since.
  const target = devices.some((d) => d.udid === chosen) ? chosen : (devices[0]?.udid ?? '')
  const [password, setPassword] = useState('')
  const [plan, setPlan] = useState<RestorePlan>()
  const [name, setName] = useState('')
  const [isLooking, setIsLooking] = useState(false)
  const [error, setError] = useState<string>()
  const { busy, failure, setFailure, send } = useRequests()

  useEffect(() => {
    dialog.current?.showModal()
  }, [])

  async function look() {
    setIsLooking(true)
    setError(undefined)
    setFailure(undefined)
    try {
      const params = { target, udid, id, password: backup.encrypted ? password : null }
      const reply = await call({ method: 'plan_restore', params })
      if (reply.kind === 'restore_plan') setPlan(reply.data)
      setPassword('')
    } catch (reason) {
      setError(failureText(reason))
    }
    setIsLooking(false)
  }

  async function restore(token: string) {
    const done = await send({ method: 'restore_backup', params: { token, name } })
    if (done) dialog.current?.close()
    // A plan is good for one attempt.
    else {
      setPlan(undefined)
      setName('')
    }
  }

  const isFitting = plan?.token != null
  return (
    <dialog
      ref={dialog}
      className="wide"
      aria-labelledby={title}
      onClose={() => {
        // The service forgets the password and the plan.
        void send({ method: 'close_backup' })
        onClose()
      }}
    >
      <h2 id={title}>{t('restore.title', { when: moment(backup.started) })}</h2>
      <Problem text={failure?.message ?? error} />
      {!plan && (
        <form
          onSubmit={(event) => {
            event.preventDefault()
            void look()
          }}
        >
          <p>{t('restore.look.help')}</p>
          <div className="secret-fields">
            <label>
              {t('restore.device')}
              <select
                value={target}
                onChange={(event) => {
                  setTarget(event.target.value)
                }}
              >
                {devices.map((device) => (
                  <option key={device.udid} value={device.udid}>
                    {device.name} ({device.about})
                  </option>
                ))}
              </select>
            </label>
            {backup.encrypted && (
              <label>
                {t('backups.password')}
                <input
                  type="password"
                  autoComplete="off"
                  value={password}
                  onChange={(event) => {
                    setPassword(event.target.value)
                  }}
                />
              </label>
            )}
          </div>
          <div className="actions">
            <button type="button" onClick={() => dialog.current?.close()}>
              {t('action.cancel')}
            </button>
            <button
              className="primary"
              disabled={isLooking || target === '' || (backup.encrypted && password === '')}
            >
              {t(isLooking ? 'restore.looking' : 'restore.look')}
            </button>
          </div>
        </form>
      )}
      {plan && (
        <form
          onSubmit={(event) => {
            event.preventDefault()
            if (plan.token !== null) void restore(plan.token)
          }}
        >
          {!isFitting && <p>{t('restore.impossible', { name: plan.device })}</p>}
          {[...plan.problems, ...plan.warnings].length > 0 && (
            <ul className="doubts">
              {[...plan.problems, ...plan.warnings].map((text) => (
                <li key={text} className="caution">
                  <WarningIcon aria-hidden />
                  {text}
                </li>
              ))}
            </ul>
          )}
          {isFitting && (
            <>
              <p>
                {t('restore.impact', {
                  name: plan.device,
                  about: `${plan.model}, ${plan.masked_id}`,
                  when: moment(backup.started),
                  size: bytes(backup.bytes),
                })}
              </p>
              <ul className="impact">
                <li>{t('restore.impact.newer')}</li>
                <li>{t('restore.impact.find')}</li>
                <li>{t('restore.impact.cable')}</li>
              </ul>
              <div className="secret-fields">
                <label>
                  {t('restore.name', { name: plan.device })}
                  <input
                    autoComplete="off"
                    spellCheck={false}
                    value={name}
                    onChange={(event) => {
                      setName(event.target.value)
                    }}
                  />
                </label>
              </div>
            </>
          )}
          <div className="actions">
            <button type="button" autoFocus onClick={() => dialog.current?.close()}>
              {t('action.cancel')}
            </button>
            {isFitting && (
              <button className="danger" disabled={busy || name.trim() !== plan.device.trim()}>
                {t('restore.go')}
              </button>
            )}
          </div>
        </form>
      )}
    </dialog>
  )
}
