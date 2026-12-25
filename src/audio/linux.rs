//! PulseAudio, or PipeWire through the PulseAudio interface it provides.
//!
//! Every stream has its own connection. The server treats streams on one connection as a group
//! that must share an output, so two speakers could not play over the same one.

use std::ffi::CString;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, SystemTime};

use anyhow::{Context, Result};
use futures::executor::block_on;
use pulseaudio::protocol::stream::{BufferAttr, StreamFlags};
use pulseaudio::protocol::{
    ChannelMap, PlaybackLatency, PlaybackStreamParams, RecordStreamParams, SampleFormat, SampleSpec, SinkInfo,
    SourceInfo,
};
use pulseaudio::{AsPlaybackSource, Client};

use super::{Device, Receive, Render, in_order};
use crate::capture::VIRTUAL_SINK;
use crate::clock::now;

/// Sound queued in the server. Bluetooth radios stall now and then, and this rides over it.
const BUFFER_SECONDS: f64 = 0.08;
/// Size of the blocks exchanged with the server.
const BLOCK_SECONDS: f64 = 0.02;
const TIMING_INTERVAL: Duration = Duration::from_millis(100);
const FRAME_BYTES: usize = 8;

pub struct System(Client);

impl System {
    pub fn connect() -> Result<Self> {
        let client = Client::from_env(c"Syncly").context("No PulseAudio or PipeWire sound server is running")?;
        Ok(Self(client))
    }

    pub fn speakers(&self) -> Result<Vec<Device>> {
        let sinks = block_on(self.0.list_sinks()).context("Could not list the speakers")?;
        let sinks = sinks.into_iter().map(|s| device(&s.name, s.description.as_ref()));
        Ok(in_order(sinks.filter(|d| d.id != VIRTUAL_SINK).collect(), |d| d.bluetooth))
    }

    /// A Bluetooth speaker's own microphone is left out: opening it switches the speaker to
    /// telephone quality.
    pub fn microphones(&self) -> Result<Vec<Device>> {
        let sources = block_on(self.0.list_sources()).context("Could not list the microphones")?;
        let microphones = sources.into_iter().filter(|s| s.monitor_of_sink_index.is_none());
        let microphones = microphones.map(|s| device(&s.name, s.description.as_ref())).filter(|d| !d.bluetooth);
        Ok(in_order(microphones.collect(), |d| d.id.starts_with("alsa_input.pci")))
    }

    pub fn default_microphone(&self) -> Option<String> {
        let name = block_on(self.0.server_info()).ok()?.default_source_name?;
        Some(name.to_string_lossy().into_owned())
    }

    fn speaker(&self, id: &str) -> Result<SinkInfo> {
        block_on(self.0.sink_info_by_name(CString::new(id)?)).context("The speaker has gone away")
    }

    fn microphone(&self, id: &str) -> Result<SourceInfo> {
        block_on(self.0.source_info_by_name(CString::new(id)?)).context("The microphone has gone away")
    }
}

fn device(name: &CString, description: Option<&CString>) -> Device {
    let id = name.to_string_lossy().into_owned();
    let name = description.unwrap_or(name).to_string_lossy().into_owned();
    Device { bluetooth: id.starts_with("bluez_"), id, name }
}

/// Runs until dropped.
pub struct Stream {
    stop: Arc<AtomicBool>,
    watcher: Option<JoinHandle<()>>,
}

impl Stream {
    /// Call `check` regularly for as long as the stream lives. When it fails, so has the stream.
    fn watch(failed: Arc<AtomicBool>, mut check: impl FnMut() -> Result<()> + Send + 'static) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let stopping = stop.clone();
        let watcher = std::thread::spawn(move || {
            while !stopping.load(Ordering::Relaxed) {
                if let Err(e) = check() {
                    log::warn!("a stream ended: {e:#}");
                    failed.store(true, Ordering::Relaxed);
                    break;
                }
                std::thread::park_timeout(TIMING_INTERVAL);
            }
        });
        Self { stop, watcher: Some(watcher) }
    }
}

impl Drop for Stream {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(watcher) = self.watcher.take() {
            watcher.thread().unpark();
            let _ = watcher.join();
        }
    }
}

