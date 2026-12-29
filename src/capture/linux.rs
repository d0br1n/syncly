//! Linux: a virtual output becomes the default, and what is played into it is captured.

use std::collections::BTreeSet;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex, MutexGuard, Once};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};

use super::{Link, State, feed_from};
use crate::audio::pactl;
use crate::audio::{self, Device, Volume};
use crate::clock::now;
use crate::renderer::Shared;

/// The name of the virtual output.
pub const VIRTUAL_SINK: &str = "syncly";

const LABEL: &str = "sink_properties=device.description=Syncly";
/// A default output that changes this soon after a device appeared was changed by the system.
const NEW_DEVICE_SECONDS: f64 = 5.0;
/// How long the sound system may take until the virtual output is as it should be.
const SETTLE: Duration = Duration::from_secs(3);
/// For this long after a change, the sound server may still say the old default output,
const STALE: Duration = Duration::from_secs(2);
/// and for this long it may go to another one by itself.
const BY_ITSELF: Duration = Duration::from_secs(10);
/// How often giving the sound back is tried at the end, if the sound server hangs.
const PATIENT_AT_EXIT: usize = 6;
const NOT_WANTED: &str = "It is not wanted any more";

pub struct Capture {
    _stream: audio::Stream,
    sink: VirtualSink,
    known: BTreeSet<String>,
    device_appeared: f64,
    /// The computer's sound has gone to the virtual output at least once.
    in_charge: bool,
}

impl Capture {
    pub fn start(shared: Arc<Shared>, link: Link) -> Result<Self> {
        let sink = VirtualSink::create(&link)?;
        if link.stopped.load(Ordering::Relaxed) {
            bail!(NOT_WANTED);
        }
        let stream = feed_from(&format!("{VIRTUAL_SINK}.monitor"), shared, link)?;
        let known = audio::System::connect()?.speakers()?.into_iter().map(|d| d.id).collect();
        let capture = Self { _stream: stream, sink, known, device_appeared: f64::NEG_INFINITY, in_charge: false };
        capture.fetch_streams();
        Ok(capture)
    }

    /// To be called regularly. A newly connected speaker often becomes the default output by itself
    /// and has to give that back. A person choosing another output wants Syncly to stop.
    pub fn check(&mut self, outputs: &[Device], chosen: &dyn Fn(&str) -> bool) -> State {
        // If the program is ending meanwhile, nothing may be taken again.
        let output = output();
        if output.ending {
            return State::Fine;
        }
        if outputs.iter().any(|d| !self.known.contains(&d.id)) {
            self.device_appeared = now();
        }
        self.known = outputs.iter().map(|d| d.id.clone()).collect();
        let Ok(current) = default_output() else { return State::Fine };
        if current == VIRTUAL_SINK {
            self.in_charge = true;
        } else {
            match modules() {
                // It is just being started afresh. The next look will tell.
                Err(_) => return State::Fine,
                // Nobody chose anything: the virtual output has been lost.
                Ok(modules) if modules.is_empty() => return State::Stale,
                Ok(_) => {}
            }
            // If it never was the default, the sound server has not got round to that yet.
            if self.in_charge && !chosen(&current) && now() - self.device_appeared > NEW_DEVICE_SECONDS {
                return State::Unwanted;
            }
            log::info!("taking the default output back from {current}");
            let _ = set_default_output(VIRTUAL_SINK);
        }
        self.fetch_streams();
        State::Fine
    }

    /// Programs can be tied to an output, for example by choosing one in the desktop's sound menu.
    fn fetch_streams(&self) {
        for stream in audio::streams_elsewhere(&self.sink.index).unwrap_or_default() {
            if let Err(e) = pactl::run(&["move-sink-input", &stream, VIRTUAL_SINK]) {
                log::debug!("a program's sound cannot be moved: {e:#}");
            }
        }
    }
}

/// The virtual output, for as long as this is kept.
struct VirtualSink {
    number: u64,
    index: String,
}

