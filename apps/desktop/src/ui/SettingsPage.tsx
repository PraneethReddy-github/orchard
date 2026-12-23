import { WarningIcon } from '@phosphor-icons/react'
import type { RememberedDevice } from '../bindings/RememberedDevice'
import { useEffect, useRef, useState } from 'react'
import type { ClipboardSettings } from '../bindings/ClipboardSettings'
import type { ClipboardState } from '../bindings/ClipboardState'
import type { DesktopSettings } from '../bindings/DesktopSettings'
import type { DesktopState } from '../bindings/DesktopState'
import type { Health } from '../bindings/Health'
import { count, duration } from '../format'
import { t } from '../messages'
import { type Lock, LockFields } from './AppLock'
import { CheckPanel } from './CheckPanel'
import { Integrations } from './Integrations'
import { call, failureText } from '../service'
import type { SettingsState } from '../settings'

const themes = ['system', 'light', 'dark'] as const
const accents = [
  [335, 'plum'],
  [25, 'coral'],
  [95, 'olive'],
  [160, 'green'],
  [215, 'blue'],
  [280, 'violet'],
] as const

export function SettingsPage(props: {
  settings: SettingsState['settings']
  desktop: DesktopState
  error: SettingsState['error']
  clipboard: ClipboardState
  lock: Lock
  devices: RememberedDevice[]
  onSave: SettingsState['save']
}) {
  const { settings, error, onSave } = props
  const [health, setHealth] = useState<Health>()

  useEffect(() => {
    call({ method: 'health' }).then(
      (reply) => {
        if (reply.kind === 'health') setHealth(reply.data)
      },
      // The page only loses its version line. A lost service is reported elsewhere.
      () => undefined,
    )
  }, [])

  return (
    <div className="settings">
      <h1>{t('nav.settings')}</h1>
      {error && (
        <p role="alert" className="error">
          {error}
        </p>
      )}
      {settings && (
        <>
          <fieldset>
            <legend>{t('settings.theme')}</legend>
            {themes.map((theme) => (
              <label key={theme}>
                <input
                  type="radio"
                  name="theme"
                  checked={settings.theme === theme}
                  onChange={() => {
                    onSave({ ...settings, theme })
                  }}
                />
                {t(`settings.theme.${theme}`)}
              </label>
            ))}
          </fieldset>
          <fieldset>
            <legend>{t('settings.accent')}</legend>
            <div className="hues">
              {accents.map(([hue, name]) => (
                <input
                  key={hue}
                  type="radio"
                  name="accent"
                  className={`hue hue-${String(hue)}`}
                  aria-label={t(`accent.${name}`)}
                  title={t(`accent.${name}`)}
                  checked={settings.accent_hue === hue}
                  onChange={() => {
                    onSave({ ...settings, accent_hue: hue })
                  }}
                />
              ))}
            </div>
          </fieldset>
          <DesktopFields
            settings={settings.desktop}
            state={props.desktop}
            onSave={(desktop) => {
              onSave({ ...settings, desktop })
            }}
          />
          <LockWithFields
            settings={settings.desktop}
            devices={props.devices}
            onSave={(desktop) => {
              onSave({ ...settings, desktop })
            }}
          />
          <fieldset className="stacked">
            <legend>{t('settings.imports')}</legend>
            <NumberField
              label={t('settings.imports.speed')}
              range={[0, 10000]}
              value={settings.imports.max_speed}
              onSave={(max_speed) => {
                onSave({ ...settings, imports: { max_speed } })
              }}
            />
          </fieldset>
          <ClipboardFields
            clipboard={settings.clipboard}
            state={props.clipboard}
            onSave={(clipboard) => {
              onSave({ ...settings, clipboard })
            }}
          />
        </>
      )}
      <LockFields lock={props.lock} />
      <Pictures />
      <Integrations />
      <CheckPanel />
      {health && (
        <section>
          <h2>{t('settings.service')}</h2>
          <p className="quiet">
            {t('settings.service.version', {
              version: health.version,
              duration: duration(health.uptime_seconds),
            })}
          </p>
        </section>
      )}
    </div>
  )
}

function Pictures() {
  const [text, setText] = useState<string>()
  return (
    <fieldset className="stacked">
      <legend>{t('pictures.title')}</legend>
      <p className="quiet">{t('pictures.help')}</p>
      <button
        className="inline"
        onClick={() => {
          call({ method: 'clear_pictures' }).then(
            () => {
              setText(t('pictures.done'))
            },
            (reason: unknown) => {
              setText(failureText(reason))
            },
          )
        }}
      >
        {t('pictures.clear')}
      </button>
      <p role="status">{text}</p>
    </fieldset>
  )
}

