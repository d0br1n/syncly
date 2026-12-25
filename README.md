# Syncly

Plays your computer's sound on several Bluetooth speakers at once, in sync, even when they are
different brands. For Linux and macOS.

Every Bluetooth speaker plays a little late, by a different amount: often 100 to 400 ms. Two brands
side by side therefore echo. Syncly plays a chirp on each speaker, listens with the computer's
microphone to find out how late each one is, and holds the faster ones back to match.

<img src="docs/window.png" width="420" alt="The Syncly window with two speakers lined up and playing">

## Install

**Linux Mint, Ubuntu, Debian**: download `syncly_…_amd64.deb` and open it, or:

```sh
sudo apt install ./syncly_0.1.0_amd64.deb
```

**macOS 14.2 or later**: unzip `Syncly-…-macos.zip` and move Syncly to Applications. The app is not
signed by a registered developer, so macOS blocks it the first time. Open System Settings, Privacy &
Security, and click *Open Anyway*. Then allow the two permissions it asks for:

- **Microphone**, to line the speakers up.
- **System audio recording**, to send the Mac's sound to them.

Both files come from the *Actions* tab: open the latest *Linux* or *macOS* run and look under
*Artifacts*.

## Use

1. Connect the speakers in your computer's Bluetooth settings as usual. They appear in Syncly.
2. Tick the ones you want.
3. Click **Line up speakers** and keep quiet for about half a minute. Have the computer where you will
   be listening.
4. Click **Start** and play something in any app.

**Test beat** plays a steady knock, which makes any echo easy to hear. If one speaker still sounds
early, open *Adjust by hand* and add a little delay to it.

Closing the window gives the computer its normal sound back.

## Good to know

- **Line up again whenever a speaker reconnects.** Its lag is different every time, by tens of
  milliseconds. Lag also creeps in the first minutes, so if you hear an echo later, line up again.
- **Two speakers work well on one Bluetooth adapter. Three may stutter,** because they share its radio
  time. A second USB adapter helps on Linux. So does keeping the Wi-Fi on 5 GHz.
- **Video will be out of step,** because everything waits for the slowest speaker. Syncly is for music.
- **Do not use a Bluetooth speaker's own microphone** in another app meanwhile. It switches the
  speaker to telephone quality. Syncly never offers those microphones.
- **While Syncly plays, all sound goes to the speakers.** Pick another output in the system's sound menu,
  or press Stop, to get it back.
- If Syncly is killed and the computer stays silent, open it again. It restores the sound output when it
  starts.

## How it works

| Part | What it does |
|---|---|
| `src/capture/` | Takes over the computer's sound. Linux: a virtual output becomes the default. macOS: a process tap captures and mutes the other apps. |
| `src/ring.rs`, `src/clock.rs` | One timeline at 48 kHz that the source writes and every speaker reads. |
| `src/renderer.rs` | One per speaker. Keeps its place on the timeline to a fraction of a millisecond by adjusting the playback rate by a few parts per million. |
| `src/calibrate.rs` | The chirps, and finding them in the recording despite echoes and noise. |
| `src/audio/` | Speakers and microphones: PulseAudio or PipeWire on Linux, Core Audio on macOS. |
| `src/engine.rs` | Runs all of it. `src/ui.rs` draws what the engine reports. |

## Develop

Needs [Rust](https://rustup.rs). No other libraries are needed to build.

```sh
cargo run
cargo test                                                    # simulated speakers
cargo test --test fake_speakers -- --ignored --nocapture      # a real PulseAudio with pretend speakers
SYNCLY_TEST_SERVER=pipewire cargo test --test fake_speakers -- --ignored --nocapture

cargo build --release && packaging/linux/build-deb.sh         # dist/syncly_…_amd64.deb
packaging/macos/build-app.sh                                  # dist/Syncly-…-macos.zip, on a Mac
```
