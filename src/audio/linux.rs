//! PulseAudio, or PipeWire through the PulseAudio interface it provides.
//!
//! Every stream has its own connection. The server treats streams on one connection as a group
//! that must share an output, so two speakers could not play over the same one.

use std::cell::RefCell;
use std::ffi::CString;
use std::io::ErrorKind;
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::pin::pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Context as TaskContext, Poll, Wake, Waker};
use std::thread::{JoinHandle, Thread};
use std::time::{Duration, Instant, SystemTime};

use anyhow::{Context, Result, bail};
use futures::FutureExt;
use pulseaudio::protocol::stream::{BufferAttr, StreamFlags};
use pulseaudio::protocol::{
    ChannelMap, ChannelVolume, PlaybackLatency, PlaybackStreamParams, Prop, Props, RecordStreamParams, SampleFormat,
    SampleSpec,
};
use pulseaudio::{AsPlaybackSource, Client};

use super::pactl::{self, Entry};
use super::slots::{self, Slots};
use super::{Device, NO_ANSWER, Receive, Render, Volume, in_order};
use crate::capture::VIRTUAL_SINK;
use crate::clock::now;

const NOT_RUNNING: &str = "No PulseAudio or PipeWire sound server is running";
/// Sound queued in the server. Bluetooth radios stall now and then, and this rides over it.
const BUFFER_SECONDS: f64 = 0.08;
/// Size of the blocks exchanged with the server.
const BLOCK_SECONDS: f64 = 0.02;
const TIMING_INTERVAL: Duration = Duration::from_millis(100);
const RETRY_INTERVAL: Duration = Duration::from_secs(2);
const FRAME_BYTES: usize = 8;

/// Marks Syncly's own streams, so they are not mistaken for something to capture.
const OWN_STREAM: &str = "syncly.speaker";

/// Wait before asking again where there is no Bluetooth service to talk to.
const NO_BLUETOOTH_SECONDS: f64 = 30.0;

pub struct System {
    pipewire: bool,
    extra: RefCell<Extra>,
    computers_volume: RefCell<Option<Volume>>,
}

/// Places for more speakers than the sound server can handle.
enum Extra {
    Off,
    /// To be opened at this time.
    Wanted(f64),
    On(Slots),
}

impl System {
    pub fn connect() -> Result<Self> {
        let pipewire = pactl::run(&["info"])?.contains("PipeWire");
        Ok(Self { pipewire, extra: RefCell::new(Extra::Off), computers_volume: RefCell::default() })
    }

    /// Whether to connect speakers that Linux itself has no room for.
    pub fn allow_extra_speakers(&self, allowed: bool) {
        let mut extra = self.extra.borrow_mut();
        match (&*extra, allowed) {
            (Extra::Off, true) => *extra = Extra::Wanted(0.0),
            (Extra::Wanted(_) | Extra::On(_), false) => *extra = Extra::Off,
            _ => {}
        }
    }

    /// The speakers in those places. Trouble with them must not get in the way of the others.
    fn extra_speakers(&self) -> Vec<Device> {
        let mut extra = self.extra.borrow_mut();
        let found = match &mut *extra {
            Extra::Off => return vec![],
            Extra::Wanted(when) if now() < *when => return vec![],
            Extra::Wanted(_) => Slots::open().and_then(|mut slots| {
                let found = slots.scan()?;
                *extra = Extra::On(slots);
                Ok(found)
            }),
            Extra::On(slots) => slots.scan(),
        };
        let found = found.unwrap_or_else(|e| {
            log::info!("no extra places for speakers: {e:#}");
            *extra = Extra::Wanted(now() + NO_BLUETOOTH_SECONDS);
            vec![]
        });
        let device = |s: slots::Speaker| {
            // The name the sound server would give it, so that it keeps its settings either way.
            let id = if self.pipewire {
                format!("bluez_output.{}.1", s.address)
            } else {
                format!("bluez_sink.{}.a2dp_sink", s.address)
            };
            Device { id, name: s.name, bluetooth: true, volume: s.volume, direct: true }
        };
        found.into_iter().map(device).collect()
    }

    pub fn speakers(&self) -> Result<Vec<Device>> {
        let sinks = pactl::list("sinks").context("Could not list the speakers")?;
        *self.computers_volume.borrow_mut() =
            sinks.iter().find(|s| s.get("Name") == VIRTUAL_SINK).and_then(Entry::volume);
        let extra = self.extra_speakers();
        // Opening a telephone would also switch the speaker to that quality for every other program.
        let sinks = sinks.iter().filter(|s| !is_telephone(s)).map(device);
        let sinks = sinks.filter(|d| d.id != VIRTUAL_SINK);
        Ok(in_order(with_extra(sinks.collect(), extra), |d| d.bluetooth))
    }

