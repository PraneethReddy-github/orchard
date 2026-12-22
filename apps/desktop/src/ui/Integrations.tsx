import { WarningIcon } from '@phosphor-icons/react'
import { useEffect, useId, useRef, useState } from 'react'
import type { Addon } from '../bindings/Addon'
import type { EventKind } from '../bindings/EventKind'
import type { Integrations as State } from '../bindings/Integrations'
import type { Reply } from '../bindings/Reply'
import type { Request } from '../bindings/Request'
import { moment } from '../format'
import { t } from '../messages'
import { call, chooseFolder, failureText } from '../service'
import { Problem } from './Problem'

const EVENTS: EventKind[] = [
  'import_finished',
  'backup_finished',
  'rule_finished',
  'files_received',
]

/** Everything that other programs can get from Orchard. All of it is off until it is set up. */
export function Integrations() {
  const [state, setState] = useState<State>()
  const [busy, setBusy] = useState(false)
  const [problem, setProblem] = useState<string>()
  const [secret, setSecret] = useState<string>()
  const [isOpen, setIsOpen] = useState(false)

  async function load() {
    try {
      const reply = await call({ method: 'integrations' })
      if (reply.kind === 'integrations') setState(reply.data)
    } catch (reason) {
      setProblem(failureText(reason))
    }
  }
  // A delivery goes on by itself, so the list is asked for again while somebody looks at it.
  useEffect(() => {
    if (!isOpen) return
    const timer = setInterval(() => void load(), 3000)
    return () => {
      clearInterval(timer)
    }
  }, [isOpen])

  async function send(request: Request): Promise<Reply | undefined> {
    setBusy(true)
    setProblem(undefined)
    setSecret(undefined)
    try {
      const reply = await call(request)
      if (reply.kind === 'secret') setSecret(reply.data)
      await load()
      return reply
    } catch (reason) {
      setProblem(failureText(reason))
      return undefined
    } finally {
      setBusy(false)
    }
  }
  const test = (target: string) => void send({ method: 'test_integration', params: { target } })

  return (
    <details
      className="integrations"
      onToggle={(event) => {
        setIsOpen(event.currentTarget.open)
        if (event.currentTarget.open) void load()
        else setSecret(undefined)
      }}
    >
      <summary>{t('extend.title')}</summary>
      <p className="quiet">{t('extend.help')}</p>
      <Problem text={problem} />
      <div role="status" className={secret === undefined ? undefined : 'secret'}>
        {secret !== undefined && (
          <>
            <p>{t('extend.secret')}</p>
            <code>{secret}</code>
          </>
        )}
      </div>
      {state && (
        <>
          <Api state={state} busy={busy} send={send} />
          <Hooks state={state} busy={busy} send={send} onTest={test} />
          <Addons state={state} busy={busy} send={send} onTest={test} onProblem={setProblem} />
          {state.deliveries.length > 0 && (
            <section>
              <h3>{t('extend.sent')}</h3>
              <ul className="made">
                {state.deliveries.map((delivery) => (
                  <li key={delivery.id}>
                    <span>
                      {receiver(state, delivery.target)}: {t(`extend.event.${delivery.event.kind}`)}
                      , {t(`extend.state.${delivery.state}`)}
                    </span>
                    <span className="quiet">
                      {moment(delivery.event.at)} {delivery.answer}
                    </span>
                  </li>
                ))}
              </ul>
            </section>
          )}
        </>
      )}
    </details>
  )
}

function receiver(state: State, target: string): string {
  const id = target.slice(target.indexOf(':') + 1)
  const addon = state.addons.find((one) => one.id === id)
  return addon?.manifest?.name ?? state.hooks.find((hook) => hook.id === id)?.url ?? id
}

interface PartProps {
  state: State
  busy: boolean
  send: (request: Request) => Promise<Reply | undefined>
}

function Api({ state, busy, send }: PartProps) {
  const { on, port } = state.api
  const [name, setName] = useState('')
  const [canAct, setCanAct] = useState(false)
  return (
    <section>
      <h3>{t('extend.api')}</h3>
      <label className="check">
        <input
          type="checkbox"
          checked={on}
          disabled={busy}
          onChange={(event) => {
            const settings = { on: event.target.checked, port }
            void send({ method: 'set_api', params: { settings } })
          }}
        />
        {t('extend.api.on')}
      </label>
      <p className="quiet">
        {t('extend.api.help', { address: `http://127.0.0.1:${String(port)}/v1/status` })}
      </p>
      {on && state.api_problem !== null && (
        <p role="alert" className="caution">
          <WarningIcon aria-hidden />
          {state.api_problem}
        </p>
      )}
      <ul className="made">
        {state.tokens.map((token) => (
          <li key={token.id}>
            <span>
              {token.name}{' '}
              <span className="quiet">
                {t(token.can_act ? 'extend.token.act' : 'extend.token.read')}, {moment(token.made)}
              </span>
            </span>
            <button
              className="inline"
              disabled={busy}
              aria-label={t('extend.remove.named', { name: token.name })}
              onClick={() => void send({ method: 'remove_token', params: { id: token.id } })}
            >
              {t('extend.remove')}
            </button>
          </li>
        ))}
      </ul>
      <form
        onSubmit={(event) => {
          event.preventDefault()
          void send({ method: 'add_token', params: { name, can_act: canAct } }).then((reply) => {
            if (reply) setName('')
          })
        }}
      >
        <label>
          {t('extend.token.name')}
          <input
            type="text"
            value={name}
            maxLength={60}
            onChange={(event) => {
              setName(event.target.value)
            }}
          />
        </label>
        <label className="check">
          <input
            type="checkbox"
            checked={canAct}
            onChange={(event) => {
              setCanAct(event.target.checked)
            }}
          />
          {t('extend.token.may_act')}
        </label>
        <button disabled={busy || name.trim() === ''}>{t('extend.token.add')}</button>
      </form>
    </section>
  )
}