/// Who has taken the computer's sound over, if anybody, and what to give back.
///
/// Whoever takes it over or gives it back keeps this locked until that is done. Each takes several questions to the
/// sound server, which may be slow, and doing only half of one would leave the computer silent.
struct Output {
    /// Kept until it has been given back. If the sound server does not answer, that is tried again.
    taken: Option<Taken>,
    /// Whoever took it has gone, but it has not been given back yet.
    overdue: bool,
    last: Option<GivenBack>,
    /// How often it has been taken over.
    count: u64,
    /// The program is ending, so nobody may take it over any more.
    ending: bool,
}

struct Taken {
    by: u64,
    /// Not known if it was left by an earlier run.
    previous_default: Option<String>,
}

/// Which output got the computer's sound back, and how that went.
struct GivenBack {
    to: String,
    when: Instant,
    /// The sound server had lost the virtual output, and gone to another one by itself.
    was_lost: bool,
    /// It has taken this one instead, as asked.
    accepted: bool,
}

static OUTPUT: Mutex<Output> = Mutex::new(Output { taken: None, overdue: false, last: None, count: 0, ending: false });

fn output() -> MutexGuard<'static, Output> {
    OUTPUT.lock().unwrap_or_else(|e| e.into_inner())
}

impl Output {
    /// If the sound server does not answer, everything stays as it is.
    fn give_back(&mut self) -> Result<()> {
        let Some(taken) = &self.taken else { return Ok(()) };
        let previous_default = taken.previous_default.clone();
        let there = !modules()?.is_empty();
        if there && default_output()? != VIRTUAL_SINK {
            // Someone has chosen that in the meantime.
            remove()?;
            self.last = None;
        } else if let Some(to) = previous_default {
            // Before it is removed, so that whatever plays goes straight there and not to one that the sound server
            // picks. And once more afterwards, in case anything has made it the default again.
            let _ = set_default_output(&to);
            remove()?;
            let accepted = set_default_output(&to).inspect_err(|e| log::warn!("could not go back to {to}: {e:#}"));
            let (accepted, when) = (accepted.is_ok(), Instant::now());
            self.last = Some(GivenBack { to, when, was_lost: !there, accepted });
        } else {
            remove()?;
        }
        (self.taken, self.overdue) = (None, false);
        Ok(())
    }

    /// The same for somebody who cannot wait until it works.
    fn give_back_or_later(&mut self) {
        if let Err(e) = self.give_back() {
            log::warn!("the computer's sound could not be given back yet: {e:#}");
            self.overdue = true;
        }
    }
}

/// Which output to give the computer's sound back to later, when it is taken over now. `current` is the default at this
/// moment, and `goes_on` and `speakers` are as in `Link`.
///
/// Mostly that is the current one. But right after a change the sound server may still say the old one, and if it has
/// lost the virtual output, or a speaker has just connected, it has chosen the current one by itself.
fn to_give_back(last: Option<&GivenBack>, current: &str, goes_on: bool, speakers: &[String], now: Instant) -> String {
    let instead = last.filter(|last| {
        let ago = now.duration_since(last.when);
        let by_itself = speakers.iter().any(|s| s == current);
        let fell_back = last.was_lost && (!last.accepted || ago < BY_ITSELF);
        ago < STALE || current == VIRTUAL_SINK || goes_on && (by_itself || fell_back)
    });
    instead.map_or(current, |last| &last.to).to_owned()
}

/// Losing the desktop session ends the program without dropping anything, and closing the window does not wait for a
/// capture that takes long to end. Then this still runs, and waits for whoever is at it.
extern "C" fn at_exit() {
    let mut output = output();
    output.ending = true;
    // There is no later any more, but the window has gone, so nobody waits for this.
    for _ in 0..PATIENT_AT_EXIT {
        output.give_back_or_later();
        if !output.overdue {
            break;
        }
    }
}

fn give_back_at_exit() {
    static HOOK: Once = Once::new();
    // Safety: the hook does not unwind and uses nothing that is gone by the time it runs.
    HOOK.call_once(|| unsafe {
        libc::atexit(at_exit);
    });
}

