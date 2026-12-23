import {
  ArrowDownIcon,
  ArrowUpIcon,
  CheckCircleIcon,
  DeviceMobileIcon,
  PaperPlaneTiltIcon,
  WarningIcon,
  WifiHighIcon,
} from '@phosphor-icons/react'
import { useEffect, useRef, useState } from 'react'
import type { ClipboardState } from '../bindings/ClipboardState'
import type { Exchanged } from '../bindings/Exchanged'
import type { Handoff } from '../bindings/Handoff'
import type { Phone } from '../bindings/Phone'
import type { PhoneRequest } from '../bindings/PhoneRequest'
import type { Request } from '../bindings/Request'
import type { Rights } from '../bindings/Rights'
import type { Settings } from '../bindings/Settings'
import type { SharedClipboard } from '../bindings/SharedClipboard'
import type { Wireless } from '../bindings/Wireless'
import type { WirelessSettings } from '../bindings/WirelessSettings'
import type { WirelessState } from '../bindings/WirelessState'
import { bytes, count, moment, time } from '../format'
import { t } from '../messages'
import { recipes, type Recipe, type Step } from '../recipes'
import { call, chooseFiles, chooseFolder, failureText, useDroppedFiles } from '../service'
import { Actions, Grants, Notes } from './Handoff'

const usual: Rights = {
  send_clipboard: true,
  get_clipboard: true,
  send_files: true,
  get_files: true,
  without_asking: false,
  notes: true,
}

type Send = (request: Request) => Promise<boolean>

interface Sending {
  count: number
  error: string | undefined
  send: (phone: string, paths: string[]) => Promise<void>
}

/** Lives above the page, because a large folder is still packed after somebody left the page. */
export function useSending(): Sending {
  const [count, setCount] = useState(0)
  const [error, setError] = useState<string>()
  const send = async (phone: string, paths: string[]) => {
    setError(undefined)
    setCount((n) => n + 1)
    try {
      await call({ method: 'send_files', params: { phone, paths } })
    } catch (reason) {
      setError(failureText(reason))
    }
    setCount((n) => n - 1)
  }
  return { count, error, send }
}

/** Exchanges the clipboard and files with phones over the network. */
export function WirelessPage(props: {
  wireless: Wireless
  handoff: Handoff
  clipboard: ClipboardState
  sending: Sending
  settings: Settings | undefined
  saveError?: string | undefined
  onSave: (settings: Settings) => void
}) {
  const { wireless, settings, sending } = props
  const { phones, state } = wireless
  const [failure, setError] = useState<string>()
  const error = failure ?? sending.error ?? props.saveError
  const [guide, setGuide] = useState(false)
  const only = phones.length === 1 ? phones[0] : undefined

  const send: Send = async (request) => {
    setError(undefined)
    try {
      await call(request)
      return true
    } catch (reason) {
      setError(failureText(reason))
      return false
    }
  }
  const sendFiles = (phone: string, paths: string[]) => {
    setError(undefined)
    return sending.send(phone, paths)
  }
  useDroppedFiles((paths, x, y) => {
    const place = document.elementFromPoint(x, y)?.closest<HTMLElement>('[data-phone]')
    const phone = place?.dataset['phone'] ?? only?.id
    if (phone) void sendFiles(phone, paths)
    else setError(t('phones.drop.which'))
  })

  if (!settings) return null
  const save = (change: Partial<WirelessSettings>) => {
    setError(undefined)
    props.onSave({ ...settings, wireless: { ...settings.wireless, ...change } })
  }
  if (state.state === 'off') {
    return (
      <>
        {error && (
          <p role="alert" className="error">
            {error}
          </p>
        )}
        <Off settings={settings.wireless} onSave={save} />
      </>
    )
  }
  const address = state.state === 'on' ? state.address : undefined
  return (
    <div className="phones">
      <h1>{t('nav.phones')}</h1>
      {error && (
        <p role="alert" className="error">
          {error}
        </p>
      )}
      <Connection
        state={state}
        onRetry={() => void send({ method: 'retry_wireless' })}
        onOff={() => {
          save({ on: false })
        }}
      />
      <div className="sides">
        <div>
          <section aria-labelledby="exchanges">
            <h2 id="exchanges">{t('phones.exchanges')}</h2>
            {phones.length > 0 && (
              <Sharing
                shared={wireless.shared}
                isPrivate={props.clipboard.private !== null}
                send={send}
              />
            )}
            <Exchanges wireless={wireless} send={send} />
            <p className="quiet folder">
              {t('phones.folder', { folder: wireless.folder })}{' '}
              <button
                className="inline"
                onClick={() => {
                  void chooseFolder().then(
                    (folder) => {
                      if (folder !== null) save({ folder })
                    },
                    (reason: unknown) => {
                      setError(failureText(reason))
                    },
                  )
                }}
              >
                {t('import.change')}
              </button>
            </p>
          </section>
          <Notes notes={props.handoff.notes} phones={phones} send={send} onError={setError} />
          <Actions actions={props.handoff.actions} phones={phones} />
        </div>
        <section aria-labelledby="paired">
          <h2 id="paired">{t('phones.paired')}</h2>
          {phones.map((phone) => (
            <PhoneCard key={phone.id} phone={phone} send={send} onSend={sendFiles} />
          ))}
          <p className="quiet" role="status">
            {sending.count > 0 && t('phones.preparing')}
          </p>
          {phones.length === 0 && <p className="quiet">{t('phones.none')}</p>}
          {address && (
            <div className="actions start">
              <button
                className={phones.length === 0 ? 'primary' : undefined}
                onClick={() => {
                  setGuide(true)
                }}
              >
                {t(phones.length === 0 ? 'phones.connect' : 'phones.guide')}
              </button>
            </div>
          )}
        </section>
      </div>
      {guide && address && (
        <Guide
          address={address}
          isTailscale={settings.wireless.route.kind === 'tailscale'}
          onClose={() => {
            setGuide(false)
          }}
        />
      )}
    </div>
  )
}

