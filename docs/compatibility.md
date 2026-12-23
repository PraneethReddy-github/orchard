# Compatibility

“Tested” means that somebody or a test did it with the real thing. “Simulated” means that only
automatic tests with a made-up device or a private desktop did it.

## Devices

| | |
|---|---|
| iPhone, iOS 27.2, cable | Tested: detection, import, second import, reading files, apps, backup, reading that backup |
| Other iPhones and iPads, iOS 17 and later | Should work, not tested |
| Backup with password, changing it, restore | Simulated |
| Documents of apps, mounting | Simulated |
| Devices over Wi-Fi without Shortcuts | Backups may work, not tested |
| Shortcuts | The computer's side is tested. The shortcuts were not tried on an iPhone |
| Mirroring | The receiver starts and stops. No iPhone was connected |
| Picture of the device's screen | Only with older versions of iOS or developer mode |

## Desktops

| | KDE Plasma, Wayland | GNOME, Wayland | X11 |
|---|---|---|---|
| Window, tray, notifications | Yes | The tray needs an extension | Yes |
| Clipboard history | Yes | Only through X11 programs, or Copy and Paste by hand | Yes |
| Shortcuts for the keyboard | Yes | From GNOME 48 | In the settings of the desktop |
| “Send to iPhone” in file managers | Dolphin | Nautilus, under Scripts | Either |
| Slides and screen pictures from a phone | Asks once | Asks | Not offered |
| Lock when unplugged | Yes | Yes | If the desktop has a screen saver service |

Tests run in private, simulated sessions. Parrot OS with KDE Plasma on Wayland is the only real
desktop where the window was used.

## Packages

64-bit Intel and AMD with glibc 2.41 or later: Debian 13, Parrot OS 7, Ubuntu 25.04, Fedora 42. The
AppImage has the same limit.

The Flatpak runs on other systems too, but is closed in: it does not start with the session by itself,
adds nothing to file managers, cannot mount devices, show the screen of a phone or run add-ons, and
does not find `ffmpeg` and `heif-dec` of the system. It has been started only in a container, without a
device.

## With and without a network

| Works offline over the cable | Needs a network |
|---|---|
| Photos, checking, second copies, files, storage, backups, rules | Clipboard, files and notes with Shortcuts |
| | Mirroring, messages to addresses |

## Limits

- Orchard cannot see what a phone does until a shortcut runs on it. There is no way for it to push.
- Very large files are too much for Shortcuts, which holds them in memory. Use the cable.
- An interrupted upload from a shortcut begins again.
- Computers that share a backup folder take turns for each device, and all need version 0.2.1 or later.
