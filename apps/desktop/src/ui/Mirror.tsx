import { ScreencastIcon, WarningIcon } from '@phosphor-icons/react'
import { useState } from 'react'
import type { MirrorOutput } from '../bindings/MirrorOutput'
import type { MirrorSettings } from '../bindings/MirrorSettings'
import type { MirrorSound } from '../bindings/MirrorSound'
import type { MirrorState } from '../bindings/MirrorState'
import type { Request } from '../bindings/Request'
import { count } from '../format'
import { t } from '../messages'
import { call, failureText } from '../service'

const times = [10, 60, 0] as const

/** Shows the screen of a phone in a window of its own. The phone begins it. */
export function Mirror({ state }: { state: MirrorState }) {
  const { settings, stage, sound } = state
  const [error, setError] = useState<string>()
  const [outputs, setOutputs] = useState<MirrorOutput[]>()
  const [name, setName] = useState(settings.name)
  const [port, setPort] = useState(String(settings.port))
  const isOn = stage.stage !== 'off' && stage.stage !== 'problem'

  async function send(request: Request) {
    setError(undefined)
    try {
      const reply = await call(request)
      if (reply.kind === 'mirror_outputs') setOutputs(reply.data)
    } catch (reason) {
      setError(failureText(reason))
    }
  }
  const save = (change: Partial<MirrorSettings>) =>
    void send({ method: 'save_mirror', params: { settings: { ...settings, ...change } } })
  const hear = (change: Partial<MirrorSound>) =>
    void send({ method: 'mirror_sound', params: { sound: { ...sound, ...change } } })

  return (
    <section className="mirror" aria-labelledby="mirror">
      <h2 id="mirror">{t('mirror.title')}</h2>
      <p className="quiet">{t('mirror.help')}</p>
      <div className={isOn ? 'sharing on' : 'sharing'}>
        <div role="status">
          {stage.stage === 'problem' ? (
            <p className="caution">
              <WarningIcon aria-hidden />
              <span>
                <b>{t(`mirror.problem.${stage.reason}`)}</b>{' '}
                {t(`mirror.problem.${stage.reason}.help`)}
                {stage.detail !== null && <span className="quiet"> {stage.detail}</span>}
              </span>
            </p>
          ) : stage.stage === 'code' ? (
            <p>
              {t('mirror.code')} <output className="pin">{stage.pin}</output>
            </p>
          ) : (
            <p>
              {t(`mirror.stage.${stage.stage}`, {
                name: settings.name,
                phone: stage.stage === 'showing' ? stage.phone : '',
              })}
            </p>
          )}
        </div>
        <button onClick={() => void send({ method: 'switch_mirror', params: { on: !isOn } })}>
          <ScreencastIcon aria-hidden />
          {t(isOn ? 'mirror.stop' : 'mirror.start')}
        </button>
      </div>
      {error && (
        <p role="alert" className="error">
          {error}
        </p>
      )}
      {isOn && (
        <div className="mirror-sound">
          <label>
            {t('mirror.volume')}
            <input
              type="range"
              min={0}
              max={100}
              step={5}
              value={sound.volume}
              onChange={(event) => {
                hear({ volume: Number(event.target.value) })
              }}
            />
          </label>
          <label>
            <input
              type="checkbox"
              checked={sound.muted}
              onChange={(event) => {
                hear({ muted: event.target.checked })
              }}
            />
            {t('mirror.mute')}
          </label>
          {outputs ? (
            <label>
              {t('mirror.output')}
              <select
                value={sound.output ?? ''}
                onChange={(event) => {
                  hear({ output: event.target.value || null })
                }}
              >
                <option value="">{t('mirror.output.usual')}</option>
                {outputs.map((output) => (
                  <option key={output.id} value={output.id}>
                    {output.name}
                  </option>
                ))}
              </select>
            </label>
          ) : (
            <button className="inline" onClick={() => void send({ method: 'mirror_outputs' })}>
              {t('mirror.output.choose')}
            </button>
          )}
        </div>
      )}
      <details>
        <summary>{t('mirror.settings')}</summary>
        <form
          className="mirror-settings"
          onSubmit={(event) => {
            event.preventDefault()
            save({ name, port: Number(port) })
          }}
        >
          <label>
            {t('mirror.name')}
            <input
              type="text"
              value={name}
              onChange={(event) => {
                setName(event.target.value)
              }}
            />
          </label>
          <label>
            {t('mirror.port')}
            <input
              type="number"
              min={1024}
              max={65532}
              value={port}
              onChange={(event) => {
                setPort(event.target.value)
              }}
            />
          </label>
          <button disabled={name === settings.name && port === String(settings.port)}>
            {t('mirror.save')}
          </button>
        </form>
        <div className="mirror-settings">
          <label>
            {t('mirror.visible')}
            <select
              value={settings.visible_minutes}
              onChange={(event) => {
                save({ visible_minutes: Number(event.target.value) })
              }}
            >
              {times.map((minutes) => (
                <option key={minutes} value={minutes}>
                  {t(`mirror.visible.${minutes}`)}
                </option>
              ))}
            </select>
          </label>
          <label>
            {t('mirror.rotate')}
            <select
              value={settings.rotate}
              onChange={(event) => {
                save({ rotate: event.target.value as MirrorSettings['rotate'] })
              }}
            >
              {(['none', 'left', 'right'] as const).map((way) => (
                <option key={way} value={way}>
                  {t(`mirror.rotate.${way}`)}
                </option>
              ))}
            </select>
          </label>
          <label>
            <input
              type="checkbox"
              checked={settings.full_screen}
              onChange={(event) => {
                save({ full_screen: event.target.checked })
              }}
            />
            {t('mirror.full')}
          </label>
        </div>
        <p className="quiet">
          {t('mirror.network', {
            ports: `${String(settings.port)}–${String(settings.port + 2)}`,
          })}
        </p>
        <p>
          {t('mirror.known', { count: count(state.known) })}{' '}
          {state.known > 0 && (
            <button className="inline" onClick={() => void send({ method: 'forget_mirrored' })}>
              {t('mirror.forget')}
            </button>
          )}
        </p>
      </details>
    </section>
  )
}
