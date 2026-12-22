import {
  ArrowDownIcon,
  ArrowUpIcon,
  CheckCircleIcon,
  WarningIcon,
  XIcon,
} from '@phosphor-icons/react'
import { useEffect, useId, useRef, useState } from 'react'
import type { Action } from '../bindings/Action'
import type { Condition } from '../bindings/Condition'
import type { Rule } from '../bindings/Rule'
import type { Run } from '../bindings/Run'
import type { Snapshot } from '../bindings/Snapshot'
import type { Trigger } from '../bindings/Trigger'
import { moment } from '../format'
import { t } from '../messages'
import { call, chooseFolder, failureText } from '../service'
import { Problem } from './Problem'
import { useRequests } from './useRequests'

type Choice = [id: string, text: string]
interface Known {
  devices: Choice[]
  connected: Choice[]
  archives: Choice[]
  replicas: [...Choice, archive: string][]
}

const TEMPLATE = '{year}/{month}/{name}'
const TRIGGERS = [
  'connected',
  'new_media',
  'drive_arrived',
  'daily',
  'network',
  'checked',
  'backed_up',
] as const
const ACTIONS = ['import', 'check', 'organize', 'replicate', 'back_up', 'notify'] as const
const ABOUT_DEVICE: Trigger['when'][] = ['connected', 'new_media', 'backed_up']

/** What happens by itself, what happened, and the way to change it. */
export function Rules({ snapshot }: { snapshot: Snapshot }) {
  const { rules, runs } = snapshot.rules
  const [edited, setEdited] = useState<Rule>()
  const known: Known = {
    devices: snapshot.remembered.map((d) => [d.udid, d.name]),
    connected: snapshot.connected.map((d) => [d.udid, d.facts?.name ?? d.udid]),
    archives: snapshot.imports.archives.map((a) => [a.id, a.path]),
    replicas: snapshot.upkeep.replicas.map((r) => [r.id, r.path, r.archive]),
  }
  return (
    <section className="backups" aria-labelledby="rules-title">
      <h2 id="rules-title" className="headline">
        {t('rules.title')}
      </h2>
      <p className="quiet">{t('rules.help')}</p>
      <button
        onClick={() => {
          setEdited(routine(known))
        }}
      >
        {t('rules.add')}
      </button>
      <ul className="made">
        {rules.map((rule) => (
          <Item
            key={rule.id}
            rule={rule}
            last={runs.find((run) => run.rule === rule.id)}
            known={known}
            onEdit={() => {
              setEdited(rule)
            }}
          />
        ))}
      </ul>
      {runs.length > 0 && (
        <details>
          <summary>{t('rules.history')}</summary>
          <ul className="made">
            {runs.map((run) => (
              <li key={run.id}>
                <b>
                  {run.name}
                  {run.device !== null && ` · ${run.device}`}
                </b>
                <Outcome run={run} />
                {run.steps.length > 0 && <span className="quiet">{run.steps.join(' ')}</span>}
              </li>
            ))}
          </ul>
        </details>
      )}
      {edited && (
        <Editor
          first={edited}
          isNew={!rules.some((rule) => rule.id === edited.id)}
          known={known}
          onClose={() => {
            setEdited(undefined)
          }}
        />
      )}
    </section>
  )
}

