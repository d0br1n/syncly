//! Runs the real engine against a real sound server with pretend speakers in a pretend room.
//!
//! Needs a sound server and `pactl`, so it is not part of a plain `cargo test`:
//! `cargo test --test fake_speakers -- --ignored --nocapture`
//!
//! It starts its own PulseAudio, or its own PipeWire when `SYNCLY_TEST_SERVER=pipewire`.
#![cfg(target_os = "linux")]

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use syncly::config::{Change, Preferences};
use syncly::engine::{Command as Tell, Engine, Options, Source, State, Timing, View};
use syncly::resample::StreamResampler;
use syncly::{audio, clock};

/// (sink name, name on screen, sample rate, lag in ms that nothing reports)
///
/// 44.0 rather than 44.1 kHz: PulseAudio's pretend outputs work in 0.5 ms steps, and at 44.1 kHz
/// that is not a whole number of samples, which makes them run 0.2 % fast.
const SPEAKERS: [(&str, &str, u32, f64); 3] = [
    ("bluez_sink.AA_AA_AA_AA_AA_01.a2dp_sink", "JBL Flip", 44_000, 60.0),
    ("bluez_sink.AA_AA_AA_AA_AA_02.a2dp_sink", "Bose Mini", 48_000, 245.0),
    ("bluez_sink.AA_AA_AA_AA_AA_03.a2dp_sink", "No-name", 48_000, 130.0),
];

/// How much later than that each speaker has become by itself, in ms.
static SLIPPED: [AtomicU32; 3] = [const { AtomicU32::new(0) }; 3];

struct Server {
    process: Child,
    dir: PathBuf,
}

