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
use futures::FutureExt;
use futures::executor::block_on;
use pulseaudio::protocol::stream::{BufferAttr, StreamFlags};
use pulseaudio::protocol::{
    ChannelMap, ChannelVolume, PlaybackLatency, PlaybackStreamParams, Prop, Props, RecordStreamParams, SampleFormat,
    SampleSpec,
};
use pulseaudio::{AsPlaybackSource, Client};

use super::pactl::{self, Entry};
use super::{Device, Receive, Render, in_order};
use crate::capture::VIRTUAL_SINK;
use crate::clock::now;

/// Sound queued in the server. Bluetooth radios stall now and then, and this rides over it.
const BUFFER_SECONDS: f64 = 0.08;
/// Size of the blocks exchanged with the server.
const BLOCK_SECONDS: f64 = 0.02;
const TIMING_INTERVAL: Duration = Duration::from_millis(100);
const FRAME_BYTES: usize = 8;

/// Marks Syncly's own streams, so they are not mistaken for something to capture.
const OWN_STREAM: &str = "syncly.speaker";

pub struct System;

impl System {
    pub fn connect() -> Result<Self> {
        pactl::run(&["info"])?;
        Ok(Self)
    }

    pub fn speakers(&self) -> Result<Vec<Device>> {
        let sinks = pactl::list("sinks").context("Could not list the speakers")?;
        let sinks = sinks.iter().map(device).filter(|d| d.id != VIRTUAL_SINK);
        Ok(in_order(sinks.collect(), |d| d.bluetooth))
    }

    /// A Bluetooth speaker's own microphone is left out: opening it switches the speaker to
    /// telephone quality.
    pub fn microphones(&self) -> Result<Vec<Device>> {
        let sources = pactl::list("sources").context("Could not list the microphones")?;
        let microphones = sources.iter().filter(|s| s.get("Monitor of Sink") == "n/a").map(device);
        Ok(in_order(microphones.filter(|d| !d.bluetooth).collect(), |d| d.id.starts_with("alsa_input.pci")))
    }

    pub fn default_microphone(&self) -> Option<String> {
        pactl::run(&["get-default-source"]).ok()
    }
}

fn device(entry: &Entry) -> Device {
    let id = entry.get("Name").to_owned();
    let name = Some(entry.get("Description")).filter(|d| !d.is_empty()).unwrap_or(&id).to_owned();
    Device { bluetooth: id.starts_with("bluez_"), id, name }
}

fn rate_and_channels(what: &str, id: &str) -> Result<(u32, u8)> {
    let devices = pactl::list(what)?;
    let device = devices.iter().find(|d| d.get("Name") == id).context("It has gone away")?;
    device.rate_and_channels().context("Its format could not be read")
}

/// Streams of other programs that do not play on the output with this index. Syncly has to fetch
/// them, because programs can be tied to an output and then ignore the default.
pub fn streams_elsewhere(sink: &str) -> Result<Vec<String>> {
    let streams = pactl::list("sink-inputs")?;
    let others = streams.iter().filter(|s| s.get("Sink") != sink && s.get(OWN_STREAM).is_empty());
    Ok(others.map(|s| s.index.clone()).collect())
}

/// A connection to the sound server.
struct Connection(Client);

impl Connection {
    fn open() -> Result<Self> {
        let client = Client::from_env(c"Syncly").context("No PulseAudio or PipeWire sound server is running")?;
        Ok(Self(client))
    }
}

impl Drop for Connection {
    fn drop(&mut self) {
        // The library's thread sleeps until something happens and only then sees that it is no longer
        // needed. Without this nudge connections pile up until the server refuses new ones.
        let _ = self.0.server_info().now_or_never();
    }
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
    let (rate, _) = rate_and_channels("sinks", id).context("The speaker could not be opened")?;
    let connection = Connection::open()?;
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
        sink_name: Some(CString::new(id)?),
        buffer_attr: BufferAttr {
            max_length: u32::MAX,
            target_length: bytes(BUFFER_SECONDS, rate, 2),
            // Keep going through a hiccup, dropping what came too late, rather than play late.
            pre_buffering: 0,
            minimum_request_length: bytes(BLOCK_SECONDS, rate, 2),
            ..BufferAttr::default()
        },
        // The server remembers the volume of programs and would give one speaker's to the next.
        cvolume: Some(ChannelVolume::norm(2)),
        props: own_stream(id),
        flags: StreamFlags { start_muted: Some(false), ..flags() },
        ..PlaybackStreamParams::default()
    };
    let stream = block_on(connection.0.create_playback_stream(params, fill.as_playback_source()))
        .context("The speaker could not be opened")?;
    block_on(stream.uncork())?;
    let name = id.to_owned();
    Ok(Stream::watch(failed, move || {
        // The connection lives as long as its stream.
        let _ = &connection;
        let timing = block_on(stream.timing_info())?;
        if timing.playing {
            let new = (timing.write_offset, heard_at(&timing, byte_rate));
            let old = anchor.lock().unwrap().replace(new);
            let moved = old.map_or(0.0, |old| new.1 - old.1 - (new.0 - old.0) as f64 / byte_rate);
            if moved.abs() > 0.005 {
                log::info!("{name}: sound is now heard {:.1} ms later than expected", moved * 1000.0);
            }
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
    let (rate, channels) = rate_and_channels("sources", id).context("The microphone could not be opened")?;
    let channels = channels.clamp(1, 2);
    let connection = Connection::open()?;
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
        source_name: Some(CString::new(id)?),
        buffer_attr: BufferAttr {
            max_length: u32::MAX,
            fragment_size: bytes(BLOCK_SECONDS, rate, channels),
            ..BufferAttr::default()
        },
        flags: flags(),
        ..RecordStreamParams::default()
    };
    let stream = block_on(connection.0.create_record_stream(params, Sink(take)))
        .context("The microphone could not be opened")?;
    block_on(stream.uncork())?;
    Ok(Stream::watch(failed, move || {
        let _ = &connection;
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

/// Labels a stream for `streams_elsewhere` and for the system's own mixer.
fn own_stream(id: &str) -> Props {
    let mut props = Props::new();
    let text = |s: String| CString::new(s).unwrap_or_default();
    props.set(Prop::MediaName, text(format!("Syncly on {id}")));
    let mut set = |key: &str, value: &str| {
        props.set_bytes(text(key.to_owned()), text(value.to_owned()).as_bytes_with_nul());
    };
    set(OWN_STREAM, id);
    set("module-stream-restore.id", &format!("syncly-{id}"));
    set("state.restore-props", "false");
    props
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