function Item(props: { rule: Rule; last: Run | undefined; known: Known; onEdit: () => void }) {
  const { rule, last, known, onEdit } = props
  const { busy, failure, send } = useRequests()
  const confirm = useRef<HTMLDialogElement>(null)
  const target = useTarget(rule.trigger, known)
  const title = useId()
  const isRunning = last?.state === 'running'
  const { name, id } = rule
  return (
    <li>
      <label className="switch">
        <input
          type="checkbox"
          checked={rule.on}
          disabled={busy}
          onChange={(event) => {
            void send({
              method: 'save_rule',
              params: { rule: { ...rule, on: event.target.checked } },
            })
          }}
        />
        <b>{name}</b>
      </label>
      <span className="quiet">
        {triggerText(rule.trigger, known)}:{' '}
        {rule.actions.map((a) => t(`rules.do.${a.kind}`)).join(', ')}
      </span>
      {last && <Outcome run={last} />}
      <Problem text={failure?.message} />
      {target.choice}
      <div className="actions start">
        {isRunning ? (
          <button
            className="inline"
            aria-label={t('rules.stop.of', { name })}
            onClick={() => void send({ method: 'stop_rule', params: { id } })}
          >
            {t('rules.stop')}
          </button>
        ) : (
          <button
            className="inline"
            aria-label={t('rules.run.of', { name })}
            disabled={busy}
            onClick={() => void send({ method: 'run_rule', params: { id, device: target.device } })}
          >
            {t('rules.run')}
          </button>
        )}
        <button className="inline" aria-label={t('rules.edit.of', { name })} onClick={onEdit}>
          {t('rules.edit')}
        </button>
        <button
          className="inline"
          aria-label={t('rules.remove.of', { name })}
          onClick={() => confirm.current?.showModal()}
        >
          {t('rules.remove')}
        </button>
      </div>
      <dialog ref={confirm} aria-labelledby={title}>
        <form method="dialog">
          <h2 id={title}>{t('rules.remove.title', { name })}</h2>
          <p>{t('rules.remove.help')}</p>
          <div className="actions">
            <button>{t('action.cancel')}</button>
            <button
              className="danger"
              onClick={() => void send({ method: 'remove_rule', params: { id } })}
            >
              {t('rules.remove')}
            </button>
          </div>
        </form>
      </dialog>
    </li>
  )
}

function Outcome({ run }: { run: Run }) {
  const { state, problem } = run
  const text = `${t(`rules.state.${state}`)}, ${moment(run.ended ?? run.began)}.`
  const isBad = state === 'failed' || state === 'needs_person'
  return (
    <span className={isBad ? 'caution' : 'fact'} role="status">
      {isBad && <WarningIcon aria-hidden />}
      {state === 'done' && <CheckCircleIcon aria-hidden className="good" />}
      {text} {problem}
    </span>
  )
}