/** Says what it needs and shows, before anything is reachable or published. */
function Off(props: {
  settings: WirelessSettings
  onSave: (change: Partial<WirelessSettings>) => void
}) {
  const { route } = props.settings
  const [own, setOwn] = useState(
    route.kind === 'own' ? route : { kind: 'own' as const, host: '', certificate: '', key: '' },
  )
  const [kind, setKind] = useState(route.kind)
  const [error, setError] = useState<string>()
  const isReady = kind === 'tailscale' || Boolean(own.host && own.certificate && own.key)

  async function pick(field: 'certificate' | 'key') {
    try {
      const [path] = (await chooseFiles(false)) ?? []
      if (path) setOwn((before) => ({ ...before, [field]: path }))
    } catch (reason) {
      setError(failureText(reason))
    }
  }

  return (
    <div className="phones-off">
      <WifiHighIcon aria-hidden weight="light" size={56} />
      <h1>{t('phones.off')}</h1>
      <p>{t('phones.off.help')}</p>
      {error && (
        <p role="alert" className="error">
          {error}
        </p>
      )}
      <fieldset>
        <legend>{t('phones.route')}</legend>
        <label>
          <input
            type="radio"
            name="route"
            checked={kind === 'tailscale'}
            onChange={() => {
              setKind('tailscale')
            }}
          />
          <span>
            <b>{t('phones.route.tailscale')}</b>
            <span className="quiet">{t('phones.route.tailscale.help')}</span>
          </span>
        </label>
        <label>
          <input
            type="radio"
            name="route"
            checked={kind === 'own'}
            onChange={() => {
              setKind('own')
            }}
          />
          <span>
            <b>{t('phones.route.own')}</b>
            <span className="quiet">{t('phones.route.own.help')}</span>
          </span>
        </label>
        {kind === 'own' && (
          <div className="own">
            <label>
              {t('phones.host')}
              <input
                type="text"
                placeholder="desk.example.org"
                value={own.host}
                onChange={(event) => {
                  setOwn({ ...own, host: event.target.value.trim() })
                }}
              />
            </label>
            {(['certificate', 'key'] as const).map((field) => (
              <p key={field}>
                <button onClick={() => void pick(field)}>{t(`phones.${field}`)}</button>
                <span className="path quiet">{own[field]}</span>
              </p>
            ))}
          </div>
        )}
      </fieldset>
      <button
        className="primary"
        disabled={!isReady}
        onClick={() => {
          props.onSave({ on: true, route: kind === 'own' ? own : { kind } })
        }}
      >
        {t('phones.on')}
      </button>
    </div>
  )
}

function Connection(props: { state: WirelessState; onRetry: () => void; onOff: () => void }) {
  const { state } = props
  return (
    <div className="connection">
      <div aria-live="polite">
        {state.state === 'starting' && <p>{t('phones.starting')}</p>}
        {state.state === 'on' && !state.untrusted && (
          <p className="fact">
            <CheckCircleIcon aria-hidden className="good" />
            <span>{t('phones.ready', { address: state.address })}</span>
          </p>
        )}
        {state.state === 'on' && state.untrusted && (
          <Warning title={t('phones.untrusted')} help={t('phones.untrusted.help')}>
            {state.untrusted}
          </Warning>
        )}
        {state.state === 'problem' && (
          <Warning
            title={t(`phones.problem.${state.reason}`)}
            help={t(`phones.problem.${state.reason}.help`)}
          >
            {state.detail}
          </Warning>
        )}
      </div>
      <div className="actions">
        {(state.state === 'problem' || (state.state === 'on' && state.untrusted)) && (
          <button onClick={props.onRetry}>{t('phones.retry')}</button>
        )}
        <button onClick={props.onOff}>{t('phones.switch_off')}</button>
      </div>
    </div>
  )
}