    /// A Bluetooth speaker's own microphone is left out: opening it switches the speaker to
    /// telephone quality.
    pub fn microphones(&self) -> Result<Vec<Device>> {
        let sources = pactl::list("sources").context("Could not list the microphones")?;
        let microphones = sources.iter().filter(|s| s.get("Monitor of Sink") == "n/a").map(device);
        Ok(in_order(microphones.filter(|d| !d.bluetooth).collect(), |d| d.id.starts_with("alsa_input.pci")))
    }

    pub fn set_volume(&self, id: &str, volume: &Volume) -> Result<()> {
        if let Some(address) = in_extra_place(id) {
            return slots::set_volume(address, volume.level);
        }
        let channels = pactl::channels(volume);
        let mut args = vec!["set-sink-volume", id];
        args.extend(channels.iter().map(String::as_str));
        pactl::run(&args)?;
        pactl::run(&["set-sink-mute", id, if volume.muted { "1" } else { "0" }])?;
        Ok(())
    }

    pub fn default_microphone(&self) -> Option<String> {
        pactl::run(&["get-default-source"]).ok()
    }

    /// What the volume keys have set while the computer's sound is taken over, when the speakers were last listed.
    pub fn computers_volume(&self) -> Option<Volume> {
        self.computers_volume.borrow().clone()
    }
}

/// Bluetooth carries calls in mono at no more than 32 kHz, and music never below 44.1 kHz.
fn is_telephone(sink: &Entry) -> bool {
    let called = sink.rate_and_channels().is_some_and(|(rate, channels)| rate <= 32_000 && channels == 1);
    called && sink.get("Name").starts_with("bluez_")
}

/// The Bluetooth address in the name of an output.
fn address(id: &str) -> Option<&str> {
    id.split('.').find(|part| part.len() == 17 && part.bytes().filter(|b| *b == b'_').count() == 5)
}

fn in_extra_place(id: &str) -> Option<&str> {
    address(id).filter(|a| slots::has(a))
}

/// The sound server may offer a speaker it had no room for as well, but only as a telephone.
fn with_extra(mut sinks: Vec<Device>, extra: Vec<Device>) -> Vec<Device> {
    sinks.retain(|sink| extra.iter().all(|e| address(&e.id) != address(&sink.id)));
    sinks.extend(extra);
    sinks
}

