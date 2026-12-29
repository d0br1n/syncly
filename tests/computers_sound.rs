//! Whether the computer gets its own sound back, whatever happens, against a real sound server.
//!
//! `SYNCLY_TEST_SERVER=pipewire cargo test --test computers_sound -- --ignored --nocapture --test-threads 1`
#![cfg(target_os = "linux")]

use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use syncly::capture::{Capture, Link};
use syncly::config::Change;
use syncly::engine::{Command as Tell, Engine, Options, Source, State};
use syncly::renderer::Shared;

#[path = "common/sound_server.rs"]
mod sound_server;
use sound_server::{Server, add_sink, pactl, wait_for};

const SPEAKER: &str = "bluez_sink.AA_AA_AA_AA_AA_01.a2dp_sink";
/// Tells the copy of this program that is to be closed or killed when to close.
const CLOSE_AFTER_MS: &str = "SYNCLY_TEST_CLOSE_AFTER_MS";
/// For as long as this file exists, everything Syncly asks the sound server takes this long.
const SLOW: &str = "slow";
const SLOW_SECONDS: &str = "0.35";
/// What Syncly has asked, line by line.
const ASKED: &str = "asked";

fn server(name: &str) -> Server {
    let server = Server::start_with(name, true);
    add_sink("laptop", "Laptop speakers", 48_000);
    add_sink(SPEAKER, "JBL Flip", 48_000);
    pactl(&["set-default-sink", "laptop"]).unwrap();
    // Between Syncly and the real one.
    let real = Command::new("sh").args(["-c", "command -v pactl"]).output().unwrap().stdout;
    let real = String::from_utf8(real).unwrap();
    let bin = server.dir.join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    let script = format!(
        "#!/bin/sh\ncd '{}'\necho \"$*\" >> {ASKED}\n[ -e {SLOW} ] && sleep \
         {SLOW_SECONDS}\nexec {} \"$@\"\n",
        server.dir.display(),
        real.trim()
    );
    std::fs::write(bin.join("pactl"), script).unwrap();
    std::fs::set_permissions(bin.join("pactl"), std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
    server
}

/// Runs what asks for `pactl` through the slow one.
fn through_the_slow_one(dir: &Path) {
    let path = std::env::var("PATH").unwrap();
    // Safety: called before the engine is started, when nothing else runs in this process.
    unsafe { std::env::set_var("PATH", format!("{}:{path}", dir.join("bin").display())) };
}

fn open(dir: &Path) -> Engine {
    let engine = Engine::start(Options { config_path: dir.join("settings.json"), settle_seconds: 1.0 });
    engine.send(Tell::Change(SPEAKER.into(), Change::Enabled(true)));
    wait_for("the speaker to start", 15.0, || engine.view().speakers.iter().any(|s| s.state == State::Ready));
    engine
}

fn default_output() -> String {
    pactl(&["get-default-sink"]).unwrap()
}

fn outputs_of_syncly() -> usize {
    pactl(&["list", "short", "sinks"]).unwrap().lines().filter(|l| l.split('\t').nth(1) == Some("syncly")).count()
}

fn taken_over() -> bool {
    default_output() == "syncly" && outputs_of_syncly() == 1
}

fn given_back() -> bool {
    default_output() == "laptop" && outputs_of_syncly() == 0
}

fn volume() -> (String, bool) {
    let volume = pactl(&["get-sink-volume", "syncly"]).unwrap_or_default();
    let percent = volume.split('/').nth(1).unwrap_or_default().trim().to_owned();
    (percent, pactl(&["get-sink-mute", "syncly"]).unwrap_or_default().ends_with("yes"))
}

#[test]
#[ignore = "needs a sound server; see the top of this file"]
fn stopping_and_starting_again_while_the_sound_server_is_slow() {
    let server = server("restarting");
    through_the_slow_one(&server.dir);
    let engine = open(&server.dir);
    std::fs::write(server.dir.join(SLOW), "").unwrap();
    // Start takes about three seconds now, so each Stop comes in the middle of it, at another place.
    for (stop_after, start_after) in [(500, 200), (1300, 400), (1900, 50)] {
        let wait = |ms| std::thread::sleep(Duration::from_millis(ms));
        engine.send(Tell::Play(Some(Source::Computer)));
        wait(stop_after);
        engine.send(Tell::Play(None));
        wait(start_after);
        engine.send(Tell::Play(Some(Source::Computer)));
        wait(stop_after);
        engine.send(Tell::Play(None));
        // For good, because something may still be under way that takes it again.
        let mut since = Instant::now();
        wait_for(&format!("the sound to be given back, stopped after {stop_after} ms"), 15.0, || {
            if !given_back() {
                since = Instant::now();
            }
            since.elapsed() > Duration::from_secs(2)
        });
    }
    // And it still works.
    engine.send(Tell::Play(Some(Source::Computer)));
    wait_for("the sound to be taken over", 15.0, taken_over);
    drop(engine);
    wait_for("the sound to be given back", 10.0, given_back);
}

#[test]
#[ignore = "needs a sound server; see the top of this file"]
fn a_capture_begins_while_the_last_one_is_still_ending() {
    let server = server("overlapping");
    through_the_slow_one(&server.dir);
    std::fs::write(server.dir.join(SLOW), "").unwrap();
    let start = |link: &Link| {
        let link = link.clone();
        std::thread::spawn(move || Capture::start(Arc::new(Shared::new()), link))
    };
    for after_ms in [200, 1100, 1900] {
        let (first, second) = (Link::default(), Link::default());
        let starting = start(&first);
        std::thread::sleep(Duration::from_millis(after_ms));
        // As the engine does it, which does not wait for long either.
        first.stopped.store(true, Ordering::Relaxed);
        let next = start(&second);
        drop(starting.join().unwrap());
        let next = next.join().unwrap().expect("the second one is wanted");
        assert!(taken_over(), "{after_ms} ms: {} with {} outputs", default_output(), outputs_of_syncly());
        drop(next);
        assert!(given_back(), "{after_ms} ms: {} with {} outputs", default_output(), outputs_of_syncly());
    }
}

/// Another copy of this program that plays, and closes after this many milliseconds.
fn copy(dir: &Path, close_after_ms: u64) -> Child {
    let mut copy = Command::new(std::env::current_exe().unwrap());
    copy.args(["--ignored", "--exact", "plays_until_it_is_told_to_close"]);
    copy.env(CLOSE_AFTER_MS, close_after_ms.to_string()).env("SYNCLY_TEST_DIR", dir);
    copy.stdout(Stdio::null()).stderr(Stdio::null()).spawn().unwrap()
}

/// Not a test, but what `copy` runs.
#[test]
#[ignore = "only a part of the others"]
fn plays_until_it_is_told_to_close() {
    let Ok(close_after) = std::env::var(CLOSE_AFTER_MS) else { return };
    let dir = PathBuf::from(std::env::var("SYNCLY_TEST_DIR").unwrap());
    through_the_slow_one(&dir);
    let engine = open(&dir);
    std::fs::write(dir.join(SLOW), "").unwrap();
    engine.send(Tell::Play(Some(Source::Computer)));
    std::thread::sleep(Duration::from_millis(close_after.parse().unwrap()));
    drop(engine);
}

#[test]
#[ignore = "needs a sound server; see the top of this file"]
fn closing_while_the_sound_server_is_slow() {
    let server = server("closing");
    // While it is being taken over, and when it has been.
    for close_after in [0, 300, 700, 1000, 1500, 2200, 5000] {
        let mut copy = copy(&server.dir, close_after);
        assert!(copy.wait().unwrap().success());
        // What it had asked for last may still be on its way.
        std::thread::sleep(Duration::from_millis(700));
        let (now, outputs) = (default_output(), outputs_of_syncly());
        assert!(given_back(), "closed after {close_after} ms: {now} is the output, and {outputs} of Syncly are left");
        std::fs::remove_file(server.dir.join(SLOW)).unwrap();
    }
}

#[test]
#[ignore = "needs a sound server; see the top of this file"]
fn full_volume_even_if_the_system_remembers_another_one_late() {
    let server = server("late");
    through_the_slow_one(&server.dir);
    let engine = open(&server.dir);
    std::fs::write(server.dir.join(SLOW), "").unwrap();
    engine.send(Tell::Play(Some(Source::Computer)));
    // PipeWire's session manager restores what it remembers by itself. Here that comes after everything Syncly has
    // set, and it makes the old output the default again as well.
    let asked = || std::fs::read_to_string(server.dir.join(ASKED)).unwrap();
    wait_for("Syncly to have set everything", 8.0, || asked().contains("set-default-sink syncly"));
    wait_for("that to have been done", 2.0, || default_output() == "syncly");
    pactl(&["set-sink-volume", "syncly", "40%"]).unwrap();
    pactl(&["set-sink-mute", "syncly", "1"]).unwrap();
    pactl(&["set-default-sink", "laptop"]).unwrap();
    std::fs::remove_file(server.dir.join(SLOW)).unwrap();
    wait_for("the sound to be taken over", 5.0, taken_over);
    std::thread::sleep(Duration::from_millis(1500));
    let view = engine.view();
    assert_eq!(view.source, Some(Source::Computer), "{:?}", view.notice);
    assert_eq!(volume(), ("100%".into(), false), "the speakers are silent although their faders are up");
}

#[test]
#[ignore = "needs a sound server; see the top of this file"]
fn the_output_from_before_is_given_back_after_an_interruption() {
    let server = server("interrupted");
    through_the_slow_one(&server.dir);
    let engine = open(&server.dir);
    engine.send(Tell::Play(Some(Source::Computer)));
    wait_for("the sound to be taken over", 5.0, taken_over);
    std::thread::sleep(Duration::from_millis(1500));
    // The sound server loses it, and falls back to a speaker, as PulseAudio does by its own order.
    unload_from_outside();
    pactl(&["set-default-sink", SPEAKER]).unwrap();
    wait_for("the sound to be taken over again", 8.0, taken_over);
    std::fs::remove_file(server.dir.join(ASKED)).unwrap();
    engine.send(Tell::Play(None));
    wait_for("the sound to be given back to the laptop and not to a speaker", 5.0, given_back);
    // Whatever plays goes straight there, and not to another one first.
    let asked = std::fs::read_to_string(server.dir.join(ASKED)).unwrap();
    let place = |what: &str| asked.lines().position(|l| l.starts_with(what)).unwrap_or_else(|| panic!("no {what}"));
    assert!(place("set-default-sink laptop") < place("unload-module"), "{asked}");
}

#[test]
#[ignore = "needs a sound server; see the top of this file"]
fn a_sound_server_that_hangs_for_a_while() {
    let server = server("hanging");
    through_the_slow_one(&server.dir);
    let engine = open(&server.dir);
    engine.send(Tell::Play(Some(Source::Computer)));
    wait_for("the sound to be taken over", 5.0, taken_over);
    let signal = |signal| freeze(&server, signal);
    assert!(signal("-STOP"));
    // If it comes at a bad moment, this takes a few questions longer.
    wait_for("somebody to be told", 40.0, || engine.view().notice.is_some_and(|n| n.text.contains("does not answer")));
    assert!(signal("-CONT"));
    let plays = || {
        let view = engine.view();
        let ready = view.speakers.iter().any(|s| s.id == SPEAKER && s.state == State::Ready);
        ready && view.notice.is_none() && !view.waiting && view.source == Some(Source::Computer)
    };
    wait_for("the music to go on", 30.0, || plays() && taken_over());
    // Closing does not wait for it for ever, although much has been asked for.
    assert!(signal("-STOP"));
    std::thread::sleep(Duration::from_millis(500));
    for percent in 40..80 {
        engine.send(Tell::Change(SPEAKER.into(), Change::Volume(percent as f32 / 100.0)));
    }
    engine.send(Tell::Change(SPEAKER.into(), Change::Delay(12.0)));
    let closing = Instant::now();
    drop(engine);
    let settings = std::fs::read_to_string(server.dir.join("settings.json")).unwrap();
    assert!(settings.contains("12.0"), "what was changed last is lost: {settings}");
    let took = closing.elapsed();
    signal("-CONT");
    assert!(took < Duration::from_secs(25), "closing took {took:?}");
    wait_for("the sound to be given back all the same", 30.0, given_back);
}

/// Stops the sound server with `-STOP`, and lets it go on with `-CONT`.
fn freeze(server: &Server, signal: &str) -> bool {
    ["pulseaudio", "pipewire-pulse"].iter().any(|program| server.signal(signal, program))
}

#[test]
#[ignore = "needs a sound server; see the top of this file"]
fn what_could_not_be_given_back_is_given_back_later() {
    let server = server("later");
    let engine = open(&server.dir);
    engine.send(Tell::Play(Some(Source::Computer)));
    wait_for("the sound to be taken over", 5.0, taken_over);
    assert!(freeze(&server, "-STOP"));
    engine.send(Tell::Play(None));
    // Longer than anybody waits for an answer.
    std::thread::sleep(Duration::from_secs(13));
    assert!(freeze(&server, "-CONT"));
    wait_for("the sound to be given back", 20.0, given_back);
    drop(engine);

    // The same for what an earlier run has left.
    let mut copy = copy(&server.dir, 60_000);
    wait_for("the sound to be taken over", 20.0, taken_over);
    copy.kill().unwrap();
    copy.wait().unwrap();
    assert!(freeze(&server, "-STOP"));
    let engine = Engine::start(Options { config_path: server.dir.join("settings.json"), settle_seconds: 1.0 });
    std::thread::sleep(Duration::from_secs(8));
    assert!(freeze(&server, "-CONT"));
    wait_for("the output that was left to be removed", 20.0, || outputs_of_syncly() == 0);
    assert_ne!(default_output(), "syncly");
    drop(engine);
}

/// As if the sound server had lost the virtual output.
fn unload_from_outside() {
    let modules = pactl(&["list", "short", "modules"]).unwrap();
    let module = modules.lines().find(|l| l.contains("sink_name=syncly ")).unwrap().split_whitespace().next();
    pactl(&["unload-module", module.unwrap()]).unwrap();
}

#[test]
#[ignore = "needs a sound server; see the top of this file"]
fn opening_it_again_after_it_was_killed() {
    let server = server("killed");
    std::fs::write(server.dir.join("settings.json"), r#"{"preferences":{"animations":false}}"#).unwrap();
    let mut copy = copy(&server.dir, 60_000);
    wait_for("the sound to be taken over", 20.0, taken_over);
    copy.kill().unwrap();
    copy.wait().unwrap();
    assert!(taken_over(), "nobody has given it back");
    let settings = Options { config_path: server.dir.join("settings.json"), settle_seconds: 1.0 };
    let engine = Engine::start(settings);
    assert!(!engine.view().preferences.animations, "known from the first moment on");
    drop(engine);
    let engine = open(&server.dir);
    assert_ne!(default_output(), "syncly");
    assert_eq!(outputs_of_syncly(), 0);
    // What it finds then is what it gives back later.
    let before = default_output();
    engine.send(Tell::Play(Some(Source::Computer)));
    wait_for("the sound to be taken over", 5.0, taken_over);
    engine.send(Tell::Play(None));
    wait_for("the sound to be given back", 5.0, || default_output() == before && outputs_of_syncly() == 0);
}

#[test]
#[ignore = "needs a sound server; see the top of this file"]
fn volume_and_interruptions() {
    let server = server("volume");
    // Only then does this say anything.
    let remembered = || {
        let volume = pactl(&["get-sink-volume", "other"]).unwrap_or_default();
        volume.contains(" 40%") && pactl(&["get-sink-mute", "other"]).unwrap_or_default().ends_with("yes")
    };
    add_sink("other", "Other", 48_000);
    pactl(&["set-sink-volume", "other", "40%"]).unwrap();
    pactl(&["set-sink-mute", "other", "1"]).unwrap();
    std::thread::sleep(Duration::from_millis(1500));
    let modules = pactl(&["list", "short", "modules"]).unwrap();
    let module = modules.lines().find(|l| l.contains("sink_name=other ")).unwrap().split_whitespace().next();
    pactl(&["unload-module", module.unwrap()]).unwrap();
    std::thread::sleep(Duration::from_millis(500));
    add_sink("other", "Other", 48_000);
    wait_for("the sound server to remember a volume", 3.0, remembered);

    let engine = open(&server.dir);
    let play = || {
        engine.send(Tell::Play(Some(Source::Computer)));
        wait_for("the sound to be taken over", 5.0, taken_over);
    };
    play();
    assert_eq!(volume(), ("100%".into(), false));
    // Somebody uses the computer's volume keys, and stops for today.
    pactl(&["set-sink-volume", "syncly", "40%"]).unwrap();
    pactl(&["set-sink-mute", "syncly", "1"]).unwrap();
    std::thread::sleep(Duration::from_millis(1500));
    engine.send(Tell::Play(None));
    wait_for("the sound to be given back", 5.0, given_back);
    std::thread::sleep(Duration::from_millis(500));
    play();
    std::thread::sleep(Duration::from_millis(700));
    assert_eq!(volume(), ("100%".into(), false), "the speakers would be silent although their faders are up");

    // The sound server loses it, at different moments between two of Syncly's looks. Nobody pressed Stop, so it goes
    // on by itself, and just as loud as it was.
    pactl(&["set-sink-volume", "syncly", "55%"]).unwrap();
    for pause in [1500, 1100, 1300, 1450, 1650, 1800, 1200, 1900] {
        std::thread::sleep(Duration::from_millis(pause));
        unload_from_outside();
        wait_for("the sound to be taken over again", 8.0, taken_over);
        std::thread::sleep(Duration::from_millis(600));
        let view = engine.view();
        assert_eq!(view.source, Some(Source::Computer), "{:?}", view.notice);
        assert_eq!(volume(), ("55%".into(), false));
        assert!(view.notice.is_none(), "{:?}", view.notice);
    }
}
