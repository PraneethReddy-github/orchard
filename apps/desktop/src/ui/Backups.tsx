import { CheckCircleIcon, LockSimpleIcon, WarningIcon } from '@phosphor-icons/react'
import { useEffect, useId, useRef, useState } from 'react'
import type { Backup } from '../bindings/Backup'
import type { BackupDifference } from '../bindings/BackupDifference'
import type { BackupEnd } from '../bindings/BackupEnd'
import type { BackupSettings } from '../bindings/BackupSettings'
import type { BackupTask } from '../bindings/BackupTask'
import type { Snapshot } from '../bindings/Snapshot'
import { bytes, count, moment } from '../format'
import { t } from '../messages'
import { call, chooseFolder, failureText } from '../service'
import type { SettingsState } from '../settings'
import { BackupProgress } from './BackupProgress'
import { InsideBackup } from './InsideBackup'
import { Problem } from './Problem'
import { RestoreDialog } from './RestoreDialog'
import { useRequests } from './useRequests'

const KEEP = [1, 2, 3, 5, 10]
const EVERY = [
  [1, 'backups.every.day'],
  [7, 'backups.every.week'],
  [30, 'backups.every.month'],
] as const

/** Whole devices, unlike the archives of single files on the same page. */
export function Backups(props: {
  snapshot: Snapshot
  settings: SettingsState['settings']
  saveError: SettingsState['error']
  onSave: SettingsState['save']
}) {
  const { snapshot, settings, onSave } = props
  const { folder, made, task, ended } = snapshot.backups
  const { busy, failure, setFailure, send } = useRequests()

  async function choose() {
    try {
      const path = await chooseFolder()
      if (path !== null) await send({ method: 'choose_backup_folder', params: { path } })
    } catch (reason) {
      setFailure({ code: 'internal', message: failureText(reason) })
    }
  }

  const ready = snapshot.connected.filter((d) => d.trust === 'trusted' && d.facts)
  const devices = ready.map((d) => ({
    udid: d.udid,
    name: d.facts?.name ?? '',
    about: `${d.facts?.product_type ?? ''}, ${d.masked_id}`,
    isHere: true,
  }))
  const others = made.map((b) => [b.udid, b.device] as const)
  // One that got a backup starts again, and may have none of its own.
  for (const [udid, end] of Object.entries(ended)) {
    if (end.work === 'restore') others.push([udid, end.device])
  }
  if (task?.work === 'restore') {
    const known = snapshot.remembered.find((d) => d.udid === task.udid)
    others.push([task.udid, known?.name ?? ''])
  }
  for (const [udid, name] of others) {
    if (!devices.some((d) => d.udid === udid))
      devices.push({ udid, name, about: '', isHere: false })
  }

  return (
    <section className="backups" aria-labelledby="backups-title">
      <h2 id="backups-title" className="headline">
        {t('backups.title')}
      </h2>
      <p className="quiet">{t('backups.help')}</p>
      {folder && (
        <p className="path" title={folder.path}>
          {folder.path}
          {!folder.problem && (
            <span className="quiet"> {t('backups.free', { free: bytes(folder.free) })}</span>
          )}
        </p>
      )}
      <Problem text={failure?.message ?? folder?.problem ?? props.saveError} />
      <button
        className={folder ? 'inline' : undefined}
        disabled={busy || task !== null}
        onClick={() => void choose()}
      >
        {t(folder ? 'backups.folder.change' : 'backups.folder')}
      </button>
      {folder && settings && (
        <Rules
          rules={settings.backups}
          onSave={(backups) => {
            onSave({ ...settings, backups })
          }}
        />
      )}
      {folder && devices.length === 0 && <p className="quiet">{t('backups.none.devices')}</p>}
      {folder && devices.length > 0 && (
        <div className="pair">
          {devices.map((device) => (
            <Device
              key={device.udid}
              {...device}
              isPlugged={snapshot.connected.some((d) => d.udid === device.udid)}
              made={made.filter((b) => b.udid === device.udid)}
              targets={devices.filter((d) => d.isHere)}
              task={task?.udid === device.udid ? task : null}
              ended={ended[device.udid]}
              isBlocked={task !== null || folder.problem !== null}
            />
          ))}
        </div>
      )}
    </section>
  )
}

