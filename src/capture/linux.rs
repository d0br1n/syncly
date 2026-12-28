//! Linux: a virtual output becomes the default, and what is played into it is captured.

use std::collections::BTreeSet;
use std::sync::{Arc, Mutex, Once};

use anyhow::Result;

use super::{Link, State, feed_from};
use crate::audio::pactl;
use crate::audio::{self, Device};
use crate::clock::now;
use crate::renderer::Shared;

/// The name of the virtual output.
pub const VIRTUAL_SINK: &str = "syncly";

const LABEL: &str = "sink_properties=device.description=Syncly";
/// A default output that changes this soon after a device appeared was changed by the system.
const NEW_DEVICE_SECONDS: f64 = 5.0;

pub struct Capture {
    _stream: audio::Stream,
    sink: VirtualSink,
    known: BTreeSet<String>,
    device_appeared: f64,
}

impl Capture {
    pub fn start(shared: Arc<Shared>, link: Link) -> Result<Self> {
        let sink = VirtualSink::create()?;
        let stream = feed_from(&format!("{VIRTUAL_SINK}.monitor"), shared, link)?;
        let known = audio::System::connect()?.speakers()?.into_iter().map(|d| d.id).collect();
        let capture = Self { _stream: stream, sink, known, device_appeared: f64::NEG_INFINITY };
        capture.fetch_streams();
        Ok(capture)
    }

    /// To be called regularly. A newly connected speaker often becomes the default output by itself
    /// and has to give that back. A person choosing another output wants Syncly to stop.
    pub fn check(&mut self, outputs: &[Device], chosen: &dyn Fn(&str) -> bool) -> State {
        if outputs.iter().any(|d| !self.known.contains(&d.id)) {
            self.device_appeared = now();
        }
        self.known = outputs.iter().map(|d| d.id.clone()).collect();
        let Ok(current) = pactl::run(&["get-default-sink"]) else { return State::Fine };
        if current != VIRTUAL_SINK {
            if !chosen(&current) && now() - self.device_appeared > NEW_DEVICE_SECONDS {
                return State::Unwanted;
            }
            log::info!("taking the default output back from {current}");
            let _ = pactl::run(&["set-default-sink", VIRTUAL_SINK]);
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

struct VirtualSink {
    index: String,
}

/// What to undo. Kept here because losing the desktop session ends the program without dropping
/// anything, and only the exit hook still runs.
static ACTIVE: Mutex<Option<Active>> = Mutex::new(None);

struct Active {
    module: String,
    previous_default: String,
}

extern "C" fn restore() {
    let Some(active) = ACTIVE.lock().unwrap_or_else(|e| e.into_inner()).take() else { return };
    // Leave an output alone that someone has chosen in the meantime.
    let in_charge = pactl::run(&["get-default-sink"]).is_ok_and(|current| current == VIRTUAL_SINK);
    // Removed first, so that nothing can make it the default again.
    if let Err(e) = pactl::run(&["unload-module", &active.module]) {
        log::warn!("could not remove the Syncly output: {e:#}");
    }
    if in_charge {
        let _ = pactl::run(&["set-default-sink", &active.previous_default]);
    }
}

impl VirtualSink {
    fn create() -> Result<Self> {
        static HOOK: Once = Once::new();
        // Safety: the hook does not unwind and uses nothing that is gone by the time it runs.
        HOOK.call_once(|| unsafe {
            libc::atexit(restore);
        });
        let previous_default = pactl::run(&["get-default-sink"])?;
        let name = format!("sink_name={VIRTUAL_SINK}");
        let base = ["load-module", "module-null-sink", &name, "rate=48000", "channels=2", LABEL];
        // Without `norewinds` PulseAudio may hand sound over in two-second lumps. Versions before
        // 15 do not know the option.
        let module = pactl::run(&[&base[..], &["norewinds=1"]].concat()).or_else(|_| pactl::run(&base))?;
        *ACTIVE.lock().unwrap_or_else(|e| e.into_inner()) = Some(Active { module, previous_default });
        // From here on, dropping this undoes everything.
        let mut sink = Self { index: String::new() };
        pactl::run(&["set-default-sink", VIRTUAL_SINK])?;
        let sinks = pactl::list("sinks")?;
        sink.index = sinks.iter().find(|s| s.get("Name") == VIRTUAL_SINK).map(|s| s.index.clone()).unwrap_or_default();
        Ok(sink)
    }
}

impl Drop for VirtualSink {
    fn drop(&mut self) {
        restore();
    }
}

pub fn repair() {
    let Ok(modules) = pactl::run(&["list", "short", "modules"]) else { return };
    for line in modules.lines().filter(|l| l.contains(&format!("sink_name={VIRTUAL_SINK} "))) {
        if let Some(module) = line.split_whitespace().next() {
            log::info!("removing the output left by an earlier run");
            let _ = pactl::run(&["unload-module", module]);
        }
    }
}