function DesktopFields(props: {
  settings: DesktopSettings
  state: DesktopState
  onSave: (settings: DesktopSettings) => void
}) {
  const { settings, state, onSave } = props
  const parts = [
    ['tray', state.no_tray],
    ['notifications', state.no_notifications],
    ['shortcuts', state.no_shortcuts],
    ['start_with_session', false],
    ['file_managers', false],
  ] as const
  return (
    <fieldset className="stacked">
      <legend>{t('settings.desktop')}</legend>
      {parts.map(([part, isMissing]) => (
        <div key={part}>
          <label>
            <input
              type="checkbox"
              checked={settings[part]}
              onChange={(event) => {
                onSave({ ...settings, [part]: event.target.checked })
              }}
            />
            {t(`settings.desktop.${part}`)}
          </label>
          {settings[part] && isMissing && (
            <p className="caution" role="status">
              <WarningIcon aria-hidden />
              {t(`settings.desktop.${part}.missing`)}
            </p>
          )}
          {part === 'file_managers' && settings.file_managers && (
            <p className="quiet">{t('settings.desktop.file_managers.help')}</p>
          )}
          {part === 'shortcuts' && settings.shortcuts && !isMissing && (
            <p className="quiet">{t('settings.desktop.shortcuts.help')}</p>
          )}
        </div>
      ))}
    </fieldset>
  )
}

function LockWithFields(props: {
  settings: DesktopSettings
  devices: RememberedDevice[]
  onSave: (settings: DesktopSettings) => void
}) {
  const { settings, devices, onSave } = props
  return (
    <fieldset className="stacked">
      <legend>{t('lockwith.title')}</legend>
      <label>
        {t('lockwith.device')}{' '}
        <select
          value={settings.lock_with ?? ''}
          onChange={(event) => {
            onSave({ ...settings, lock_with: event.target.value || null })
          }}
        >
          <option value="">{t('lockwith.none')}</option>
          {devices.map((device) => (
            <option key={device.udid} value={device.udid}>
              {device.name}
            </option>
          ))}
        </select>
      </label>
      {settings.lock_with !== null && (
        <label>
          {t('lockwith.after')}{' '}
          <select
            value={settings.lock_after}
            onChange={(event) => {
              onSave({ ...settings, lock_after: Number(event.target.value) })
            }}
          >
            {[10, 30, 60, 300].map((seconds) => (
              <option key={seconds} value={seconds}>
                {duration(seconds)}
              </option>
            ))}
          </select>
        </label>
      )}
      <p className="quiet">{t('lockwith.help')}</p>
    </fieldset>
  )
}

function ClipboardFields(props: {
  clipboard: ClipboardSettings
  state: ClipboardState
  onSave: (clipboard: ClipboardSettings) => void
}) {
  const { clipboard, state, onSave } = props
  const confirm = useRef<HTMLDialogElement>(null)
  return (
    <fieldset className="stacked">
      <legend>{t('settings.clipboard')}</legend>
      <label>
        <input
          type="checkbox"
          checked={clipboard.history}
          onChange={(event) => {
            // Turning it off removes every entry, so that is asked first.
            if (!event.target.checked && state.entries > 0) confirm.current?.showModal()
            else onSave({ ...clipboard, history: event.target.checked })
          }}
        />
        {t('settings.clipboard.on')}
      </label>
      <dialog ref={confirm} aria-labelledby="stop-title">
        <h2 id="stop-title">{t('settings.clipboard.off.title')}</h2>
        <p>{t('settings.clipboard.off.help', { count: count(state.entries) })}</p>
        <form method="dialog" className="actions">
          <button>{t('action.cancel')}</button>
          <button
            className="danger"
            onClick={() => {
              onSave({ ...clipboard, history: false })
            }}
          >
            {t('settings.clipboard.off.confirm')}
          </button>
        </form>
      </dialog>
      {clipboard.history && (
        <>
          <label>
            <input
              type="checkbox"
              checked={clipboard.persist}
              onChange={(event) => {
                onSave({ ...clipboard, persist: event.target.checked })
              }}
            />
            {t('settings.clipboard.persist')}
          </label>
          <p className="quiet">{t('settings.clipboard.persist.help')}</p>
          {clipboard.persist && state.storage === 'failed' && (
            <p role="alert" className="error">
              {t('settings.clipboard.unsaved')}
            </p>
          )}
          <NumberField
            label={t('settings.clipboard.days')}
            range={[1, 365]}
            value={clipboard.days}
            onSave={(days) => {
              onSave({ ...clipboard, days })
            }}
          />
          <NumberField
            label={t('settings.clipboard.items')}
            range={[10, 2000]}
            value={clipboard.items}
            onSave={(items) => {
              onSave({ ...clipboard, items })
            }}
          />
          <p className="quiet">{t('settings.clipboard.apps')}</p>
        </>
      )}
    </fieldset>
  )
}

/** Saves a number once it is complete and allowed. */
function NumberField(props: {
  label: string
  range: [number, number]
  value: number
  onSave: (value: number) => void
}) {
  const { range, value } = props
  const [text, setText] = useState(String(value))
  const [least, most] = range
  return (
    <label>
      <input
        type="number"
        min={least}
        max={most}
        required
        value={text}
        onChange={(event) => {
          setText(event.target.value)
        }}
        onBlur={(event) => {
          const next = Number(text)
          if (!event.target.checkValidity() || !Number.isInteger(next)) setText(String(value))
          else if (next !== value) props.onSave(next)
        }}
      />
      {props.label}
    </label>
  )
}