function Rules(props: { rules: BackupSettings; onSave: (rules: BackupSettings) => void }) {
  const { rules, onSave } = props
  const number = (value: string) => (value === '' ? null : Number(value))
  const { keep, every_days: every } = rules
  // A number that another program chose has to show as well.
  const isOther = every !== null && EVERY.every(([days]) => days !== every)
  return (
    <>
      <div className="rules">
        <label>
          {t('backups.keep')}
          <select
            value={keep ?? ''}
            onChange={(event) => {
              onSave({ ...rules, keep: number(event.target.value) })
            }}
          >
            <option value="">{t('backups.keep.all')}</option>
            {[...new Set([...KEEP, ...(keep ? [keep] : [])])].map((n) => (
              <option key={n} value={n}>
                {t('backups.keep.some', { count: count(n) })}
              </option>
            ))}
          </select>
        </label>
        <label>
          {t('backups.every')}
          <select
            value={every ?? ''}
            onChange={(event) => {
              onSave({ ...rules, every_days: number(event.target.value) })
            }}
          >
            <option value="">{t('backups.every.never')}</option>
            {EVERY.map(([days, text]) => (
              <option key={days} value={days}>
                {t(text)}
              </option>
            ))}
            {isOther && (
              <option value={every}>{t('backups.every.days', { count: count(every) })}</option>
            )}
          </select>
        </label>
      </div>
      {keep !== null && <p className="quiet">{t('backups.keep.help')}</p>}
      {every !== null && <p className="quiet">{t('backups.every.help')}</p>}
    </>
  )
}

function Device(props: {
  udid: string
  name: string
  /** Connected and ready for a backup. */
  isHere: boolean
  isPlugged: boolean
  made: Backup[]
  /** What can get a backup. */
  targets: { udid: string; name: string; about: string }[]
  task: BackupTask | null
  ended: BackupEnd | undefined
  /** Something else runs, or the folder cannot be used. */
  isBlocked: boolean
}) {
  const { udid, name, isHere, isPlugged, made, targets, task, ended, isBlocked } = props
  const { busy, failure, setFailure, send } = useRequests()
  const confirm = useRef<HTMLDialogElement>(null)
  const [inside, setInside] = useState<Backup>()
  const [restored, setRestored] = useState<Backup>()
  const isQuestion = failure?.code === 'needs_confirmation'

  useEffect(() => {
    if (isQuestion) confirm.current?.showModal()
  }, [isQuestion])

  const start = (confirmed: boolean) =>
    void send({ method: 'start_backup', params: { udid, confirmed } })
  // The service never deletes this one.
  const kept = made.find((b) => !b.checked?.damaged) ?? made[0]
  return (
    <section aria-label={name}>
      <div>
        <h3 className="headline">{name}</h3>
        {!isHere && <p className="quiet">{t(isPlugged ? 'backups.shut' : 'backups.away')}</p>}
      </div>
      {!isQuestion && <Problem text={failure?.message ?? ended?.problem} />}
      {ended?.work === 'restore' && ended.problem === null && (
        <p role="status">{t('restore.done')}</p>
      )}
      {task ? (
        <BackupProgress task={task} />
      ) : (
        isHere && (
          <button
            className="primary"
            disabled={busy || isBlocked}
            onClick={() => {
              start(false)
            }}
          >
            {t('backups.make')}
          </button>
        )
      )}
      {isHere && !task && (
        // A quick task can begin and end between two states that arrive here.
        <Encryption key={ended?.at ?? 0} udid={udid} name={name} isBlocked={isBlocked} />
      )}
      {made.length === 0 && !task && <p className="quiet">{t('backups.none')}</p>}
      <ul className="made">
        {made.map((backup, index) => (
          <Made
            key={backup.id}
            backup={backup}
            isShared={new Set(made.map((b) => b.computer?.id)).size > 1}
            before={made[index + 1]}
            isKept={backup === kept}
            isBlocked={busy || isBlocked}
            onLook={() => {
              setInside(backup)
            }}
            onRestore={
              targets.length > 0
                ? () => {
                    setRestored(backup)
                  }
                : undefined
            }
          />
        ))}
      </ul>
      {restored && (
        <RestoreDialog
          backup={restored}
          devices={targets}
          onClose={() => {
            setRestored(undefined)
          }}
        />
      )}
      {inside && (
        <InsideBackup
          backup={inside}
          task={task}
          ended={ended}
          isBlocked={isBlocked}
          onClose={() => {
            setInside(undefined)
          }}
        />
      )}
      <dialog
        ref={confirm}
        aria-labelledby={`small-${udid}`}
        onClose={() => {
          setFailure(undefined)
        }}
      >
        <h2 id={`small-${udid}`}>{t('backups.anyway')}</h2>
        <p>{failure?.message}</p>
        <div className="actions">
          <button onClick={() => confirm.current?.close()}>{t('action.cancel')}</button>
          <button
            className="primary"
            onClick={() => {
              confirm.current?.close()
              start(true)
            }}
          >
            {t('backups.anyway.go')}
          </button>
        </div>
      </dialog>
    </section>
  )
}