impl Server {
    fn start() -> Self {
        use std::os::unix::process::CommandExt;
        let pipewire = std::env::var("SYNCLY_TEST_SERVER").is_ok_and(|s| s == "pipewire");
        let dir = std::env::temp_dir().join(format!("syncly-sound-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("pulse")).unwrap();
        let socket = dir.join("pulse/native");
        // Safety: nothing else runs in this process yet.
        unsafe {
            std::env::set_var("PULSE_SERVER", format!("unix:{}", socket.display()));
            std::env::set_var("PULSE_RUNTIME_PATH", dir.join("pulse"));
            // The Bluetooth of whoever runs this is not to be touched.
            std::env::set_var("DBUS_SYSTEM_BUS_ADDRESS", format!("unix:path={}", dir.join("no-bus").display()));
        }
        let mut command = if pipewire {
            let mut c = Command::new(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/pipewire.sh"));
            c.arg(&dir);
            c
        } else {
            let mut c = Command::new("pulseaudio");
            c.args(["-n", "--daemonize=no", "--use-pid-file=no", "--exit-idle-time=-1", "--log-level=error", "-L"]);
            c.arg(format!("module-native-protocol-unix auth-anonymous=1 socket={}", socket.display()));
            c
        };
        // In its own group, so everything it starts can be stopped together.
        let process = command.process_group(0).stderr(Stdio::null()).spawn().expect("a sound server is installed");
        wait_for("the sound server", 10.0, || socket.exists() && pactl(&["info"]).is_some());
        // PipeWire answers a little before its session manager is ready to change defaults.
        std::thread::sleep(Duration::from_secs(if pipewire { 2 } else { 0 }));
        Self { process, dir }
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = Command::new("kill").args(["--", &format!("-{}", self.process.id())]).status();
        let _ = self.process.wait();
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn pactl(args: &[&str]) -> Option<String> {
    let out = Command::new("pactl").args(args).stderr(Stdio::null()).output().unwrap();
    out.status.success().then(|| String::from_utf8(out.stdout).unwrap().trim().to_owned())
}

fn add_sink(name: &str, label: &str, rate: u32) {
    let ok = pactl(&[
        "load-module",
        "module-null-sink",
        &format!("sink_name={name}"),
        &format!("rate={rate}"),
        // Without this they deliver sound in lumps of up to two seconds, unlike any real speaker.
        "norewinds=1",
        &format!("sink_properties='device.description=\"{label}\"'"),
    ]);
    assert!(ok.is_some(), "could not add {name}");
}

fn wait_for(what: &str, seconds: f64, mut done: impl FnMut() -> bool) {
    let start = Instant::now();
    while !done() {
        assert!(start.elapsed().as_secs_f64() < seconds, "gave up waiting for {what}");
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// What has come out of one speaker, on a common sample count since the program started.
#[derive(Default)]
struct Heard {
    first: usize,
    samples: Vec<f32>,
}

/// Carries sound from the speakers to the microphone, each with its own lag.
struct Room {
    paths: Vec<Arc<Mutex<Heard>>>,
    stop: Arc<AtomicBool>,
    mixer: Option<std::thread::JoinHandle<()>>,
    _streams: Vec<audio::Stream>,
}

const RATE: f64 = 48_000.0;

fn heard(paths: &[Arc<Mutex<Heard>>], speaker: usize, sample: usize) -> f32 {
    let path = paths[speaker].lock().unwrap();
    let slipped = f64::from(SLIPPED[speaker].load(Ordering::Relaxed));
    let lag = ((SPEAKERS[speaker].3 + slipped) * RATE / 1000.0) as usize + path.first;
    sample.checked_sub(lag).and_then(|i| path.samples.get(i)).copied().unwrap_or(0.0)
}

/// What each speaker's place in the room adds: how much later (ms) and how loud.
const ECHOES: [[(f64, f32); 3]; 3] = [
    [(4.1, 0.5), (11.3, 0.4), (23.0, 0.25)],
    [(6.2, 0.6), (17.4, 0.4), (29.0, 0.2)],
    [(2.9, 0.4), (9.4, 0.5), (33.3, 0.2)],
];

/// With echoes, as the microphone hears it.
fn heard_in_the_room(paths: &[Arc<Mutex<Heard>>], speaker: usize, sample: usize) -> f32 {
    let echo = |(ms, gain): &(f64, f32)| {
        let earlier = sample.saturating_sub((ms * RATE / 1000.0) as usize);
        gain * heard(paths, speaker, earlier)
    };
    heard(paths, speaker, sample) + ECHOES[speaker].iter().map(echo).sum::<f32>()
}

impl Room {
    fn build() -> Self {
        let mut running = vec![];
        let ok = Arc::new(AtomicBool::new(false));
        let paths: Vec<_> = SPEAKERS
            .iter()
            .map(|(sink, _, rate, _)| {
                let path = Arc::new(Mutex::new(Heard::default()));
                let mut to_48k = StreamResampler::new(*rate as f64, RATE);
                let writer = path.clone();
                let record = move |samples: &[f32], channels: usize| {
                    let mut path = writer.lock().unwrap();
                    if path.samples.is_empty() {
                        path.first = (clock::now() * RATE) as usize;
                    }
                    for frame in samples.chunks_exact(channels) {
                        to_48k.push([frame[0]; 2], |f| path.samples.push(f[0]));
                    }
                };
                let monitor = format!("{sink}.monitor");
                running.push(audio::record(&monitor, |_| Box::new(record), ok.clone()).unwrap());
                path
            })
            .collect();

        let air = Arc::new(Mutex::new(VecDeque::new()));
        let stop = Arc::new(AtomicBool::new(false));
        let (mix_paths, mix_air, mix_stop) = (paths.clone(), air.clone(), stop.clone());
        let mixer = std::thread::spawn(move || {
            let mut next = (clock::now() * RATE) as usize;
            while !mix_stop.load(Ordering::Relaxed) {
                // Stay far enough behind for every speaker's sound to have arrived.
                let until = ((clock::now() - 0.12).max(0.0) * RATE) as usize;
                while next < until {
                    let s: f32 = (0..SPEAKERS.len()).map(|i| heard_in_the_room(&mix_paths, i, next)).sum();
                    mix_air.lock().unwrap().push_back(s * 0.3);
                    next += 1;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
        });
        let mut primed = false;
        let play = move |block: &mut [f32], _: f64| {
            let mut air = air.lock().unwrap();
            primed |= air.len() > 4800;
            for frame in block.as_chunks_mut::<2>().0 {
                frame.fill(if primed { air.pop_front().unwrap_or(0.0) } else { 0.0 });
            }
        };
        running.push(audio::play("room", |_| Box::new(play), ok).unwrap());
        Self { paths, stop, mixer: Some(mixer), _streams: running }
    }

    /// The speaker that is making the most noise right now, if any.
    fn loudest(&self) -> Option<usize> {
        let peak = |path: &Arc<Mutex<Heard>>| {
            let samples = &path.lock().unwrap().samples;
            samples[samples.len().saturating_sub(2400)..].iter().fold(0.0, |peak: f32, s| peak.max(s.abs()))
        };
        let peaks: Vec<f32> = self.paths.iter().map(peak).collect();
        (0..peaks.len()).max_by(|a, b| peaks[*a].total_cmp(&peaks[*b])).filter(|i| peaks[*i] > 0.05)
    }

    /// Listen for `seconds` and return, for each knock, how far apart (ms) the speakers were.
    fn spread_of_knocks(&self, seconds: f64) -> Vec<f64> {
        let from = (clock::now() * RATE) as usize;
        std::thread::sleep(Duration::from_secs_f64(seconds + 0.5));
        let to = from + (seconds * RATE) as usize;
        let onsets: Vec<Vec<usize>> = (0..SPEAKERS.len())
            .map(|i| {
                let mut onsets = vec![];
                let mut quiet_since = from;
                for n in from..to {
                    if heard(&self.paths, i, n).abs() > 0.1 {
                        if n - quiet_since > 9600 {
                            onsets.push(n);
                        }
                        quiet_since = n;
                    }
                }
                onsets
            })
            .collect();
        println!("  knocks heard per speaker: {:?}", onsets.iter().map(Vec::len).collect::<Vec<_>>());
        onsets[0]
            .iter()
            .filter_map(|n| {
                let near = onsets.iter().map(|o| o.iter().min_by_key(|m| m.abs_diff(*n)).copied());
                let near: Option<Vec<usize>> = near.collect();
                let near = near?;
                let edge = |m: &usize| *m < from + 24_000 || *m > to - 24_000;
                if near.iter().any(edge) {
                    return None;
                }
                Some((near.iter().max()? - near.iter().min()?) as f64 / RATE * 1000.0)
            })
            .collect()
    }
}

impl Drop for Room {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        self.mixer.take().unwrap().join().unwrap();
    }
}

fn worst(values: &[f64]) -> f64 {
    println!("  apart, ms: {values:.1?}");
    assert!(values.len() >= 4, "too few knocks heard to judge: {values:?}");
    values.iter().fold(0.0, |a, b| a.max(*b))
}

fn all(view: &View, f: impl Fn(&syncly::engine::SpeakerView) -> bool) -> bool {
    view.speakers.iter().filter(|s| s.bluetooth).filter(|s| f(s)).count() == SPEAKERS.len()
}

/// The volume the system shows for each channel of this speaker, in percent, and whether it is muted.
fn channels(sink: &str) -> (Vec<u32>, bool) {
    let volume = pactl(&["get-sink-volume", sink]).unwrap();
    let percents = volume.split('/').filter_map(|p| p.trim().strip_suffix('%')?.parse().ok());
    (percents.collect(), pactl(&["get-sink-mute", sink]).unwrap().ends_with("yes"))
}

fn system_volume(sink: &str) -> (u32, bool) {
    let (channels, muted) = channels(sink);
    (channels[0], muted)
}

fn record_a_knocking_file(path: &Path) {
    let samples = (0..48_000 * 14).map(|n| {
        let t = (n % 28_800) as f64 / RATE;
        (0.7 * (-t * 90.0).exp() * (std::f64::consts::TAU * 1300.0 * t).sin() * 32_000.0) as i16
    });
    write_wav(path, samples);
}

/// The same on both sides.
fn write_wav(path: &Path, samples: impl Iterator<Item = i16>) {
    let samples: Vec<u8> = samples.flat_map(|s| [s, s]).flat_map(i16::to_le_bytes).collect();
    let mut wav = vec![];
    wav.extend(b"RIFF");
    wav.extend((36 + samples.len() as u32).to_le_bytes());
    wav.extend(b"WAVEfmt ");
    wav.extend(16u32.to_le_bytes());
    wav.extend([1u16, 2].into_iter().flat_map(u16::to_le_bytes));
    wav.extend([48_000u32, 192_000].into_iter().flat_map(u32::to_le_bytes));
    wav.extend([4u16, 16].into_iter().flat_map(u16::to_le_bytes));
    wav.extend(b"data");
    wav.extend((samples.len() as u32).to_le_bytes());
    wav.extend(samples);
    std::fs::write(path, wav).unwrap();
}

/// Syncly's volume slider and the system's show and move the same thing.
fn volume_is_the_systems_own(engine: &Engine) {
    let shown = |i: usize| {
        let view = engine.view();
        let speaker = view.speakers.iter().find(|s| s.id == SPEAKERS[i].0).unwrap();
        ((speaker.settings.volume * 100.0).round() as u32, speaker.muted)
    };
    // The old setting is merged into the system's volume once, just as loud as before.
    wait_for("the old volume to be merged", 3.0, || channels(SPEAKERS[0].0) == (vec![50, 25], false));
    // This one is turned on only now. Its slider means nothing until its old setting is merged.
    engine.send(Tell::Change(SPEAKERS[2].0.into(), Change::Enabled(true)));
    wait_for("the old volume to be merged at once", 0.5, || system_volume(SPEAKERS[2].0) == (50, false));
    std::thread::sleep(Duration::from_millis(1500));
    assert_eq!((channels(SPEAKERS[0].0), shown(0)), ((vec![50, 25], false), (50, false)), "merged only once");

    // Somebody presses the buttons on the speaker, or uses the system's sound settings.
    let (sink, ..) = SPEAKERS[1];
    let drag = |percents: &mut dyn Iterator<Item = u32>| {
        for percent in percents {
            engine.send(Tell::Change(sink.into(), Change::Volume(percent as f32 / 100.0)));
        }
    };
    pactl(&["set-sink-volume", sink, "38%", "19%"]).unwrap();
    wait_for("the slider to follow", 3.0, || shown(1) == (38, false));
    pactl(&["set-sink-mute", sink, "1"]).unwrap();
    wait_for("muting to be noticed", 3.0, || shown(1) == (38, true));

    // Dragging the slider sends many changes. The last one counts, a muted speaker is heard again, and
    // the balance between left and right stays.
    drag(&mut (38..=70));
    wait_for("the system to follow", 1.0, || channels(sink) == (vec![70, 35], false));
    std::thread::sleep(Duration::from_millis(1500));
    assert_eq!((channels(sink), shown(1)), ((vec![70, 35], false), (70, false)));

    // Turning a muted speaker down must not let it blare on the way.
    pactl(&["set-sink-mute", sink, "1"]).unwrap();
    wait_for("muting to be noticed", 3.0, || shown(1) == (70, true));
    drag(&mut (30..70).rev());
    wait_for("the speaker to be heard again", 1.0, || {
        let (percent, muted) = system_volume(sink);
        assert!(muted || percent < 40, "unmuted at {percent} %");
        !muted
    });

    // Switched to the old way, the slider leaves the speaker's own volume alone. Back again, what Syncly
    // turned down moves into it, so the loudness stays.
    engine.send(Tell::Change(sink.into(), Change::Enabled(true)));
    let prefer = |own_volume| engine.send(Tell::Prefer(Preferences { own_volume, ..Preferences::default() }));
    prefer(false);
    wait_for("the slider to be Syncly's own", 1.0, || shown(1) == (100, false));
    drag(&mut (50..100).rev());
    wait_for("the slider to move", 1.0, || shown(1) == (50, false));
    std::thread::sleep(Duration::from_millis(1200));
    assert_eq!(channels(sink), (vec![30, 15], false));
    prefer(true);
    wait_for("the volumes to be merged", 1.0, || channels(sink) == (vec![19, 9], false) && shown(1) == (19, false));
}

/// Something like music, with changing notes and a noisy beat every 0.6 s that can be told apart.
fn record_a_song(path: &Path, seconds: usize) {
    let mut noise = 1u32;
    let mut smooth = 0.0;
    let samples = (0..48_000 * seconds).map(|n| {
        let t = n as f64 / RATE;
        let tone = |hz: f64| (std::f64::consts::TAU * hz * t).sin();
        let since_beat = (n % 28_800) as f64 / RATE;
        let note = [1100.0, 1650.0, 1320.0, 2200.0, 1480.0, 990.0, 1760.0][(t / 0.3) as usize * 3 % 7];
        noise ^= noise << 13;
        noise ^= noise >> 17;
        noise ^= noise << 5;
        smooth = 0.4 * smooth + (f64::from(noise) / f64::from(u32::MAX) - 0.5);
        let quiet = 0.02 * (tone(note) + tone(note * 1.5)) + 0.03 * smooth;
        let beat = 0.6 * (-since_beat * 90.0).exp() * tone(1300.0);
        ((quiet + beat).clamp(-1.0, 1.0) * 32_000.0) as i16
    });
    write_wav(path, samples);
}

/// A speaker's lag changes while music plays. Nobody touches anything, and it is put right.
fn stays_together_when_a_speaker_slips(engine: &Engine, room: &Room, dir: &Path) {
    println!("a speaker slips by 24 ms:");
    let song = dir.join("song.wav");
    record_a_song(&song, 90);
    let mut player = Command::new("paplay").arg(&song).spawn().unwrap();
    let preferences = Preferences { live_sync: true, ..engine.view().preferences };
    engine.send(Tell::Prefer(preferences));
    let says = |text: &str| engine.view().live.is_some_and(|(live, _)| live.contains(text));
    wait_for("the speakers to be recognised", 20.0, || says("Keeping 3 speakers together"));
    std::thread::sleep(Duration::from_secs(3));
    assert!(!says("Put"), "{:?}", engine.view().live);
    SLIPPED[1].store(24, Ordering::Relaxed);
    let slipped = Instant::now();
    wait_for("the speaker to be put back", 25.0, || says("Put Bose Mini back by"));
    println!("  {:?} after {:.1} s", engine.view().live, slipped.elapsed().as_secs_f64());
    std::thread::sleep(Duration::from_secs(1));
    let apart = worst(&room.spread_of_knocks(5.0));
    assert!(apart < 3.0, "{apart} ms apart");

    println!("somebody turns on a speaker that was not lined up:");
    engine.send(Tell::Change("laptop".into(), Change::Enabled(true)));
    wait_for("the new speaker to be noticed", 8.0, || says("Line up again to include"));
    assert!(!listening(), "the microphone is closed");
    engine.send(Tell::Change("laptop".into(), Change::Enabled(false)));
    wait_for("the others to be kept together again", 25.0, || says("Keeping 3 speakers together"));
    assert!(listening());

    println!("the music stops, and goes on:");
    let _ = player.kill();
    let _ = player.wait();
    wait_for("the microphone to be closed", 16.0, || says("Begins when music plays") && !listening());
    let mut player = Command::new("paplay").arg(&song).spawn().unwrap();
    wait_for("the speakers to be recognised again", 25.0, || says("Keeping 3 speakers together") && listening());
    std::thread::sleep(Duration::from_secs(5));
    let apart = worst(&room.spread_of_knocks(4.0));
    let _ = player.kill();
    let _ = player.wait();
    assert!(apart < 3.0, "{apart} ms apart");
    engine.send(Tell::Prefer(Preferences { live_sync: false, ..preferences }));
}

/// The chirps are repeated until two times agree, and that changes nothing for speakers that are steady.
fn measures_again_when_a_speaker_has_just_connected(engine: &Engine) {
    let delays = || -> Vec<f32> {
        let view = engine.view();
        SPEAKERS.map(|s| view.speakers.iter().find(|v| v.id == s.0).unwrap().settings.delay_ms).to_vec()
    };
    let before = delays();
    let sink = SPEAKERS[1].0;
    let state = || engine.view().speakers.iter().find(|s| s.id == sink).map(|s| s.state.clone());
    engine.send(Tell::Change(sink.into(), Change::Enabled(false)));
    wait_for("the speaker to be off", 5.0, || state() == Some(State::Off));
    engine.send(Tell::Change(sink.into(), Change::Enabled(true)));
    wait_for("the speaker to be back", 10.0, || state() == Some(State::Ready));
    engine.send(Tell::Measure);
    wait_for("the measurement to start", 2.0, || engine.view().measuring.is_some());
    let mut said: Vec<String> = vec![];
    wait_for("the measurement to finish", 180.0, || {
        let step = engine.view().measuring.map(|(step, _)| step);
        let done = step.is_none();
        said.extend(step.filter(|step| said.last() != Some(step)));
        done
    });
    println!("measuring a speaker that has just connected: {said:?}");
    assert!(said.iter().any(|step| step.starts_with("Listening once more")), "{said:?}");
    let after = delays();
    println!("  held back by {before:.2?} ms before, {after:.2?} ms now");
    assert!(before.iter().zip(&after).all(|(a, b)| (a - b).abs() < 2.0));
    assert!(engine.view().notice.is_some_and(|n| !n.problem));
}

/// Whether anybody has the microphone open.
fn listening() -> bool {
    let sources = pactl(&["list", "short", "sources"]).unwrap();
    let microphone = sources.lines().find(|l| l.contains("laptop_mic")).unwrap().split_whitespace().next().unwrap();
    let users = pactl(&["list", "short", "source-outputs"]).unwrap();
    users.lines().any(|l| l.split_whitespace().nth(1) == Some(microphone))
}

fn refuses_to_measure_what_cannot_be_heard(engine: &Engine) {
    let (sink, name, ..) = SPEAKERS[1];
    let refusal = || {
        engine.send(Tell::Measure);
        std::thread::sleep(Duration::from_millis(300));
        let view = engine.view();
        assert!(view.measuring.is_none());
        view.notice.expect("a reason").text
    };
    let shown = |percent: f32, muted| {
        let view = engine.view();
        let speaker = view.speakers.iter().find(|s| s.id == sink).unwrap();
        (speaker.settings.volume * 100.0).round() == percent && speaker.muted == muted
    };
    pactl(&["set-sink-mute", sink, "1"]).unwrap();
    wait_for("muting to be noticed", 3.0, || shown(100.0, true));
    assert_eq!(refusal(), format!("{name} is muted. Move its volume slider, then line up again"));
    // Unless it is left out: then the others can be measured without it.
    engine.send(Tell::Change(sink.into(), Change::LineUp(false)));
    engine.send(Tell::Measure);
    wait_for("the others to be measured", 1.0, || engine.view().measuring.is_some());
    engine.send(Tell::CancelMeasuring);
    engine.send(Tell::Change(sink.into(), Change::LineUp(true)));
    wait_for("the measurement to stop", 1.0, || engine.view().measuring.is_none());
    pactl(&["set-sink-mute", sink, "0"]).unwrap();
    pactl(&["set-sink-volume", sink, "10%"]).unwrap();
    wait_for("the slider to follow", 3.0, || shown(10.0, false));
    assert_eq!(refusal(), format!("{name} is turned down to 10 %. Turn it up, then line up again"));
    engine.send(Tell::Change(sink.into(), Change::Volume(1.0)));
    wait_for("the complaint to be withdrawn", 1.0, || engine.view().notice.is_none());
}

#[test]
#[ignore = "needs pulseaudio; see the top of this file"]
fn mixed_brands_play_together() {
    env_logger::init();
    let server = Server::start();
    add_sink("laptop", "Laptop speakers", 48_000);
    for (sink, label, rate, _) in SPEAKERS {
        add_sink(sink, label, rate);
    }
    add_sink("room", "Room", 48_000);
    pactl(&["load-module", "module-remap-source", "master=room.monitor", "source_name=laptop_mic"]).unwrap();
    pactl(&["set-default-sink", "laptop"]).unwrap();

    // Saved by a version whose slider only turned down what Syncly itself sent.
    let settings = server.dir.join("settings.json");
    let old = |i: usize, on| format!(r#""{}":{{"enabled":{on},"volume":0.5}}"#, SPEAKERS[i].0);
    std::fs::write(&settings, format!(r#"{{"speakers":{{{},{}}}}}"#, old(0, true), old(2, false))).unwrap();
    pactl(&["set-sink-volume", SPEAKERS[0].0, "80%", "40%"]).unwrap();
    pactl(&["set-sink-volume", SPEAKERS[2].0, "80%"]).unwrap();

    let room = Room::build();
    let start = || Engine::start(Options { config_path: settings.clone(), settle_seconds: 2.0 });
    let engine = start();
    wait_for("the speakers to be found", 5.0, || all(&engine.view(), |_| true));
    let view = engine.view();
    assert!(view.speakers[..3].iter().all(|s| s.bluetooth), "Bluetooth speakers come first");
    assert_eq!(view.microphone.as_deref(), Some("laptop_mic"));

    volume_is_the_systems_own(&engine);
    drop(engine);
    let before = SPEAKERS.map(|s| channels(s.0));
    let engine = start();
    std::thread::sleep(Duration::from_secs(2));
    assert_eq!(SPEAKERS.map(|s| channels(s.0)), before, "starting again changes no volume");

    for (sink, _, _, _) in SPEAKERS {
        for change in [Change::Volume(1.0), Change::Enabled(true)] {
            engine.send(Tell::Change(sink.into(), change));
        }
    }
    wait_for("the speakers to start", 10.0, || all(&engine.view(), |s| s.state == State::Ready));
    wait_for("full volume", 2.0, || SPEAKERS.iter().all(|s| system_volume(s.0) == (100, false)));

    refuses_to_measure_what_cannot_be_heard(&engine);

    println!("before measuring:");
    engine.send(Tell::Play(Some(Source::Beat)));
    std::thread::sleep(Duration::from_secs(2));
    let before = worst(&room.spread_of_knocks(4.0));
    println!("  up to {before:.1} ms apart");
    assert!(before > 150.0);

    engine.send(Tell::Measure);
    wait_for("the measurement to start", 2.0, || engine.view().measuring.is_some());
    let mut turns = vec![];
    wait_for("the measurement to finish", 100.0, || {
        let view = engine.view();
        let chirps = |i: &usize| view.speakers.iter().any(|s| s.id == SPEAKERS[*i].0 && s.chirping);
        let said: Vec<usize> = (0..SPEAKERS.len()).filter(chirps).collect();
        assert!(said.len() < 2, "one at a time: {said:?}");
        turns.extend(said.first().copied().zip(room.loudest()));
        view.measuring.is_none()
    });
    // Between the two looks the next speaker may begin, so what was said just before or after is right as well.
    let said_around = |i: usize| turns[i.saturating_sub(1)..(i + 2).min(turns.len())].iter().map(|(said, _)| *said);
    let right = (0..turns.len()).filter(|i| said_around(*i).any(|said| said == turns[*i].1)).count();
    println!("said rightly who is chirping {right} of {} times", turns.len());
    // A chirp is short, so it is only caught a few times.
    assert!(turns.len() > 30 && right * 20 > turns.len() * 19, "{turns:?}");
    assert!((0..SPEAKERS.len()).all(|i| turns.iter().any(|(said, _)| *said == i)), "each had its turn");
    let view = engine.view();
    assert!(all(&view, |s| s.own_volume && !s.chirping), "{view:#?}");
    println!("notice: {:?}", view.notice);
    assert!(all(&view, |s| s.timing == Timing::Measured), "{view:#?}");
    for s in view.speakers.iter().filter(|s| s.bluetooth) {
        println!("  {} is held back {:.1} ms", s.settings.name, s.settings.delay_ms);
    }

    measures_again_when_a_speaker_has_just_connected(&engine);

    println!("after measuring, with the test beat:");
    std::thread::sleep(Duration::from_secs(1));
    let after = worst(&room.spread_of_knocks(6.0));
    println!("  up to {after:.2} ms apart");
    assert!(after < 3.0);

    println!("with another program's sound:");
    let file = server.dir.join("knocks.wav");
    record_a_knocking_file(&file);
    // It is tied to an output that is not the default, as happens when one was chosen for it.
    add_sink("elsewhere", "Elsewhere", 48_000);
    engine.send(Tell::Play(Some(Source::Computer)));
    wait_for("the sound to be taken over", 5.0, || pactl(&["get-default-sink"]).as_deref() == Some("syncly"));
    let mut player = Command::new("paplay").args(["-d", "elsewhere"]).arg(&file).spawn().unwrap();
    std::thread::sleep(Duration::from_secs(4));
    let captured = worst(&room.spread_of_knocks(6.0));
    println!("  up to {captured:.2} ms apart, level {:.2}", engine.view().level);
    let _ = player.kill();
    let _ = player.wait();
    assert!(captured < 3.0);
    assert!(engine.view().notice.is_none(), "{:?}", engine.view().notice);

    stays_together_when_a_speaker_slips(&engine, &room, &server.dir);

    // Unplug one: the others carry on, and it is shown as away.
    let modules = pactl(&["list", "short", "modules"]).unwrap();
    let gone = modules.lines().find(|l| l.contains(SPEAKERS[2].0)).unwrap().split_whitespace().next().unwrap();
    pactl(&["unload-module", gone]).unwrap();
    wait_for("the lost speaker to be noticed", 5.0, || {
        let view = engine.view();
        let state = |i: usize| view.speakers.iter().find(|s| s.id == SPEAKERS[i].0).map(|s| s.state.clone());
        state(2) == Some(State::Away) && state(0) == Some(State::Ready) && state(1) == Some(State::Ready)
    });
    // It may vanish while its slider is being dragged. That is not an old setting to be merged later.
    engine.send(Tell::Change(SPEAKERS[2].0.into(), Change::Volume(0.5)));
    // And back: it plays again, but its lag is no longer known. Many systems also make a new speaker
    // the default output, and it must not keep that.
    add_sink(SPEAKERS[2].0, SPEAKERS[2].1, SPEAKERS[2].2);
    pactl(&["set-default-sink", SPEAKERS[2].0]).unwrap();
    wait_for("the speaker to return", 8.0, || {
        let view = engine.view();
        let back = view.speakers.iter().find(|s| s.id == SPEAKERS[2].0).unwrap();
        back.state == State::Ready && back.timing == Timing::Unknown
    });
    assert_eq!(system_volume(SPEAKERS[2].0), (100, false), "a speaker that returns keeps its volume");
    wait_for("the default output to be taken back", 3.0, || pactl(&["get-default-sink"]).as_deref() == Some("syncly"));

    engine.send(Tell::Play(None));
    wait_for("the output to be given back", 3.0, || pactl(&["get-default-sink"]).as_deref() == Some("laptop"));

    // Someone choosing another output while Syncly plays wants that output, not Syncly.
    engine.send(Tell::Play(Some(Source::Computer)));
    wait_for("the sound to be taken over", 5.0, || pactl(&["get-default-sink"]).as_deref() == Some("syncly"));
    std::thread::sleep(Duration::from_secs(2));
    pactl(&["set-default-sink", "elsewhere"]).unwrap();
    wait_for("Syncly to give way", 3.0, || engine.view().source.is_none());

    drop(engine);
    assert_eq!(pactl(&["get-default-sink"]).as_deref(), Some("elsewhere"), "the choice is respected");
    assert!(!pactl(&["list", "short", "sinks"]).unwrap().contains("syncly"));
}