function Warning(props: { title: string; help: string; children: string | null }) {
  return (
    <div className="caution">
      <WarningIcon aria-hidden />
      <div>
        <p>
          <b>{props.title}</b>
        </p>
        <p>{props.help}</p>
        {props.children && <p className="quiet">{props.children}</p>}
      </div>
    </div>
  )
}

function Sharing(props: { shared: SharedClipboard | null; isPrivate: boolean; send: Send }) {
  const { shared, isPrivate, send } = props
  const share = (minutes: number | null) =>
    void send({ method: 'share_clipboard', params: { minutes } })
  if (!shared) {
    return (
      <p className="sharing">
        <span>{t('phones.share.off')}</span>
        <button
          onClick={() => {
            share(15)
          }}
        >
          {t('phones.share')}
        </button>
      </p>
    )
  }
  return (
    <p className="sharing on" role="status">
      <span>
        {isPrivate
          ? t('phones.share.private')
          : t(shared.once ? 'phones.share.once' : 'phones.share.on', { time: time(shared.until) })}
      </span>
      <button
        onClick={() => {
          share(null)
        }}
      >
        {t('phones.share.stop')}
      </button>
    </p>
  )
}

function Exchanges({ wireless, send }: { wireless: Wireless; send: Send }) {
  const { exchanges, phones } = wireless
  if (exchanges.length === 0) return <p className="quiet">{t('phones.exchanges.none')}</p>
  return (
    <ul className="exchanges">
      {exchanges.map((exchange) => (
        <ExchangeRow
          key={exchange.id}
          exchange={exchange}
          phone={phones.find((p) => p.id === exchange.phone)?.name ?? ''}
          send={send}
        />
      ))}
    </ul>
  )
}

function ExchangeRow(props: { exchange: Exchanged; phone: string; send: Send }) {
  const { exchange, phone, send } = props
  const { id, incoming, state } = exchange
  const Icon = incoming ? ArrowDownIcon : ArrowUpIcon
  const isOffer = incoming && state === 'waiting'
  const isOpen = state === 'waiting' || state === 'accepted'
  const isMoving = isOpen && exchange.done_bytes > 0
  const more = exchange.files - exchange.names.length
  const answer = (accept: boolean) => void send({ method: 'answer_offer', params: { id, accept } })
  return (
    <li className={isOffer ? 'offer' : undefined}>
      <Icon aria-hidden size={20} />
      <div>
        <p className="names">
          <b>{exchange.names.join(', ')}</b>
          {more > 0 && ` ${t('phones.more', { count: count(more) })}`}
        </p>
        <p className="quiet">
          {t(incoming ? 'phones.from' : 'phones.to', { phone })}
          {exchange.bytes > 0 && ` · ${bytes(exchange.bytes)}`}
          {' · '}
          {isOffer
            ? t('phones.offer')
            : isMoving
              ? t('phones.progress', {
                  done: count(exchange.done_files),
                  count: count(exchange.files),
                })
              : t(`phones.state.${incoming ? 'in' : 'out'}.${state}`, {
                  time: moment(exchange.until),
                })}
        </p>
        {isMoving && exchange.bytes > 0 && (
          <progress
            aria-label={exchange.names[0]}
            max={exchange.bytes}
            value={exchange.done_bytes}
          />
        )}
      </div>
      <div className="actions">
        {isOffer ? (
          <>
            <button
              onClick={() => {
                answer(false)
              }}
            >
              {t('phones.decline')}
            </button>
            <button
              className="primary"
              onClick={() => {
                answer(true)
              }}
            >
              {t('phones.accept')}
            </button>
          </>
        ) : (
          <button
            className="inline"
            aria-label={t(isOpen ? 'phones.cancel.one' : 'phones.remove.one', {
              name: exchange.names[0] ?? '',
            })}
            onClick={() => void send({ method: 'remove_exchange', params: { id } })}
          >
            {t(isOpen ? 'action.cancel' : 'phones.remove')}
          </button>
        )}
      </div>
    </li>
  )
}