/// Play on a speaker. `start` gets the sample rate and returns what fills the blocks.
pub fn play(id: &str, start: impl FnOnce(f64) -> Render, failed: Arc<AtomicBool>) -> Result<Stream> {
    let system = System::connect()?;
    let speaker = system.speaker(id)?;
    let rate = speaker.sample_spec.sample_rate;
    let mut render = start(rate as f64);

    // When byte `.0` of the stream is heard, according to the server.
    let anchor: Arc<Mutex<Option<(i64, f64)>>> = Arc::default();
    let latest = anchor.clone();
    let byte_rate = rate as f64 * FRAME_BYTES as f64;
    let mut written = 0i64;
    let mut known = None;
    let mut block = Vec::new();
    let fill = move |bytes: &mut [u8]| {
        if let Ok(anchor) = latest.try_lock() {
            known = *anchor;
        }
        let heard_at = match known {
            Some((byte, time)) => time + (written - byte) as f64 / byte_rate,
            None => now() + BUFFER_SECONDS,
        };
        block.clear();
        block.resize(bytes.len() / FRAME_BYTES * 2, 0.0);
        render(&mut block, heard_at);
        for (out, sample) in bytes.as_chunks_mut::<4>().0.iter_mut().zip(&block) {
            out.copy_from_slice(&sample.to_le_bytes());
        }
        written += bytes.len() as i64;
        bytes.len()
    };

    let params = PlaybackStreamParams {
        sample_spec: spec(rate, 2),
        channel_map: ChannelMap::stereo(),
        sink_index: Some(speaker.index),
        buffer_attr: BufferAttr {
            max_length: u32::MAX,
            target_length: bytes(BUFFER_SECONDS, rate, 2),
            // Keep going through a hiccup, dropping what came too late, rather than play late.
            pre_buffering: 0,
            minimum_request_length: bytes(BLOCK_SECONDS, rate, 2),
            ..BufferAttr::default()
        },
        flags: flags(),
        ..PlaybackStreamParams::default()
    };
    let stream = block_on(system.0.create_playback_stream(params, fill.as_playback_source()))
        .context("The speaker could not be opened")?;
    block_on(stream.uncork())?;
    Ok(Stream::watch(failed, move || {
        // The connection lives as long as its stream.
        let _ = &system;
        let timing = block_on(stream.timing_info())?;
        if timing.playing {
            *anchor.lock().unwrap() = Some((timing.write_offset, heard_at(&timing, byte_rate)));
        }
        Ok(())
    }))
}

/// When the byte at the end of what the server has received so far will be heard.
fn heard_at(timing: &PlaybackLatency, byte_rate: f64) -> f64 {
    let queued = (timing.write_offset - timing.read_offset) as f64 / byte_rate;
    // The reply took a moment to get here; the server says when it was true.
    let age = SystemTime::now().duration_since(timing.remote_time).map_or(0.0, |d| d.as_secs_f64());
    let age = if age < 1.0 { age } else { 0.0 };
    now() - age + queued + timing.sink_usec as f64 / 1e6
}

/// Record from a microphone, or from the `.monitor` of an output. `start` gets the sample rate and
/// returns what receives the blocks.
pub fn record(id: &str, start: impl FnOnce(f64) -> Receive, failed: Arc<AtomicBool>) -> Result<Stream> {
    let system = System::connect()?;
    let microphone = system.microphone(id)?;
    let rate = microphone.sample_spec.sample_rate;
    let channels = microphone.sample_spec.channels.clamp(1, 2);
    let mut receive = start(rate as f64);
    let mut rest: Vec<u8> = Vec::new();
    let mut block = Vec::new();
    let take = move |bytes: &[u8]| {
        rest.extend_from_slice(bytes);
        let whole = rest.len() - rest.len() % (4 * channels as usize);
        block.clear();
        block.extend(rest[..whole].as_chunks::<4>().0.iter().map(|b| f32::from_le_bytes([b[0], b[1], b[2], b[3]])));
        rest.drain(..whole);
        receive(&block, channels as usize);
    };

    let params = RecordStreamParams {
        sample_spec: spec(rate, channels),
        channel_map: if channels == 1 { ChannelMap::mono() } else { ChannelMap::stereo() },
        source_index: Some(microphone.index),
        buffer_attr: BufferAttr {
            max_length: u32::MAX,
            fragment_size: bytes(BLOCK_SECONDS, rate, channels),
            ..BufferAttr::default()
        },
        flags: flags(),
        ..RecordStreamParams::default()
    };
    let stream =
        block_on(system.0.create_record_stream(params, Sink(take))).context("The microphone could not be opened")?;
    block_on(stream.uncork())?;
    Ok(Stream::watch(failed, move || {
        let _ = &system;
        block_on(stream.timing_info())?;
        Ok(())
    }))
}

struct Sink<F>(F);

impl<F: FnMut(&[u8]) + Send + 'static> pulseaudio::RecordSink for Sink<F> {
    fn write(&mut self, data: &[u8]) {
        (self.0)(data);
    }
}

fn spec(sample_rate: u32, channels: u8) -> SampleSpec {
    SampleSpec { format: SampleFormat::Float32Le, channels, sample_rate }
}

fn bytes(seconds: f64, rate: u32, channels: u8) -> u32 {
    (seconds * rate as f64) as u32 * channels as u32 * 4
}

fn flags() -> StreamFlags {
    StreamFlags {
        start_corked: true,
        adjust_latency: true,
        // If the device goes away, end. Do not carry on somewhere else.
        no_move: true,
        ..StreamFlags::default()
    }
}