fn default_output() -> Result<String> {
    pactl::run(&["get-default-sink"])
}

fn set_default_output(name: &str) -> Result<()> {
    pactl::run(&["set-default-sink", name]).map(drop)
}

/// The modules that make outputs of this name. Not remembered by number, because a sound server that has been started
/// afresh gives the same numbers to others.
fn modules() -> Result<Vec<String>> {
    let modules = pactl::run(&["list", "short", "modules"])?;
    let ours = modules.lines().filter(|l| l.contains(&format!("sink_name={VIRTUAL_SINK} ")));
    Ok(ours.filter_map(|l| l.split_whitespace().next()).map(str::to_owned).collect())
}

/// Removes the virtual output, however many of it there are. Returns whether there was one.
fn remove() -> Result<bool> {
    let mut any = false;
    let mut trouble = None;
    // It is worth asking more than once, because the computer stays silent if it is left there.
    for pause_ms in [0, 200, 500] {
        std::thread::sleep(Duration::from_millis(pause_ms));
        let modules = modules()?;
        any |= !modules.is_empty();
        trouble = modules.iter().map(|module| pactl::run(&["unload-module", module])).find_map(Result::err);
        match &trouble {
            None => return Ok(any),
            Some(e) if audio::unanswered(e) => break,
            Some(_) => {}
        }
    }
    Err(trouble.expect("it has just failed").context("Could not remove the Syncly output"))
}

/// Makes the virtual output and the computer's sound go there. Returns its index.
fn make(link: &Link) -> Result<String> {
    let name = format!("sink_name={VIRTUAL_SINK}");
    let base = ["load-module", "module-null-sink", &name, "rate=48000", "channels=2", LABEL];
    // Without `norewinds` PulseAudio may hand sound over in two-second lumps. Versions before 15 do not
    // know the option.
    pactl::run(&[&base[..], &["norewinds=1"]].concat()).or_else(|_| pactl::run(&base))?;
    // The sound system remembers what the volume keys did to it last, even days ago. The speakers have volumes of
    // their own, so this one begins at full, unless it goes on for one that was lost.
    let full = Volume { level: 1.0, muted: false, balance: vec![1.0; 2] };
    let volume = link.volume.as_ref().unwrap_or(&full);
    set_volume(volume)?;
    set_default_output(VIRTUAL_SINK)?;

    // PipeWire's session manager restores the volume and changes the default in its own time, so it may come later
    // than this. Two good looks in a row will do.
    let (mut good, began) = (0, Instant::now());
    loop {
        let sinks = pactl::list("sinks")?;
        let sink = sinks.iter().find(|s| s.get("Name") == VIRTUAL_SINK).context("The Syncly output has gone away")?;
        let loud = sink.volume().is_some_and(|v| alike(&v, volume));
        let default = default_output()? == VIRTUAL_SINK;
        good = if loud && default { good + 1 } else { 0 };
        let patience_ends = began.elapsed() > SETTLE;
        if good == 2 || patience_ends || link.stopped.load(Ordering::Relaxed) {
            if patience_ends {
                log::warn!("the Syncly output does not settle: volume {loud}, default {default}");
            }
            return Ok(sink.index.clone());
        }
        if !loud {
            set_volume(volume)?;
        }
        if !default {
            set_default_output(VIRTUAL_SINK)?;
        }
        std::thread::sleep(Duration::from_millis(150));
    }
}

fn alike(a: &Volume, b: &Volume) -> bool {
    let near = |a: f32, b: f32| (a - b).abs() < 0.005;
    a.muted == b.muted && near(a.level, b.level) && a.balance.iter().zip(&b.balance).all(|(a, b)| near(*a, *b))
}

