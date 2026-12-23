<!--
Edit this before tagging a release. It becomes the text of the GitHub release.
This comment is not shown.
-->

First public release of Orchard, a Linux desktop app for iPhone and iPad.

- **Photos and videos:** import the originals over a cable, with edits and Live Photo videos. Every file is read back and compared before it counts as saved. An interrupted import goes on where it was.
- **Second copies:** keep a copy on another drive. Orchard shows what would change first.
- **Backups:** make and check device backups, and look inside for contacts, messages, notes and files. Several computers can share one backup folder.
- **Files:** this computer and the device side by side.
- **Clipboard, files and notes without a cable:** through Apple's Shortcuts app. Off until you switch it on.
- **Rules, command line, local API, webhooks and add-ons** for things that should happen by themselves.

**Know before you use it**

- Tested with one iPhone on iOS 27 over a cable: import, reading files, making a backup and reading it.
- **Restoring a backup was only tested with a simulated device.** Shortcuts on a real iPhone and mirroring from one were not tested either. See [Compatibility](https://github.com/PraneethReddy-github/orchard/blob/main/docs/compatibility.md).
- Only 64-bit Intel and AMD. DEB, RPM and AppImage need glibc 2.41: Debian 13, Parrot OS 7, Ubuntu 25.04, Fedora 42 or later. The Flatpak runs on older systems, but can do less.
- There are no automatic updates. Compare downloads with `SHA256SUMS`.
