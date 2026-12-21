import { DeviceMobileIcon, DeviceTabletIcon, GearSixIcon } from '@phosphor-icons/react'
import { useEffect, useState } from 'react'
import type { ConnectedDevice } from './bindings/ConnectedDevice'
import { t } from './messages'
import { useService } from './service'
import { useSettings } from './settings'
import { DevicePage } from './ui/DevicePage'
import { EmptyPage } from './ui/EmptyPage'
import { SettingsPage } from './ui/SettingsPage'
import { TransferStrip } from './ui/TransferStrip'
import { TrustBadge } from './ui/TrustBadge'

type Page = 'device' | 'settings'

export function App() {
  const service = useService()
  const [page, setPage] = useState<Page>('device')
  const [chosen, setChosen] = useState<string>()
  const { settings, error, save } = useSettings(service.state === 'connected')

  useEffect(() => {
    if (!settings) return
    const root = document.documentElement
    root.dataset['theme'] = settings.theme
    root.style.setProperty('--hue', String(settings.accent_hue))
  }, [settings])

  if (service.state !== 'connected') {
    return (
      <main className="notice" aria-live="polite">
        {service.state === 'connecting' ? (
          <p>{t('service.connecting')}</p>
        ) : (
          <>
            <h1>{t('service.lost')}</h1>
            <p>{service.message}</p>
            <p>{t('service.lost.help')}</p>
          </>
        )}
      </main>
    )
  }

  const { snapshot } = service
  // Falls back when the chosen device leaves, and returns to it when it comes back.
  const device = snapshot.connected.find((d) => d.udid === chosen) ?? snapshot.connected[0]

  return (
    <>
      <header>
        <nav className="shelf" aria-label={t('nav.devices')}>
          {snapshot.connected.length === 0 && <span className="quiet">{t('nav.none')}</span>}
          {snapshot.connected.map((d) => (
            <DeviceTab
              key={d.udid}
              device={d}
              selected={page === 'device' && d.udid === device?.udid}
              onSelect={() => {
                setChosen(d.udid)
                setPage('device')
              }}
            />
          ))}
        </nav>
        {snapshot.simulated && <strong className="simulated">{t('simulated')}</strong>}
        <nav aria-label={t('nav.main')}>
          {page === 'settings' ? (
            <button
              className="plain"
              onClick={() => {
                setPage('device')
              }}
            >
              <DeviceMobileIcon aria-hidden />
              {t('nav.device')}
            </button>
          ) : (
            <button
              className="plain"
              onClick={() => {
                setPage('settings')
              }}
            >
              <GearSixIcon aria-hidden />
              {t('nav.settings')}
            </button>
          )}
        </nav>
      </header>
      <main>
        {page === 'settings' ? (
          <SettingsPage settings={settings} error={error} onSave={save} />
        ) : device ? (
          <DevicePage key={device.udid} device={device} snapshot={snapshot} />
        ) : (
          <EmptyPage bus={snapshot.bus} remembered={snapshot.remembered} />
        )}
      </main>
      <TransferStrip snapshot={snapshot} />
    </>
  )
}

function DeviceTab(props: { device: ConnectedDevice; selected: boolean; onSelect: () => void }) {
  const { device } = props
  const Icon = device.facts?.product_type.startsWith('iPad') ? DeviceTabletIcon : DeviceMobileIcon
  return (
    <button className="tab" aria-current={props.selected} onClick={props.onSelect}>
      <Icon aria-hidden size={22} />
      <span className="tab-name">{device.facts?.name ?? t('unnamed')}</span>
      {!device.facts && <span className="quiet">{device.masked_id}</span>}
      <TrustBadge trust={device.trust} />
    </button>
  )
}
