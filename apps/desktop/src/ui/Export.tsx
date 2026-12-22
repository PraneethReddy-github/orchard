import { WarningIcon } from '@phosphor-icons/react'
import { useEffect, useRef, useState } from 'react'
import type { Asset } from '../bindings/Asset'
import type { ExportItem } from '../bindings/ExportItem'
import type { ExportState } from '../bindings/ExportState'
import type { ExportWhat } from '../bindings/ExportWhat'
import type { Quality } from '../bindings/Quality'
import type { Request } from '../bindings/Request'
import { count } from '../format'
import { t } from '../messages'
import { call, chooseFolder, failureText } from '../service'

const PAGE = 200
const kinds = ['originals', 'jpeg', 'mp4', 'without_location', 'without_metadata'] as const
const templates = ['{year}/{month}/{name}', '{year}/{date} {time} {name}', '{device}/{year}/{name}']
const sides = [0, 3840, 1920, 1280]
const qualities: Quality[] = ['high', 'balanced', 'small']

/** Asks what copies of the selected items should be like, and where they go. */
export function ExportDialog(props: { assets: Asset[]; folder: string; onClose: () => void }) {
  const { assets, onClose } = props
  const dialog = useRef<HTMLDialogElement>(null)
  const [kind, setKind] = useState<(typeof kinds)[number]>('originals')
  const [template, setTemplate] = useState(templates[0] ?? '')
  const [utc, setUtc] = useState(false)
  const [side, setSide] = useState(0)
  const [quality, setQuality] = useState<Quality>('balanced')
  const [folder, setFolder] = useState(props.folder)
  const [error, setError] = useState<string>()
  const [busy, setBusy] = useState(false)

  useEffect(() => {
    dialog.current?.showModal()
  }, [])

  async function choose() {
    setError(undefined)
    try {
      const path = await chooseFolder()
      if (path !== null) setFolder(path)
    } catch (reason) {
      setError(failureText(reason))
    }
  }

  function what(): ExportWhat {
    const longest_side = side || null
    switch (kind) {
      case 'originals':
        return { kind, template: template.trim(), utc }
      case 'jpeg':
        return { kind, longest_side }
      case 'mp4':
        return { kind, quality, longest_side }
      default:
        return { kind }
    }
  }

  async function start() {
    setBusy(true)
    setError(undefined)
    const keys: Record<string, string[]> = {}
    for (const { device, key } of assets) (keys[device] ??= []).push(key)
    try {
      await call({
        method: 'export',
        params: { from: { kind: 'items', assets: keys }, output: folder, what: what() },
      })
      dialog.current?.close()
    } catch (reason) {
      setError(failureText(reason))
      setBusy(false)
    }
  }

  return (
    <dialog ref={dialog} className="wide export" aria-labelledby="export-title" onClose={onClose}>
      <form
        onSubmit={(event) => {
          event.preventDefault()
          void start()
        }}
      >
        <h2 id="export-title">{t('export.title', { count: count(assets.length) })}</h2>
        <p className="quiet">{t('export.help')}</p>
        <fieldset>
          <legend className="unseen">{t('export.kind')}</legend>
          {kinds.map((each) => (
            <label key={each}>
              <input
                type="radio"
                name="export-kind"
                checked={kind === each}
                onChange={() => {
                  setKind(each)
                }}
              />
              <span>
                <b>{t(`export.${each}`)}</b>
                <span className="quiet">{t(`export.${each}.help`)}</span>
              </span>
            </label>
          ))}
        </fieldset>
        {kind === 'originals' && (
          <div className="options">
            <label>
              {t('export.template')}
              <input
                type="text"
                list="export-templates"
                spellCheck={false}
                value={template}
                onChange={(event) => {
                  setTemplate(event.target.value)
                }}
              />
            </label>
            <datalist id="export-templates">
              {templates.map((each) => (
                <option key={each} value={each} />
              ))}
            </datalist>
            <p className="quiet">{t('export.template.help')}</p>
            <label className="check">
              <input
                type="checkbox"
                checked={utc}
                onChange={(event) => {
                  setUtc(event.target.checked)
                }}
              />
              {t('export.utc')}
            </label>
          </div>
        )}
        {(kind === 'jpeg' || kind === 'mp4') && (
          <div className="options row">
            <label>
              {t('export.side')}
              <select
                value={side}
                onChange={(event) => {
                  setSide(Number(event.target.value))
                }}
              >
                {sides.map((each) => (
                  <option key={each} value={each}>
                    {each ? t('export.side.pixels', { pixels: count(each) }) : t('export.side.all')}
                  </option>
                ))}
              </select>
            </label>
            {kind === 'mp4' && (
              <label>
                {t('export.quality')}
                <select
                  value={quality}
                  onChange={(event) => {
                    setQuality(qualities.find((q) => q === event.target.value) ?? quality)
                  }}
                >
                  {qualities.map((each) => (
                    <option key={each} value={each}>
                      {t(`export.quality.${each}`)}
                    </option>
                  ))}
                </select>
              </label>
            )}
          </div>
        )}
        <div className="place">
          <span className="path" title={folder}>
            {folder || t('export.folder.none')}
          </span>
          <button type="button" onClick={() => void choose()}>
            {t(folder ? 'import.change' : 'import.folder')}
          </button>
        </div>
        {error && (
          <p role="alert" className="error">
            {error}
          </p>
        )}
        <div className="actions">
          <button type="button" onClick={() => dialog.current?.close()}>
            {t('export.cancel')}
          </button>
          <button
            className="primary"
            disabled={busy || !folder || (kind === 'originals' && !template.trim())}
          >
            {t(kind === 'originals' ? 'export.preview' : 'export.start')}
          </button>
        </div>
      </form>
    </dialog>
  )
}