function Made(props: {
  backup: Backup
  /** Several computers keep backups of this device here. */
  isShared: boolean
  before: Backup | undefined
  isKept: boolean
  isBlocked: boolean
  onLook: () => void
  onRestore: (() => void) | undefined
}) {
  const { backup, isShared, before, isKept, isBlocked, onLook, onRestore } = props
  const { udid, id, checked, absent } = backup
  const { failure, setFailure, send } = useRequests()
  const [difference, setDifference] = useState<BackupDifference>()
  const confirm = useRef<HTMLDialogElement>(null)
  const title = useId()
  const when = moment(backup.started)

  async function compare(old: string) {
    try {
      const reply = await call({ method: 'compare_backups', params: { udid, old, new: id } })
      if (reply.kind === 'backup_difference') setDifference(reply.data)
    } catch (reason) {
      setFailure({ code: 'internal', message: failureText(reason) })
    }
  }

  return (
    <li>
      <b>{when}</b>
      <span className="quiet">
        {[
          t('backups.size', { size: bytes(backup.bytes), new: bytes(backup.new_bytes) }),
          t('backups.version', { version: backup.os_version }),
          backup.encrypted && t('backups.encrypted'),
          isShared && backup.computer && t('backups.computer', { name: backup.computer.name }),
        ]
          .filter(Boolean)
          .join(' · ')}
      </span>
      {checked && checked.damaged === 0 && (
        <span className="fact">
          <CheckCircleIcon aria-hidden className="good" />
          {t('backups.sound', { when: moment(checked.at) })}
        </span>
      )}
      {checked && checked.damaged > 0 && (
        <span className="caution">
          <WarningIcon aria-hidden />
          {t('backups.damaged', { count: count(checked.damaged) })}
        </span>
      )}
      {absent !== null && absent > 0 && (
        <span className="quiet">{t('backups.absent', { count: count(absent) })}</span>
      )}
      {difference && (
        <span role="status">
          {t('backups.since', {
            added: count(difference.added),
            added_size: bytes(difference.added_bytes),
            changed: count(difference.changed),
            changed_size: bytes(difference.changed_bytes),
            removed: count(difference.removed),
          })}
        </span>
      )}
      <Problem text={failure?.message} />
      <div className="actions start">
        <button
          className="inline"
          aria-label={t('inside.look.of', { when })}
          disabled={isBlocked}
          onClick={onLook}
        >
          {t('inside.look')}
        </button>
        <button
          className="inline"
          aria-label={t('backups.check.of', { when })}
          disabled={isBlocked}
          onClick={() => void send({ method: 'check_backup', params: { udid, id } })}
        >
          {t('backups.check')}
        </button>
        {before && (
          <button
            className="inline"
            aria-label={t('backups.compare.of', { when })}
            disabled={isBlocked}
            onClick={() => void compare(before.id)}
          >
            {t('backups.compare')}
          </button>
        )}
        {onRestore && (
          <button
            className="inline"
            aria-label={t('restore.of', { when })}
            disabled={isBlocked}
            onClick={onRestore}
          >
            {t('restore.open')}
          </button>
        )}
        {!isKept && (
          <button
            className="inline"
            aria-label={t('backups.remove.of', { when })}
            disabled={isBlocked}
            onClick={() => confirm.current?.showModal()}
          >
            {t('backups.remove')}
          </button>
        )}
      </div>
      <dialog ref={confirm} aria-labelledby={title}>
        <form method="dialog">
          <h2 id={title}>{t('backups.remove.title', { when })}</h2>
          <p>{t('backups.remove.help')}</p>
          <div className="actions">
            <button>{t('action.cancel')}</button>
            <button
              className="danger"
              onClick={() => void send({ method: 'remove_backup', params: { udid, id } })}
            >
              {t('backups.remove')}
            </button>
          </div>
        </form>
      </dialog>
    </li>
  )
}

