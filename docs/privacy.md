# Privacy

Orchard has no account, no telemetry and no server of its own. It fetches nothing from the internet
by itself.

## What is stored

| Where | What |
|---|---|
| Your photo folder | Originals. `.orchard` in it holds the records for checking |
| Your backup folder | Backups as the device made them |
| `~/.local/share/orchard` | Settings, names of devices, history of imports, and the clipboard history if you keep it |
| `~/.cache/orchard` | Small pictures and temporary files. Settings can empty it |
| `~/.local/share/orchard`, log | Errors, without contents, names of files or codes |

These folders can only be opened by your account. They are not encrypted by Orchard. Pairing with a
device over the cable is stored by the system, in `/var/lib/lockdown`.

## What leaves the computer

Nothing, until you switch it on:

- Send & receive: phones that you allowed reach an encrypted port. It offers no web page and cannot
  change settings. With Tailscale, the name of the computer becomes part of a public list of
  certificates.
- Mirroring: the name is visible in the local network.
- Messages to an address, and add-ons with the network permission.
- The local API answers only this computer.

## Rights of a phone

Clipboard, files and notes are allowed separately for each phone. Controls and the summary of the
computer are separate again, end after the time you choose, and are listed with what was done.
A picture of the screen needs a click at the computer each time. A locked computer refuses controls.

## Take it back

- A phone: Send & receive, the phone, Remove this phone. Its key stops working at once.
- A device on a cable: its page, Forget. On the phone: Settings, General, Transfer or Reset, Reset
  Location & Privacy.
- Tokens, addresses and add-ons: Settings, Integrations.
- Clipboard history: switch it off, which deletes it.

The lock of the window only guards the window. Whoever uses your account can still read the files.
