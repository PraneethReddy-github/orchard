# Setup

## Install

Debian 13, Parrot OS 7, Ubuntu 25.04 and later:

    sudo apt install ./orchard_VERSION_amd64.deb

Fedora:

    sudo dnf install ./orchard-VERSION-1.x86_64.rpm

Without installing anything:

    chmod +x Orchard-VERSION-x86_64.AppImage
    ./Orchard-VERSION-x86_64.AppImage

The AppImage needs `usbmuxd` from the system. It holds all three programs:
`Orchard….AppImage --command health` is the same as `orchard health`, and `--service` starts only
the background service.

As a Flatpak, which brings its own libraries but can do less, see [Compatibility](compatibility.md):

    flatpak install --user ./Orchard-VERSION-x86_64.flatpak

Compare the file with `SHA256SUMS` before you install it.

## Connect a device

1. Connect it with a cable and unlock it.
2. Tap Trust on the device and type its passcode.
3. Orchard shows its name. If not, open Settings, “Connection check”, or run `orchard diagnose`.

## Start by itself

Settings, “Start in the background when I log in” does that. `orchard background on` does
the same through systemd and also looks every hour that it runs, for rules with a time.

## Optional programs

| Program | For |
|---|---|
| `ffmpeg` | Pictures of videos, conversion to MP4 |
| `libheif-examples` and its plugins | HEIC to JPEG |
| `ifuse` | Mounting the media of a device, read-only |
| `bubblewrap`, `passt` | Add-ons, and add-ons that use the network |
| `wireplumber` | Volume from the phone |
| `uxplay`, `avahi-daemon`, `pulseaudio-utils` | [Mirroring](mirroring.md) |

`orchard diagnose` tells which of them are missing.

## Update

Install the newer package. A service of the older version is asked to end when the window opens, and
the new one goes on with what was not finished. Settings and history stay.

`orchard update FOLDER` accepts signed updates of the AppImage from a folder, but only in a build
that was made with a key. The present builds have none, so they get no updates, and no build fetches
anything by itself.

## Remove

    sudo apt remove orchard

This keeps photos, backups and settings. Before that, switch off “Start in the background when I log in” and the
entries for file managers in the settings, or run `orchard background off`, because those belong to
your account and not to the package. To delete everything that Orchard knows, also remove
`~/.local/share/orchard` and `~/.cache/orchard`. Photos and backups are in the folders you chose.