function Editor(props: { first: Rule; isNew: boolean; known: Known; onClose: () => void }) {
  const { first, isNew, known, onClose } = props
  const dialog = useRef<HTMLDialogElement>(null)
  const title = useId()
  const [rule, setRule] = useState(first)
  const [preview, setPreview] = useState<string[]>()
  const [error, setError] = useState<string>()
  const { busy, failure, setFailure, send } = useRequests()
  const { trigger, conditions, actions } = rule
  const target = useTarget(trigger, known)

  useEffect(() => {
    dialog.current?.showModal()
  }, [])

  function change(part: Partial<Rule>) {
    setRule({ ...rule, ...part })
    setPreview(undefined)
    setError(undefined)
    setFailure(undefined)
  }
  const setCondition = (kind: Condition['kind'], next: Condition | undefined) => {
    change({ conditions: [...conditions.filter((c) => c.kind !== kind), ...(next ? [next] : [])] })
  }
  const setAction = (index: number, next: Action) => {
    change({ actions: actions.map((action, at) => (at === index ? next : action)) })
  }
  function move(index: number, by: number) {
    const next = [...actions]
    next.splice(index + by, 0, ...next.splice(index, 1))
    change({ actions: next })
  }

  async function look() {
    setError(undefined)
    try {
      const reply = await call({ method: 'preview_rule', params: { rule, device: target.device } })
      if (reply.kind === 'rule_preview') setPreview(reply.data)
    } catch (reason) {
      setError(failureText(reason))
    }
  }
  async function save() {
    if (await send({ method: 'save_rule', params: { rule } })) dialog.current?.close()
  }

  const battery = conditions.find((c) => c.kind === 'battery')
  const network = conditions.find((c) => c.kind === 'network')
  const hasDevice = ABOUT_DEVICE.includes(trigger.when)
  return (
    <dialog ref={dialog} className="wide rule" aria-labelledby={title} onClose={onClose}>
      <form
        onSubmit={(event) => {
          event.preventDefault()
          void save()
        }}
      >
        <h2 id={title}>{t(isNew ? 'rules.add' : 'rules.edit')}</h2>
        <label>
          {t('rules.name')}
          <input
            value={rule.name}
            maxLength={80}
            required
            onChange={(event) => {
              change({ name: event.target.value })
            }}
          />
        </label>
        <fieldset>
          <legend>{t('rules.when')}</legend>
          <select
            aria-label={t('rules.when')}
            value={trigger.when}
            onChange={(event) => {
              const next = newTrigger(event.target.value as Trigger['when'], known)
              const kept = ABOUT_DEVICE.includes(next.when)
                ? conditions
                : conditions.filter((c) => c.kind === 'network')
              change({ trigger: next, conditions: kept })
            }}
          >
            {TRIGGERS.map((when) => (
              <option key={when} value={when}>
                {t(`rules.when.${when}`)}
              </option>
            ))}
          </select>
          <TriggerFields
            trigger={trigger}
            known={known}
            onChange={(next) => {
              change({ trigger: next })
            }}
          />
        </fieldset>
        <fieldset>
          <legend>{t('rules.if')}</legend>
          {hasDevice && (
            <>
              <label className="check">
                <input
                  type="checkbox"
                  checked={conditions.some((c) => c.kind === 'charging')}
                  onChange={(event) => {
                    setCondition(
                      'charging',
                      event.target.checked ? { kind: 'charging' } : undefined,
                    )
                  }}
                />
                {t('rules.if.charging')}
              </label>
              <label className="check">
                <input
                  type="checkbox"
                  checked={battery !== undefined}
                  onChange={(event) => {
                    setCondition(
                      'battery',
                      event.target.checked ? { kind: 'battery', least: 50 } : undefined,
                    )
                  }}
                />
                {t('rules.if.battery')}
              </label>
              {battery && (
                <input
                  type="number"
                  min={1}
                  max={100}
                  aria-label={t('rules.if.battery.least')}
                  value={battery.least}
                  onChange={(event) => {
                    const least = Math.min(100, Math.max(0, Number(event.target.value)))
                    setCondition('battery', { kind: 'battery', least: Math.round(least) })
                  }}
                />
              )}
            </>
          )}
          <label className="check">
            <input
              type="checkbox"
              checked={network !== undefined}
              onChange={(event) => {
                setCondition(
                  'network',
                  event.target.checked ? { kind: 'network', name: '' } : undefined,
                )
              }}
            />
            {t('rules.if.network')}
          </label>
          {network && (
            <Network
              name={network.name}
              onChange={(name) => {
                setCondition('network', { kind: 'network', name })
              }}
            />
          )}
        </fieldset>
        <fieldset>
          <legend>{t('rules.then')}</legend>
          <ol>
            {actions.map((action, index) => {
              const step = { step: t(`rules.do.${action.kind}`), number: String(index + 1) }
              return (
                <li key={index}>
                  <div>
                    {t(`rules.do.${action.kind}`)}
                    <ActionFields
                      action={action}
                      known={known}
                      onChange={(next) => {
                        setAction(index, next)
                      }}
                    />
                  </div>
                  <button
                    type="button"
                    className="icon"
                    aria-label={t('rules.up', step)}
                    disabled={index === 0}
                    onClick={() => {
                      move(index, -1)
                    }}
                  >
                    <ArrowUpIcon aria-hidden />
                  </button>
                  <button
                    type="button"
                    className="icon"
                    aria-label={t('rules.down', step)}
                    disabled={index === actions.length - 1}
                    onClick={() => {
                      move(index, 1)
                    }}
                  >
                    <ArrowDownIcon aria-hidden />
                  </button>
                  <button
                    type="button"
                    className="icon"
                    aria-label={t('rules.drop', step)}
                    onClick={() => {
                      change({ actions: actions.filter((_, at) => at !== index) })
                    }}
                  >
                    <XIcon aria-hidden />
                  </button>
                </li>
              )
            })}
          </ol>
          <select
            aria-label={t('rules.step')}
            value=""
            onChange={(event) => {
              const next = newAction(event.target.value as Action['kind'], known)
              change({ actions: [...actions, next] })
            }}
          >
            <option value="">{t('rules.step')}</option>
            {ACTIONS.filter(
              (kind) =>
                (hasDevice || (kind !== 'import' && kind !== 'back_up')) &&
                ((kind !== 'import' && kind !== 'check') || known.archives.length > 0) &&
                (kind !== 'replicate' || known.replicas.length > 0),
            ).map((kind) => (
              <option key={kind} value={kind}>
                {t(`rules.do.${kind}`)}
              </option>
            ))}
          </select>
        </fieldset>
        {target.choice}
        {preview && (
          <ol className="preview" role="status" aria-label={t('rules.preview')}>
            {preview.map((line, index) => (
              <li key={index}>{line}</li>
            ))}
          </ol>
        )}
        <Problem text={failure?.message ?? error} />
        <div className="actions">
          <button type="button" onClick={() => dialog.current?.close()}>
            {t('action.cancel')}
          </button>
          <button type="button" onClick={() => void look()}>
            {t('rules.preview')}
          </button>
          <button className="primary" disabled={busy || actions.length === 0}>
            {t('rules.save')}
          </button>
        </div>
      </form>
    </dialog>
  )
}

