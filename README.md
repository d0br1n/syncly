# Syncly

Plays your computer's sound on several Bluetooth speakers at once, in sync, even when they are
different brands. For Linux and macOS.

Every Bluetooth speaker plays a little late, by a different amount: often 100 to 400 ms. Two brands
side by side therefore echo. Syncly plays a chirp on each speaker, listens with the computer's
microphone to find out how late each one is, and holds the faster ones back to match.

<img src="docs/window.png" width="690" alt="The Syncly window with three speakers lined up and playing">

## Install

Download Syncly from the [latest release](https://github.com/d0br1n/syncly/releases/latest). If there is none yet,
open the newest *Linux* or *macOS* run in the *Actions* tab and look under *Artifacts*.

**Linux Mint, Ubuntu, Debian**: open the `.deb`, or:

```sh
sudo apt install ./syncly_*_amd64.deb
```

**macOS 14.2 or later**, Apple or Intel: open the `.dmg` and drag Syncly to Applications. The app is not
signed by a registered developer, so macOS blocks it the first time. Open System Settings, Privacy &
Security, and click *Open Anyway*. Then allow the two permissions it asks for:

- **Microphone**, to line the speakers up and, if you turn that on, to keep them together.
- **System audio recording**, to send the Mac's sound to them.

Download it with a browser on the Mac itself. macOS may refuse to open an app that was passed on through a
chat program, without saying why.

## Use

1. Connect the speakers in your computer's Bluetooth settings as usual. They appear in Syncly.
2. Turn on the ones you want with the **Off** key below each of them.
3. Click **Line up speakers** and keep quiet for about a minute. Have the computer where you will be
   listening. Unless the first result is clearly steady, Syncly repeats the chirps until two results agree, five
   times at the most. That can take a few minutes when a speaker has only just connected.
4. Click **Start** and play something in any app.

**Test beat** plays a steady knock, which makes any echo easy to hear. If you still hear one speaker before
the others, press the key with the two sliders below it, and hold it back a little.

The ring around the big button has a piece for each speaker. It closes into a blue circle when they are lined
up, and a piece turns orange when its speaker needs you. The space bar starts and stops too.

Closing the window gives the computer its normal sound back.

### Keeping them together

**This is experimental and off at first.** Turn on **Keep them together while music plays**, and Syncly goes on
listening through the microphone. When a speaker creeps away from the others by a few milliseconds, slips, or
comes back after losing its connection, Syncly tries to put it back while the music plays.

- **The microphone has to hear every speaker well.** With one that it hardly hears, a slip may stay, or the wrong
  speaker may be moved. If you hear an echo, line up again.
- How long it takes depends on the music and the microphone. In simulated rooms it is often ten seconds with a beat
  or a voice, and a minute in a loud room. Soft piano or pads may not be enough at all.
- Small differences are taken back in steps that nobody hears, large ones all at once.
- The microphone is on while music plays, and off again ten seconds after it stops. What it hears is compared
  with the music and forgotten; nothing is recorded or sent.
- It needs one line-up, with this microphone, since Syncly was started, with every speaker the microphone can
  hear. When you add a speaker, line up again.
- Have the computer where the microphone hears all speakers about equally well, not right next to one of them.
- If you move the computer or the speakers, line up again. The room sounds different then.
- A speaker that has reconnected is not always found, and never if it is more than about 0.15 seconds earlier or
  later than before. Line up again in that case.

## Good to know

- **Line up again whenever a speaker reconnects.** Its lag is different
  every time, by tens of milliseconds. It also creeps in the first minutes. Syncly notices that while it lines
  up and tells you if a speaker does not settle.
- **Headphones and very quiet speakers** cannot be lined up, because the microphone does not hear them.
  Press the key with the two sliders below such a speaker and turn off *Include when lining up*, and the others
  can be lined up without it.
- **Each extra speaker needs radio time.** Two work well on one Bluetooth adapter. Three may stutter if the
  radio is busy. Keeping the Wi-Fi on 5 GHz helps, and so does a second USB adapter on Linux.
- **More than two speakers on Linux:** many versions (Linux Mint 22 and Debian 13 among them) refuse the third
  Bluetooth speaker. It connects but gets no music, at most the thin sound of a telephone. Syncly gives it a
  place of its own and shows it after about ten seconds. Only Syncly can play on it, and it goes quiet when
  Syncly is closed. With this turned off under *Settings*, Syncly does not show such a speaker.
- **Video will be out of step,** because everything waits for the slowest speaker. Syncly is for music.
- **Do not use a Bluetooth speaker's own microphone** in another app meanwhile. It switches the
  speaker to telephone quality. Syncly never offers those microphones.
- **The fader is the speaker's own volume,** the same one its buttons and the system's sound settings change.
  It turns orange when the speaker is muted or too quiet for the microphone. On Linux, while Syncly plays, the
  computer's volume keys turn all speakers up or down together, and the faders do not show that.
- **While Syncly plays, all sound goes to the speakers.** Pick another output in the system's sound menu,
  or press Stop, to get it back.
- **Buttons and lights move smoothly.** *Animations* under *Settings* turns that off.
- If Syncly is killed and the computer stays silent, open it again. It restores the sound output when it
  starts.

## How it works

| Part | What it does |
|---|---|
| `src/capture/` | Takes over the computer's sound. Linux: a virtual output becomes the default. macOS: a process tap captures and mutes the other apps. |
| `src/ring.rs`, `src/clock.rs` | One timeline at 48 kHz that the source writes and every speaker reads. |
| `src/renderer.rs` | One per speaker. Keeps its place on the timeline to a fraction of a millisecond by adjusting the playback rate by a few parts per million. |
| `src/calibrate.rs` | The chirps, and finding them in the recording despite echoes and noise. |
| `src/listen.rs`, `src/live.rs` | Keeping them together: compares what the microphone hears with what every speaker played, and tries to work out which one has slipped. |
| `src/pace.rs` | When a speaker really played what it was given, although Bluetooth reports it wrongly by some milliseconds. |
| `src/audio/` | Speakers and microphones: PulseAudio or PipeWire on Linux, Core Audio on macOS. `slots.rs` talks to Bluetooth itself, for speakers Linux has no room for. |
| `src/engine.rs` | Runs all of it. `src/ui/` draws what the engine reports. |

## Develop

Needs [Rust](https://rustup.rs). No other libraries are needed to build.

```sh
cargo run
cargo run --example window                                    # the window with made-up speakers, without sound
cargo test                                                    # simulated speakers and Bluetooth
cargo test --test fake_speakers -- --ignored --nocapture      # a real PulseAudio with pretend speakers
SYNCLY_TEST_SERVER=pipewire cargo test --test fake_speakers -- --ignored --nocapture

cargo build --release && packaging/linux/build-deb.sh         # dist/syncly_…_amd64.deb
packaging/macos/build-app.sh                                  # dist/Syncly-…-macos.dmg, on a Mac
```

## Licence

Copyright © 2026 d0br1n. Syncly is free software under the [GNU General Public License, version 3](LICENSE).
You may use, change and share it. If you share a changed version, you must share its code under the same
licence. It comes without any warranty.

The font in the window is [Figtree](https://github.com/erikdkennedy/figtree), under the
[SIL Open Font License](assets/fonts/Figtree-OFL.txt).