/** Mounted again after every task, so that it asks the device anew. */
function Encryption(props: { udid: string; name: string; isBlocked: boolean }) {
  const { udid, name, isBlocked } = props
  const [isOn, setIsOn] = useState<boolean>()
  const [password, setPassword] = useState('')
  const [again, setAgain] = useState('')
  const { busy, failure, send } = useRequests()
  const dialog = useRef<HTMLDialogElement>(null)

  useEffect(() => {
    let isCurrent = true
    call({ method: 'backup_encryption', params: { udid } }).then(
      (reply) => {
        if (isCurrent && reply.kind === 'backup_encryption') setIsOn(reply.data)
      },
      // Without an answer the page says nothing about it. A backup still tells.
      () => undefined,
    )
    return () => {
      isCurrent = false
    }
  }, [udid])

  if (isOn === undefined) return null
  const differs = !isOn && again !== '' && password !== again
  return (
    <div>
      <p className={isOn ? 'fact' : 'quiet'}>
        {isOn && <LockSimpleIcon aria-hidden />}
        {t(isOn ? 'backups.locked' : 'backups.open')}
      </p>
      <Problem text={failure?.message} />
      <button
        className="inline"
        disabled={isBlocked || busy}
        onClick={() => dialog.current?.showModal()}
      >
        {t(isOn ? 'backups.unprotect' : 'backups.protect')}
      </button>
      <dialog
        ref={dialog}
        aria-labelledby={`password-${udid}`}
        onClose={() => {
          setPassword('')
          setAgain('')
        }}
      >
        <form
          onSubmit={(event) => {
            event.preventDefault()
            void send({ method: 'protect_backups', params: { udid, password, on: !isOn } })
            dialog.current?.close()
          }}
        >
          <h2 id={`password-${udid}`}>
            {t(isOn ? 'backups.unprotect.title' : 'backups.protect.title', { name })}
          </h2>
          <p>{t(isOn ? 'backups.unprotect.help' : 'backups.protect.help')}</p>
          <div className="secret-fields">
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
            {!isOn && (
              <label>
                {t('backups.password.again')}
                <input
                  type="password"
                  autoComplete="off"
                  value={again}
                  onChange={(event) => {
                    setAgain(event.target.value)
                  }}
                />
              </label>
            )}
            {differs && (
              <span role="alert" className="caution">
                <WarningIcon aria-hidden />
                {t('backups.password.differ')}
              </span>
            )}
          </div>
          <div className="actions">
            <button type="button" onClick={() => dialog.current?.close()}>
              {t('action.cancel')}
            </button>
            <button className="primary" disabled={password === '' || (!isOn && password !== again)}>
              {t(isOn ? 'backups.password.remove' : 'backups.password.set')}
            </button>
          </div>
        </form>
      </dialog>
    </div>
  )
}
