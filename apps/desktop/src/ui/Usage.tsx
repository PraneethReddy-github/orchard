import { WarningIcon } from '@phosphor-icons/react'
import { useEffect, useRef, useState } from 'react'
import type { DriveSpace } from '../bindings/DriveSpace'
import type { Filter } from '../bindings/Filter'
import type { PlaceUsage } from '../bindings/PlaceUsage'
import type { SameFiles } from '../bindings/SameFiles'
import type { Share } from '../bindings/Share'
import type { UsageReport } from '../bindings/UsageReport'
import { bytes, count, day } from '../format'
import { everything } from '../gallery'
import { t } from '../messages'
import { call, failureText } from '../service'

/** An import changes the catalog several times a second. */
const PAUSE = 1500

/** What uses the space on every device and in every archive. Shows, and removes nothing. */
export function Usage(props: {
  /** Changes when files were found or saved. */
  revision: number
  /** Drives of archives that are connected, as measured last. */
  drives: DriveSpace[]
  onBrowse: (filter: Filter) => void
}) {
  const { revision, drives, onBrowse } = props
  const connected = drives.map((d) => d.archive).join(' ')
  const [again, setAgain] = useState(0)
  const reads = useRef({ at: 0, asked: 0, shown: 0 })
  const [report, setReport] = useState<UsageReport>()
  const [error, setError] = useState<string>()

  useEffect(() => {
    const known = reads.current
    async function read() {
      known.at = Date.now()
      const number = ++known.asked
      try {
        const reply = await call({ method: 'usage' })
        // An answer that was overtaken by a later one is out of date.
        if (reply.kind !== 'usage' || number < known.shown) return
        known.shown = number
        setReport(reply.data)
        setError(undefined)
      } catch (reason) {
        if (number > known.shown) setError(failureText(reason))
      }
    }
    // Changes only move the next read up to its time, so that they never put it off.
    const timer = setTimeout(() => void read(), Math.max(0, known.at + PAUSE - Date.now()))
    return () => {
      clearTimeout(timer)
    }
  }, [revision, connected, again])

  if (error) {
    return (
      <p role="alert" className="error">
        {error}
      </p>
    )
  }
  if (!report || report.devices.length + report.archives.length === 0) return null
  return (
    <section className="usage" aria-labelledby="usage-title">
      <h2 id="usage-title" className="headline">
        {t('usage.title')}
      </h2>
      <div className="places">
        {report.devices.map((place) => (
          <Place key={place.id} place={place} name={place.name} onBrowse={onBrowse} />
        ))}
        {report.archives.map((place) => (
          <Place
            key={place.id}
            place={place}
            name={place.name.split('/').at(-1) ?? place.name}
            drive={drives.find((d) => d.archive === place.id)}
            onLook={() => {
              setAgain((n) => n + 1)
            }}
          />
        ))}
      </div>
    </section>
  )
}

