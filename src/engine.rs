//! Runs everything: keeps a stream open to each chosen speaker, plays the source on them, and
//! measures them. The window sends commands and draws the `View` published here.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;

use anyhow::{Context, Result, bail};

use crate::audio::{self, Device, System};
use crate::beat::Beat;
use crate::calibrate::{Lag, Plan, Recording, measure};
use crate::capture::{self, Capture, Link};
use crate::clock::now;
use crate::config::{self, Config, MAX_DELAY_MS};
use crate::renderer::{Control, Renderer, Shared};
use crate::ring::RATE;

const TICK: Duration = Duration::from_millis(50);
const SCAN_SECONDS: f64 = 1.0;
const RETRY_SECONDS: f64 = 5.0;
/// Room between the source and the speakers for capture blocks and scheduling hiccups.
const MARGIN_SECONDS: f64 = 0.06;
const MAX_HEADROOM_SECONDS: f64 = 2.0;
/// Capture is idle, not late, once it falls this far behind.
const IDLE_SECONDS: f64 = 0.3;
const LOCK_TIMEOUT_SECONDS: f64 = 10.0;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Source {
    /// Whatever the computer is playing.
    Computer,
    /// A steady tick for checking by ear.
    Beat,
}

pub enum Command {
    Speaker(String, config::Speaker),
    /// `None` stops.
    Play(Option<Source>),
    Measure,
    CancelMeasuring,
    Microphone(String),
    Quit,
}

#[derive(Clone, Debug, PartialEq)]
pub enum State {
    Off,
    Starting,
    Ready,
    Away,
    Failed(String),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Timing {
    /// Not measured since the speaker connected. Bluetooth lag changes with every connection.
    Unknown,
    Measured,
    NotHeard,
    Unsteady,
}

#[derive(Clone, Debug)]
pub struct SpeakerView {
    pub id: String,
    pub bluetooth: bool,
    pub settings: config::Speaker,
    pub state: State,
    pub timing: Timing,
}

#[derive(Clone, Debug)]
pub struct Notice {
    pub text: String,
    pub problem: bool,
}

#[derive(Clone, Debug, Default)]
pub struct View {
    pub speakers: Vec<SpeakerView>,
    pub microphones: Vec<Device>,
    pub microphone: Option<String>,
    pub source: Option<Source>,
    /// Loudness of the computer's sound, 0 to 1.
    pub level: f32,
    /// What the measurement is doing and how far along it is, 0 to 1.
    pub measuring: Option<(String, f32)>,
    pub notice: Option<Notice>,
}

pub struct Options {
    pub config_path: PathBuf,
    /// How long a new connection is left alone before it is measured. Lag moves most at the start.
    pub settle_seconds: f64,
}

impl Default for Options {
    fn default() -> Self {
        Self { config_path: Config::default_path(), settle_seconds: 20.0 }
    }
}

/// Dropping it stops all sound and gives the computer its own output back.
pub struct Engine {
    commands: mpsc::Sender<Command>,
    view: Arc<Mutex<View>>,
    thread: Option<JoinHandle<()>>,
}

impl Engine {
    pub fn start(options: Options) -> Self {
        let (commands, inbox) = mpsc::channel();
        let view = Arc::new(Mutex::new(View::default()));
        let published = view.clone();
        let thread = std::thread::Builder::new()
            .name("engine".into())
            .spawn(move || {
                capture::repair();
                Worker::new(options, published).run(&inbox);
            })
            .expect("a thread can be started");
        Self { commands, view, thread: Some(thread) }
    }

    pub fn send(&self, command: Command) {
        let _ = self.commands.send(command);
    }