const choices = [
  'send_clipboard',
  'get_clipboard',
  'send_files',
  'get_files',
  'notes',
  'without_asking',
] as const

/** What can be granted before a phone is known. */
const basics = choices.filter((right) => right !== 'without_asking')

function RightsFields(props: {
  rights: Rights
  offered?: readonly (keyof Rights)[]
  onChange: (rights: Rights) => void
}) {
  const { rights, offered = choices, onChange } = props
  return (
    <div className="rights">
      {offered.map((right) => (
        <label key={right}>
          <input
            type="checkbox"
            checked={rights[right]}
            disabled={right === 'without_asking' && !rights.send_files}
            onChange={(event) => {
              onChange({ ...rights, [right]: event.target.checked })
            }}
          />
          {t(`right.${right}`)}
        </label>
      ))}
    </div>
  )
}

function PhoneCard(props: {
  phone: Phone
  send: Send
  onSend: (phone: string, paths: string[]) => Promise<void>
}) {
  const { phone, send } = props
  const { id, name, rights } = phone
  const remove = useRef<HTMLDialogElement>(null)
  const [error, setError] = useState<string>()

  async function choose(what: 'files' | 'folder') {
    setError(undefined)
    try {
      const folder = what === 'folder' ? await chooseFolder() : null
      const paths = what === 'files' ? await chooseFiles(true) : folder === null ? null : [folder]
      if (paths) await props.onSend(id, paths)
    } catch (reason) {
      setError(failureText(reason))
    }
  }

  return (
    <article className="phone" data-phone={id} aria-label={name}>
      <DeviceMobileIcon aria-hidden size={28} />
      <div>
        <h3>{name}</h3>
        <p className="quiet">
          {phone.seen === null ? t('phones.never') : t('phones.seen', { when: moment(phone.seen) })}
        </p>
        {error && (
          <p role="alert" className="error">
            {error}
          </p>
        )}
        {rights.get_files && (
          <div className="actions start">
            <button onClick={() => void choose('files')}>
              <PaperPlaneTiltIcon aria-hidden />
              {t('phones.send')}
            </button>
            <button onClick={() => void choose('folder')}>{t('phones.send.folder')}</button>
            <span className="quiet">{t('phones.drop')}</span>
          </div>
        )}
        <details>
          <summary>{t('grant.title')}</summary>
          <Grants phone={phone} send={send} />
        </details>
        <details>
          <summary>{t('phones.rights')}</summary>
          <RightsFields
            rights={rights}
            onChange={(changed) =>
              void send({ method: 'change_phone', params: { id, name, rights: changed } })
            }
          />
          <button className="inline" onClick={() => remove.current?.showModal()}>
            {t('phones.unpair')}
          </button>
        </details>
      </div>
      <dialog ref={remove} aria-labelledby={`unpair-${id}`}>
        <h2 id={`unpair-${id}`}>{t('phones.unpair.question', { name })}</h2>
        <p>{t('phones.unpair.help')}</p>
        <div className="actions">
          <button onClick={() => remove.current?.close()}>{t('action.cancel')}</button>
          <button
            className="primary"
            onClick={() => {
              remove.current?.close()
              void send({ method: 'remove_phone', params: { id } })
            }}
          >
            {t('phones.unpair')}
          </button>
        </div>
      </dialog>
    </article>
  )
}

/** Shown on every page, because the phone waits only for a short time. */
export function PairingQuestion(props: { request: PhoneRequest; phones: Phone[] }) {
  const { request, phones } = props
  const [replaces, setReplaces] = useState<string | null>(null)
  const dialog = useRef<HTMLDialogElement>(null)
  const [rights, setRights] = useState(usual)
  const [error, setError] = useState<string>()

  useEffect(() => {
    dialog.current?.showModal()
  }, [])

  async function answer(granted: Rights | null) {
    try {
      await call({
        method: 'answer_phone',
        params: { request: request.request, rights: granted, replaces },
      })
    } catch (reason) {
      setError(failureText(reason))
    }
  }

  return (
    <dialog
      ref={dialog}
      aria-labelledby="pairing"
      onCancel={(event) => {
        event.preventDefault()
        void answer(null)
      }}
    >
      <h2 id="pairing">{t('pairing.question', { name: request.name })}</h2>
      <p>{t('pairing.help', { from: request.from })}</p>
      {phones.length > 0 && (
        <label>
          {t('pairing.replaces')}{' '}
          <select
            value={replaces ?? ''}
            onChange={(event) => {
              setReplaces(event.target.value || null)
            }}
          >
            <option value="">{t('pairing.replaces.none')}</option>
            {phones.map((phone) => (
              <option key={phone.id} value={phone.id}>
                {phone.name}
              </option>
            ))}
          </select>
        </label>
      )}
      <RightsFields rights={rights} offered={basics} onChange={setRights} />
      {error && (
        <p role="alert" className="error">
          {error}
        </p>
      )}
      <div className="actions">
        <button onClick={() => void answer(null)}>{t('pairing.refuse')}</button>
        <button
          className="primary"
          disabled={!basics.some((right) => rights[right])}
          onClick={() => void answer(rights)}
        >
          {t('pairing.allow')}
        </button>
      </div>
    </dialog>
  )
}