/** Which device a person means. Only asked if a rule is for any and several are connected. */
function useTarget(trigger: Trigger, known: Known) {
  const [asked, setAsked] = useState('')
  const isOpen = 'device' in trigger && trigger.device === null && known.connected.length > 1
  if (!isOpen) return { device: null, choice: null }
  const found = known.connected.find(([id]) => id === asked) ?? known.connected[0]
  const device = found?.[0] ?? null
  const choice = (
    <Pick
      label={t('rules.for')}
      value={device ?? ''}
      choices={known.connected}
      onChange={setAsked}
    />
  )
  return { device, choice }
}

function Pick(props: {
  label: string
  value: string
  choices: readonly (readonly [id: string, text: string, ...unknown[]])[]
  any?: string
  onChange: (id: string) => void
}) {
  const { label, value, choices, any, onChange } = props
  const isGone = value !== '' && !choices.some(([id]) => id === value)
  return (
    <select
      aria-label={label}
      value={value}
      onChange={(event) => {
        onChange(event.target.value)
      }}
    >
      {any !== undefined && <option value="">{any}</option>}
      {isGone && <option value={value}>{t('rules.gone')}</option>}
      {choices.map(([id, text]) => (
        <option key={id} value={id}>
          {text}
        </option>
      ))}
    </select>
  )
}

function Network({ name, onChange }: { name: string; onChange: (name: string) => void }) {
  return (
    <label>
      {t('rules.network')}
      <input
        value={name}
        required
        onChange={(event) => {
          onChange(event.target.value)
        }}
      />
    </label>
  )
}

function TriggerFields(props: {
  trigger: Trigger
  known: Known
  onChange: (trigger: Trigger) => void
}) {
  const { trigger, known, onChange } = props
  switch (trigger.when) {
    case 'connected':
    case 'new_media':
    case 'backed_up':
      return (
        <Pick
          label={t('rules.device')}
          any={t('rules.device.any')}
          value={trigger.device ?? ''}
          choices={known.devices}
          onChange={(device) => {
            onChange({ ...trigger, device: device === '' ? null : device })
          }}
        />
      )
    case 'drive_arrived':
      return (
        <Pick
          label={t('rules.archive')}
          value={trigger.archive}
          choices={known.archives}
          onChange={(archive) => {
            onChange({ ...trigger, archive })
          }}
        />
      )
    case 'checked':
      return (
        <Pick
          label={t('rules.folder')}
          value={trigger.folder}
          choices={[...known.archives, ...known.replicas]}
          onChange={(folder) => {
            onChange({ ...trigger, folder })
          }}
        />
      )
    case 'daily':
      return (
        <input
          type="time"
          aria-label={t('rules.time')}
          required
          value={clock(trigger.minute)}
          onChange={(event) => {
            const [hours, minutes] = event.target.value.split(':').map(Number)
            onChange({ ...trigger, minute: (hours ?? 0) * 60 + (minutes ?? 0) })
          }}
        />
      )
    case 'network':
      return (
        <Network
          name={trigger.name}
          onChange={(name) => {
            onChange({ ...trigger, name })
          }}
        />
      )
  }
}

