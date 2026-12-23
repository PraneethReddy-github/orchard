/** Runs the real desktop app on a private display and drives it through WebDriver. */
import { spawn, spawnSync } from "node:child_process";
import { openSync } from "node:fs";
import { mkdir, mkdtemp, rm, utimes, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { dirname, join, resolve } from "node:path";
import { setTimeout as sleep } from "node:timers/promises";

const bin = resolve(process.env.ORCHARD_BIN ?? "target/ui/debug");
const ELEMENT = "element-6066-11e4-a52e-4f735466cecf";

/** Rounded corners can differ by a few pixels between two paints of the same page. */
const SPECKS = 16;

export async function until(what, attempt, limit = 15_000) {
  const end = Date.now() + limit;
  let last;
  while (Date.now() < end) {
    try {
      const value = await attempt();
      if (value) return value;
    } catch (error) {
      last = error;
    }
    await sleep(50);
  }
  throw new Error(
    `timed out waiting for ${what}${last ? `: ${last.message}` : ""}`,
  );
}

export class App {
  #children = [];

  /** `slot` keeps displays and ports apart so that scenes can run side by side. */
  static async start({
    slot,
    devices,
    size = [1180, 760],
    env = {},
    files = {},
    headless = false,
  }) {
    const app = new App();
    try {
      app.headless = headless;
      await app.#start(slot, devices, size, env, files);
    } catch (error) {
      await app.stop();
      throw error;
    }
    return app;
  }

  async #start(slot, devices, [width, height], env, files) {
    this.home = await mkdtemp(join(tmpdir(), "orchard-ui-"));
    for (const [path, text] of Object.entries(files)) {
      await mkdir(dirname(join(this.home, path)), { recursive: true });
      await writeFile(join(this.home, path), text);
      if (text.modified)
        await utimes(join(this.home, path), text.modified, text.modified);
    }
    const display = `:${90 + slot}`;
    const [port, native] = [4500 + slot * 2, 4501 + slot * 2];
    this.env = {
      ...process.env,
      HOME: this.home,
      XDG_RUNTIME_DIR: this.home,
      XDG_DATA_HOME: join(this.home, "data"),
      XDG_CACHE_HOME: join(this.home, "cache"),
      DISPLAY: display,
      GDK_BACKEND: "x11",
      LIBGL_ALWAYS_SOFTWARE: "1",
      NO_AT_BRIDGE: "1",
      ...(typeof env === "function" ? env(this.home) : env),
    };
    delete this.env.WAYLAND_DISPLAY;
    this.#spawn("Xvfb", [
      display,
      "-screen",
      "0",
      `${width}x${height}x24`,
      "-nolisten",
      "tcp",
    ]);
    if (devices) await this.startService(devices);
    this.#spawn("dbus-run-session", [
      "--",
      "tauri-driver",
      "--port",
      String(port),
      "--native-port",
      String(native),
    ]);
    this.base = `http://127.0.0.1:${port}`;
    await until(
      "the driver",
      async () => (await fetch(`${this.base}/status`)).ok,
    );
    const session = await this.#request("POST", "/session", {
      capabilities: {
        alwaysMatch: {
          "tauri:options": { application: join(bin, "orchard-desktop") },
        },
      },
    });
    this.base += `/session/${session.sessionId}`;
    await this.#request("POST", "/window/rect", { x: 0, y: 0, width, height });
  }

  async startService(devices) {
    const script = join(this.home, "devices.json");
    const placed = devices.map((d) =>
      Object.fromEntries(
        Object.entries(d).map(([key, value]) => [
          key,
          ["media", "apps", "backup", "inspect"].includes(key)
            ? join(this.home, value)
            : value,
        ]),
      ),
    );
    await writeFile(script, JSON.stringify(placed));
    this.service = this.#spawn(
      join(bin, "orchardd"),
      ["--simulate", script],
      this.headless ? { ...this.env, DISPLAY: "" } : this.env,
      openSync(join(this.home, "service.log"), "a"),
    );
    await until("the service", () =>
      this.cli("health").then((r) => r.code === 0),
    );
  }

  cli(...args) {
    return new Promise((done, fail) => {
      const child = spawn(join(bin, "orchard"), args, { env: this.env });
      // Nothing is typed, so a question for a password ends at once.
      child.stdin.end();
      let out = "";
      child.stdout.on("data", (chunk) => (out += chunk));
      child.on("error", fail);
      child.on("close", (code) => done({ code, out }));
    });
  }

  /** Copies like another program on the same display. */
  copy(data, type = "UTF8_STRING") {
    const args = ["-selection", "clipboard", "-t", type];
    const { status } = spawnSync("xclip", args, {
      input: data,
      env: this.env,
      stdio: ["pipe", "ignore", "ignore"],
    });
    if (status !== 0) throw new Error("xclip could not copy");
  }

  /** What another program would paste. */
  pasted() {
    const args = ["-selection", "clipboard", "-o", "-t", "UTF8_STRING"];
    return spawnSync("xclip", args, { env: this.env }).stdout.toString();
  }

  #spawn(command, args, env = this.env, log = "ignore") {
    const child = spawn(command, args, {
      env,
      stdio: ["ignore", "ignore", log],
      detached: true,
    });
    child.on("error", (error) => console.error(`${command}: ${error.message}`));
    this.#children.push(child);
    return child;
  }

  async #request(method, path, body) {
    const response = await fetch(this.base + path, {
      method,
      signal: AbortSignal.timeout(30_000),
      ...(body && {
        headers: { "content-type": "application/json" },
        body: JSON.stringify(body),
      }),
    });
    const { value } = await response.json();
    if (!response.ok)
      throw new Error(`${method} ${path}: ${value.error} ${value.message}`);
    return value;
  }

  run(script, ...args) {
    return this.#request("POST", "/execute/sync", {
      script: `return ${script}`,
      args,
    });
  }

  text() {
    return this.run("document.body.innerText");
  }

  sees(text) {
    return until(`"${text}"`, async () => (await this.text()).includes(text));
  }

  async click(name) {
    const element = await until(`control "${name}"`, () =>
      this.run(
        `[...document.querySelectorAll('button, input')].find((e) => e.checkVisibility() &&
          [e.innerText?.trim(), e.ariaLabel, e.labels?.[0]?.innerText.trim()].includes(arguments[0]))`,
        name,
      ),
    );
    await this.#request("POST", `/element/${element[ELEMENT]}/click`, {});
  }

  /** Chooses an entry of a list by its visible text. */
  choose(label, entry) {
    return this.run(
      `(() => {
        const list = [...document.querySelectorAll('select')].find((e) => (e.ariaLabel ?? e.labels[0].firstChild.textContent) === arguments[0]);
        list.value = [...list.options].find((o) => o.text === arguments[1]).value;
        list.dispatchEvent(new Event('change', { bubbles: true }));
      })()`,
      label,
      entry,
    );
  }

  /** Asks the service the way the page does. */
  request(method, params) {
    return this.#request("POST", "/execute/async", {
      script: `const [request, done] = arguments;
        window.__TAURI_INTERNALS__.invoke('call', { request }).then(done, (e) => done({ failed: e }))`,
      args: [{ method, params }],
    });
  }

  openDevice(index = 0) {
    return this.run(
      `document.querySelectorAll('.tab')[5 + arguments[0]].click()`,
      index,
    );
  }

  /** Drags with the mouse from the middle of one element to another. */
  async drag(from, to) {
    const middle = (selector) =>
      this.run(
        `(() => {
          const box = document.querySelector(arguments[0]).getBoundingClientRect();
          return { x: Math.round(box.x + box.width / 2), y: Math.round(box.y + box.height / 2) };
        })()`,
        selector,
      );
    const [start, end] = [await middle(from), await middle(to)];
    const move = (at) => ({ type: "pointerMove", duration: 50, ...at });
    const actions = [
      move(start),
      { type: "pointerDown", button: 0 },
      move({ x: start.x + 20, y: start.y }),
      move(end),
      { type: "pointerUp", button: 0 },
    ];
    await this.#request("POST", "/actions", {
      actions: [{ type: "pointer", id: "mouse", actions }],
    });
  }

  /** Clicks the picture at a place in the current order. */
  async pick(index, modifier) {
    await until(`picture ${index}`, () =>
      this.run(
        `(() => {
          const tile = document.getElementById('photo-' + arguments[0]);
          tile?.dispatchEvent(new MouseEvent('click', { bubbles: true, shiftKey: arguments[1] }));
          return Boolean(tile);
        })()`,
        index,
        modifier === "shift",
      ),
    );
  }

  /** Waits until so many pictures are really decoded. */
  paints(count, selector = ".tile img") {
    return until(`${count} pictures`, () =>
      this.run(
        `[...document.querySelectorAll(arguments[0])].filter((i) => i.naturalWidth > 0).length >= arguments[1]`,
        selector,
        count,
      ),
    );
  }

  async press(...keys) {
    const actions = [
      ...keys.map((value) => ({ type: "keyDown", value })),
      ...keys.toReversed().map((value) => ({ type: "keyUp", value })),
    ];
    await this.#request("POST", "/actions", {
      actions: [{ type: "key", id: "keys", actions }],
    });
  }

  /** Text that is cut off without an ellipsis, or a page that scrolls sideways. */
  clipped() {
    return this.run(`[...document.querySelectorAll('body *')]
      .filter((e) => e.scrollWidth > e.clientWidth + 1 && e.clientWidth > 0)
      .filter((e) => { const s = getComputedStyle(e);
        return s.overflowX !== 'visible' && s.textOverflow !== 'ellipsis' && !e.matches('.unseen') })
      .map((e) => e.tagName + '.' + e.className)`);
  }

  /** `moving` is for pages with progress on them, which never settle. */
  async shoot(name, { moving = false } = {}) {
    const folder = resolve(process.env.ORCHARD_SHOTS ?? "artifacts/screens");
    await mkdir(folder, { recursive: true });
    // A busy machine paints late, so accept a picture only once it stops changing.
    const image = await until("a settled picture", async () => {
      await this.#request("POST", "/execute/async", {
        script:
          "requestAnimationFrame(() => requestAnimationFrame(arguments[0]))",
        args: [],
      });
      const before = await this.#request("GET", "/screenshot");
      await sleep(250);
      const after = await this.#request("GET", "/screenshot");
      return (
        (moving || (await this.#changed(before, after)) <= SPECKS) && after
      );
    });
    await writeFile(join(folder, `${name}.png`), Buffer.from(image, "base64"));
  }

  /** Counts the pixels that differ between two pictures. */
  async #changed(before, after) {
    if (before === after) return 0;
    const files = [join(this.home, "before.png"), join(this.home, "after.png")];
    await writeFile(files[0], Buffer.from(before, "base64"));
    await writeFile(files[1], Buffer.from(after, "base64"));
    // Text that is cut off at the edge of a scrolled area flickers there in a single row, so
    // only what is at least two rows high counts.
    const { stdout, stderr } = spawnSync("convert", [
      ...files,
      ...["-compose", "difference", "-composite", "-colorspace", "gray"],
      ...["-threshold", "0", "-morphology", "Erode", "Rectangle:1x2"],
      ...["-format", "%[fx:mean*w*h]", "info:"],
    ]);
    const count = Number.parseFloat(stdout.toString());
    if (Number.isNaN(count))
      throw new Error(`could not compare pictures: ${stderr.toString()}`);
    return count;
  }

  async stop() {
    if (this.base?.includes("/session/")) {
      await fetch(this.base, { method: "DELETE" }).catch(() => {});
    }
    // Whole groups, because the driver and the app are grandchildren.
    for (const child of this.#children.reverse()) {
      try {
        process.kill(-child.pid, "SIGKILL");
      } catch {
        // Already gone.
      }
    }
    await rm(this.home, {
      recursive: true,
      force: true,
      maxRetries: 5,
      retryDelay: 100,
    });
  }
}
