# Development

Only `podman` and `git` are needed. Everything else is in a container with fixed versions.

    tools/check                 # format, lint, types, all tests
    tools/check test            # one part: test lint types weblint webtest
    tools/ui/check              # clicks through the real window, pictures in artifacts/screens
    tools/ui/check photos       # one scene
    tools/clipboard/check       # the clipboard in private X11 and Wayland sessions
    tools/desktop/check         # tray, notifications, controls on a private message bus
    tools/mirror/check          # the real receiver without a network, after tools/ui/check
    tools/package/build         # DEB, RPM and AppImage in artifacts/packages
    tools/measure               # start, idle, a large library and speed of optimized programs
    tools/package/flatpak       # a Flatpak from those programs, also started in a container
    tools/package/check         # installs, runs, upgrades and removes them in clean containers

## Measured

With `SMALL=1500 tools/measure`, on a laptop with an SSD and btrfs, while other work was going on: the
service starts in under a second and uses 0.1 % of a processor and 4 MB of its own memory when idle.
Importing 1500 small files and 2 GiB of videos, each flushed, read back and compared, took 60 seconds
and at most 24 MB of memory. A real iPhone with 1153 files and 5.4 GB took 4 minutes over USB 2.

The public list of advisories is not part of the checks. On 23 December 2026 it had one for a library
in the programs: `rsa`, RUSTSEC-2023-0071. Orchard uses it only to make keys for pairing over the
cable, not where somebody could measure times from outside. A few other libraries are listed as
unmaintained.

No test touches the desktop, the clipboard or a device of the computer it runs on.

    tools/dev/run cargo run -p orchard-service --features simulation --bin orchardd -- --simulate FILE

starts a service with made-up devices, as `tools/ui/devices.mjs` describes them. Programs in packages
do not have this option.

| Folder | |
|---|---|
| `crates/orchard-core` | Copying, checking, second copies, backups, database, protocol |
| `crates/orchard-usb` | Devices through `usbmuxd` |
| `crates/orchard-clipboard` | Wayland and X11 |
| `crates/orchard-gateway` | What phones reach. Knows nothing about the rest |
| `crates/orchard-service` | `orchardd` and `orchard` |
| `apps/desktop` | The window |

The window and the commands speak JSON lines over a socket that belongs to the user. Types for the
window are made from the Rust types by the tests. `docs/shortcuts.md` is made from
`apps/desktop/src/recipes.ts` by `tools/docs/shortcuts`.

## Release

1. Raise the version in `Cargo.toml`, `apps/desktop/package.json` and both lock files.
2. Write what is new in `RELEASE_NOTES.md`.
3. Commit, then `git tag vVERSION && git push origin main vVERSION`.

GitHub then runs all checks, builds the packages, starts each in a container and publishes them. The
“Release” workflow can also be started by hand, which does all of that without publishing.

For signed updates, set `ORCHARD_UPDATE_KEY` to the 32 bytes of an Ed25519 public key, as
hexadecimal digits, while building. A folder then needs the AppImage, `orchard-update.json` with `version`, `appimage`,
`size` and `sha256`, and `orchard-update.json.sig` with the 64 bytes of its signature. Keep the
private key out of this repository.
