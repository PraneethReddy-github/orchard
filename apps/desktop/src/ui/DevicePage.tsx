import { useRef, useState, type ReactNode } from 'react'
import type { ConnectedDevice } from '../bindings/ConnectedDevice'
import type { Facts } from '../bindings/Facts'
import type { Reading } from '../bindings/Reading'
import type { Request } from '../bindings/Request'
import type { Snapshot } from '../bindings/Snapshot'
import { bytes, mask, percent } from '../format'
import { t } from '../messages'
import { call, failureText } from '../service'
import { DeviceFigure } from './DeviceFigure'
import { DeviceTools } from './DeviceTools'
import { ImportPanel } from './ImportPanel'
import { TrustBadge, trustIcons } from './TrustBadge'

export function DevicePage(props: {
  device: ConnectedDevice
  snapshot: Snapshot
  onBrowse: () => void
}) {
  const { device, snapshot } = props
  const { facts, trust } = device
  const [busy, setBusy] = useState(false)
  const [error, setError] = useState<string>()
  const confirm = useRef<HTMLDialogElement>(null)
  const name = facts?.name ?? t('unnamed')

  async function send(request: Request) {
    setBusy(true)
    setError(undefined)
    try {
      await call(request)
    } catch (reason) {
      setError(failureText(reason))
    } finally {
      setBusy(false)
    }
  }

  const total = known(facts?.capacity_bytes)
  const free = known(facts?.free_bytes)
  const used = total && free !== undefined ? Math.min(1, Math.max(0, 1 - free / total)) : undefined

  return (
    <div className="device">
      <figure>
        <DeviceFigure
          tablet={facts?.product_type.startsWith('iPad') ?? false}
          used={used}
          icon={trustIcons[trust]}
        />
        {total !== undefined && free !== undefined && used !== undefined && (
          <figcaption>
            <b>{t('fact.storage', { free: bytes(free), total: bytes(total) })}</b>
            <span>{t('fact.storage.used', { percent: percent(used) })}</span>
          </figcaption>
        )}
      </figure>

      <section>
        <h1>{name}</h1>
        <div aria-live="polite">
          <TrustBadge trust={trust} />
          {trust !== 'trusted' && <p className="lead">{t(`help.${trust}`)}</p>}
          {error && (
            <p role="alert" className="error">
              {error}
            </p>
          )}
        </div>

        {(trust === 'untrusted' || trust === 'denied') && (
          <button
            className="primary"
            disabled={busy}
            onClick={() => void send({ method: 'request_trust', params: { udid: device.udid } })}
          >
            {busy ? t('action.asking') : t('action.trust')}
          </button>
        )}
        {trust === 'unreachable' && (
          <button
            className="primary"
            disabled={busy}
            onClick={() => void send({ method: 'refresh' })}
          >
            {t('action.retry')}
          </button>
        )}

        {trust === 'trusted' && (
          <ImportPanel udid={device.udid} snapshot={snapshot} onBrowse={props.onBrowse} />
        )}

        {facts && <FactList device={device} facts={facts} />}

        {trust === 'trusted' && <DeviceTools udid={device.udid} />}

        {trust === 'trusted' && (
          <button className="plain" onClick={() => confirm.current?.showModal()}>
            {t('action.forget')}
          </button>
        )}
        <dialog ref={confirm} aria-labelledby="forget-title">
          <form method="dialog">
            <h2 id="forget-title">{t('action.forget.confirm', { name })}</h2>
            <p>{t('action.forget.help')}</p>
            <div className="actions">
              <button>{t('action.cancel')}</button>
              <button
                className="danger"
                onClick={() => void send({ method: 'forget', params: { udid: device.udid } })}
              >
                {t('action.forget')}
              </button>
            </div>
          </form>
        </dialog>
      </section>
    </div>
  )
}

function FactList({ device, facts }: { device: ConnectedDevice; facts: Facts }) {
  const { battery } = facts
  const charging = known(battery.charging)
  const number = new Intl.NumberFormat()
  return (
    <dl>
      <Fact label={t('fact.battery')}>
        {show(battery.percent, (v) => percent(v / 100))}
        {charging && `, ${t('fact.charging')}`}
      </Fact>
      <Fact label={t('fact.health')}>
        {show(battery.health_percent, (v) =>
          t('fact.health.estimated', { value: percent(v / 100) }),
        )}
      </Fact>
      <Fact label={t('fact.cycles')}>{show(battery.cycles, (v) => number.format(v))}</Fact>
      <Fact label={t('fact.version')}>{facts.os_version}</Fact>
      <Fact label={t('fact.model')}>{facts.product_type}</Fact>
      <Fact label={t('fact.link')}>{t(`link.${device.link}`)}</Fact>
      <Fact label={t('fact.serial')}>
        {show(facts.serial, (v) => (
          <Secret value={v} masked={mask(v)} label={t('fact.serial')} />
        ))}
      </Fact>
      <Fact label={t('fact.id')}>
        <Secret value={device.udid} masked={device.masked_id} label={t('fact.id')} />
      </Fact>
    </dl>
  )
}

function Fact({ label, children }: { label: string; children: ReactNode }) {
  return (
    <div>
      <dt>{label}</dt>
      <dd>{children}</dd>
    </div>
  )
}

function Secret(props: { value: string; masked: string; label: string }) {
  const [shown, setShown] = useState(false)
  const action = shown ? t('fact.hide') : t('fact.reveal')
  return (
    <>
      <span className="secret">{shown ? props.value : props.masked}</span>
      <button
        className="inline"
        aria-label={`${action}: ${props.label}`}
        onClick={() => {
          setShown(!shown)
        }}
      >
        {action}
      </button>
    </>
  )
}

function known<T>(reading: Reading<T> | undefined): T | undefined {
  return reading?.state === 'known' ? reading.value : undefined
}

function show<T>(reading: Reading<T>, format: (value: T) => ReactNode): ReactNode {
  if (reading.state === 'known') return format(reading.value)
  return <span className="quiet">{t(`fact.${reading.state}`)}</span>
}