    pub fn view(&self) -> View {
        self.view.lock().unwrap().clone()
    }
}

impl Drop for Engine {
    fn drop(&mut self) {
        self.send(Command::Quit);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// A speaker with a running stream.
struct Open {
    _stream: audio::Stream,
    control: Arc<Control>,
    failed: Arc<AtomicBool>,
    index: usize,
    since: f64,
    timing: Timing,
}

enum Playing {
    Computer(#[allow(dead_code, reason = "held to keep capturing")] Capture),
    Beat(#[allow(dead_code, reason = "held to keep ticking")] Beat),
}

struct Measuring {
    speakers: Vec<String>,
    began: f64,
    _microphone: audio::Stream,
    microphone_failed: Arc<AtomicBool>,
    recording: Arc<Mutex<Recording>>,
    /// Set once the chirps are under way: the plan, and when it is over.
    plan: Option<(Arc<Plan>, f64, f64)>,
}

struct Worker {
    options: Options,
    published: Arc<Mutex<View>>,
    system: Option<System>,
    shared: Arc<Shared>,
    link: Link,
    config: Config,
    unsaved: bool,
    found: Vec<Device>,
    microphones: Vec<Device>,
    open: BTreeMap<String, Open>,
    /// Why a speaker could not be opened, and when to try again.
    refused: BTreeMap<String, (String, f64)>,
    next_index: usize,
    wanted: Option<Source>,
    playing: Option<Playing>,
    playing_since: f64,
    retry_playing_at: f64,
    measuring: Option<Measuring>,
    notice: Option<Notice>,
    next_scan: f64,
}

impl Worker {
    fn new(options: Options, published: Arc<Mutex<View>>) -> Self {
        let config = Config::load(&options.config_path);
        Self {
            options,
            published,
            system: None,
            shared: Arc::new(Shared::new()),
            link: Link::default(),
            config,
            unsaved: false,
            found: vec![],
            microphones: vec![],
            open: BTreeMap::new(),
            refused: BTreeMap::new(),
            next_index: 0,
            wanted: None,
            playing: None,
            playing_since: 0.0,
            retry_playing_at: 0.0,
            measuring: None,
            notice: None,
            next_scan: 0.0,
        }
    }

    fn run(&mut self, inbox: &mpsc::Receiver<Command>) {
        loop {
            match inbox.recv_timeout(TICK) {
                Ok(Command::Quit) | Err(RecvTimeoutError::Disconnected) => break,
                Ok(command) => self.handle(command),
                Err(RecvTimeoutError::Timeout) => {}
            }
            if now() >= self.next_scan {
                if let Err(e) = self.scan() {
                    self.complain(e);
                    self.system = None;
                }
                self.save();
                self.next_scan = now() + SCAN_SECONDS;
            }
            self.update_speakers();
            self.update_source();
            self.update_headroom();
            self.update_measuring();
            self.publish();
        }
        self.stop_measuring();
        self.playing = None;
        self.save();
    }

    fn handle(&mut self, command: Command) {
        match command {
            Command::Speaker(id, mut settings) => {
                settings.delay_ms = settings.delay_ms.clamp(0.0, MAX_DELAY_MS);
                settings.volume = settings.volume.clamp(0.0, 1.0);
                self.refused.remove(&id);
                self.config.speakers.insert(id, settings);
                self.unsaved = true;
            }
            Command::Play(source) => {
                self.wanted = source;
                self.playing = None;
                self.retry_playing_at = 0.0;
                self.notice = None;
            }
            Command::Measure => {
                self.notice = None;
                if let Err(e) = self.start_measuring() {
                    self.complain(e);
                }
            }
            Command::CancelMeasuring => self.stop_measuring(),
            Command::Microphone(id) => {
                self.config.microphone = Some(id);
                self.unsaved = true;
            }
            Command::Quit => unreachable!("handled by the loop"),
        }
    }

    fn complain(&mut self, error: anyhow::Error) {
        log::warn!("{error:#}");
        self.notice = Some(Notice { text: format!("{error:#}"), problem: true });
    }

    fn save(&mut self) {
        if std::mem::take(&mut self.unsaved)
            && let Err(e) = self.config.save(&self.options.config_path)
        {
            log::warn!("could not save settings: {e:#}");
        }
    }

    fn scan(&mut self) -> Result<()> {
        let system = match self.system.take() {
            Some(system) => system,
            None => System::connect()?,
        };
        self.found = system.speakers()?;
        self.microphones = system.microphones()?;
        self.system = Some(system);
        for speaker in &self.found {
            if let Some(known) = self.config.speakers.get_mut(&speaker.id)
                && known.name != speaker.name
            {
                known.name = speaker.name.clone();
                self.unsaved = true;
            }
        }
        Ok(())
    }

    /// Open what should be playing, close what should not, and pass on settings.
    fn update_speakers(&mut self) {
        self.open.retain(|id, open| {
            let enabled = self.config.speakers.get(id).is_some_and(|s| s.enabled);
            let present = self.found.iter().any(|f| f.id == *id);
            enabled && present && !open.failed.load(Ordering::Relaxed)
        });
        for speaker in &self.found {
            let id = &speaker.id;
            let Some(settings) = self.config.speakers.get(id).filter(|s| s.enabled) else { continue };
            if !self.open.contains_key(id) && self.refused.get(id).is_none_or(|(_, retry)| now() >= *retry) {
                let index = self.next_index;
                self.next_index += 1;
                match open_speaker(speaker, self.shared.clone(), index) {
                    Ok(open) => {
                        log::info!("playing on {}", speaker.name);
                        self.refused.remove(id);
                        self.open.insert(id.clone(), open);
                    }
                    Err(e) => {
                        log::warn!("could not open {}: {e:#}", speaker.name);
                        self.refused.insert(id.clone(), (format!("{e:#}"), now() + RETRY_SECONDS));
                    }
                }
            }
            if let Some(open) = self.open.get(id) {
                // Hearing is roughly logarithmic, so square the slider.
                open.control.set(settings.delay_ms, settings.volume * settings.volume, settings.channel);
            }
        }
    }

    fn update_source(&mut self) {
        if self.link.failed.swap(false, Ordering::Relaxed) && matches!(self.playing, Some(Playing::Computer(_))) {
            self.playing = None;
            self.retry_playing_at = now() + 1.0;
        }
        let Some(source) = self.wanted.filter(|_| self.playing.is_none() && now() >= self.retry_playing_at) else {
            if self.wanted.is_none() && self.shared.ring.end() as f64 > self.source_frame() {
                self.shared.ring.restart_at(self.source_frame() as i64);
            }
            return;
        };
        self.shared.clock.free_run(self.measuring.is_some());
        self.shared.ring.restart_at(self.source_frame() as i64);
        self.shared.headroom.store((self.needed_headroom() * RATE) as i64, Ordering::Relaxed);
        self.playing_since = now();
        self.playing = match source {
            Source::Beat => Some(Playing::Beat(Beat::start(self.shared.clone()))),
            Source::Computer => match Capture::start(self.shared.clone(), self.link.clone()) {
                Ok(capture) => Some(Playing::Computer(capture)),
                Err(e) => {
                    self.wanted = None;
                    self.complain(e.context("Could not take over the computer's sound"));
                    None
                }
            },
        };
    }

    /// The frame a source should be producing right now.
    fn source_frame(&self) -> f64 {
        self.shared.clock.get().frame_at(now())
    }

    fn needed_headroom(&self) -> f64 {
        let latency = |o: &Open| o.control.device_latency_us.load(Ordering::Relaxed) as f64 / 1e6;
        let slowest = self.open.values().map(latency).fold(0.0, f64::max);
        (slowest + MARGIN_SECONDS).clamp(0.1, MAX_HEADROOM_SECONDS)
    }

    /// Sound can only be played once it has been captured. Outputs that ask for it earlier than it
    /// arrives push everything back by what was missing.
    fn update_headroom(&mut self) {
        let starved = self.open.values().map(|o| o.control.starved.swap(0, Ordering::Relaxed)).max().unwrap_or(0);
        let lateness = self.source_frame() - self.shared.ring.end() as f64;
        let flowing = self.playing.is_some() && lateness < IDLE_SECONDS * RATE && now() - self.playing_since > 1.0;
        if !flowing || self.measuring.is_some() {
            return;
        }
        let current = self.shared.headroom.load(Ordering::Relaxed) as f64 / RATE;
        let mut wanted = current.max(self.needed_headroom());
        if starved > 0 {
            wanted = wanted.max(current + starved as f64 / RATE + 0.01);
        }
        let wanted = wanted.min(MAX_HEADROOM_SECONDS);
        if wanted > current + 0.001 {
            log::info!("headroom raised from {:.0} to {:.0} ms", current * 1000.0, wanted * 1000.0);
            self.shared.headroom.store((wanted * RATE) as i64, Ordering::Relaxed);
        }
    }

    fn microphone_in_use(&self) -> Option<&Device> {
        let by_id = |id: &String| self.microphones.iter().find(|m| m.id == *id);
        let default = || self.system.as_ref()?.default_microphone();
        let chosen = self.config.microphone.as_ref().and_then(by_id);
        chosen.or_else(|| by_id(&default()?)).or(self.microphones.first())
    }

    fn start_measuring(&mut self) -> Result<()> {
        if self.measuring.is_some() {
            return Ok(());
        }
        let speakers: Vec<String> = self.open.keys().cloned().collect();
        if speakers.len() < 2 {
            bail!("Turn on at least two speakers first");
        }
        let microphone = self.microphone_in_use().context("No microphone was found. Set the delays by ear instead")?;
        let recording = Arc::new(Mutex::new(Recording::new(RATE)));
        let microphone_failed = Arc::new(AtomicBool::new(false));
        let writer = recording.clone();
        let start = move |rate| {
            writer.lock().unwrap().rate = rate;
            Box::new(move |samples: &[f32], channels: usize| {
                let mono = samples.chunks_exact(channels).map(|f| f.iter().sum::<f32>() / channels as f32);
                writer.lock().unwrap().add(mono, now());
            }) as audio::Receive
        };
        let stream = audio::record(&microphone.id, start, microphone_failed.clone())
            .with_context(|| format!("The microphone {} could not be used", microphone.name))?;
        self.measuring =
            Some(Measuring { speakers, began: now(), _microphone: stream, microphone_failed, recording, plan: None });
        Ok(())
    }

    fn stop_measuring(&mut self) {
        if self.measuring.take().is_some() {
            *self.shared.plan.lock().unwrap() = None;
            self.shared.clock.free_run(false);
        }
    }

    fn update_measuring(&mut self) {
        let Some(m) = &self.measuring else { return };
        let problem = if m.speakers.iter().any(|id| !self.open.contains_key(id)) {
            Some("A speaker disconnected while it was being measured. Try again")
        } else if m.microphone_failed.load(Ordering::Relaxed) {
            Some("The microphone stopped while measuring. Try again")
        } else {
            None
        };
        if let Some(problem) = problem {
            self.stop_measuring();
            self.complain(anyhow::anyhow!(problem));
            return;
        }

        let open: Vec<&Open> = m.speakers.iter().map(|id| &self.open[id]).collect();
        match &m.plan {
            None => {
                let ready_at = self.settled_at(m);
                if now() < ready_at {
                    return;
                }
                if !open.iter().all(|o| o.control.locked.load(Ordering::Relaxed)) {
                    if now() > ready_at + LOCK_TIMEOUT_SECONDS {
                        self.stop_measuring();
                        self.complain(anyhow::anyhow!("A speaker is not accepting sound. Reconnect it and try again"));
                    }
                    return;
                }
                self.shared.clock.free_run(true);
                let line = self.shared.clock.get();
                let headroom = self.shared.headroom.load(Ordering::Relaxed) as f64;
                let start = line.frame_at(now()) - headroom + 0.5 * RATE;
                let plan = Arc::new(Plan::new(start as i64, open.iter().map(|o| o.index).collect()));
                let end = line.time_of(plan.end() as f64 + headroom) + 0.3;
                *self.shared.plan.lock().unwrap() = Some(plan.clone());
                self.measuring.as_mut().unwrap().plan = Some((plan, now(), end));
            }
            Some((_, _, end)) if now() >= *end => {
                let line = self.shared.clock.get();
                let headroom = self.shared.headroom.load(Ordering::Relaxed) as f64;
                let recording = m.recording.lock().unwrap();
                let silent = recording.samples.iter().all(|s| *s == 0.0);
                let (plan, ..) = m.plan.as_ref().unwrap();
                let lags = measure(plan, line, headroom, &recording);
                drop(recording);
                let speakers = m.speakers.clone();
                self.stop_measuring();
                if silent {
                    self.complain(anyhow::anyhow!(SILENT_MICROPHONE));
                } else {
                    self.apply(&speakers, &lags);
                }
            }
            Some(_) => {}
        }
    }

    fn settled_at(&self, m: &Measuring) -> f64 {
        let newest = m.speakers.iter().filter_map(|id| self.open.get(id)).map(|o| o.since).fold(0.0, f64::max);
        m.began.max(newest + self.options.settle_seconds)
    }

    /// Hold every speaker back until the slowest one catches up.
    fn apply(&mut self, speakers: &[String], lags: &[Lag]) {
        let slowest = lags.iter().filter_map(|l| if let Lag::Measured { ms, .. } = l { Some(*ms) } else { None });
        let slowest = slowest.fold(0.0, f64::max);
        let (mut measured, mut problems) = (0, vec![]);
        for (id, lag) in speakers.iter().zip(lags) {
            log::info!("{id}: {lag:?}");
            let (Some(open), Some(settings)) = (self.open.get_mut(id), self.config.speakers.get_mut(id)) else {
                continue;
            };
            open.timing = match lag {
                Lag::Measured { ms, .. } => {
                    settings.delay_ms = (slowest - ms) as f32;
                    measured += 1;
                    Timing::Measured
                }
                Lag::NotHeard => {
                    problems.push(format!(
                        "The microphone did not hear {}. Turn it up or move the computer closer, then measure again.",
                        settings.name
                    ));
                    Timing::NotHeard
                }
                Lag::Unsteady => {
                    problems.push(format!(
                        "{} kept changing its timing. Its connection may be weak. Wait a minute, then measure again.",
                        settings.name
                    ));
                    Timing::Unsteady
                }
            };
        }
        self.unsaved = true;
        self.notice = Some(if problems.is_empty() {
            let who = if measured == 2 { "Both speakers".to_owned() } else { format!("All {measured} speakers") };
            let text = format!("{who} are lined up. They were {slowest:.0} ms apart.");
            Notice { text, problem: false }
        } else {
            Notice { text: problems.join(" "), problem: true }
        });
    }

    fn publish(&self) {
        let mut speakers: Vec<SpeakerView> = self
            .found
            .iter()
            .map(|f| {
                let mut settings = self.config.speakers.get(&f.id).cloned().unwrap_or_default();
                settings.name = f.name.clone();
                let open = self.open.get(&f.id);
                let state = match (open, self.refused.get(&f.id)) {
                    _ if !settings.enabled => State::Off,
                    (Some(o), _) if o.control.locked.load(Ordering::Relaxed) => State::Ready,
                    (None, Some((why, _))) => State::Failed(why.clone()),
                    _ => State::Starting,
                };
                let timing = open.map_or(Timing::Unknown, |o| o.timing);
                SpeakerView { id: f.id.clone(), bluetooth: f.bluetooth, settings, state, timing }
            })
            .collect();
        let away = self.config.speakers.iter().filter(|(id, s)| s.enabled && !self.found.iter().any(|f| f.id == **id));
        speakers.extend(away.map(|(id, settings)| SpeakerView {
            id: id.clone(),
            bluetooth: true,
            settings: settings.clone(),
            state: State::Away,
            timing: Timing::Unknown,
        }));

        let measuring = self.measuring.as_ref().map(|m| {
            let portion = |from: f64, to: f64| ((now() - from) / (to - from).max(0.001)).clamp(0.0, 1.0) as f32;
            match &m.plan {
                None => ("Letting the speakers settle".to_owned(), portion(m.began, self.settled_at(m))),
                Some((_, start, end)) => ("Listening to each speaker. Keep quiet".to_owned(), portion(*start, *end)),
            }
        });
        *self.published.lock().unwrap() = View {
            speakers,
            microphones: self.microphones.clone(),
            microphone: self.microphone_in_use().map(|m| m.id.clone()),
            source: self.wanted,
            level: match self.playing {
                Some(Playing::Computer(_)) => f32::from_bits(self.link.level.load(Ordering::Relaxed)),
                _ => 0.0,
            },
            measuring,
            notice: self.notice.clone(),
        };
    }
}

const SILENT_MICROPHONE: &str = if cfg!(target_os = "macos") {
    "The microphone recorded only silence. Allow Syncly under System Settings, Privacy & Security, Microphone, then \
     measure again"
} else {
    "The microphone recorded only silence. Check that it is not muted, then measure again"
};

fn open_speaker(speaker: &Device, shared: Arc<Shared>, index: usize) -> Result<Open> {
    let control = Arc::new(Control::default());
    let failed = Arc::new(AtomicBool::new(false));
    let renderer_control = control.clone();
    let start = move |rate| {
        let mut renderer = Renderer::new(shared, renderer_control, index, rate);
        Box::new(move |block: &mut [f32], heard_at| renderer.render(block, heard_at)) as audio::Render
    };
    let stream = audio::play(&speaker.id, start, failed.clone())?;
    Ok(Open { _stream: stream, control, failed, index, since: now(), timing: Timing::Unknown })
}