function ActionFields(props: { action: Action; known: Known; onChange: (action: Action) => void }) {
  const { action, known, onChange } = props
  switch (action.kind) {
    case 'import':
      return (
        <Pick
          label={t('rules.archive')}
          value={action.archive}
          choices={known.archives}
          onChange={(archive) => {
            onChange({ ...action, archive })
          }}
        />
      )
    case 'check':
      return (
        <Pick
          label={t('rules.folder')}
          value={action.folder}
          choices={[...known.archives, ...known.replicas]}
          onChange={(folder) => {
            onChange({ ...action, folder })
          }}
        />
      )
    case 'replicate':
      return (
        <Pick
          label={t('rules.replica')}
          value={action.replica}
          choices={known.replicas}
          onChange={(replica) => {
            onChange({ ...action, replica })
          }}
        />
      )
    case 'organize':
      return (
        <>
          <button
            type="button"
            className="inline path"
            onClick={() => {
              void chooseFolder().then((folder) => {
                if (folder !== null) onChange({ ...action, folder })
              })
            }}
          >
            {action.folder === '' ? t('rules.choose') : action.folder}
          </button>
          <input
            aria-label={t('rules.template')}
            value={action.template}
            onChange={(event) => {
              onChange({ ...action, template: event.target.value })
            }}
          />
        </>
      )
    case 'back_up':
    case 'notify':
      return null
  }
}

const clock = (minute: number) =>
  [Math.floor(minute / 60), minute % 60].map((n) => String(n).padStart(2, '0')).join(':')

function triggerText(trigger: Trigger, known: Known): string {
  const text = t(`rules.when.${trigger.when}`)
  if (trigger.when === 'daily') return `${text}, ${clock(trigger.minute)}`
  if (trigger.when === 'network') return `${text}, ${trigger.name}`
  if ('device' in trigger && trigger.device !== null) {
    const name = known.devices.find(([id]) => id === trigger.device)?.[1]
    return `${text}, ${name ?? t('rules.gone')}`
  }
  return text
}

function newTrigger(when: Trigger['when'], known: Known): Trigger {
  const archive = known.archives[0]?.[0] ?? ''
  switch (when) {
    case 'connected':
    case 'new_media':
    case 'backed_up':
      return { when, device: null }
    case 'drive_arrived':
      return { when, archive }
    case 'checked':
      return { when, folder: archive }
    case 'daily':
      return { when, minute: 20 * 60 }
    case 'network':
      return { when, name: '' }
  }
}

function newAction(kind: Action['kind'], known: Known): Action {
  const archive = known.archives[0]?.[0] ?? ''
  switch (kind) {
    case 'import':
      return { kind, archive }
    case 'check':
      return { kind, folder: archive }
    case 'organize':
      return { kind, folder: '', template: TEMPLATE }
    case 'replicate':
      return { kind, replica: known.replicas[0]?.[0] ?? '' }
    case 'back_up':
    case 'notify':
      return { kind }
  }
}

/** A new rule starts as everything that can be done with what is there. */
function routine(known: Known): Rule {
  const actions: Action[] = []
  const archive = known.archives[0]?.[0]
  const replica = known.replicas.find(([, , of]) => of === archive)?.[0]
  if (archive !== undefined) {
    actions.push({ kind: 'import', archive }, { kind: 'check', folder: archive })
    if (replica !== undefined)
      actions.push({ kind: 'replicate', replica }, { kind: 'check', folder: replica })
  }
  actions.push({ kind: 'notify' })
  return {
    id: crypto.randomUUID(),
    name: t('rules.routine'),
    on: true,
    trigger: { when: 'new_media', device: null },
    conditions: [],
    actions,
  }
}
