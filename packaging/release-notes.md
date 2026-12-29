Plays your computer's sound on several Bluetooth speakers at once, in sync, even when they are different
brands.

## Download

| Your computer | File |
|---|---|
| Linux Mint 21 or later, Ubuntu 22.04 or later, Debian 12 or later | `syncly_…_amd64.deb` |
| Mac with macOS 14.2 or later, Apple or Intel | `Syncly-…-macos.dmg` |

**On a Mac**, macOS blocks Syncly the first time, because it is not signed by a registered developer. Try to
open it once, then go to System Settings, Privacy & Security, and click *Open Anyway*.

## Fixed since 0.2.0

- **A line-up that may not hold says so for as long as that is true.** *Lined up for now* used to disappear when you
  pressed Start.
- **The music goes on by itself** when taking over the computer's sound fails for a moment, for example because a Mac
  changes its output when a speaker connects. Before, you had to press Start again.
- **A speaker with a long delay** could stay silent until you pressed Stop and Start.
- **The computer gets its own sound back** on Linux after Stop and after closing, also if the sound system is slow or
  does not answer for a while.
- **Each Start begins at full volume** on Linux. Before, the volume keys you had pressed days ago still counted, and the
  speakers could be too quiet although their faders were up.
- **Two fingers on a touchpad no longer move a fader.** The wheel of a mouse still does.
- **A double click counts once,** and so does a key that is held down.
- If you open Syncly again while it is still closing, it waits a moment and then opens.

## New in 0.2

- **A new window.** One big button, a fader for each speaker, and a ring that shows at a glance whether they are
  together.
- **More reliable lining up.** Many speakers still change their timing in the first minutes after connecting. Syncly
  notices that, repeats the chirps until two results agree, and tells you if they do not.
- **Keep them together while music plays (experimental).** Syncly can go on listening and try to put back a speaker
  that slips or has reconnected, without chirps. The microphone has to hear every speaker well. It is off at first;
  turn it on at the bottom of the window.
- The faders move each speaker's own volume and follow its buttons.
- Syncly says when a speaker is muted or too quiet to be lined up.
- On Linux, more than two Bluetooth speakers can play at once. Many versions of Linux refuse the third one;
  Syncly connects it itself.
- Quiet devices such as headphones can be left out of lining up.

## Good to know

- This version has been tried with real speakers on Linux. On a Mac it has only been tested automatically so far.
- On Ubuntu 22.04 and Linux Mint 21, the music can stop when you connect another device while Syncly plays. Press Start
  again.

`SHA256SUMS.txt` lets you check that a download is complete.

Syncly is free and open source under the GPL-3.0. The code for this version is attached below as *Source code*.