/** Stays below every page, like imports: what an export does, planned or did. */
export function ExportStrip({ state }: { state: ExportState }) {
  const { folder, task, plan, result, problem } = state
  const list = useRef<HTMLDialogElement>(null)
  const [items, setItems] = useState<ExportItem[]>([])
  const [more, setMore] = useState(false)
  const [error, setError] = useState<string>()
  // What was read or went wrong before says nothing about the next export.
  const phase = JSON.stringify([task !== null, plan, result, problem])
  const [seen, setSeen] = useState(phase)
  const latest = useRef(phase)
  useEffect(() => {
    latest.current = phase
  })
  if (phase !== seen) {
    setSeen(phase)
    setItems([])
    setMore(false)
    setError(undefined)
  }
  if (!task && !plan && !result && !problem) return null

  async function send(request: Request) {
    setError(undefined)
    try {
      return await call(request)
    } catch (reason) {
      setError(failureText(reason))
      return undefined
    }
  }

  async function read(offset: number) {
    const reply = await send({ method: 'export_items', params: { offset, limit: PAGE } })
    // Late answers belong to another export.
    if (reply?.kind !== 'export_items' || latest.current !== phase) return
    setItems((before) => [...before.slice(0, offset), ...reply.data.items])
    setMore(reply.data.more)
    if (!list.current?.open) list.current?.showModal()
  }

  const title = task
    ? t(task.total > 0 ? 'export.running' : 'export.preparing')
    : plan
      ? t(plan.new > 0 ? 'export.planned' : 'export.planned.none', { count: count(plan.new) })
      : result
        ? result.stopped
          ? t('export.stopped')
          : result.failed + result.not_reached === 0
            ? t('export.done')
            : t(result.made + result.present > 0 ? 'export.partly' : 'export.problem')
        : t('export.problem')
  const facts = plan ?? result
  const details = [
    task &&
      task.total > 0 &&
      t('strip.files', { done: count(task.files), total: count(task.total) }),
    result && t('export.made', { count: count(result.made) }),
    facts && facts.present > 0 && t('export.present', { count: count(facts.present) }),
    facts && facts.failed > 0 && t('export.failed', { count: count(facts.failed) }),
    result &&
      result.not_reached > 0 &&
      t('export.not_reached', { count: count(result.not_reached) }),
    problem,
  ].filter(Boolean)

  return (
    <aside className="strip" aria-label={t('export.label')}>
      {task && (
        <progress
          aria-label={t('export.progress')}
          max={100}
          value={task.total > 0 ? task.percent : undefined}
        />
      )}
      <div className="strip-text">
        <b aria-live="polite">{title}</b>
        <span className="quiet">{details.join(', ')}</span>
        {!problem && (
          <span className="quiet path" title={folder}>
            {t('export.to', { folder })}
          </span>
        )}
        {error && (
          <span role="alert" className="error">
            {error}
          </span>
        )}
      </div>
      <div className="actions">
        {task && (
          <button onClick={() => void send({ method: 'stop_export' })}>{t('storage.stop')}</button>
        )}
        {facts && <button onClick={() => void read(0)}>{t('export.show')}</button>}
        {!task && (
          <button onClick={() => void send({ method: 'dismiss_export' })}>
            {t(plan ? 'export.cancel' : 'strip.close')}
          </button>
        )}
        {plan && plan.new > 0 && (
          <button
            className="primary"
            onClick={() => void send({ method: 'apply_export', params: { plan: plan.number } })}
          >
            {t('export.apply', { count: count(plan.new) })}
          </button>
        )}
      </div>
      <dialog key={phase} ref={list} aria-labelledby="export-list" className="wide">
        <form method="dialog">
          <h2 id="export-list">{t(plan ? 'export.list.plan' : 'export.list')}</h2>
          <ul className="failed">
            {items.map((item, index) => (
              <li key={index}>
                <b>
                  {item.outcome === 'failed' && <WarningIcon aria-hidden />}{' '}
                  {item.target || item.source}
                </b>
                <span className="quiet">
                  {[
                    item.target && t('export.from', { name: item.source }),
                    item.outcome !== 'planned' &&
                      item.outcome !== 'made' &&
                      t(`export.item.${item.outcome}`),
                    item.detail,
                  ]
                    .filter(Boolean)
                    .join(' · ')}
                </span>
              </li>
            ))}
          </ul>
          <div className="actions">
            {more && (
              <button type="button" onClick={() => void read(items.length)}>
                {t('export.more')}
              </button>
            )}
            <button>{t('strip.close')}</button>
          </div>
        </form>
      </dialog>
    </aside>
  )
}
