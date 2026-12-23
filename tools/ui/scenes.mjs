/** Checks each device state in the real app and keeps a screenshot of it. */
import assert from "node:assert/strict";
import { execFileSync, spawn, spawnSync } from "node:child_process";
import https from "node:https";
import { createServer } from "node:net";
import {
  chmod,
  readdir,
  readFile,
  rename,
  rm,
  stat,
  writeFile,
} from "node:fs/promises";
import { join } from "node:path";
import { DatabaseSync } from "node:sqlite";
import { phone, tablet } from "./devices.mjs";
import { App, until } from "./driver.mjs";
import { pictures } from "./pictures.mjs";

const small = [1366, 768];
const large = [1920, 1080];
const narrow = [720, 520];
const TAB = "\uE004";
const ENTER = "\uE007";
const ESCAPE = "\uE00C";
const SHIFT = "shift";
const CONTROL = "\uE009";
const BACKSPACE = "\uE003";

/** A Live Photo, a picture and whatever else a scene needs. */
function camera(more) {
  const sizes = {
    "IMG_0001.HEIC": 9e5,
    "IMG_0001.MOV": 4e5,
    "IMG_0002.JPG": 2e5,
    ...more,
  };
  return Object.fromEntries(
    Object.entries(sizes).map(([name, size], index) => [
      `phone/DCIM/100APPLE/${name}`,
      Buffer.alloc(size, index + 1),
    ]),
  );
}

