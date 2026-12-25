//! Linux: a virtual output becomes the default, and what is played into it is captured.

use std::process::Command;
use std::sync::Arc;

use anyhow::{Context, Result, bail};

use super::{Link, feed_from};
use crate::audio;
use crate::renderer::Shared;

/// The name of the virtual output.
pub const VIRTUAL_SINK: &str = "syncly";

const LABEL: &str = "sink_properties=device.description=Syncly";

pub struct Capture {
    _stream: audio::Stream,
    _sink: VirtualSink,
}

impl Capture {
    pub fn start(shared: Arc<Shared>, link: Link) -> Result<Self> {
        let sink = VirtualSink::create()?;
        let stream = feed_from(&format!("{VIRTUAL_SINK}.monitor"), shared, link)?;
        Ok(Self { _stream: stream, _sink: sink })
    }

    /// Whether to start afresh. Never needed here, but a newly connected Bluetooth speaker may have
    /// become the default output, and then has to give that back.
    pub fn is_stale(&self) -> bool {
        if pactl(&["get-default-sink"]).is_ok_and(|current| current != VIRTUAL_SINK) {
            log::info!("taking the default output back");
            let _ = pactl(&["set-default-sink", VIRTUAL_SINK]);
        }
        false
    }
}

struct VirtualSink {
    module: String,
    previous_default: String,
}

impl VirtualSink {
    fn create() -> Result<Self> {
        let previous_default = pactl(&["get-default-sink"])?;
        let name = format!("sink_name={VIRTUAL_SINK}");
        let base = ["load-module", "module-null-sink", &name, "rate=48000", "channels=2", LABEL];
        // Without `norewinds` PulseAudio may hand sound over in two-second lumps. Versions before
        // 15 do not know the option.
        let module = pactl(&[&base[..], &["norewinds=1"]].concat()).or_else(|_| pactl(&base))?;
        let sink = Self { module, previous_default };
        pactl(&["set-default-sink", VIRTUAL_SINK])?;
        Ok(sink)
    }
}

impl Drop for VirtualSink {
    fn drop(&mut self) {
        let restored = pactl(&["set-default-sink", &self.previous_default]);
        let removed = pactl(&["unload-module", &self.module]);
        for problem in [restored, removed].into_iter().filter_map(Result::err) {
            log::warn!("could not fully restore the sound output: {problem:#}");
        }
    }
}

pub fn repair() {
    let Ok(modules) = pactl(&["list", "short", "modules"]) else { return };
    for line in modules.lines().filter(|l| l.contains(&format!("sink_name={VIRTUAL_SINK} "))) {
        if let Some(module) = line.split_whitespace().next() {
            log::info!("removing the output left by an earlier run");
            let _ = pactl(&["unload-module", module]);
        }
    }
}

fn pactl(args: &[&str]) -> Result<String> {
    let output = Command::new("pactl")
        .args(args)
        .output()
        .context("The pactl command is missing. Install the pulseaudio-utils package")?;
    if !output.status.success() {
        bail!("pactl {}: {}", args.join(" "), String::from_utf8_lossy(&output.stderr).trim());
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_owned())
}