impl VirtualSink {
    fn create(link: &Link) -> Result<Self> {
        give_back_at_exit();
        let mut output = output();
        // While this waited for an earlier one to end, somebody may have pressed Stop.
        if link.stopped.load(Ordering::Relaxed) {
            bail!(NOT_WANTED);
        }
        if output.ending {
            bail!("Syncly is closing");
        }
        // An earlier capture may still be about to end, or somebody else may have left it like this.
        output.give_back()?;
        let mut current = default_output()?;
        if current == VIRTUAL_SINK && remove()? {
            current = default_output()?;
        }
        let previous = to_give_back(output.last.as_ref(), &current, link.goes_on, &link.speakers, Instant::now());
        // Giving it back to itself would leave the computer silent.
        let previous_default = Some(previous).filter(|previous| previous != VIRTUAL_SINK);
        output.count += 1;
        // From here on, dropping this undoes everything, and so does the end of the program.
        let mut sink = Self { number: output.count, index: String::new() };
        output.taken = Some(Taken { by: sink.number, previous_default });
        let index = make(link);
        // It locks this again when it is dropped.
        drop(output);
        sink.index = index?;
        Ok(sink)
    }
}

fn set_volume(volume: &Volume) -> Result<()> {
    let mut args = vec!["set-sink-volume".to_owned(), VIRTUAL_SINK.to_owned()];
    args.extend(pactl::channels(volume));
    pactl::run(&args.iter().map(String::as_str).collect::<Vec<_>>())?;
    pactl::run(&["set-sink-mute", VIRTUAL_SINK, if volume.muted { "1" } else { "0" }])?;
    Ok(())
}

impl Drop for VirtualSink {
    fn drop(&mut self) {
        let mut output = output();
        // A later one has given back what this one took.
        if output.taken.as_ref().is_some_and(|taken| taken.by == self.number) {
            output.give_back_or_later();
        }
    }
}

pub fn repair() {
    give_back_at_exit();
    let mut output = output();
    match remove() {
        Ok(true) => log::info!("removed the output left by an earlier run"),
        Ok(false) => {}
        Err(e) => {
            log::warn!("could not look for an output left by an earlier run: {e:#}");
            output.taken = Some(Taken { by: 0, previous_default: None });
            output.overdue = true;
        }
    }
}

/// To be called regularly while nothing is captured and the sound server answers. Whoever is still busy with the
/// output is not waited for.
pub fn finish() {
    if let Ok(mut output) = OUTPUT.try_lock()
        && output.overdue
    {
        output.give_back_or_later();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_output_a_person_uses_is_what_is_given_back() {
        let start = Instant::now();
        let after = |seconds| start + Duration::from_secs(seconds);
        let speakers = ["jbl".to_owned(), "bose".to_owned()];
        let given = |was_lost, accepted| Some(GivenBack { to: "laptop".into(), when: start, was_lost, accepted });
        let decide = |last: Option<GivenBack>, current: &str, goes_on, seconds| {
            to_give_back(last.as_ref(), current, goes_on, &speakers, after(seconds))
        };
        // Start is pressed for the first time, and again a while later. A speaker may well be what a person uses.
        assert_eq!(decide(None, "laptop", false, 0), "laptop");
        assert_eq!(decide(None, "jbl", false, 0), "jbl");
        assert_eq!(decide(given(false, true), "hdmi", false, 60), "hdmi");
        assert_eq!(decide(given(true, true), "jbl", false, 60), "jbl");
        // Stop and Start again: the sound server has not got round to the change yet.
        assert_eq!(decide(given(false, true), "jbl", false, 1), "laptop");
        // It has lost the output and gone to a speaker by itself, or did not take the right one.
        assert_eq!(decide(given(true, true), "jbl", true, 3), "laptop");
        assert_eq!(decide(given(true, false), "hdmi", true, 60), "laptop");
        // While Syncly waited for a speaker, somebody chose another output. The speaker then took it for itself.
        assert_eq!(decide(given(true, true), "hdmi", true, 60), "hdmi");
        assert_eq!(decide(given(true, true), "jbl", true, 60), "laptop");
        // The same without anything being lost: all speakers were away for a while.
        assert_eq!(decide(given(false, true), "hdmi", true, 60), "hdmi");
        assert_eq!(decide(given(false, true), "jbl", true, 60), "laptop");
        // Never to itself.
        assert_eq!(decide(given(false, true), VIRTUAL_SINK, false, 60), "laptop");
    }
}