fn device(entry: &Entry) -> Device {
    let id = entry.get("Name").to_owned();
    let name = Some(entry.get("Description")).filter(|d| !d.is_empty()).unwrap_or(&id).to_owned();
    Device { bluetooth: id.starts_with("bluez_"), id, name, volume: entry.volume(), direct: false }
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

/// Waits for the sound server's answer, but not for ever.
fn answer<T>(question: impl Future<Output = T>) -> Result<T> {
    struct Awake(Thread);
    impl Wake for Awake {
        fn wake(self: Arc<Self>) {
            self.0.unpark();
        }
    }
    let waker = Waker::from(Arc::new(Awake(std::thread::current())));
    let (mut question, began) = (pin!(question), Instant::now());
    loop {
        if let Poll::Ready(answer) = question.as_mut().poll(&mut TaskContext::from_waker(&waker)) {
            return Ok(answer);
        }
        let Some(left) = pactl::PATIENCE.checked_sub(began.elapsed()) else { bail!(NO_ANSWER) };
        std::thread::park_timeout(left);
    }
}

/// A connection to the sound server.
struct Connection(Client);

impl Connection {
    fn open() -> Result<Self> {
        let socket = pulseaudio::socket_path_from_env().context(NOT_RUNNING)?;
        let cookie = pulseaudio::cookie_path_from_env().and_then(|path| std::fs::read(path).ok());
        Self::open_at(&socket, cookie)
    }

    /// The library waits for the first answers without a limit of its own.
    fn open_at(socket: &Path, cookie: Option<Vec<u8>>) -> Result<Self> {
        let socket = UnixStream::connect(socket).context(NOT_RUNNING)?;
        socket.set_read_timeout(Some(pactl::PATIENCE))?;
        socket.set_write_timeout(Some(pactl::PATIENCE))?;
        let late = |e: &std::io::Error| matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut);
        match Client::new_unix(c"Syncly", socket, cookie).map_err(anyhow::Error::from) {
            Ok(client) => Ok(Self(client)),
            Err(e) if e.chain().any(|cause| cause.downcast_ref().is_some_and(late)) => bail!(NO_ANSWER),
            Err(e) => Err(e.context(NOT_RUNNING)),
        }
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

    /// Run `work` until it is told to stop. If it ends before that, the stream has failed.
    fn run(failed: Arc<AtomicBool>, work: impl FnOnce(&AtomicBool) -> Result<()> + Send + 'static) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let stopping = stop.clone();
        let watcher = std::thread::spawn(move || {
            if let Err(e) = work(&stopping) {
                log::warn!("a stream ended: {e:#}");
                // Give the speaker a moment before it is tried again.
                std::thread::park_timeout(RETRY_INTERVAL);
                failed.store(true, Ordering::Relaxed);
            }
        });
        Self { stop, watcher: Some(watcher) }
    }
}

#[cfg(test)]
impl Stream {
    /// Stands in for one in tests.
    pub fn silent() -> Self {
        Self { stop: Arc::default(), watcher: None }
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
    if let Some(address) = in_extra_place(id) {
        let mut render = start(slots::rate(address).context("The speaker has gone away")?);
        let address = address.to_owned();
        return Ok(Stream::run(failed, move |stop| slots::feed(&address, &mut render, stop)));
    }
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
    let stream = answer(connection.0.create_playback_stream(params, fill.as_playback_source()))?
        .context("The speaker could not be opened")?;
    answer(stream.uncork())??;
    let name = id.to_owned();
    Ok(Stream::watch(failed, move || {
        // The connection lives as long as its stream.
        let _ = &connection;
        let timing = answer(stream.timing_info())??;
        if timing.playing {
            let new = (timing.write_offset, heard_at(&timing, byte_rate));
            let old = anchor.lock().unwrap().replace(new);
            let moved = old.map_or(0.0, |old| new.1 - old.1 - (new.0 - old.0) as f64 / byte_rate);
            if moved.abs() > 0.005 {
                log::debug!("{name}: sound is now heard {:.1} ms later than expected", moved * 1000.0);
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
    let stream =
        answer(connection.0.create_record_stream(params, Sink(take)))?.context("The microphone could not be opened")?;
    answer(stream.uncork())??;
    Ok(Stream::watch(failed, move || {
        let _ = &connection;
        answer(stream.timing_info())??;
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_telephone_is_not_a_speaker() {
        let sink = |name: &str, format: &str| {
            let text = format!("Sink #1\n\tName: {name}\n\tSample Specification: {format}\n");
            is_telephone(&pactl::parse(&text)[0])
        };
        assert!(sink("bluez_output.AA_AA_AA_AA_AA_03.1", "s16le 1ch 16000Hz"));
        assert!(!sink("bluez_output.AA_AA_AA_AA_AA_03.1", "s16le 2ch 48000Hz"));
        assert!(!sink("bluez_output.AA_AA_AA_AA_AA_03.1", "s16le 1ch 44100Hz"));
        assert!(!sink("alsa_output.usb-headset", "s16le 1ch 16000Hz"));
    }

    #[test]
    fn a_sound_server_that_never_greets_is_not_waited_for() {
        let path = std::env::temp_dir().join(format!("syncly-silent-{}", std::process::id()));
        let _silent = std::os::unix::net::UnixListener::bind(&path).unwrap();
        let began = Instant::now();
        let error = Connection::open_at(&path, None).err().expect("nobody has answered");
        std::fs::remove_file(&path).unwrap();
        assert!(crate::audio::unanswered(&error), "{error:#}");
        assert!(began.elapsed() < pactl::PATIENCE * 2);
        let error = Connection::open_at(&path, None).err().expect("nobody is there");
        assert_eq!(error.to_string(), NOT_RUNNING);
    }

    #[test]
    fn a_speaker_in_an_extra_place_is_listed_once() {
        let speaker = |id: &str, name: &str| Device {
            id: id.into(),
            name: name.into(),
            bluetooth: true,
            volume: None,
            direct: false,
        };
        let sinks = vec![
            speaker("bluez_output.AA_AA_AA_AA_AA_01.1", "Bose"),
            speaker("bluez_output.AA_AA_AA_AA_AA_03.1", "JBL, as a telephone"),
            speaker("alsa_output.pci-0000_00_1f.3.analog-stereo", "Laptop"),
        ];
        let names = |devices: Vec<Device>| devices.into_iter().map(|d| d.name).collect::<Vec<_>>();
        let extra = vec![speaker("bluez_output.AA_AA_AA_AA_AA_03.1", "JBL")];
        assert_eq!(names(with_extra(sinks.clone(), extra)), ["Bose", "Laptop", "JBL"]);
        assert_eq!(names(with_extra(sinks, vec![])).len(), 3);
    }
}
