# Troubleshooting

`orchard diagnose` finds most problems. Settings, “Connection check” shows the same, and its copy
holds no names or identifiers.

| What you see | What helps |
|---|---|
| No device | Unlock it, use another cable and a port of the computer itself. `systemctl status usbmuxd` |
| “Tap Trust” comes again and again | Page of the device, Forget, plug it in again |
| Connected, but no photos | Unlock it once. After a restart a device shows nothing before that |
| Another program has the device | Close it. File managers mount phones by themselves: unmount it there |
| “Connect the drive” although it is there | It is mounted elsewhere or is another drive. Orchard knows its folder by a hidden file |
| Fewer photos than on the phone | The others are only in iCloud: Settings, Photos, Download and Keep Originals |
| Import is slow | See the USB speed in “Connection check”. Many cables only do 480 Mbit/s |
| Video or HEIC without a picture | Install `ffmpeg` and `libheif-examples` with its plugins |
| The clipboard is not seen | GNOME on Wayland does not offer it. Use Copy and Paste by hand |

## Shortcuts

| On the phone | What helps |
|---|---|
| “Could not connect” | Is Send & receive on? Same network, or Tailscale on? Allow Shortcuts under Settings, Privacy, Local Network |
| Certificate is not trusted | The address must be the name in the certificate, not a number. Never switch checking off |
| “Not allowed” | The phone was removed, or the right is off. Pair again and paste the new key into the shortcut Orchard |
| Works at home, not elsewhere | Only Tailscale or a public name works from elsewhere |
| The address changed | Change it in the shortcut Orchard. All others read it from there |

## Mirroring

| | |
|---|---|
| The phone does not list the computer | `systemctl status avahi-daemon`, firewall, guest network |
| Black window | Install `gstreamer1.0-libav`. Films may be protected |
| The code comes every time | The phone was forgotten, or the name was changed |

## Start again

End the service with `pkill -x orchardd`, then open Orchard. Unfinished work goes on. If it does not start, the
window shows why and where the log is.

If the database is damaged, move `~/.local/share/orchard/` away. Photos and backups are not in
it. Add the same folder again, and Orchard recognizes what is there.
