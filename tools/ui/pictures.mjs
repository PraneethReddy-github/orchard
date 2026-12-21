/** Draws landscapes as real JPEG, HEIC and video files, dated over four years. */
import { spawnSync } from "node:child_process";
import { mkdtempSync, readFileSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";

const SCENES = 16;

function run(command, ...args) {
  const { status, stderr } = spawnSync(command, args);
  if (status !== 0) throw new Error(`${command}: ${stderr}`);
}

/** Files for `App.start`, below `folder`. */
export function pictures(folder, count) {
  const work = mkdtempSync(join(tmpdir(), "orchard-pictures-"));
  const at = (name) => join(work, name);
  try {
    const drawn = Array.from({ length: SCENES }, (_, i) => {
      const hue = (i * 47) % 360;
      const hill = 300 + ((i * 53) % 120);
      const size = i % 3 === 0 ? [480, 640] : [640, 480];
      const [w, h] = size;
      run(
        "convert",
        ...["-size", `${w}x${h}`],
        `gradient:hsl(${hue},55%,62%)-hsl(${(hue + 40) % 360},70%,88%)`,
        ...["-fill", "#fff6d8", "-draw"],
        `circle ${80 + i * 27},120 ${80 + i * 27},${150 + (i % 4) * 9}`,
        ...["-fill", `hsl(${(hue + 150) % 360},30%,34%)`, "-draw"],
        `path 'M 0,${hill} Q ${w / 3},${hill - 130} ${w / 1.6},${hill} T ${w},${hill - 40} L ${w},${h} L 0,${h} Z'`,
        ...["-fill", `hsl(${(hue + 170) % 360},34%,22%)`, "-draw"],
        `path 'M 0,${hill + 70} Q ${w / 2},${hill - 20} ${w},${hill + 90} L ${w},${h} L 0,${h} Z'`,
        ...["-quality", "88", at(`${i}.jpg`)],
      );
      return readFileSync(at(`${i}.jpg`));
    });
    run("heif-enc", "-q", "60", at("1.jpg"), "-o", at("live.heic"));
    run(
      ...["ffmpeg", "-loglevel", "error", "-loop", "1", "-i", at("2.jpg")],
      ...["-t", "1", "-pix_fmt", "yuv420p", at("video.mov")],
    );
    const video = readFileSync(at("video.mov"));
    const live = readFileSync(at("live.heic"));

    const files = {};
    const add = (number, ending, data, when) => {
      const name = `IMG_${String(number).padStart(4, "0")}.${ending}`;
      const file = Buffer.from(data);
      file.modified = when;
      files[`${folder}/DCIM/100APPLE/${name}`] = file;
    };
    const newest = Date.UTC(2026, 10, 20, 12);
    for (let i = 0; i < count; i++) {
      const when = new Date(newest - i * (1400 / count) * 864e5);
      const number = count - i;
      if (i % 9 === 4) add(number, "MOV", video, when);
      else if (i % 7 === 1) {
        add(number, "HEIC", live, when);
        add(number, "MOV", video, when);
      } else add(number, "JPG", drawn[i % SCENES], when);
    }
    // Looks like a picture and is none.
    add(count + 1, "HEIC", "not a picture", new Date(newest + 864e5));
    return files;
  } finally {
    rmSync(work, { recursive: true, force: true });
  }
}