function Place(props: {
  place: PlaceUsage
  name: string
  /** Only for devices, because the photos page cannot show one archive alone. */
  onBrowse?: (filter: Filter) => void
  drive?: DriveSpace | undefined
  /** Looks for the drive again. */
  onLook?: () => void
}) {
  const { place, name, onBrowse, drive, onLook } = props
  const { scan } = place
  const { usage, history } = place
  const now = drive?.space ?? history.at(-1)
  const first = history[0]
  const used = now && now.total - now.free
  const grown =
    now && first && first !== now ? now.total - now.free - (first.total - first.free) : 0
  const device = place.id
  const show = (filter: Partial<Filter>) =>
    onBrowse &&
    (() => {
      onBrowse({ ...everything, order: 'largest', place: 'on_device', device, ...filter })
    })
  const isRead = !onBrowse || scan !== null
  return (
    <article aria-label={place.name}>
      <h3 title={place.name}>{name}</h3>
      {now && used !== undefined ? (
        <>
          <meter aria-label={t('usage.used')} min={0} max={now.total} value={used} />
          <p>
            {t(onBrowse ? 'usage.space' : 'usage.space.drive', {
              free: bytes(now.free),
              total: bytes(now.total),
            })}{' '}
            <span className="quiet">{t('usage.measured', { day: day(now.at) })}</span>
          </p>
          {now.free < Math.min(1e10, now.total / 10) && (
            <p className="caution">
              <WarningIcon aria-hidden />
              {t(onBrowse ? 'usage.low' : 'usage.low.drive')}
            </p>
          )}
        </>
      ) : (
        <p className="quiet">{t('usage.unmeasured')}</p>
      )}
      {!onBrowse && !drive && (
        <p className="quiet">
          {t('usage.away')}
          <button className="inline" onClick={onLook}>
            {t('usage.look.again')}
          </button>
        </p>
      )}
      {onBrowse && (
        <p className="quiet">
          {scan ? t('usage.scanned', { day: day(scan.at) }) : t('usage.unscanned')}
        </p>
      )}
      {scan?.complete === false && (
        <p className="caution">
          <WarningIcon aria-hidden />
          {t('usage.gaps')}
        </p>
      )}
      {isRead && (
        <>
          <table aria-label={t('usage.kinds')}>
            <tbody>
              <Row label={t('usage.all')} share={usage.all} />
              {usage.kinds.map(([kind, share]) => (
                <Row key={kind} label={t(`kind.${kind}`)} share={share} onShow={show({ kind })} />
              ))}
            </tbody>
          </table>
          <table>
            <caption>{t('usage.look')}</caption>
            <tbody>
              <Row
                label={t('usage.old')}
                share={usage.old_videos}
                onShow={show({ kind: 'video', until: usage.old_until })}
              />
              <Row
                label={t('usage.screenshots')}
                share={usage.screenshots}
                onShow={show({ kind: 'photo', format: 'PNG' })}
              />
              <Row label={t('usage.same')} share={usage.repeated} />
              {scan?.complete && (
                <Row
                  label={t('usage.saved')}
                  share={usage.saved}
                  onShow={show({ place: 'saved' })}
                />
              )}
            </tbody>
          </table>
          {scan?.complete && usage.saved.items > 0 && (
            <p className="quiet">
              {t('usage.before')} {t('usage.icloud')}
            </p>
          )}
          {usage.largest.length > 0 && (
            <details>
              <summary>{t('usage.largest')}</summary>
              <ol className="failed">
                {usage.largest.map((asset) => (
                  <li key={`${asset.device} ${asset.key}`}>
                    <b>{asset.key.split('/').at(-1)}</b>
                    <span className="quiet">
                      {[asset.format, bytes(asset.bytes), asset.taken !== null && day(asset.taken)]
                        .filter(Boolean)
                        .join(', ')}
                    </span>
                  </li>
                ))}
              </ol>
            </details>
          )}
          {usage.formats.length > 1 && (
            <details>
              <summary>{t('usage.formats')}</summary>
              <table>
                <tbody>
                  {usage.formats.map(([format, share]) => (
                    <Row key={format} label={format} share={share} onShow={show({ format })} />
                  ))}
                </tbody>
              </table>
            </details>
          )}
          {usage.same.length > 0 && <Same groups={usage.same} />}
        </>
      )}
      {history.length > 1 && first && (
        <details>
          <summary>{t('usage.history')}</summary>
          <p>
            {t(grown < 0 ? 'usage.shrunk' : 'usage.grown', {
              size: bytes(Math.abs(grown)),
              day: day(first.at),
            })}
          </p>
          <table>
            <tbody>
              {history
                .slice(-30)
                .reverse()
                .map((space) => (
                  <tr key={space.at}>
                    <th scope="row">{day(space.at)}</th>
                    <td>{t('usage.free', { free: bytes(space.free) })}</td>
                  </tr>
                ))}
            </tbody>
          </table>
        </details>
      )}
    </article>
  )
}

function Row({
  label,
  share,
  onShow,
}: {
  label: string
  share: Share
  onShow?: (() => void) | undefined
}) {
  return (
    <tr>
      <th scope="row">
        {onShow && share.items > 0 ? (
          <button className="inline" onClick={onShow}>
            {label}
          </button>
        ) : (
          label
        )}
      </th>
      <td>{t('usage.items', { count: count(share.items) })}</td>
      <td>{share.items > 0 ? bytes(share.bytes) : ''}</td>
    </tr>
  )
}

function Same({ groups }: { groups: SameFiles[] }) {
  return (
    <details>
      <summary>{t('usage.same.show')}</summary>
      <p className="quiet">{t('usage.same.help')}</p>
      <ul className="failed">
        {groups.map((group) => (
          <li key={group.paths[0]}>
            <b>{t('usage.same.group', { count: count(group.count), size: bytes(group.bytes) })}</b>
            {group.paths.map((path) => (
              <span key={path} className="quiet">
                {path}
              </span>
            ))}
          </li>
        ))}
      </ul>
    </details>
  )
}
