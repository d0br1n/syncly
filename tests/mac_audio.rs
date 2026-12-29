//! Runs the engine against real Core Audio devices: the BlackHole virtual outputs, which hand back
//! whatever is played into them.
//!
//! `brew install blackhole-2ch blackhole-16ch`, then
//! `cargo test --test mac_audio -- --ignored --nocapture`
#![cfg(target_os = "macos")]

use std::process::Command as Process;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use syncly::capture::{Capture, Link};
use syncly::config::Change;
use syncly::engine::{Command, Engine, Options, Source, State};
use syncly::renderer::Shared;
use syncly::{audio, clock};

const OUTPUTS: [&str; 2] = ["BlackHole2ch_UID", "BlackHole16ch_UID"];

fn wait_for(what: &str, seconds: f64, mut done: impl FnMut() -> bool) {
    let start = Instant::now();
    while !done() {
        assert!(start.elapsed().as_secs_f64() < seconds, "gave up waiting for {what}");
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn listen(id: &str) -> (audio::Stream, Arc<Mutex<Heard>>) {
    let heard = Arc::new(Mutex::new(Heard::default()));
    let writer = heard.clone();
    let start = move |rate| {
        writer.lock().unwrap().rate = rate;
        Box::new(move |samples: &[f32], channels: usize| {
            writer.lock().unwrap().add(samples.iter().step_by(channels).copied(), clock::now());
        }) as audio::Receive
    };
    (audio::record(id, start, Arc::new(AtomicBool::new(false))).unwrap(), heard)
}

include!("common/heard.rs");

#[test]
#[ignore = "needs BlackHole; see the top of this file"]
fn two_outputs_play_together() {
    let _ = env_logger::builder().filter_module("syncly", log::LevelFilter::Info).try_init();
    let dir = std::env::temp_dir().join(format!("syncly-mac-{}", std::process::id()));
    let engine = Engine::start(Options { config_path: dir.join("settings.json"), settle_seconds: 1.0 });
    wait_for("the outputs to be found", 10.0, || {
        let view = engine.view();
        OUTPUTS.iter().all(|id| view.speakers.iter().any(|s| s.id == *id))
    });
    println!("{:#?}", engine.view().speakers.iter().map(|s| (&s.id, &s.settings.name)).collect::<Vec<_>>());
    for id in OUTPUTS {
        for change in [Change::Volume(1.0), Change::Enabled(true)] {
            engine.send(Command::Change(id.into(), change));
        }
    }
    wait_for("both to start", 15.0, || {
        engine.view().speakers.iter().filter(|s| s.state == State::Ready).count() == OUTPUTS.len()
    });
    engine.send(Command::Play(Some(Source::Beat)));
    let ears = OUTPUTS.map(listen);
    // Beginning to listen can disturb an output, and so can playing.
    std::thread::sleep(Duration::from_secs(3));
    ears.iter().for_each(|(_, heard)| heard.lock().unwrap().forget());
    std::thread::sleep(Duration::from_secs(8));
    let ears = ears.map(|(_stream, heard)| std::mem::take(&mut *heard.lock().unwrap()));
    let heard = ears.each_ref().map(Heard::knocks);
    println!("knocks: {} and {}", heard[0].len(), heard[1].len());
    let nearest = |t: &f64| heard[1].iter().map(|u| (u - t) * 1000.0).min_by(|a, b| a.abs().total_cmp(&b.abs()));
    let apart: Vec<(f64, f64)> = heard[0].iter().filter_map(|t| Some((*t, nearest(t)?))).collect();
    let apart: Vec<(f64, f64)> = apart.into_iter().filter(|(_, ms)| ms.abs() < 250.0).collect();
    println!("apart, ms: {:.2?}", apart.iter().map(|(_, ms)| *ms).collect::<Vec<_>>());
    // A busy build machine now and then skips a piece of what an output plays. Syncly notices that and catches up,
    // which takes it a moment.
    let skips: Vec<(f64, f64)> = ears.iter().flat_map(Heard::skips).collect();
    println!("skipped by the machine, s and ms: {skips:.2?}");
    let catching_up = |t: f64| skips.iter().any(|(when, _)| (-1.0..3.0).contains(&(t - when)));
    let apart: Vec<f64> = apart.into_iter().filter(|(t, _)| !catching_up(*t)).map(|(_, ms)| ms).collect();
    assert!(apart.len() > 4, "too few knocks to judge: {apart:?}");
    // Two different devices have a fixed offset, which lining up removes. It must not wander.
    let (low, high) = apart.iter().fold((f64::MAX, f64::MIN), |(l, h), v| (l.min(*v), h.max(*v)));
    assert!(high - low < 2.0, "wandered by {} ms", high - low);
}

#[test]
#[ignore = "needs BlackHole; see the top of this file"]
fn the_volume_slider_moves_the_devices_own() {
    let system = audio::System::connect().unwrap();
    let own = || system.speakers().unwrap().into_iter().find(|s| s.id == OUTPUTS[0]).unwrap().volume.unwrap();
    let near = |level: f32| move |v: audio::Volume| (v.level - level).abs() < 0.02 && !v.muted;
    let dir = std::env::temp_dir().join(format!("syncly-mac-volume-{}", std::process::id()));
    let engine = Engine::start(Options { config_path: dir.join("settings.json"), settle_seconds: 1.0 });
    let shown = || engine.view().speakers.into_iter().find(|s| s.id == OUTPUTS[0]);
    wait_for("the output to be found", 10.0, || shown().is_some());

    engine.send(Command::Change(OUTPUTS[0].into(), Change::Volume(0.4)));
    wait_for("the system to follow", 3.0, || near(0.4)(own()));
    system.set_volume(OUTPUTS[0], &audio::Volume { level: 0.7, muted: true, balance: vec![] }).unwrap();
    wait_for("the slider to follow", 3.0, || {
        shown().is_some_and(|s| s.muted && (s.settings.volume - 0.7).abs() < 0.02)
    });
    engine.send(Command::Change(OUTPUTS[0].into(), Change::Volume(1.0)));
    wait_for("sound to be back", 3.0, || near(1.0)(own()));
}

/// Syncly always has a speaker open before it captures.
fn a_quiet_speaker() -> audio::Stream {
    let quiet = |_| Box::new(|block: &mut [f32], _| block.fill(0.0)) as audio::Render;
    let speaker = audio::play(OUTPUTS[1], quiet, Arc::new(AtomicBool::new(false))).unwrap();
    std::thread::sleep(Duration::from_millis(500));
    speaker
}

/// The terminal needs permission: System Settings, Privacy & Security, Screen & System Audio
/// Recording.
#[test]
#[ignore = "needs a sound output; see the top of this file"]
fn other_apps_are_captured() {
    let _speaker = a_quiet_speaker();
    // A Mac changes its output whenever a speaker comes or goes, and then the capture begins afresh. The last one may
    // still be there, as here, or macOS may not be done with removing it.
    let mut last = None;
    for i in 0..6 {
        let next = Capture::start(Arc::new(Shared::new()), Link::default());
        last = Some(next.unwrap_or_else(|e| panic!("could not begin afresh, time {i}: {e:#}")));
    }
    drop(last);
    let shared = Arc::new(Shared::new());
    let link = Link::default();
    let capture = Capture::start(shared.clone(), link.clone()).unwrap();
    let mut player = Process::new("afplay").arg("/System/Library/Sounds/Submarine.aiff").spawn().unwrap();
    let mut peak = 0.0f32;
    for _ in 0..40 {
        std::thread::sleep(Duration::from_millis(100));
        peak = peak.max(f32::from_bits(AtomicU32::load(&link.level, Ordering::Relaxed)));
    }
    let _ = player.wait();
    let flowed = shared.ring.end() as f64 / 48_000.0;
    println!("captured {flowed:.1} s of sound, loudest sample {peak:.3}, failed: {:?}", link.failed);
    assert!(peak > 0.01, "only silence arrived. Is this terminal allowed to record system audio?");
    drop(capture);
}
