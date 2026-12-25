//! Linux: a virtual output becomes the default, and what is played into it is captured.

use std::process::Command;
use std::sync::Arc;

use anyhow::{Context, Result, bail};

use super::{Link, feed_from};
use crate::devices::{self, VIRTUAL_SINK};
use crate::renderer::Shared;

pub struct Capture {
    _stream: cpal::Stream,
    _sink: VirtualSink,
}

impl Capture {
    pub fn start(host: &cpal::Host, shared: Arc<Shared>, link: Link) -> Result<Self> {
        let sink = VirtualSink::create()?;
        let monitor = devices::by_id(host, &format!("{VIRTUAL_SINK}.monitor"))
            .context("The Syncly output was created but cannot be read")?;
        let stream = feed_from(&monitor, shared, link)?;
        Ok(Self { _stream: stream, _sink: sink })
    }
}

struct VirtualSink {
    module: String,
    previous_default: String,
}

impl VirtualSink {
    fn create() -> Result<Self> {
        let previous_default = pactl(&["get-default-sink"])?;
        let module = pactl(&[
            "load-module",
            "module-null-sink",
            &format!("sink_name={VIRTUAL_SINK}"),
            "rate=48000",
            "channels=2",
            "sink_properties=device.description=Syncly",
        ])?;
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
