import {
  ArrowsLeftRightIcon,
  ClipboardTextIcon,
  DeviceMobileIcon,
  DeviceTabletIcon,
  FoldersIcon,
  GearSixIcon,
  HardDrivesIcon,
  ImagesIcon,
} from '@phosphor-icons/react'
import { useEffect, useState } from 'react'
import type { ConnectedDevice } from './bindings/ConnectedDevice'
import type { Filter } from './bindings/Filter'
import { t } from './messages'
import { useService, useWantedPage } from './service'
import { useSettings } from './settings'
import { Activity } from './ui/Activity'
import { LockedPage, useLock } from './ui/AppLock'
import { ClipboardPage } from './ui/ClipboardPage'
import { DevicePage } from './ui/DevicePage'
import { EmptyPage } from './ui/EmptyPage'
import { firstPhotos, PhotosPage } from './ui/PhotosPage'
import { SettingsPage } from './ui/SettingsPage'
import { Mirror } from './ui/Mirror'
import { StoragePage } from './ui/StoragePage'
import { CopyStrip } from './ui/CopyStrip'
import { ExportStrip } from './ui/Export'
import { FilesPage, type Spots } from './ui/FilesPage'
import { LockingStrip, ScreenQuestion } from './ui/Handoff'
import { TransferStrip } from './ui/TransferStrip'
import { PairingQuestion, WirelessPage, useSending } from './ui/WirelessPage'
import { TrustBadge } from './ui/TrustBadge'

type Page = 'device' | 'photos' | 'clipboard' | 'storage' | 'files' | 'phones' | 'settings'

export function App() {
  const service = useService()
  const [page, setPage] = useState<Page>('device')
  const [spots, setSpots] = useState<Spots>()
  const [photos, setPhotos] = useState(firstPhotos)
  const [chosen, setChosen] = useState<string>()
  useWantedPage((wanted) => {
    if (wanted === 'clipboard' || wanted === 'phones' || wanted === 'storage') setPage(wanted)
  })
  const sending = useSending()
  const lock = useLock(service.state === 'connected')
  const { settings, error, save } = useSettings(service.state === 'connected')

  useEffect(() => {
    if (!settings) return
    const root = document.documentElement
    root.dataset['theme'] = settings.theme
    root.style.setProperty('--hue', String(settings.accent_hue))
  }, [settings])

  function browse(filter: Filter) {
    setPhotos((before) => ({ ...firstPhotos, size: before.size, filter }))
    setPage('photos')
  }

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

  if (lock.state === 'unknown') {
    return (
      <main className="notice" aria-live="polite">
        <p>{lock.failure ?? t('service.connecting')}</p>
      </main>
    )
  }
  if (lock.state === 'locked') return <LockedPage onOpen={lock.open} />

  const { snapshot } = service
  // Falls back when the chosen device leaves, and returns to it when it comes back.
  const device = snapshot.connected.find((d) => d.udid === chosen) ?? snapshot.connected[0]

  return (
    <>
      <header>
        <nav className="shelf" aria-label={t('nav.main')}>
          <button
            className="tab"
            aria-current={page === 'photos'}
            onClick={() => {
              setPage('photos')
            }}
          >
            <ImagesIcon aria-hidden size={22} />
            {t('nav.photos')}
          </button>
          <button
            className="tab"
            aria-current={page === 'clipboard'}
            onClick={() => {
              setPage('clipboard')
            }}
          >
            <ClipboardTextIcon aria-hidden size={22} />
            {t('nav.clipboard')}
          </button>
          <button
            className="tab"
            aria-current={page === 'storage'}
            onClick={() => {
              setPage('storage')
            }}
          >
            <HardDrivesIcon aria-hidden size={22} />
            {t('nav.storage')}
          </button>
          <button
            className="tab"
            aria-current={page === 'files'}
            onClick={() => {
              setPage('files')
            }}
          >
            <FoldersIcon aria-hidden size={22} />
            {t('nav.files')}
          </button>
          <button
            className="tab"
            aria-current={page === 'phones'}
            onClick={() => {
              setPage('phones')
            }}
          >
            <ArrowsLeftRightIcon aria-hidden size={22} />
            {t('nav.phones')}
          </button>
          {snapshot.connected.length === 0 && (
            <button
              className="tab"
              aria-current={page === 'device'}
              onClick={() => {
                setPage('device')
              }}
            >
              <DeviceMobileIcon aria-hidden size={22} />
              {t('nav.none')}
            </button>
          )}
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
        <Activity snapshot={snapshot} onOpen={setPage} />
        <button
          className="tab"
          aria-current={page === 'settings'}
          onClick={() => {
            setPage('settings')
          }}
        >
          <GearSixIcon aria-hidden size={22} />
          {t('nav.settings')}
        </button>
      </header>
      <main>
        {page === 'settings' ? (
          <SettingsPage
            settings={settings}
            desktop={snapshot.desktop}
            error={error}
            clipboard={snapshot.clipboard}
            lock={lock}
            devices={snapshot.remembered}
            onSave={save}
          />
        ) : page === 'photos' ? (
          <PhotosPage
            snapshot={snapshot}
            state={photos}
            onChange={(change) => {
              setPhotos((before) => ({ ...before, ...change }))
            }}
          />
        ) : page === 'clipboard' ? (
          <ClipboardPage
            state={snapshot.clipboard}
            settings={settings}
            phones={
              snapshot.wireless.state.state === 'on' &&
              snapshot.wireless.phones.some((phone) => phone.rights.get_clipboard)
            }
            onSave={save}
          />
        ) : page === 'storage' ? (
          <StoragePage
            snapshot={snapshot}
            settings={settings}
            saveError={error}
            onSave={save}
            onBrowse={browse}
          />
        ) : page === 'files' ? (
          <FilesPage snapshot={snapshot} spots={spots} onMove={setSpots} />
        ) : page === 'phones' ? (
          <>
            <WirelessPage
              wireless={snapshot.wireless}
              handoff={snapshot.handoff}
              sending={sending}
              saveError={error}
              clipboard={snapshot.clipboard}
              settings={settings}
              onSave={save}
            />
            <Mirror state={snapshot.mirror} />
          </>
        ) : device ? (
          <DevicePage
            key={device.udid}
            device={device}
            snapshot={snapshot}
            onBrowse={() => {
              browse({ ...firstPhotos.filter, device: device.udid })
            }}
          />
        ) : (
          <EmptyPage bus={snapshot.bus} remembered={snapshot.remembered} />
        )}
      </main>
      <TransferStrip snapshot={snapshot} />
      <ExportStrip state={snapshot.export} />
      <CopyStrip snapshot={snapshot} />
      <LockingStrip handoff={snapshot.handoff} />
      {snapshot.handoff.question && (
        <ScreenQuestion
          key={snapshot.handoff.question.id}
          handoff={snapshot.handoff}
          phones={snapshot.wireless.phones}
        />
      )}
      {snapshot.wireless.request && (
        <PairingQuestion
          key={snapshot.wireless.request.request}
          request={snapshot.wireless.request}
          phones={snapshot.wireless.phones}
        />
      )}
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
