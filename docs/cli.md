# Command line

`orchard` talks to the same service as the window. It does not start the service: open Orchard, or
run `orchard background on`. `orchard help COMMAND` explains every option. Only the groups:

| | |
|---|---|
| Devices | `devices`, `trust`, `forget`, `health`, `diagnose`, `inspect` |
| Photos | `scan`, `import`, `imports`, `report`, `totals`, `first`, `pause`, `resume`, `cancel`, `retry`, `failures`, `export` |
| Proof and copies, also without the service | `verify`, `replica create`, `replica sync`, `replica displaced`, `replica restore` |
| Files and storage | `files`, `usage` |
| Clipboard | `clips`, `copy`, `private` |
| Phones | `phones`, `phones pair`, `change`, `remove`, `send`, `handoff`, `mirror` |
| Backups | `backup folder`, `create`, `list`, `check`, `compare`, `show`, `extract`, `restore`, `password`, `remove` |
| By itself | `rules`, `background`, `integrations` |
| Window and version | `settings`, `settings set`, `lock`, `update` |

## Scripts

`--json` prints one JSON document on standard output. Fields may be added, but the meaning of the present ones
stays within one version of the first number. Messages for people go to standard error.

| Exit code | |
|---|---|
| 0 | Done |
| 1 | An error |
| 2 | Finished, but something needs attention: damaged files, a failed file, not trusted yet |

    orchard import ~/Pictures/iPhone && orchard verify ~/Pictures/iPhone
    orchard --json imports | jq '.[0]'
    orchard --json report 12 > report.json
    orchard replica sync ~/Pictures/iPhone /media/disk/iPhone           # only shows
    orchard replica sync ~/Pictures/iPhone /media/disk/iPhone --apply

    orchard settings set backups.keep 5
    orchard settings set wireless.on true
    orchard phones pair --may get-files,get-clipboard

An open window shows changed settings when it gets the focus again.

Passwords are asked for or read from standard input. They are never options. A restore needs a
person in a terminal.
