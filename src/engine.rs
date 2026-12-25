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
use crate::calibrate::{Lag, Plan, Recording, delays, measure};
use crate::capture::{self, Capture, Link};
use crate::clock::now;
use crate::config::{self, Change, Config};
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
/// Running dry twice within this time is a pattern.
const STARVING_SECONDS: f64 = 5.0;
const LOCK_TIMEOUT_SECONDS: f64 = 10.0;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Source {
    /// Whatever the computer is playing.
    Computer,
    /// A steady tick for checking by ear.
    Beat,
}

pub enum Command {
    /// Change a setting of the speaker with this id.
    Change(String, Change),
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
    about: About,
}

/// Decides when a notice has stopped being true.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum About {
    SoundSystem,
    LinedUp,
    Other,
}

#[derive(Clone, Debug, Default)]
pub struct View {
    pub speakers: Vec<SpeakerView>,
    pub microphones: Vec<Device>,
    pub microphone: Option<String>,
    pub source: Option<Source>,
    /// The computer's sound has been asked for but is not coming yet.
    pub waiting: bool,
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
    /// Capture is being started elsewhere, because macOS may first ask the user for permission.
    Starting(mpsc::Receiver<Result<Capture>>),
    Computer(Capture),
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
    /// Since when sound has been arriving without interruption.
    flowing_since: f64,
    starved_at: f64,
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
            flowing_since: 0.0,
            starved_at: f64::NEG_INFINITY,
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
                match self.scan() {
                    Ok(()) => self.withdraw_notice(About::SoundSystem),
                    Err(e) => {
                        self.system = None;
                        self.notice = Some(Notice { text: format!("{e:#}"), problem: true, about: About::SoundSystem });
                    }
                }
                self.save();
                self.check_capture();
                self.next_scan = now() + SCAN_SECONDS;
            }
            self.update_speakers();
            self.update_starting();
            self.update_source();
            self.update_headroom();
            self.update_measuring();
            self.publish();
        }
        self.stop_measuring();
        self.stop_playing();
        self.save();
    }

    fn handle(&mut self, command: Command) {
        match command {
            Command::Change(id, change) => {
                self.refused.remove(&id);
                self.config.speakers.entry(id).or_default().change(change);
                self.unsaved = true;
            }
            Command::Play(source) => {
                self.wanted = source;
                self.stop_playing();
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
        self.notice = Some(Notice { text: format!("{error:#}"), problem: true, about: About::Other });
    }

    fn withdraw_notice(&mut self, about: About) {
        self.notice.take_if(|n| n.about == about);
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
        let before = self.open.len();
        self.open.retain(|id, open| {
            let enabled = self.config.speakers.get(id).is_some_and(|s| s.enabled);
            let present = self.found.iter().any(|f| f.id == *id);
            enabled && present && !open.failed.load(Ordering::Relaxed)
        });
        if self.open.len() < before {
            self.withdraw_notice(About::LinedUp);
        }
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
                        self.notice.take_if(|n| n.about == About::LinedUp);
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
            self.stop_playing();
            self.retry_playing_at = now() + 1.0;
        }
        if self.open.is_empty() {
            // Nowhere to play, so let the computer play for itself until a speaker is back.
            self.stop_playing();
            return;
        }
        let Some(source) = self.wanted.filter(|_| self.playing.is_none() && now() >= self.retry_playing_at) else {
            if self.wanted.is_none() && self.shared.ring.end() as f64 > self.source_frame() {
                self.shared.ring.restart_at(self.source_frame() as i64);
            }
            return;
        };
        self.shared.clock.free_run(self.measuring.is_some());
        self.shared.ring.restart_at(self.source_frame() as i64);
        if self.measuring.as_ref().is_none_or(|m| m.plan.is_none()) {
            // Every speaker jumps when this changes, which would spoil the chirps.
            self.shared.headroom.store((self.needed_headroom() * RATE) as i64, Ordering::Relaxed);
        }
        self.flowing_since = now();
        self.playing = match source {
            Source::Beat => Some(Playing::Beat(Beat::start(self.shared.clone()))),
            Source::Computer => {
                let (done, starting) = mpsc::channel();
                let (shared, link) = (self.shared.clone(), self.link.clone());
                std::thread::spawn(move || {
                    let _ = done.send(Capture::start(shared, link));
                });
                Some(Playing::Starting(starting))
            }
        };
    }

    fn check_capture(&mut self) {
        let Some(Playing::Computer(capture)) = &mut self.playing else { return };
        let chosen = |id: &str| self.config.speakers.get(id).is_some_and(|s| s.enabled);
        match capture.check(&self.found, &chosen) {
            // Starting over now would disturb the measurement. It will still be stale afterwards.
            capture::State::Stale if self.measuring.is_none() => {
                log::info!("the computer's own output changed, starting capture afresh");
                self.stop_playing();
            }
            capture::State::Unwanted => {
                self.wanted = None;
                self.stop_playing();
                let text = "Stopped, because another output was chosen for this computer's sound".to_owned();
                self.notice = Some(Notice { text, problem: false, about: About::Other });
            }
            _ => {}
        }
    }

    /// Follow up on a capture that was starting.
    fn update_starting(&mut self) {
        let Some(Playing::Starting(starting)) = &self.playing else { return };
        match starting.try_recv() {
            Ok(Ok(capture)) => {
                self.playing = Some(Playing::Computer(capture));
                self.flowing_since = now();
            }
            Ok(Err(e)) => {
                self.playing = None;
                self.wanted = None;
                self.complain(e.context("Could not take over the computer's sound"));
            }
            Err(mpsc::TryRecvError::Disconnected) => self.playing = None,
            Err(mpsc::TryRecvError::Empty) => {}
        }
    }

    /// On macOS, ending a capture can hang for a minute and a half if its permission question was
    /// never answered. So it ends elsewhere, and gets a moment to do so in the normal case.
    fn stop_playing(&mut self) {
        let (done, ended) = mpsc::channel();
        match self.playing.take() {
            Some(Playing::Starting(starting)) => std::thread::spawn(move || {
                drop(starting.recv());
                let _ = done.send(());
            }),
            Some(Playing::Computer(capture)) => std::thread::spawn(move || {
                drop(capture);
                let _ = done.send(());
            }),
            Some(Playing::Beat(_)) | None => return,
        };
        let _ = ended.recv_timeout(Duration::from_secs(1));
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

    /// Sound can only be played once it has been captured. Outputs that keep asking for it earlier
    /// than it arrives push everything back by what was missing. A single hiccup or a pause does not
    /// count, because the delay this adds stays until the source is started again.
    fn update_headroom(&mut self) {
        let starved = self.open.values().map(|o| o.control.starved.swap(0, Ordering::Relaxed)).max().unwrap_or(0);
        let starved = starved as f64 / RATE;
        let lateness = (self.source_frame() - self.shared.ring.end() as f64) / RATE;
        let playing = matches!(self.playing, Some(Playing::Computer(_) | Playing::Beat(_)));
        if !playing || lateness > IDLE_SECONDS || starved > IDLE_SECONDS || self.measuring.is_some() {
            self.flowing_since = now();
            return;
        }
        if now() - self.flowing_since < 1.0 {
            return;
        }
        let current = self.shared.headroom.load(Ordering::Relaxed) as f64 / RATE;
        let mut wanted = current.max(self.needed_headroom());
        if starved > 0.0 {
            if (0.2..STARVING_SECONDS).contains(&(now() - self.starved_at)) {
                wanted = wanted.max(current + starved + 0.01);
            }
            self.starved_at = now();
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
        if let Some(gone) = m.speakers.iter().find(|id| !self.open.contains_key(*id)) {
            let turned_off = !self.config.speakers.get(gone).is_some_and(|s| s.enabled);
            self.stop_measuring();
            if turned_off {
                let text = "Lining up was stopped because a speaker was turned off".to_owned();
                self.notice = Some(Notice { text, problem: false, about: About::Other });
            } else {
                self.complain(anyhow::anyhow!("A speaker disconnected while it was being measured. Try again"));
            }
            return;
        }
        if m.microphone_failed.load(Ordering::Relaxed) {
            self.stop_measuring();
            self.complain(anyhow::anyhow!("The microphone stopped while measuring. Try again"));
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

    /// Take over the delays that line the speakers up, or explain why there are none.
    fn apply(&mut self, speakers: &[String], lags: &[Lag]) {
        let delays = delays(lags);
        let mut problems = vec![];
        for (i, (id, lag)) in speakers.iter().zip(lags).enumerate() {
            log::info!("{id}: {lag:?}");
            let (Some(open), Some(settings)) = (self.open.get_mut(id), self.config.speakers.get_mut(id)) else {
                continue;
            };
            match (lag, &delays) {
                (_, Some(delays)) => {
                    settings.change(Change::Delay(delays[i] as f32));
                    open.timing = Timing::Measured;
                }
                (Lag::Measured { .. }, None) => {}
                (Lag::NotHeard, None) => {
                    problems.push(format!(
                        "The microphone did not hear {}. Turn it up with its own buttons, or move the computer closer.",
                        settings.name
                    ));
                    open.timing = Timing::NotHeard;
                }
                (Lag::Unsteady, None) => {
                    problems.push(format!(
                        "{} kept changing its timing. Its connection may be weak, or the room too loud.",
                        settings.name
                    ));
                    open.timing = Timing::Unsteady;
                }
            };
        }
        self.unsaved = true;
        self.notice = Some(if let Some(delays) = delays {
            let who = if speakers.len() == 2 { "Both".to_owned() } else { format!("All {}", speakers.len()) };
            let apart = delays.iter().copied().fold(0.0, f64::max);
            let text = format!("{who} speakers are lined up. They were {apart:.0} ms apart.");
            Notice { text, problem: false, about: About::LinedUp }
        } else {
            problems.push("Nothing was changed. Line up again when that is fixed.".to_owned());
            Notice { text: problems.join(" "), problem: true, about: About::Other }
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
            waiting: matches!(self.playing, Some(Playing::Starting(_))),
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
