# Usage

Everything on this page works with a cable and without a network.

## Save photos

Open Photos or the page of the device, choose a folder once, and click Import. Orchard copies the
original files with their dates and everything that belongs to them: edits, Live Photo videos and
`.AAE` files. Each file is read back from the drive and compared before it counts as saved.

- A second import copies only what is new.
- Unplugging, a full drive or a restart only pauses an import. It goes on where it was.
- If another file has the name already, both are kept. You can choose to leave the existing one or
  to replace it. A replaced file moves to `.orchard/displaced` inside the folder.
- “Import when connected” does it by itself. That never replaces anything.
- Settings, Imports limits the speed for each device.

Photos that are only in iCloud are not on the phone, so they cannot be copied. The page says how
many that may be. It is an estimate.

## Check and keep a second copy

The Storage page checks a folder against its records, with or without reading every byte. The
folder describes itself, so `orchard verify FOLDER` works on any computer without the service.

A second copy goes one way. Orchard first shows what would change. Files that an update replaces are
moved aside in the copy and can be put back. If the first folder cannot be read completely, nothing
is moved aside.

## Convert and sort

Select photos, then Export: originals sorted into folders by date, HEIC as JPEG, or videos as MP4.
These are always new files somewhere else.

## Files

Files shows this computer on one side and the device on the other. Photos of the device can only be
read. Apps that share their documents allow writing, creating, renaming and deleting, and deleting
asks first. To delete photos, use the Photos app. If iCloud Photos is on, that deletes them
everywhere.

## Clipboard

The clipboard history is off until you switch it on. Private mode stops it for a while. Wayland does
not tell which program copied something, so single programs cannot be left out. What a program marks
as secret is never kept. When a phone is connected and may fetch the clipboard, the phone button of
an entry lets it fetch that one entry once, within ten minutes.

## Rules

On the Storage page: when a device connects, a drive arrives, at a time and so on, do steps in this
order. A step begins only if the one before it is proven complete. The first update of a second copy
has to be looked at and applied by you. A rule stops and asks if files would be replaced. No rule can
restore a device or delete anything on it.

## Lock the screen when a device is unplugged

Settings, “Lock when unplugged”: choose a device. After it is unplugged, a countdown runs that you
can stop. Orchard never unlocks the computer, and wireless devices do not count.
