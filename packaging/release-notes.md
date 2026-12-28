Plays your computer's sound on several Bluetooth speakers at once, in sync, even when they are different
brands.

## Download

| Your computer | File |
|---|---|
| Linux Mint 21 or later, Ubuntu 22.04 or later, Debian 12 or later | `syncly_…_amd64.deb` |
| Mac with macOS 14.2 or later, Apple or Intel | `Syncly-…-macos.dmg` |

**On a Mac**, macOS blocks Syncly the first time, because it is not signed by a registered developer. Try to
open it once, then go to System Settings, Privacy & Security, and click *Open Anyway*.

## New

- **A new window.** One big button, a fader for each speaker, and a ring that shows at a glance whether they are
  together.
- **More reliable lining up.** Many speakers still change their timing in the first minutes after connecting. Syncly
  now notices that, repeats the chirps until two results agree, and tells you if they do not.
- **Keep them together while music plays (experimental).** Syncly can go on listening and try to put back a speaker
  that slips or has reconnected, without chirps. The microphone has to hear every speaker well. It is off at first;
  turn it on at the bottom of the window.
- The faders move each speaker's own volume and follow its buttons.
- Syncly says when a speaker is muted or too quiet to be lined up.
- On Linux, more than two Bluetooth speakers can play at once. Many versions of Linux refuse the third one;
  Syncly now connects it itself.
- Quiet devices such as headphones can be left out of lining up.
- Everything here but the new window itself can be turned on or off.

`SHA256SUMS.txt` lets you check that a download is complete.

Syncly is free and open source under the GPL-3.0. The code for this version is attached below as *Source code*.