function Hooks({ state, busy, send, onTest }: PartProps & { onTest: (target: string) => void }) {
  const [url, setUrl] = useState('')
  const [events, setEvents] = useState<EventKind[]>(['import_finished'])
  return (
    <section>
      <h3>{t('extend.hooks')}</h3>
      <p className="quiet">{t('extend.hooks.help')}</p>
      <ul className="made">
        {state.hooks.map((hook) => (
          <li key={hook.id}>
            <span>
              {hook.url}{' '}
              <span className="quiet">
                {hook.events.map((event) => t(`extend.event.${event}`)).join(', ')}
              </span>
            </span>
            <span className="actions">
              <button
                className="inline"
                disabled={busy}
                aria-label={t('extend.test.named', { name: hook.url })}
                onClick={() => {
                  onTest(`hook:${hook.id}`)
                }}
              >
                {t('extend.test')}
              </button>
              <button
                className="inline"
                disabled={busy}
                aria-label={t('extend.remove.named', { name: hook.url })}
                onClick={() => void send({ method: 'remove_hook', params: { id: hook.id } })}
              >
                {t('extend.remove')}
              </button>
            </span>
          </li>
        ))}
      </ul>
      <form
        onSubmit={(event) => {
          event.preventDefault()
          void send({ method: 'add_hook', params: { url, events } }).then((reply) => {
            if (reply) setUrl('')
          })
        }}
      >
        <label>
          {t('extend.hooks.url')}
          <input
            type="text"
            inputMode="url"
            placeholder="https://"
            value={url}
            onChange={(event) => {
              setUrl(event.target.value)
            }}
          />
        </label>
        <fieldset>
          <legend>{t('extend.hooks.events')}</legend>
          {EVENTS.map((kind) => (
            <label key={kind} className="check">
              <input
                type="checkbox"
                checked={events.includes(kind)}
                onChange={(event) => {
                  const others = events.filter((one) => one !== kind)
                  setEvents(event.target.checked ? [...others, kind] : others)
                }}
              />
              {t(`extend.event.${kind}`)}
            </label>
          ))}
        </fieldset>
        <button disabled={busy || url === '' || events.length === 0}>
          {t('extend.hooks.add')}
        </button>
      </form>
    </section>
  )
}

function Addons(
  props: PartProps & { onTest: (target: string) => void; onProblem: (text: string) => void },
) {
  const { state, busy, send, onTest, onProblem } = props
  const [asked, setAsked] = useState<Addon>()
  const dialog = useRef<HTMLDialogElement>(null)
  const title = useId()

  async function add() {
    try {
      const path = await chooseFolder()
      if (path !== null) await send({ method: 'add_addon', params: { path } })
    } catch (reason) {
      onProblem(failureText(reason))
    }
  }
  return (
    <section>
      <h3>{t('extend.addons')}</h3>
      <p className="quiet">{t('extend.addons.help')}</p>
      <ul className="made">
        {state.addons.map((addon) => {
          const name = addon.manifest?.name ?? addon.id
          return (
            <li key={addon.id}>
              <span>
                {name} <span className="quiet">{addon.manifest?.version}</span>
                <span className="quiet"> {addon.problem ?? addon.manifest?.description}</span>
              </span>
              <span className="actions">
                {addon.allowed && (
                  <button
                    className="inline"
                    disabled={busy}
                    aria-label={t('extend.test.named', { name })}
                    onClick={() => {
                      onTest(`addon:${addon.id}`)
                    }}
                  >
                    {t('extend.test')}
                  </button>
                )}
                {addon.manifest && (
                  <button
                    className="inline"
                    disabled={busy}
                    aria-label={t(addon.allowed ? 'extend.block.named' : 'extend.allow.named', {
                      name,
                    })}
                    onClick={() => {
                      if (addon.allowed) {
                        void send({
                          method: 'allow_addon',
                          params: { id: addon.id, digest: null },
                        })
                        return
                      }
                      setAsked(addon)
                      dialog.current?.showModal()
                    }}
                  >
                    {t(addon.allowed ? 'extend.block' : 'extend.allow')}
                  </button>
                )}
                <button
                  className="inline"
                  disabled={busy}
                  aria-label={t('extend.remove.named', { name })}
                  onClick={() => void send({ method: 'remove_addon', params: { id: addon.id } })}
                >
                  {t('extend.remove')}
                </button>
              </span>
            </li>
          )
        })}
      </ul>
      <button disabled={busy} onClick={() => void add()}>
        {t('extend.addons.add')}
      </button>
      <dialog ref={dialog} aria-labelledby={title}>
        <form method="dialog">
          <h2 id={title}>{t('extend.allow.title', { name: asked?.manifest?.name ?? '' })}</h2>
          <p>{t('extend.allow.help')}</p>
          <ul>
            <li>{t('extend.permission.always')}</li>
            {asked?.manifest?.events.map((event) => (
              <li key={event}>
                {t('extend.permission.event', { event: t(`extend.event.${event}`) })}
              </li>
            ))}
            {asked?.manifest?.permissions.map((permission) => (
              <li key={permission}>
                <strong>{t(`extend.permission.${permission}`)}</strong>
              </li>
            ))}
          </ul>
          <div className="actions">
            <button>{t('action.cancel')}</button>
            <button
              className="primary"
              onClick={() => {
                if (!asked) return
                const params = { id: asked.id, digest: asked.digest }
                void send({ method: 'allow_addon', params })
              }}
            >
              {t('extend.allow')}
            </button>
          </div>
        </form>
      </dialog>
    </section>
  )
}
