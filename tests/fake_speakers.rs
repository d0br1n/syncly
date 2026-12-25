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
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use syncly::config::Change;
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
    let lag = (SPEAKERS[speaker].3 * RATE / 1000.0) as usize + path.first;
    sample.checked_sub(lag).and_then(|i| path.samples.get(i)).copied().unwrap_or(0.0)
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
                    let s: f32 = (0..SPEAKERS.len()).map(|i| heard(&mix_paths, i, next)).sum();
                    mix_air.lock().unwrap().push_back(s * 0.5);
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

fn record_a_knocking_file(path: &Path) {
    let mut wav = vec![];
    let samples: Vec<u8> = (0..48_000 * 14)
        .flat_map(|n| {
            let t = (n % 28_800) as f64 / RATE;
            let s = (0.7 * (-t * 90.0).exp() * (std::f64::consts::TAU * 1300.0 * t).sin() * 32_000.0) as i16;
            [s, s].into_iter().flat_map(i16::to_le_bytes)
        })
        .collect();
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

    let room = Room::build();
    let options = Options { config_path: server.dir.join("settings.json"), settle_seconds: 2.0 };
    let engine = Engine::start(options);
    wait_for("the speakers to be found", 5.0, || all(&engine.view(), |_| true));
    let view = engine.view();
    assert!(view.speakers[..3].iter().all(|s| s.bluetooth), "Bluetooth speakers come first");
    assert_eq!(view.microphone.as_deref(), Some("laptop_mic"));

    for (sink, _, _, _) in SPEAKERS {
        for change in [Change::Volume(1.0), Change::Enabled(true)] {
            engine.send(Tell::Change(sink.into(), change));
        }
    }
    wait_for("the speakers to start", 10.0, || all(&engine.view(), |s| s.state == State::Ready));

    println!("before measuring:");
    engine.send(Tell::Play(Some(Source::Beat)));
    std::thread::sleep(Duration::from_secs(2));
    let before = worst(&room.spread_of_knocks(4.0));
    println!("  up to {before:.1} ms apart");
    assert!(before > 150.0);

    engine.send(Tell::Measure);
    wait_for("the measurement to start", 2.0, || engine.view().measuring.is_some());
    wait_for("the measurement to finish", 40.0, || engine.view().measuring.is_none());
    let view = engine.view();
    println!("notice: {:?}", view.notice);
    assert!(all(&view, |s| s.timing == Timing::Measured), "{view:#?}");
    for s in view.speakers.iter().filter(|s| s.bluetooth) {
        println!("  {} is held back {:.1} ms", s.settings.name, s.settings.delay_ms);
    }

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

    // Unplug one: the others carry on, and it is shown as away.
    let modules = pactl(&["list", "short", "modules"]).unwrap();
    let gone = modules.lines().find(|l| l.contains(SPEAKERS[2].0)).unwrap().split_whitespace().next().unwrap();
    pactl(&["unload-module", gone]).unwrap();
    wait_for("the lost speaker to be noticed", 5.0, || {
        let view = engine.view();
        let state = |i: usize| view.speakers.iter().find(|s| s.id == SPEAKERS[i].0).map(|s| s.state.clone());
        state(2) == Some(State::Away) && state(0) == Some(State::Ready) && state(1) == Some(State::Ready)
    });
    // And back: it plays again, but its lag is no longer known. Many systems also make a new speaker
    // the default output, and it must not keep that.
    add_sink(SPEAKERS[2].0, SPEAKERS[2].1, SPEAKERS[2].2);
    pactl(&["set-default-sink", SPEAKERS[2].0]).unwrap();
    wait_for("the speaker to return", 8.0, || {
        let view = engine.view();
        let back = view.speakers.iter().find(|s| s.id == SPEAKERS[2].0).unwrap();
        back.state == State::Ready && back.timing == Timing::Unknown
    });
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
