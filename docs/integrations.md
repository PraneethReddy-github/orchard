# Integrations

All of these are off until you switch them on in Settings, Integrations, or with
`orchard integrations`.

## Answers for programs on this computer

`orchard integrations add-token NAME` shows a token once. Only this computer can reach the port.

    curl -H "Authorization: Bearer TOKEN" http://127.0.0.1:PORT/v1/devices

| Request | Answer |
|---|---|
| `GET /v1/status` | Version and what is running |
| `GET /v1/devices` | Connected devices, with masked identifiers |
| `GET /v1/imports` | Imports, newest first |
| `GET /v1/backups` | Backups |
| `GET /v1/rules` | Rules and their last runs |
| `POST /v1/rules/ID/run` | Starts a rule. Needs a token made with `--act` |

Errors are `{"error": "…"}` with a fitting status. Requests from web pages are refused.

## Messages to an address

`orchard integrations add-hook URL --events import_finished` sends a JSON message when something ends.
Addresses outside this computer need `https`. The headers are:

- `orchard-event`: the same for every try of one message, so it can be counted once
- `orchard-time`: seconds since 1970
- `orchard-signature`: HMAC-SHA256 in hexadecimal digits, with the secret as key, over the time, a
  dot and the body

Compare the signature, and refuse old times. A message that nobody accepted is tried again later.
Messages hold counts, not names of files.

## Add-ons

An add-on is a folder with an `addon.json` and a program. [import-log](../examples/addons/import-log)
is a complete example.

    orchard integrations add-addon examples/addons/import-log
    orchard integrations allow import-log

`allow` shows what it asks for, and a digest. Any change to its files takes the permission away.

| In `addon.json` | |
|---|---|
| `api` | `1` |
| `id`, `name`, `version`, `description` | Shown to the person |
| `run` | The program, inside the folder |
| `events` | When it runs, such as `import_finished` |
| `permissions` | `archive`: reads the import folder. `network`: reaches the internet |

It gets the event as JSON on standard input. It sees its own folder as `/addon`, a place that stays
as `/data` and, if allowed, the import folder as `/archive`, which it can only read. It sees no other
files of yours. Its first line of output is shown in Orchard. It has a time limit and limits on memory and
output. The limits count for each process, so do not add programs that you do not trust at all.
