<div align="center">
  <img src="apps/desktop/src-tauri/icons/icon.svg" width="96" alt="" />
  <h1>Orchard</h1>
  <p><strong>Your iPhone and iPad, at home on Linux.</strong></p>
  <p>Save photos and prove that they arrived, make backups and look inside them, and exchange files and the clipboard. No account, no cloud, no app on the phone.</p>

  <p>
    <a href="https://github.com/PraneethReddy-github/orchard/releases"><strong>Download</strong></a> ·
    <a href="#screenshots"><strong>Screenshots</strong></a> ·
    <a href="#documentation"><strong>Documentation</strong></a>
  </p>

  <p>
    <a href="LICENSE"><img alt="License: MIT" src="https://img.shields.io/badge/License-MIT-blue.svg" /></a>
    <a href="https://github.com/PraneethReddy-github/orchard/releases"><img alt="Latest release" src="https://img.shields.io/github/v/release/PraneethReddy-github/orchard" /></a>
    <img alt="Platform: Linux" src="https://img.shields.io/badge/platform-Linux-lightgrey.svg" />
    <img alt="Rust" src="https://img.shields.io/badge/Rust-2024-b7410e?logo=rust" />
    <img alt="Tauri 2" src="https://img.shields.io/badge/Tauri-2-24C8DB?logo=tauri&logoColor=white" />
    <img alt="React and TypeScript" src="https://img.shields.io/badge/React-TypeScript-3178C6?logo=react" />
  </p>
</div>

## About

Copying photos from an iPhone to a Linux computer often ends with a question: did everything
arrive? Orchard answers it. It copies the originals over the cable, reads each file back from the
drive and compares it before it calls the file saved. If the cable comes out, it goes on later.

Around that it does the other things that an iPhone needs from a computer. All of it works from a
window or from the command line, and the cable features need no network. Imports never delete
photos from the phone.

> [!WARNING]
> Orchard is young. Importing photos and making and reading a backup were tested with one real
> iPhone. **Restoring a backup was only tested with a simulated device**, and the shortcuts and
> mirroring were not tried with a real iPhone. [Compatibility](docs/compatibility.md) lists what was tested.

## Screenshots

These show the real app with a made-up device, which is why they say “Simulated devices”.

<table>
  <tr>
    <td><img src="docs/screenshots/device.png" width="420" alt="The page of an iPhone after an import: everything found is saved, with free space, battery and model" /></td>
    <td><img src="docs/screenshots/photos.png" width="420" alt="The photo library in the dark theme, grouped by month" /></td>
  </tr>
  <tr>
    <td><img src="docs/screenshots/backup.png" width="420" alt="Contacts inside a backup, beside calendar, calls, messages, voice memos, notes and files" /></td>
    <td><img src="docs/screenshots/files.png" width="420" alt="Files of the computer on the left and photos of the iPhone on the right" /></td>
  </tr>
  <tr>
    <td><img src="docs/screenshots/rules.png" width="420" alt="A rule that imports new photos, checks every file and tells about it" /></td>
    <td><img src="docs/screenshots/storage.png" width="420" alt="What uses the space on the phone and in the photo folder, in the dark theme" /></td>
  </tr>
</table>

## Features

| | |
|---|---|
| **Photos** | Originals with edits, Live Photo videos and dates. Only what is new. HEIC to JPEG, video to MP4, folders by date |
| **Proof** | Check a folder at any time, on any computer, even without the phone |
| **Second copy** | One way, to another drive. Shows changes first, and replaced files can be put back |
| **Backups** | Full and incremental, with or without a password. Read contacts, messages, calls, notes, voice memos and files, and save them as VCF, ICS or CSV |
| **Files** | Computer and device side by side, with documents of apps that share them |
| **Send & receive** | Clipboard, files and notes through Apple's Shortcuts app, with rights for each phone |
| **Clipboard history** | Search and pin. Off until you switch it on |
| **Rules** | When a device connects, a drive arrives or at a time: import, check, copy, back up |
| **Mirroring** | The screen of a phone on the computer, with [UxPlay](https://github.com/FDH2/UxPlay) |
| **For scripts** | `orchard` with JSON output, a local API, webhooks and add-ons |

**Privacy:** no account and no telemetry. Everything that uses the network is off until you switch it
on. [What is stored where](docs/privacy.md).

## Install

Download a file from [Releases](https://github.com/PraneethReddy-github/orchard/releases). They are for
64-bit Intel and AMD.

| System | |
|---|---|
| Debian 13, Parrot OS 7, Ubuntu 25.04 or later | `sudo apt install ./orchard_*_amd64.deb` |
| Fedora 42 or later | `sudo dnf install ./orchard-*.x86_64.rpm` |
| The same systems, without installing | `chmod +x Orchard-*.AppImage`, then start it. Needs `usbmuxd` |
| Others, with fewer features | `flatpak install --user ./Orchard-*.flatpak` |

Then connect the phone, unlock it and tap **Trust**. [Setup](docs/setup.md) has the details and the
optional programs.

## Documentation

| | |
|---|---|
| [Setup](docs/setup.md) | Install, start, connect a device, remove |
| [Usage](docs/usage.md) | Photos, second copies, files, storage, rules |
| [Shortcuts](docs/shortcuts.md) | Send and receive without a cable, step by step |
| [Backups](docs/backups.md) | Make, check, read and restore backups |
| [Mirroring](docs/mirroring.md) | Show the screen of a phone, optional |
| [Command line](docs/cli.md) | `orchard`, JSON and exit codes |
| [Integrations](docs/integrations.md) | Local API, webhooks, add-ons |
| [Privacy](docs/privacy.md) | What is stored where, and what leaves the computer |
| [Compatibility](docs/compatibility.md) | What works where, and what was tested |
| [Troubleshooting](docs/troubleshooting.md) | When something does not work |
| [Development](docs/development.md) | Build, test, package |

## Build

Only `podman` and `git` are needed. The tools are in a container with fixed versions.

    tools/check            # format, lint, types, all tests
    tools/package/build    # DEB, RPM and AppImage in artifacts/packages

## License

[MIT](LICENSE). Libraries inside the programs keep their own licenses, which every package lists in
`/usr/share/doc/orchard/third-party.txt`.

Orchard is not made or endorsed by Apple. iPhone and iPad are trademarks of Apple Inc.
