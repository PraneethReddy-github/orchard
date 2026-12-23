# Backups

A backup is made by the device itself, over a cable, and holds its settings, messages, app data and
more. It is not a replacement for saved photos in an archive, and it does not hold what is only in
iCloud.

## Make one

Storage, Backups: choose a folder, then Back up now. The device may ask for its passcode. The first one
takes long and needs about as much room as the device uses. Later ones copy only what changed, and
files that stayed the same share their room with the older ones on drives that support links.

A failed backup never touches the last good one. Orchard keeps as many as you choose, and always the
newest good one.

Several computers can use the same folder, on a drive that moves between them or in the network.
While one of them changes the backups of a device, the others wait or say so. Each removes only old backups that
it made itself, so “keep 3” on two computers can leave six. If a computer was cut off in the middle,
another one needs up to three minutes to be sure of that. Every computer needs this version or a later one.

## Password

Only encrypted backups hold saved passwords, health data and call history. The password belongs to
the device and counts for all its backups, also in other programs. **Nobody can recover it.** If it is lost, old
backups stay closed. Orchard asks for it and never stores it. Making a backup does not need it.

## Check and read

“Check” reads every file again. “Look inside” shows contacts, calendars, calls, messages, voice memos,
notes and files, and saves them as VCF, ICS, CSV or as they are. The backup stays unchanged and closes
by itself after ten minutes.

## Restore

A restore replaces what is on a device. Orchard checks the backup and the device, says what will
happen, and wants the name of the device typed. It cannot be started by a rule or a script.

1. Save new photos first. What is not in the backup is gone afterwards.
2. Connect the device to power, and switch off Find My iPhone on it.
3. Look inside the backup, choose Restore, read the summary and type the name.
4. Leave the cable in until the device has started again.

**Restoring was only tested against a simulated device, never on a real one.**

## If a backup is needed and Orchard is not there

Each backup is in the usual format in a folder named after the device. Other programs that read
iPhone backups can use a copy of it.