const scenes = {
  async ready({ start }) {
    const app = await start({ devices: [phone, tablet], size: large });
    await app.sees("71.4 GB free of 256 GB");
    await app.shoot("ready-1920-light");
    await app.click("Settings");
    await app.click("Dark");
    await app.sees("running for");
    await app.click("Run the check");
    await app.sees("Other programs using the device");
    await app.shoot("settings-1920-dark");
    await app.openDevice();
    await app.sees("Battery health");
    await app.shoot("ready-1920-dark");
    // The choice belongs to the service, so another client sees it too.
    await until("the saved theme", () =>
      app.run(`document.documentElement.dataset.theme === 'dark'`),
    );
  },

  async second({ start }) {
    const app = await start({ devices: [phone, tablet], size: small });
    await app.sees("Mara’s iPhone");
    await app.openDevice(1);
    await app.sees("Not offered by this device");
    await app.shoot("tablet-1366-light");
    assert.match(
      await app.run(`document.querySelector('h1').innerText`),
      /^Studio iPad/,
    );
    await app.click("Remove trust");
    await app.sees("Imported files stay where they are");
    await app.shoot("forget-1366-light");
    await app.click("Cancel");
  },

  async trust({ start }) {
    const device = {
      ...phone,
      trust: "untrusted",
      answers: ["pending", "pending", "trusted"],
    };
    const app = await start({ devices: [device], size: small });
    await app.sees("Not trusted");
    await app.shoot("untrusted-1366-light");
    // Photos, Clipboard, Storage, Files, Send & receive, the device, the bell, Settings, then the only action.
    for (let i = 0; i < 9; i++) await app.press(TAB);
    assert.equal(
      await app.run("document.activeElement.innerText"),
      "Ask to trust this computer",
    );
    await app.shoot("focus-1366-light");
    await app.press(ENTER);
    await app.sees("Waiting for you");
    await app.shoot("pending-1366-light");
    await app.sees("Connected");
  },

  async attention({ start }) {
    const declined = { ...phone, trust: "untrusted", answers: ["denied"] };
    const locked = { ...tablet, trust: "locked" };
    const app = await start({ devices: [declined, locked], size: narrow });
    await app.click("Ask to trust this computer");
    await app.sees("Declined");
    await app.shoot("declined-720-light");
    await app.openDevice(1);
    await app.sees("Enter the passcode");
    await app.shoot("locked-720-light");
  },

  async empty({ start }) {
    const app = await start({ devices: [], size: small });
    await app.sees("Connect an iPhone or iPad");
    await app.shoot("empty-1366-light");
  },

  async broken({ start }) {
    const files = {
      "data/orchard/orchard.db": "this is not a database, only text",
    };
    const app = await start({ size: small, files });
    await app.sees("It stopped right after starting");
    await app.shoot("broken-1366-light");
  },

  async importing({ start }) {
    const files = { "photos/.keep": "", ...camera({ "IMG_0003.MOV": 12e6 }) };
    const device = { ...phone, media: "phone", chunk_delay_ms: 150 };
    const app = await start({ devices: [device], size: small, files });
    await app.sees("3 new, 13.5 MB");
    await app.shoot("import-first-1366-light");
    const folder = join(app.home, "photos");
    const queued = await app.cli("import", folder, "--detach");
    assert.equal(queued.code, 0, queued.out);
    await app.sees("per second");
    await app.shoot("importing-1366-light", { moving: true });
    await app.click("Pause");
    await app.sees("is paused");
    await app.shoot("paused-1366-light");
    await app.click("Resume");
    await app.sees("is complete");
    await app.sees("Everything found here is saved");
    await app.shoot("imported-1366-light");
    const checked = await app.cli("--json", "verify", folder);
    assert.equal(checked.code, 0, checked.out);
    assert.equal(JSON.parse(checked.out).verified, 4);
    // Asking again must not copy anything.
    assert.match((await app.cli("import")).out, /^Nothing new/);
  },

  async problems({ start }) {
    const files = { "photos/.keep": "", ...camera({}) };
    const app = await start({
      devices: [{ ...phone, media: "phone" }],
      size: large,
      files,
    });
    await app.sees("2 new");
    await app.click("Settings");
    await app.click("Dark");
    await app.openDevice();
    await rm(join(app.home, "phone/DCIM/100APPLE/IMG_0002.JPG"));
    const folder = join(app.home, "photos");
    assert.equal((await app.cli("import", folder)).code, 2);
    await app.sees("some files are missing");
    await app.shoot("incomplete-1920-dark");
    await app.click("Show reasons");
    await app.sees("IMG_0002.JPG");
    await app.shoot("reasons-1920-dark");
  },

  async drive({ start }) {
    const files = { "photos/.keep": "", ...camera({}) };
    const app = await start({
      devices: [{ ...phone, media: "phone" }],
      size: narrow,
      files,
    });
    await app.sees("2 new");
    const folder = join(app.home, "photos");
    await app.cli("import", folder);
    await app.sees("Everything found here is saved");
    await rename(folder, `${folder}-away`);
    await writeFile(
      join(app.home, "phone/DCIM/100APPLE/IMG_0009.JPG"),
      Buffer.alloc(5000, 9),
    );
    await app.click("Check again");
    await app.click("Import 1 new");
    await app.sees("Connect the drive");
    await app.shoot("drive-720-light");
    await rename(`${folder}-away`, folder);
    await app.sees("is complete");
  },

  async photos({ start }) {
    const files = { "photos/.keep": "", ...pictures("phone", 160) };
    const app = await start({
      devices: [{ ...phone, media: "phone" }],
      size: small,
      files,
    });
    await app.sees("161 new");
    await app.click("Photos");
    await app.sees("161 items");
    await app.paints(12);
    await app.shoot("photos-1366-light");

    await app.pick(1);
    await app.sees("On the device");
    await app.sees("No verified copy");
    await app.click("View");
    await app.paints(1, ".viewer img");
    await app.shoot("viewer-1366-light");
    await app.press(ESCAPE);

    // The damaged one says why there is nothing to see.
    await app.pick(0);
    await app.click("View");
    await until("a reason", () =>
      app.run(`document.querySelector('.viewer [role=alert]')?.innerText`),
    );
    await app.shoot("viewer-damaged-1366-light");
    await app.press(ESCAPE);

    const folder = join(app.home, "photos");
    // The folder dialog belongs to the desktop and cannot be driven from here.
    await app.request("add_archive", { path: folder });
    await app.pick(1);
    await app.pick(4, SHIFT);
    await app.sees("4 selected");
    await app.shoot("photos-selected-1366-light");
    await app.click("Import 4");
    await app.sees("is complete");
    await app.choose("Where", "Saved");
    await app.sees("4 items");
    await app.pick(0);
    await app.sees("Saved and compared");
    await app.shoot("photos-saved-1366-light");
  },

  async library({ start }) {
    const files = pictures("phone", 400);
    const app = await start({
      devices: [{ ...phone, media: "phone" }],
      size: large,
      files,
    });
    await app.click("Settings");
    await app.click("Dark");
    await app.click("Photos");
    await app.sees("401 items");
    await app.paints(24);
    await app.shoot("photos-1920-dark");
    await app.choose("Size", "List");
    await app.sees("IMG_0400");
    await app.paints(8);
    await app.shoot("photos-list-1920-dark");
    await app.click("2024");
    await app.sees("2024");
    await app.run(`document.querySelector('.tools input').focus()`);
    await app.press("z");
    await app.sees("No name matches");
    await app.shoot("photos-none-1920-dark");
    await app.click("Show everything");
    await app.sees("401 items");
  },

  async export({ start }) {
    const files = {
      "photos/.keep": "",
      "out/.keep": "",
      ...pictures("phone", 12),
    };
    const app = await start({
      devices: [{ ...phone, media: "phone" }],
      size: small,
      files,
    });
    const [folder, out] = ["photos", "out"].map((f) => join(app.home, f));
    assert.equal((await app.cli("import", folder)).code, 0);
    // The window offers the folder of the last export, because the folder dialog belongs
    // to the desktop and cannot be driven from here.
    const shown = await app.cli("export", out, "--find", "IMG_0002");
    assert.equal(shown.code, 0, shown.out);
    assert.match(shown.out, /would copy: IMG_0002/);
    assert.deepEqual(await readdir(out), [".keep"]);
    await app.sees("1 file would be copied");
    await app.click("Cancel");

    await app.click("Photos");
    await app.paints(3);
    await app.pick(1);
    await app.click("Export…");
    await app.sees("Export 1 item");
    await app.shoot("export-1366-light");
    await app.click("Show names");
    await app.sees("1 file would be copied");
    await app.click("Show files");
    await app.sees("What would be copied");
    await app.shoot("export-plan-1366-light");
    await app.press(ESCAPE);
    await app.click("Copy 1 file");
    await app.sees("Export finished");
    const names = await readdir(out, { recursive: true });
    assert.equal(
      names.filter((n) => n.endsWith(".JPG")).length,
      1,
      names.join(),
    );

    await app.click("Settings");
    await app.click("Dark");
    await app.click("Photos");
    await app.click("Export…");
    await app.run(
      `[...document.querySelectorAll('.export [type=radio]')][2].click()`,
    );
    await app.shoot("export-video-1366-dark");
    await app.click("Export");
    await app.sees("1 not possible");
    await app.shoot("export-failed-1366-dark");
  },

  async small_library({ start }) {
    const app = await start({
      devices: [{ ...phone, media: "phone" }],
      size: narrow,
      files: pictures("phone", 40),
    });
    await app.click("Photos");
    await app.sees("41 items");
    await app.paints(1); // How many fit depends on how the months fall.
    // Every tab has its place in a narrow window.
    const right = `Math.max(...[...document.querySelectorAll('.tab')].map((t) => t.getBoundingClientRect().right))`;
    assert.ok(await app.run(`${right} <= innerWidth`));
    await app.shoot("photos-720-light");
    await app.pick(1);
    await app.sees("On the device");
    await app.shoot("photos-selected-720-light");
  },

  async clipboard({ start }) {
    const app = await start({ devices: [phone], size: small });
    await app.click("Clipboard");
    await app.sees("Nothing is read until you turn this on");
    await app.shoot("clipboard-off-1366-light");
    app.copy("copied before it was wanted");
    await app.click("Keep a history");
    await app.sees("Copy something in any program");
    const line = "Fährt der Zug um 9:40? 🚆\nGleis 7, Wagen 12";
    await until("the first entry", () => {
      app.copy(line);
      return app.text().then((text) => text.includes("Gleis 7"));
    });
    app.copy("https://example.org/tickets?ref=4711");
    await app.sees("example.org");
    const [picture] = Object.values(pictures("p", 1));
    app.copy(picture, "image/jpeg");
    await app.paints(1, ".entry img");
    app.copy(
      Array(12).fill("A longer paragraph that needs several lines.").join(" "),
    );
    await app.sees("A longer paragraph");
    assert.ok(!(await app.text()).includes("copied before"));
    await app.run(`[...document.querySelectorAll('.entry')]
      .find((e) => e.innerText.includes('example.org'))
      .querySelector('[aria-label=Pin]').click()`);
    await until("a pinned entry", () =>
      app.run(`document.querySelectorAll('.pinned').length === 1`),
    );
    await app.shoot("clipboard-1366-light");
    // Another program can paste what is chosen here.
    await app.run(`[...document.querySelectorAll('.entry .body')]
      .find((e) => e.innerText.includes('Gleis 7')).click()`);
    await until("the copied text", () => app.pasted() === line);
    // Search ignores case beyond ASCII, and waits until the typing stops.
    await app.run(`document.querySelector('.tools input').focus()`);
    for (const key of "FÄHRT") await app.press(key);
    await until("only the matching entry", async () => {
      const text = await app.text();
      return text.includes("Gleis 7") && !text.includes("example.org");
    });
    await app.press(CONTROL, "a");
    await app.press(BACKSPACE);
    await app.sees("example.org");
    // Removing an entry hands the focus to the next one.
    await app.run(`[...document.querySelectorAll('.entry')]
      .find((e) => e.innerText.includes('A longer paragraph'))
      .querySelector('[aria-label=Remove]').click()`);
    await until("the entry to go and the focus to move", () =>
      app.run(`!document.body.innerText.includes('A longer paragraph')
        && document.activeElement.closest('.entry') !== null`),
    );
    // A menu opens on a click, not on an arrow key, and Escape closes it.
    await app.click("Private mode");
    await app.sees("Until I end it");
    await app.shoot("clipboard-menu-1366-light");
    await app.press(ESCAPE);
    assert.ok(!(await app.text()).includes("Until I end it"));
    await app.click("Private mode");
    await app.click("For 60 minutes");
    await app.sees("Private mode until");
    await until("the focus on the button that took its place", () =>
      app.run(`document.activeElement.innerText === 'End private mode'`),
    );
    app.copy("not for the history");
    await app.shoot("clipboard-private-1366-light", { moving: true });
    assert.ok(!(await app.text()).includes("not for the history"));
    await app.click("End private mode");
    await until("the focus back on the menu", () =>
      app.run(`document.activeElement.innerText === 'Private mode'`),
    );
    await app.click("Clear history…");
    await app.sees("Pinned entries stay");
    await app.shoot("clipboard-clear-1366-light");
    await app.click("Clear history");
    await until("only the pinned entry", () =>
      app.run(`document.querySelectorAll('.entry').length === 1`),
    );
  },

  async storage({ start }) {
    const files = {
      "photos/.keep": "",
      "second/.keep": "",
      ...camera({ "IMG_0003.MOV": 3e6 }),
    };
    const app = await start({
      devices: [{ ...phone, media: "phone" }],
      size: small,
      files,
    });
    await app.click("Storage");
    await app.sees("No folder for your photos yet");
    await app.shoot("storage-empty-1366-light");
    const [folder, second] = ["photos", "second"].map((f) => join(app.home, f));
    assert.equal((await app.cli("import", folder)).code, 0);
    await app.sees("No second copy");
    await app.shoot("storage-single-1366-light");
    await app.click("Check every file");
    await app.sees("4 files are unchanged.");
    for (const f of [folder, second]) await rm(join(f, ".keep"));
    const { archives } = (await app.request("snapshot")).data.imports;
    const params = { archive: archives[0].id, path: second, confirmed: true };
    assert.equal((await app.request("add_replica", params)).kind, "replica");
    await app.click("Compare with the archive");
    await app.sees("Copy 4 new files");
    await app.shoot("storage-plan-1366-light");
    await app.click("Update the copy");
    await app.sees("4 files written and read back.");
    const copied = await app.cli("--json", "verify", second);
    assert.equal(JSON.parse(copied.out).verified, 4, copied.out);
    // Damage that leaves the size as it was.
    const names = await readdir(second, { recursive: true });
    const damaged = names.find((name) => name.endsWith("IMG_0002.JPG"));
    await writeFile(join(second, damaged), Buffer.alloc(2e5, 77));
    await app.run(`document.querySelectorAll('.pair > section')[1]
      .querySelectorAll('button').forEach((b) => b.innerText === 'Check every file' && b.click())`);
    await app.sees("1 file is missing or damaged.");
    await app.sees("Show files");
    await app.run(
      `[...document.querySelectorAll('summary')].find((s) => s.innerText === 'Show files').click()`,
    );
    await app.sees("damaged");
    await app.shoot("storage-damaged-1366-light");
    await app.click("Compare with the archive");
    await app.sees("Replace 1 file that differs");
    await app.click("Update the copy");
    await app.sees("1 moved aside.");
    await app.sees("Not checked since the last update.");
    const same = await app.cli("replica", "sync", folder, second);
    assert.equal(same.code, 0, same.out);
    assert.match(same.out, /^4 files are equal/);
    await app.click("Settings");
    await app.click("Dark");
    await app.click("Storage");
    await app.sees("1 moved aside.");
    await app.shoot("storage-updated-1366-dark");

    const usage = await app.cli("usage");
    assert.match(usage.out, /3 photos and videos, /);
    assert.doesNotMatch(usage.out, /not connected/);
    await app.sees("71.4 GB free of 256 GB.");
    await app.run(`document.querySelector('.usage').scrollIntoView()`);
    await app.shoot("storage-usage-1366-dark");
    await app.click("Video");
    await app.sees("1 item");
  },

  async integrations({ start }) {
    const app = await start({
      devices: [{ ...phone, media: "phone" }],
      size: small,
      files: { ...camera(), "archive/.keep": "" },
    });
    await app.sees("71.4 GB free");
    const cli = async (...args) => {
      const done = await app.cli(...args);
      assert.equal(done.code, 0, `${args.join(" ")}: ${JSON.stringify(done)}`);
      return done.out;
    };
    await cli(
      "integrations",
      "add-addon",
      join(import.meta.dirname, "../../examples/addons/import-log"),
    );
    await app.click("Settings");
    await app.sees("Other programs");
    await app.run(`document.querySelector('.integrations summary').click()`);
    await app.sees("Writes a line into a table");
    await app.click("Allow");
    await app.sees("It may read all photos in the import folder.");
    await app.shoot("addon-1366-light");
    await app.run(
      `document.querySelector('.integrations dialog .primary').click()`,
    );
    await app.sees("Stop allowing");
    await cli("integrations", "add-token", "script");
    await cli("import", join(app.home, "archive"));
    await app.sees("3 files noted.");
    await app.run(`document.querySelector('.integrations').scrollIntoView()`);
    await app.shoot("integrations-1366-light");
    // A second import finds nothing new, so there is nothing to tell.
    await cli("import", join(app.home, "archive"));
    const state = JSON.parse(await cli("--json", "integrations"));
    assert.equal(state.deliveries.length, 1);
  },

  async lock({ start }) {
    const app = await start({ devices: [phone], size: small });
    await app.sees("71.4 GB free");
    await app.click("Settings");
    await app.sees("Lock this window");
    await app.run(
      `[...document.querySelectorAll('legend')].find((l) => l.innerText === 'Lock this window').scrollIntoView()`,
    );
    const fields = `[...document.querySelectorAll('.secret-fields input[type=password]')]`;
    for (const index of [0, 1]) {
      await app.run(`${fields}[${index}].focus()`);
      await app.press(..."pear");
    }
    await app.shoot("lock-settings-1366-light");
    await app.click("Turn on");
    await app.click("Lock now");
    await app.sees("Orchard is locked");
    assert.equal(
      await app.run(`document.body.innerText.includes('Mara')`),
      false,
    );
    await app.shoot("lock-1366-light");
    await app.press(..."pear");
    await app.press(ENTER);
    await app.sees("Lock this window");
    const off = await app.cli("lock", "off");
    assert.equal(off.code, 0, off.out);
  },

  async tools({ start }) {
    const files = {
      "inspect/log.txt":
        "Dec 22 22:30:01 backboardd[66]: display on\nDec 22 22:30:02 sharingd[71]: found Mara’s iPhone at 192.168.1.7\n",
      "inspect/apps.json": JSON.stringify([
        {
          id: "org.example.notes",
          name: "Field Notes",
          version: "4.2",
          is_system: false,
          shares_documents: true,
        },
        {
          id: "com.example.system",
          name: "System",
          version: null,
          is_system: true,
          shares_documents: false,
        },
      ]),
      "inspect/crashes/Field Notes-2026-12-20-101500.ips":
        '{"app_name":"Field Notes"}',
      "inspect/screen.png": Buffer.from(
        "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNk+M9QDwADhgGAWjR9awAAAABJRU5ErkJggg==",
        "base64",
      ),
      "out/.keep": "",
    };
    const app = await start({
      devices: [{ ...phone, inspect: "inspect" }],
      size: small,
      files,
    });
    await app.sees("71.4 GB free");
    await app.openDevice();
    await app.run(`document.querySelector('.tools summary').click()`);
    await app.sees("Developer mode is off.");
    await app.click("Installed apps");
    await app.sees("Field Notes");
    await app.click("Crash reports");
    await app.sees("Save 1 report…");
    await app.click("Read the log…");
    await app.click("Read it");
    await app.sees("2 lines");
    await app.run(`document.querySelector('.tools').scrollIntoView()`);
    await app.shoot("tools-1366-light");
    const out = join(app.home, "out");
    const log = await app.cli("inspect", "log", "--yes", "--to", out);
    assert.equal(log.code, 0, log.out);
    const text = await readFile(log.out.trim(), "utf8");
    assert.match(text, /found <device> at <ip address>/);
    assert.notEqual((await app.cli("inspect", "log")).code, 0);
    const picture = await app.cli("inspect", "screenshot", "--to", out);
    assert.equal(picture.code, 0, picture.out);
  },

  async rules({ start }) {
    const files = { "photos/.keep": "", ...camera() };
    const app = await start({
      devices: [{ ...phone, media: "phone" }],
      size: small,
      files,
    });
    assert.equal((await app.cli("import", join(app.home, "photos"))).code, 0);
    await app.click("Storage");
    await app.sees("New rule…");
    await app.run(
      `document.querySelector('[aria-labelledby="rules-title"]').scrollIntoView()`,
    );
    await app.click("New rule…");
    await app.click("What it would do now");
    await app.sees("Imports 0 new files.");
    await app.shoot("rules-editor-1366-light");
    await app.click("Save");
    await app.sees("Save new photos");
    await app.click("Run now");
    await app.sees("Done,");
    await app.run(
      `document.querySelector('[aria-labelledby="rules-title"]').scrollIntoView()`,
    );
    await app.run(`document.querySelector('.backups summary').click()`);
    await app.sees("3 files read and sound.");
    await app.shoot("rules-1366-light");
    await app.click("Activity");
    await app.sees("3 files imported from Mara’s iPhone");
    await app.sees("Save new photos: Done");
    await app.shoot("activity-1366-light");
    await app.click("Close");
    const again = await app.cli("rules", "run", "save new photos");
    assert.equal(again.code, 0, again.out);
    assert.match(again.out, /done\. Nothing new to import\./);
  },

  async backups({ start }) {
    const ids = ["aa", "bb", "cc"].map((start) => start.padEnd(40, "0"));
    const files = Object.fromEntries(
      ids.map((id, n) => [
        `device/${id.slice(0, 2)}/${id}`,
        Buffer.alloc(3e5 * (n + 1), n + 1),
      ]),
    );
    const app = await start({
      devices: [{ ...phone, backup: "device", chunk_delay_ms: 700 }],
      size: small,
      files: {
        ...files,
        "device/Manifest.plist": `<plist version="1.0"><dict><key>IsEncrypted</key><false/></dict></plist>`,
        "drive/letter.txt": "not a backup",
      },
    });
    const list = new DatabaseSync(join(app.home, "device/Manifest.db"));
    list.exec("CREATE TABLE Files (fileID TEXT, flags INTEGER)");
    for (const id of ids)
      list.prepare("INSERT INTO Files VALUES (?, 1)").run(id);
    list.close();
    await app.click("Storage");
    await app.sees("Choose a folder for backups…");
    const early = await app.cli("backup", "create");
    assert.equal(early.code, 1);
    const folder = await app.cli("backup", "folder", join(app.home, "drive"));
    assert.match(folder.out, /drive\/Device backups/);
    await app.sees("They leave out saved passwords");
    // The phone in this scene uses more than the drive of a test machine may have.
    await app.request("start_backup", { udid: phone.udid, confirmed: true });
    await app.sees("Backing up…");
    await app.shoot("backups-running-1366-light", { moving: true });
    await app.sees("of it new");
    await writeFile(join(app.home, `device/bb/${ids[1]}`), "changed");
    assert.equal((await app.cli("backup", "create", "--confirm")).code, 0);
    await until("two backups", () =>
      app.run(`document.querySelectorAll('.backups .made > li').length === 2`),
    );
    await app.click("Compare");
    await app.sees("changed (");
    const { made } = (await app.request("snapshot")).data.backups;
    assert.equal(made.length, 2);
    // Damage in a file that both share, with the size as it was.
    const shared = join(phone.udid, ids[0].slice(0, 2), ids[0]);
    const newest = join(
      app.home,
      "drive/Device backups",
      phone.udid,
      made[0].id,
    );
    await writeFile(join(newest, shared), Buffer.alloc(3e5, 9));
    const check = await app.cli("backup", "check", made[0].id);
    assert.equal(check.code, 2, check.out);
    await app.sees("The next backup will not build on it.");
    await app.run(`document.querySelector('.backups').scrollIntoView()`);
    await app.shoot("backups-damaged-1366-light");
    await app.click("Set a password…");
    await app.sees("Without it nobody can read or restore these backups");
    for (const key of [..."secret", TAB, ..."secret"]) await app.press(key);
    await app.shoot("backups-password-1366-light");
    await app.press(ENTER);
    await app.sees("New backups of this device are encrypted.");
    await app.click("Settings");
    await app.click("Dark");
    await app.click("Storage");
    await app.sees("New backups of this device are encrypted.");
    await app.shoot("backups-1366-dark");
  },

  async inside({ start }) {
    const app = await start({
      devices: [{ ...phone, backup: "device", chunk_delay_ms: 0 }],
      size: small,
      files: { "drive/letter.txt": "not a backup", "out/other.txt": "stays" },
    });
    const device = join(app.home, "device");
    execFileSync("target/ui/debug/examples/test_backup", [device, "secret"]);
    await app.cli("backup", "folder", join(app.home, "drive"));
    const create = await app.cli("backup", "create", "--confirm");
    assert.equal(create.code, 0, create.out);
    const { id } = (await app.request("snapshot")).data.backups.made[0];
    await app.click("Storage");
    await app.click("Look inside…");
    await app.sees("This backup is encrypted.");
    for (const key of [..."wrong", ENTER]) await app.press(key);
    await app.sees("The password is wrong.");
    await app.shoot("inside-locked-1366-light");
    await app.run(`document.querySelector('.inside input').select()`);
    for (const key of [..."secret", ENTER]) await app.press(key);
    await app.sees("Bakery Lindholm");
    await app.shoot("inside-contacts-1366-light");
    await app.click("Calendar");
    await app.sees("Boat trip");
    await app.click("Messages");
    await app.click("+33600000001");
    await app.sees("I bring the jackets");
    await app.shoot("inside-messages-1366-light");
    await app.click("Notes");
    await app.sees("Locked with a password of its own.");
    await app.click("Apps and files");
    await app.sees("1 app was installed.");
    await app.shoot("inside-places-1366-light");
    // The window for choosing a folder belongs to the desktop, so this goes past it.
    await app.request("extract_backup", {
      udid: phone.udid,
      id,
      wanted: { what: "personal", kind: "messages" },
      folder: join(app.home, "out"),
    });
    await app.sees("Saved in ");
    await app.shoot("inside-saved-1366-light");
    const [folder] = (await readdir(join(app.home, "out"))).filter(
      (name) => name !== "other.txt",
    );
    const picture = "Boat crew attachments/pier.jpg";
    const copy = await readFile(join(app.home, "out", folder, picture), "utf8");
    assert.equal(copy, "picture");
    const calls = await app.cli("backup", "show", id, "calls");
    assert.match(calls.out, /missed from \+46800000/);
    await app.click("Close");
    await until("it is closed", async () => {
      const reply = await app.cli("backup", "show", id, "calls");
      return reply.code !== 0;
    });
    const scripted = await app.cli("backup", "restore", id, "--to", "Mara");
    assert.equal(scripted.code, 1);
    await app.click("Restore…");
    await app.press(TAB);
    for (const key of [..."secret", ENTER]) await app.press(key);
    await app.sees("Replace and restore");
    await app.shoot("restore-1366-light");
    const { connected } = (await app.request("snapshot")).data;
    await app.run(`document.querySelector('dialog.wide[open] input').focus()`);
    for (const key of [...connected[0].facts.name, ENTER]) await app.press(key);
    await until("it is restored", async () => {
      const { ended } = (await app.request("snapshot")).data.backups;
      return ended[phone.udid].work === "restore";
    });
    const { ended } = (await app.request("snapshot")).data.backups;
    assert.equal(ended[phone.udid].problem, null);
    await readFile(join(app.home, "device.restored/Manifest.db"));
  },

  async files({ start }) {
    const app = await start({
      devices: [{ ...phone, media: "phone", apps: "apps" }],
      size: small,
      files: {
        ...camera(),
        "apps/Notes/Shopping.txt": "Milk\nBread\nApples\n",
        "apps/Notes/Old/list.txt": "old",
        "Documents/Trip/plan.txt": "Lisbon on Friday\n",
        "Documents/Budget.pdf": "%PDF-1.7 nothing",
      },
    });
    const pane = (side) => `[data-side="${side}"]`;
    const row = (side, name) =>
      until(`"${name}" on side ${side}`, () =>
        app.run(
          `(() => {
            const row = [...document.querySelectorAll('[data-side="${side}"] [role=option]')]
              .find((e) => e.querySelector('.name').firstChild.textContent === arguments[0]);
            document.querySelector('[data-found="${side}"]')?.removeAttribute('data-found');
            if (row) row.dataset.found = '${side}';
            return Boolean(row);
          })()`,
          name,
        ),
      );
    const enter = async (side, name) => {
      await row(side, name);
      await app.run(
        `document.querySelector('[data-found="${side}"]').dispatchEvent(new MouseEvent('dblclick', { bubbles: true }))`,
      );
    };
    const pick = async (side, name) => {
      await row(side, name);
      await app.run(`document.querySelector('[data-found="${side}"]').click()`);
    };
    const press = (side, name) =>
      app.run(
        `[...document.querySelectorAll('${pane(side)} button')]
          .find((b) => b.innerText === arguments[0] && !b.disabled).click()`,
        name,
      );
    await app.click("Files");
    await enter(0, "Documents");
    await enter(1, "DCIM");
    await enter(1, "100APPLE");
    await row(1, "IMG_0001.HEIC");
    await app.sees("Read-only.");
    await app.shoot("files-1366-light");

    // From the phone to this computer with the mouse.
    await row(1, "IMG_0002.JPG");
    await app.drag('[data-found="1"]', `${pane(0)} [role=listbox]`);
    await app.sees("Files copied");
    await row(0, "IMG_0002.JPG");
    const copied = await readFile(join(app.home, "Documents/IMG_0002.JPG"));
    assert.equal(copied.length, 2e5);
    await app.click("Close");

    // A photo on the phone shows where it is saved and how to remove it there.
    await app.sees("3 entries.");
    await enter(1, "IMG_0002.JPG");
    await app.sees("To remove it from the device");
    await app.sees("Import it first.");
    await app.shoot("files-photo-1366-light");
    await app.press(ESCAPE);

    // Into an app and changes there.
    await app.choose("Place on the right", "Notes on Mara’s iPhone");
    await pick(0, "Trip");
    await press(0, "Copy to the right");
    await row(1, "Trip");
    await app.click("Close");
    await pick(1, "Shopping.txt");
    await press(1, "Details");
    await app.sees("Apples");
    await app.shoot("files-text-1366-light");
    await app.press(ESCAPE);
    await press(1, "New folder…");
    await app.press(..."N");
    await app.press(ENTER);
    await row(1, "N");
    await pick(1, "Old");
    await press(1, "Delete…");
    await app.sees("Delete Old for good?");
    await app.shoot("files-delete-1366-light");
    await app.click("Delete for good");
    await until("the folder to go", async () => {
      const left = await readdir(join(app.home, "apps/Notes"));
      return !left.includes("Old");
    });

    // Searching goes below the folder.
    await app.click("Settings");
    await app.click("Dark");
    await app.click("Files");
    await app.click("Search in this folder");
    await app.press(..."p");
    await app.press(..."l");
    await app.press(ENTER);
    await row(0, "plan.txt");
    await app.shoot("files-search-1366-dark");

    const { code, out } = await app.cli("files", "list", "Notes:/Trip");
    assert.equal(code, 0, out);
    assert.match(out, /17 B {2}plan\.txt/);
    const target = join(app.home, "Documents/Trip");
    const both = await app.cli("files", "copy", "phone:/DCIM", target);
    assert.equal(both.code, 0, both.out);
    assert.match(both.out, /^3 of 3 files copied/);
    const refused = await app.cli(
      "files",
      "remove",
      "phone:/DCIM",
      "--forever",
    );
    assert.equal(refused.code, 1);
  },

  async phones({ start }) {
    const files = {
      "Itinerary Lisbon.pdf": Buffer.alloc(48_000, 7),
      "Lisbon/tickets.txt": "Tram 28",
    };
    const app = await start({ devices: [], size: small, files });
    await app.click("Send & receive");
    await app.sees("Nothing is reachable until you switch this on");
    await app.shoot("phones-off-1366-light");
    await app.click("Switch on");
    await app.sees("Tailscale is not installed");
    await app.shoot("phones-problem-1366-light");

    const [certificate, key] = ["phone.crt", "phone.key"].map((f) =>
      join(app.home, f),
    );
    execFileSync("openssl", [
      ...["req", "-x509", "-newkey", "ec", "-nodes", "-days", "2"],
      ...["-pkeyopt", "ec_paramgen_curve:prime256v1", "-subj", "/CN=localhost"],
      ...["-addext", "subjectAltName=DNS:localhost"],
      ...["-keyout", key, "-out", certificate],
    ]);
    const settings = (await app.request("settings")).data;
    const route = { kind: "own", host: "localhost", certificate, key };
    const port = 18473;
    settings.wireless = { ...settings.wireless, on: true, route, port };
    await app.request("save_settings", { settings });
    await app.sees("iPhones will refuse this certificate");
    const ca = await readFile(certificate);
    let access;
    const phone = (method, path, body) =>
      new Promise((done, failed) => {
        const request = https.request(
          `https://localhost:${port}/v1/${path}`,
          {
            method,
            ca,
            headers: {
              "content-type": "application/json",
              ...(access && { authorization: `Bearer ${access}` }),
            },
          },
          async (answer) => {
            const chunks = await answer.toArray();
            done(JSON.parse(Buffer.concat(chunks).toString()));
          },
        );
        request.on("error", failed);
        request.end(Buffer.isBuffer(body) ? body : JSON.stringify(body));
      });

    await app.click("Connect a phone…");
    await app.sees("Create the shortcut that knows this computer");
    await app.shoot("phones-guide-1366-light");
    await app.click("Make a code");
    await app.sees("works once");
    const code = await app.run(`document.querySelector('output').innerText`);
    await app.run(`document.querySelector('.code').scrollIntoView()`);
    await app.shoot("phones-code-1366-light");
    await app.click("Close");
    const asking = phone("POST", "pair", { code, name: "Mara’s iPhone" });
    await app.sees("Allow “Mara’s iPhone”?");
    await app.shoot("phones-question-1366-light");
    await app.click("Allow");
    access = (await asking).token;
    assert.ok(access);
    await app.sees("Never used its access yet");

    const names = "IMG_2041.HEIC\nIMG_2042.HEIC\nLetter.pdf";
    const { offer } = await phone("POST", "offers", { names });
    await app.sees("waits for your answer");
    const paths = ["Itinerary Lisbon.pdf", "Lisbon"].map((name) =>
      join(app.home, name),
    );
    const sent = await app.cli("send", "--phone", "mara’s iphone", ...paths);
    assert.equal(sent.code, 0, sent.out);
    assert.match((await app.cli("phones")).out, /0 of 2 files to Mara/);
    await app.sees("can be fetched until");
    // Another program than the one that packed it can open the folder.
    const { items } = await phone("GET", "outbox");
    assert.deepEqual(
      items.map((item) => item.name),
      ["Itinerary Lisbon.pdf", "Lisbon.zip"],
    );
    const waiting = join(app.home, "data/orchard/outgoing");
    const [packed] = await readdir(waiting);
    const listed = execFileSync("python3", [
      ...["-m", "zipfile", "-l", join(waiting, packed)],
    ]);
    assert.match(listed.toString(), /Lisbon\/tickets\.txt/);
    await app.click("Share for 15 minutes");
    await app.sees("Phones can fetch whatever is on the clipboard");
    await app.shoot("phones-1366-light");
    await app.click("Accept");
    await app.sees("accepted, waiting for the phone");
    for (const [index, size] of [9e5, 7e5, 4e4].entries()) {
      const path = `offers/${offer}/files/${index + 1}`;
      const answer = await phone("PUT", path, Buffer.alloc(size, index));
      assert.equal(answer.state, "done");
    }
    await app.sees("received");
    const { folder } = (await app.request("snapshot")).data.wireless;
    assert.deepEqual((await readdir(folder)).sort(), names.split("\n"));
    await app.click("Settings");
    await app.click("Show “Send to iPhone” in Dolphin and Nautilus");
    await app.sees("Right-click files or folders");
    // The way Nautilus runs it: with names from the folder that it shows.
    const script = join(app.home, "data/nautilus/scripts/Send to iPhone");
    await until("the script is there", () =>
      readFile(script).then(
        () => true,
        () => false,
      ),
    );
    await writeFile(join(app.home, "-one more.txt"), "x");
    execFileSync(script, ["-one more.txt"], { cwd: app.home, env: app.env });
    const { items: all } = await phone("GET", "outbox");
    // No name can be taken for an option of a program.
    assert.equal(all.at(-1).name, "_one more.txt");
    // Places like a search have no files to give.
    const { stderr } = spawnSync(script, [], { env: app.env });
    assert.match(stderr.toString(), /only files on this computer/);
    const [entry] = await readdir(join(app.home, "data/kio/servicemenus"));
    assert.match(entry, /\.desktop$/);
    await app.click("Send & receive");
    const url = "https://recipes.example/plum-cake";
    await phone("POST", "notes", { url });
    await app.sees(url);
    const note = ["handoff", "note", "--task", "Water the plants"];
    assert.equal((await app.cli(...note)).code, 0);
    await app.sees("waits for “Get Notes from Linux”");
    const { items: notes } = await phone("GET", "notes");
    assert.deepEqual(
      notes.map(({ kind, text }) => [kind, text]),
      [["task", "Water the plants"]],
    );
    await phone("POST", `notes/${notes[0].id}/done`);
    // One entry of the history, instead of whatever is copied.
    await app.click("Clipboard");
    await app.click("Keep a history");
    await app.sees("Nothing copied yet");
    await app.request("add_clip", { text: "Gate B14" });
    await app.sees("Gate B14");
    await app.run(
      `document.querySelector('[aria-label="Let a phone fetch it"]').click()`,
    );
    await app.sees("A phone can fetch this entry once");
    await app.shoot("clipboard-shared-1366-light");
    const shared = await phone("GET", "clipboard?as=json");
    assert.match(JSON.stringify(shared), /Gate B14/);

    // A second phone, connected without the window. Now the file managers offer both.
    const may = ["phones", "pair", "--yes", "--may", "get-files"];
    const pairing = spawn("target/ui/debug/orchard", may, { env: app.env });
    let told = "";
    pairing.stderr.on("data", (text) => (told += text));
    await until("there is a code", () => /Code: +\S/.test(told));
    const [, second] = /Code: +(\S+)/.exec(told);
    const other = phone("POST", "pair", { code: second, name: "Work" });
    assert.ok((await other).token);
    const both = async () => (await readdir(script).catch(() => [])).sort();
    await until("both have an entry", async () => (await both()).length === 2);
    assert.deepEqual(await both(), ["Mara’s iPhone", "Work"]);
    execFileSync(join(script, "Work"), ["-one more.txt"], {
      cwd: app.home,
      env: app.env,
    });
    assert.match((await app.cli("phones")).out, /0 of 1 files to Work/);
    const less = ["phones", "change", "work", "--deny", "get-files"];
    assert.equal((await app.cli(...less)).code, 0);
    await until("one is no choice", () => stat(script).then((s) => s.isFile()));
    assert.equal((await app.cli("phones", "remove", "work")).code, 0);

    const dark = ["settings", "set", "theme", "dark"];
    assert.equal((await app.cli(...dark)).code, 0);
    assert.match((await app.cli("settings")).out, /^theme = "dark"$/m);
    await app.run("window.dispatchEvent(new Event('focus'))");
    await until("the window follows", () =>
      app.run("document.documentElement.dataset.theme === 'dark'"),
    );
    await app.click("Send & receive");
    await app.sees("on the phone");
    assert.match((await phone("GET", "control")).message, /not allowed/);
    await app.run(`document.querySelector('.phone summary').click()`);
    await app.click("For 1 hour");
    await app.sees("Allowed until");
    const { ticket } = await phone("GET", "control");
    // Nothing here tells whether the screen is locked, so nothing may happen.
    const did = await phone("POST", "control", { action: "louder", ticket });
    assert.match(did.message, /does not say whether it is locked/);
    await app.sees("What phones did here");
    await app.shoot("handoff-1366-light");
    await app.click("Open…");
    await app.sees("Open a page of recipes.example?");
    await app.shoot("handoff-link-1366-light");
    await app.run(`document.querySelector("dialog[open] button").click()`);
    assert.equal((await app.cli("handoff", "stop")).code, 0);
    await app.run(`document.querySelector('.phone summary').click()`);
    await app.click("Settings");
    await app.click("Dark");
    await app.click("Send & receive");
    // Another setting was saved by the window, and the route was not touched.
    const kept = (await app.request("settings")).data.wireless.route;
    assert.deepEqual(kept, route);
    await app.run(`document.querySelectorAll('.phone summary')[1].click()`);
    await app.shoot("phones-1366-dark");
  },

  async mirror({ start }) {
    // A receiver that says what the real one says, when its files tell it to.
    const receiver = `#!/bin/sh
[ "$1" = -v ] && { echo "UxPlay version $(cat "$0.version"); for help"; exit; }
echo "$*" > "$0.arguments"; echo $$ > "$0.pid"
echo "Initialized server socket(s)"
while sleep 0.1; do
  [ -s "$0.say" ] && cat "$0.say" && : > "$0.say"
  [ -e "$0.crash" ] && exit 1
done
`;
    const files = { receiver, "receiver.version": "1.67" };
    const app = await start({
      devices: [],
      size: small,
      files,
      env: (home) => ({
        ORCHARD_UXPLAY: join(home, "receiver"),
        ORCHARD_ANNOUNCER: join(home, "announcer"),
      }),
    });
    const at = (name) => join(app.home, `receiver.${name}`);
    await chmod(join(app.home, "receiver"), 0o755);
    const announcer = createServer().listen(join(app.home, "announcer"));
    await app.click("Send & receive");
    await app.sees("Phones do not see this computer");
    await app.click("Make visible");
    await app.sees("cannot ask for a code");
    await app.run(`document.querySelector('.mirror').scrollIntoView()`);
    await app.shoot("mirror-old-1366-light");
    await writeFile(at("version"), "1.71");
    // Another program has one of the ports.
    const other = createServer().listen(7101);
    await app.click("Make visible");
    await app.sees("Another program uses the ports");
    other.close();
    await app.click("Make visible");
    await app.sees("see “Orchard”");
    const said = await readFile(at("arguments"), "utf8");
    assert.match(said, /^-n Orchard -nh -pin -reg \S+ -key \S+ -p 7100 /);
    const name =
      "connection request from Mara’s iPhone (iPhone17,1) with deviceID = A";
    const pin = '*** CLIENT MUST NOW ENTER PIN = "0427" AS AIRPLAY PASSWORD';
    await writeFile(at("say"), `${name}\n${pin}\n`);
    await app.sees("0427");
    assert.match((await app.cli("mirror")).out, /0427/);
    await app.run(`document.querySelector('.mirror summary').click()`);
    await app.run(`document.querySelector('.mirror').scrollIntoView()`);
    await app.shoot("mirror-code-1366-light");
    await writeFile(at("say"), "Begin streaming to GStreamer video pipeline\n");
    await app.sees("Mara’s iPhone shows its screen");
    await writeFile(at("say"), "Open connections: 0\n");
    await app.sees("see “Orchard”");
    // It comes back after an accident, and only what was started here is stopped.
    const first = await readFile(at("pid"), "utf8");
    await writeFile(at("crash"), "");
    await app.sees("The receiver ended by itself");
    await rm(at("crash"));
    await app.click("Make visible");
    await app.sees("see “Orchard”");
    const second = await readFile(at("pid"), "utf8");
    assert.notEqual(first, second);
    await app.click("Stop");
    await app.sees("Phones do not see this computer");
    assert.throws(() => process.kill(Number(second), 0));
    announcer.close();
  },

  async desktop({ start }) {
    const app = await start({ devices: [phone], size: small });
    await app.click("Settings");
    await app.click("Keyboard shortcuts that work in every program");
    // Nothing of a desktop runs here, and the page says so instead of pretending.
    await app.sees("no place for such icons");
    await app.sees("does not offer this to programs");
    await app.click("Start in the background when I log in");
    await app.shoot("settings-desktop-1366-light");
  },

  async window_only({ start }) {
    const app = await start({
      devices: [phone],
      size: narrow,
      headless: true,
    });
    await app.click("Settings");
    await app.click("Dark");
    await app.click("Keep what I copy");
    await app.sees("Also after a restart");
    await app.shoot("settings-clipboard-720-dark");
    await app.click("Clipboard");
    await app.sees("cannot watch the clipboard on this desktop");
    assert.ok(!(await app.text()).includes("WAYLAND_DISPLAY"));
    // Nothing can be read, so private mode is not offered.
    assert.ok(!(await app.text()).includes("Private mode"));
    await app.request("add_clip", { text: "Pasted by hand" });
    await app.sees("Pasted by hand");
    // The time stays in the row of its entry, even in a narrow window.
    assert.ok(
      await app.run(`(() => {
        const row = document.querySelector('.entry').getBoundingClientRect();
        const time = document.querySelector('.entry > .quiet').getBoundingClientRect();
        return time.top >= row.top && time.bottom <= row.bottom && time.height < 40;
      })()`),
      "the time left its row",
    );
    await app.shoot("clipboard-by-hand-720-dark");
    await app.click("Copy: Pasted by hand");
    await until("the copied text", () => app.pasted() === "Pasted by hand");
    // Turning the history off says first that everything goes.
    await app.click("Settings");
    await app.click("Keep what I copy");
    await app.sees("This removes the one entry for good");
    await app.shoot("settings-clipboard-off-720-dark");
    await app.click("Stop and remove");
    await app.click("Clipboard");
    await app.sees("Nothing is read until you turn this on");
  },

  async restart({ start }) {
    const app = await start({
      devices: [phone],
      size: small,
      env: { GDK_SCALE: "2" },
    });
    await app.sees("Mara’s iPhone");
    await app.shoot("ready-1366-double");
    // Killed outright, the app must bring the service back and reconnect by itself.
    app.service.kill("SIGKILL");
    await app.sees("USB devices cannot be seen");
    await app.sees("Seen before");
    await app.shoot("offline-1366-double");
    const health = await app.cli("health", "--json");
    assert.equal(JSON.parse(health.out).simulated, false);
  },
};

async function play(name, slot) {
  const apps = [];
  const start = async (options) => {
    const app = await App.start({ slot, ...options });
    apps.push(app);
    return app;
  };
  try {
    await scenes[name]({ start });
    for (const app of apps)
      assert.deepEqual(await app.clipped(), [], "content is clipped");
    return `ok    ${name}`;
  } catch (error) {
    await apps[0]?.shoot(`FAILED-${name}`).catch(() => {});
    process.exitCode = 1;
    const log = join(apps[0]?.home ?? "", "service.log");
    const lines = await readFile(log, "utf8").catch(() => "");
    const last = lines.trim().split("\n").slice(-12).join("\n");
    return `FAIL  ${name}: ${error.message}\n${last}`;
  } finally {
    await Promise.all(apps.map((app) => app.stop()));
  }
}

const wanted = process.argv.slice(2);
const names = wanted.length > 0 ? wanted : Object.keys(scenes);
// Three web views at a time keeps memory use modest.
let next = 0;
await Promise.all(
  Array.from({ length: 3 }, async (_, worker) => {
    while (next < names.length) console.log(await play(names[next++], worker));
  }),
);
process.exit();
