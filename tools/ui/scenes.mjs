/** Checks each device state in the real app and keeps a screenshot of it. */
import assert from 'node:assert/strict'
import { phone, tablet } from './devices.mjs'
import { App, until } from './driver.mjs'

const small = [1366, 768]
const large = [1920, 1080]
const narrow = [720, 520]
const TAB = '\uE004'
const ENTER = '\uE007'

const scenes = {
  async ready({ start }) {
    const app = await start({ devices: [phone, tablet], size: large })
    await app.sees('71.4 GB free of 256 GB')
    await app.shoot('ready-1920-light')
    await app.click('Settings')
    await app.click('Dark')
    await app.sees('running for')
    await app.shoot('settings-1920-dark')
    await app.click('Device')
    await app.sees('Battery health')
    await app.shoot('ready-1920-dark')
    // The choice belongs to the service, so another client sees it too.
    await until('the saved theme', () => app.run(`document.documentElement.dataset.theme === 'dark'`))
  },

  async second({ start }) {
    const app = await start({ devices: [phone, tablet], size: small })
    await app.sees('Mara’s iPhone')
    await app.run(`document.querySelectorAll('.tab')[1].click()`)
    await app.sees('Not offered by this device')
    await app.shoot('tablet-1366-light')
    assert.match(await app.run(`document.querySelector('h1').innerText`), /^Studio iPad/)
    await app.click('Remove trust')
    await app.sees('Imported files stay where they are')
    await app.shoot('forget-1366-light')
    await app.click('Cancel')
  },

  async trust({ start }) {
    const device = { ...phone, trust: 'untrusted', answers: ['pending', 'pending', 'trusted'] }
    const app = await start({ devices: [device], size: small })
    await app.sees('Not trusted')
    await app.shoot('untrusted-1366-light')
    await app.press(TAB)
    await app.press(TAB)
    await app.press(TAB)
    assert.equal(await app.run('document.activeElement.innerText'), 'Ask to trust this computer')
    await app.shoot('focus-1366-light')
    await app.press(ENTER)
    await app.sees('Waiting for you')
    await app.shoot('pending-1366-light')
    await app.sees('Ready')
  },

  async attention({ start }) {
    const declined = { ...phone, trust: 'untrusted', answers: ['denied'] }
    const locked = { ...tablet, trust: 'locked' }
    const app = await start({ devices: [declined, locked], size: narrow })
    await app.click('Ask to trust this computer')
    await app.sees('Declined')
    await app.shoot('declined-720-light')
    await app.run(`document.querySelectorAll('.tab')[1].click()`)
    await app.sees('Enter the passcode')
    await app.shoot('locked-720-light')
  },

  async empty({ start }) {
    const app = await start({ devices: [], size: small })
    await app.sees('Connect an iPhone or iPad')
    await app.shoot('empty-1366-light')
  },

  async broken({ start }) {
    const files = { 'data/orchard/orchard.db': 'this is not a database, only text' }
    const app = await start({ size: small, files })
    await app.sees('It stopped right after starting')
    await app.shoot('broken-1366-light')
  },

  async restart({ start }) {
    const app = await start({ devices: [phone], size: small, env: { GDK_SCALE: '2' } })
    await app.sees('Mara’s iPhone')
    await app.shoot('ready-1366-double')
    // Killed outright, the app must bring the service back and reconnect by itself.
    app.service.kill('SIGKILL')
    await app.sees('USB devices cannot be seen')
    await app.sees('Seen before')
    await app.shoot('offline-1366-double')
    const health = await app.cli('health', '--json')
    assert.equal(JSON.parse(health.out).simulated, false)
  },
}

async function play(name, slot) {
  const apps = []
  const start = async (options) => {
    const app = await App.start({ slot, ...options })
    apps.push(app)
    return app
  }
  try {
    await scenes[name]({ start })
    for (const app of apps) assert.deepEqual(await app.clipped(), [], 'content is clipped')
    return `ok    ${name}`
  } catch (error) {
    await apps[0]?.shoot(`FAILED-${name}`).catch(() => {})
    process.exitCode = 1
    return `FAIL  ${name}: ${error.message}`
  } finally {
    await Promise.all(apps.map((app) => app.stop()))
  }
}

const wanted = process.argv.slice(2)
const names = wanted.length > 0 ? wanted : Object.keys(scenes)
// Three web views at a time keeps memory use modest.
let next = 0
await Promise.all(
  Array.from({ length: 3 }, async (_, worker) => {
    while (next < names.length) console.log(await play(names[next++], worker))
  }),
)
process.exit()
