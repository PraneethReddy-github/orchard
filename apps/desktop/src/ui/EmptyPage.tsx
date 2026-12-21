import { PlugsIcon, WarningCircleIcon } from '@phosphor-icons/react'
import { useState } from 'react'
import type { Bus } from '../bindings/Bus'
import type { RememberedDevice } from '../bindings/RememberedDevice'
import { ago } from '../format'
import { t } from '../messages'
import { call, failureText } from '../service'
import { DeviceFigure } from './DeviceFigure'

export function EmptyPage(props: { bus: Bus; remembered: RememberedDevice[] }) {
  const { bus, remembered } = props
  const [now] = useState(() => Date.now())
  const [error, setError] = useState<string>()

  function forget(udid: string) {
    setError(undefined)
    call({ method: 'forget', params: { udid } }).catch((reason: unknown) => {
      setError(failureText(reason))
    })
  }

  return (
    <div className="device">
      <figure>
        <DeviceFigure
          tablet={false}
          icon={bus.state === 'offline' ? WarningCircleIcon : PlugsIcon}
        />
      </figure>
      <section>
        <div aria-live="polite">
          {bus.state === 'offline' ? (
            <>
              <h1>{t('bus.offline')}</h1>
              <p className="lead">{t('bus.offline.help')}</p>
              <p className="quiet">{t('bus.offline.reason', { reason: bus.reason })}</p>
            </>
          ) : bus.state === 'starting' ? (
            <h1>{t('bus.starting')}</h1>
          ) : (
            <h1>{t('empty.title')}</h1>
          )}
        </div>
        {bus.state === 'online' && (
          <ol className="steps">
            <li>{t('empty.step1')}</li>
            <li>{t('empty.step2')}</li>
            <li>{t('empty.step3')}</li>
          </ol>
        )}
        {error && (
          <p role="alert" className="error">
            {error}
          </p>
        )}
        {remembered.length > 0 && (
          <>
            <h2>{t('known.title')}</h2>
            <ul className="known">
              {remembered.map((device) => (
                <li key={device.udid}>
                  <span>
                    <b>{device.name}</b>
                    <span className="quiet">
                      {t('known.seen', { when: ago(device.last_seen, now) })}
                    </span>
                  </span>
                  <button
                    className="plain"
                    aria-label={`${t('known.forget')}: ${device.name}`}
                    onClick={() => {
                      forget(device.udid)
                    }}
                  >
                    {t('known.forget')}
                  </button>
                </li>
              ))}
            </ul>
          </>
        )}
      </section>
    </div>
  )
}