/** Everything that has to be done on the phone, in order. */
function Guide(props: { address: string; isTailscale: boolean; onClose: () => void }) {
  const { address, isTailscale, onClose } = props
  const dialog = useRef<HTMLDialogElement>(null)
  const [code, setCode] = useState<{ code: string; until: number }>()
  const [error, setError] = useState<string>()
  const list = recipes(address)
  const [first, second, ...actions] = list

  useEffect(() => {
    dialog.current?.showModal()
  }, [])

  async function make() {
    setError(undefined)
    try {
      const reply = await call({ method: 'pairing_code' })
      if (reply.kind === 'pairing_code') setCode(reply.data)
    } catch (reason) {
      setError(failureText(reason))
    }
  }

  return (
    <dialog ref={dialog} className="guide" aria-labelledby="guide" onClose={onClose}>
      <header>
        <h2 id="guide">{t('guide.title')}</h2>
        <button onClick={() => dialog.current?.close()}>{t('guide.close')}</button>
      </header>
      <ol className="chapters">
        {isTailscale && (
          <li>
            <h3>{t('guide.tailscale')}</h3>
            <p>{t('guide.tailscale.help')}</p>
          </li>
        )}
        <li>
          <h3>{t('guide.base')}</h3>
          <p>{t('guide.base.help')}</p>
          {first && <RecipeSteps recipe={first} isOpen />}
        </li>
        <li>
          <h3>{t('guide.pair')}</h3>
          <p>{t('guide.pair.help')}</p>
          {second && <RecipeSteps recipe={second} isOpen />}
          <div className="code" aria-live="polite">
            {code ? (
              <>
                <output>{`${code.code.slice(0, 4)} ${code.code.slice(4)}`}</output>
                <span className="quiet">{t('guide.code.until', { time: time(code.until) })}</span>
              </>
            ) : (
              <button className="primary" onClick={() => void make()}>
                {t('guide.code')}
              </button>
            )}
            {code && <button onClick={() => void make()}>{t('guide.code.again')}</button>}
          </div>
          {error && (
            <p role="alert" className="error">
              {error}
            </p>
          )}
        </li>
        <li>
          <h3>{t('guide.actions')}</h3>
          <p>{t('guide.actions.help')}</p>
          {actions.map((recipe) => (
            <RecipeSteps key={recipe.id} recipe={recipe} />
          ))}
        </li>
        <li>
          <h3>{t('guide.gestures')}</h3>
          <p>{t('guide.gestures.help')}</p>
        </li>
        <li>
          <h3>{t('guide.trouble')}</h3>
          <ul>
            {(['network', 'trust', 'address', 'lost'] as const).map((topic) => (
              <li key={topic}>{t(`guide.trouble.${topic}`)}</li>
            ))}
          </ul>
        </li>
      </ol>
    </dialog>
  )
}

function RecipeSteps({ recipe, isOpen }: { recipe: Recipe; isOpen?: boolean }) {
  return (
    <details className="recipe" open={isOpen}>
      <summary>
        <b>{recipe.name}</b> <span className="quiet">{t(`recipe.${recipe.id}`)}</span>
      </summary>
      <Steps steps={recipe.steps} />
    </details>
  )
}

function Steps({ steps }: { steps: Step[] }) {
  return (
    <ol>
      {steps.map((step, index) =>
        typeof step === 'string' ? (
          <li key={index}>
            <Action text={step} />
          </li>
        ) : (
          <li key={index}>
            <Action text={step.when} />
            {step.then.length > 0 && <Steps steps={step.then} />}
            {step.otherwise && step.otherwise.length > 0 && (
              <>
                <b>{t('recipe.otherwise')}</b>
                <Steps steps={step.otherwise} />
              </>
            )}
          </li>
        ),
      )}
    </ol>
  )
}

/** The name of the action stands out, because it is what to search for in the app. */
function Action({ text }: { text: string }) {
  const end = text.indexOf(':')
  if (end === -1) return <b>{text}</b>
  return (
    <>
      <b>{text.slice(0, end)}</b>
      {text.slice(end)}
    </>
  )
}
