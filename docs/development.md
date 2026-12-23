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
    tools/package/check         # installs, runs, upgrades and removes them in clean containers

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

For signed updates, set `ORCHARD_UPDATE_KEY` to the 32 bytes of an Ed25519 public key, as
hexadecimal digits, while building. A folder then needs the AppImage, `orchard-update.json` with `version`, `appimage`,
`size` and `sha256`, and `orchard-update.json.sig` with the 64 bytes of its signature. Keep the
private key out of this repository.
