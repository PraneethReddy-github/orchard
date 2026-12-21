import { useEffect, useState } from 'react'
import type { Health } from '../bindings/Health'
import { duration } from '../format'
import { t } from '../messages'
import { CheckPanel } from './CheckPanel'
import { call } from '../service'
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
  error: SettingsState['error']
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
        </>
      )}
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
