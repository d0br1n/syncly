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

use crate::audio::{self, Device, System, Volume};
use crate::beat::Beat;
use crate::calibrate::{Lag, Plan, Recording, TIMES, delays, measure, settled};
use crate::capture::{self, Capture, Link};
use crate::clock::now;
use crate::config::{self, Change, Config, Preferences};
use crate::listen::{LineUp, Listener, Session};
use crate::live::{self, Whereabouts, Why};
use crate::pace::chirps_played;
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
/// Time between two changes of a speaker's volume while its slider is dragged.
const TURN_SECONDS: f64 = 0.1;
/// A muted speaker is heard again this long after its slider moved, so that dragging it down first does
/// not let it blare on the way.
const UNMUTE_SECONDS: f64 = 0.3;
/// Before the microphone is opened again after it failed.
const LISTEN_AGAIN_SECONDS: f64 = 5.0;
/// If the speakers have not been heard where they should be for this long, it is not known where they are.
const RECOGNISE_SECONDS: f64 = 45.0;
/// If a speaker that has reconnected has not been found after this long, it will not be.
const FIND_SECONDS: f64 = 75.0;
/// As shares of `Options::settle_seconds`: for how long a speaker may still creep after it was opened, and how long to
/// wait before the chirps are repeated.
const FRESH: f64 = 15.0;
const PAUSE: f64 = 0.5;
/// Without sound for this long, the music has stopped and the microphone is closed.
const PAUSE_SECONDS: f64 = 10.0;
/// Sound that never gets louder than this is silence.
const SILENCE: f32 = 5e-4;
/// Corrections larger than this are worth telling, unlike trials.
const TOLD_MS: f64 = 2.0;
/// Small steps that follow each other within this time are one correction.
const STEPS_SECONDS: f64 = 30.0;
/// A speaker that suddenly asks for its sound this much earlier than before may be about to disappear. All
/// others would have to pause for it, so it has to go on for this long first.
const SUDDEN_SECONDS: f64 = 0.05;
const LASTING_SECONDS: f64 = 15.0;
/// But when a speaker has just been opened, that is how it settles.
const OPENING_SECONDS: f64 = 5.0;
/// Suspicions in a row that did not prove right, until the room must have changed.
const ROOM_CHANGED: u32 = 4;
/// Below this no microphone hears a speaker, so measuring it is pointless.
pub const INAUDIBLE: f32 = 0.2;
/// Below this the volume is worth mentioning when a measurement fails.
const QUIET: f32 = 0.6;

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
    Prefer(Preferences),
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
    /// By the system, not by Syncly.
    pub muted: bool,
    /// Its place is not known yet, but it will be found while music plays.
    pub finding: bool,
    /// It has a volume of its own. Without one its slider only turns down what Syncly sends.
    pub own_volume: bool,
    /// It is the one that is being listened to right now.
    pub chirping: bool,
}

#[derive(Clone, Debug)]
pub struct Notice {
    pub text: String,
    pub problem: bool,
    about: About,
}

impl Notice {
    /// Whether it says that the speakers have just been lined up.
    pub fn lined_up(&self) -> bool {
        self.about == About::LinedUp
    }

    /// Only for showing the window without an engine.
    pub fn new(text: &str, problem: bool, lined_up: bool) -> Self {
        Self { text: text.to_owned(), problem, about: if lined_up { About::LinedUp } else { About::Other } }
    }
}

/// Decides when a notice has stopped being true.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum About {
    SoundSystem,
    LinedUp,
    /// They are lined up, but still changed their timing.
    Unsettled,
    /// A speaker that is muted or turned down too far to be measured.
    TooQuiet,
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
    pub preferences: Preferences,
    /// How keeping the speakers together goes.
    pub live: Option<(String, Together)>,
}

/// Whether the speakers are kept together.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Together {
    /// They are, or will be as soon as music plays.
    Fine,
    /// The music does not tell. That alone is nothing to worry about.
    Unsure,
    /// They are not, and somebody has to do something.
    Problem,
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

/// How long before it is heard a speaker asks for its sound, as far as the others wait for that.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct Latency {
    seconds: f64,
    /// Since when it has suddenly been longer.
    longer_since: Option<f64>,
}

impl Latency {
    fn update(&mut self, measured: f64, now: f64, opened: f64) {
        let sudden = measured > self.seconds + SUDDEN_SECONDS && now - opened > OPENING_SECONDS;
        if sudden && now - *self.longer_since.get_or_insert(now) < LASTING_SECONDS {
            return;
        }
        *self = Self { seconds: measured, longer_since: None };
    }
}

/// A line-up that worked, and what the speakers were like then.
struct LinedUp {
    lineup: Arc<LineUp>,
    /// How loud the system made each, in the line-up's order.
    loudness: Vec<f64>,
    /// `Open::index` of each.
    connections: Vec<usize>,
}

/// A speaker with a running stream.
struct Open {
    _stream: audio::Stream,
    control: Arc<Control>,
    failed: Arc<AtomicBool>,
    index: usize,
    since: f64,
    latency: Latency,
    timing: Timing,
    /// See `Device::direct`.
    direct: bool,
    /// How much its delay has been corrected while playing, since the last line-up.
    live_ms: f64,
}

/// The microphone and those who listen to it while music plays.
struct Following {
    listener: Listener,
    speakers: Vec<String>,
    /// `Open::index` of each. A speaker that reconnected at once has another one.
    connections: Vec<usize>,
    /// How loud each speaker was when the listener was last told.
    loudness: Vec<f64>,
    since: f64,
    /// When all were last heard where they should be.
    together_at: Option<f64>,
    act_ms: f32,
    _microphone: audio::Stream,
    microphone_failed: Arc<AtomicBool>,
}

enum Playing {
    /// Capture is being started elsewhere, because macOS may first ask the user for permission.
    Starting(mpsc::Receiver<Result<Capture>>),
    Computer(Capture),
    Beat(#[allow(dead_code, reason = "held to keep ticking")] Beat),
}

struct Measuring {
    speakers: Vec<String>,
    /// See `Following`.
    connections: Vec<usize>,
    microphone: String,
    began: f64,
    _microphone: audio::Stream,
    microphone_failed: Arc<AtomicBool>,
    recording: Arc<Mutex<Recording>>,
    /// Set once the chirps are under way: the plan, and when it is over.
    plan: Option<(Arc<Plan>, f64, f64)>,
    /// What came of it each time so far.
    times: Vec<Vec<Lag>>,
    /// The last time all speakers were measured. If nothing better comes, it is better than nothing.
    usable: Option<(Vec<Lag>, LinedUp)>,
    /// Whether a speaker had been opened only lately at the first of them.
    fresh: bool,
    /// From when to when the speakers are given time before the next one.
    pause: (f64, f64),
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
    default_microphone: Option<String>,
    open: BTreeMap<String, Open>,
    /// Why a speaker could not be opened, and when to try again.
    refused: BTreeMap<String, (String, f64)>,
    next_index: usize,
    /// Volumes the system has yet to be told.
    turned: BTreeMap<String, Volume>,
    next_turn: f64,
    wanted: Option<Source>,
    playing: Option<Playing>,
    /// Since when sound has been arriving without interruption.
    flowing_since: f64,
    starved_at: f64,
    /// Headroom beyond what is needed otherwise, because sound arrives late.
    spare: f64,
    /// When there was last something to hear in the music.
    sound_at: f64,
    retry_playing_at: f64,
    measuring: Option<Measuring>,
    lineup: Option<LinedUp>,
    /// Where each connection was when it was last followed, see `Whereabouts`.
    whereabouts: BTreeMap<usize, Option<f64>>,
    common_ms: f64,
    following: Option<Following>,
    follow_again_at: f64,
    /// The last speaker that was put back, by how much, and when.
    put_back: Option<(String, f64, f64)>,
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
            default_microphone: None,
            open: BTreeMap::new(),
            refused: BTreeMap::new(),
            next_index: 0,
            turned: BTreeMap::new(),
            next_turn: 0.0,
            wanted: None,
            playing: None,
            flowing_since: 0.0,
            starved_at: f64::NEG_INFINITY,
            spare: 0.0,
            sound_at: f64::NEG_INFINITY,
            retry_playing_at: 0.0,
            measuring: None,
            lineup: None,
            whereabouts: BTreeMap::new(),
            common_ms: 0.0,
            following: None,
            follow_again_at: 0.0,
            put_back: None,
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
                        self.notice = Some(Notice { text: format!("{e:#}"), problem: true, about: About::SoundSystem });
                    }
                }
                self.save();
                self.check_capture();
                self.next_scan = now() + SCAN_SECONDS;
            }
            self.turn_volumes();
            if self.too_quiet().is_none() {
                self.withdraw_notice(About::TooQuiet);
            }
            self.update_speakers();
            self.update_starting();
            self.update_source();
            self.update_headroom();
            self.update_measuring();
            self.update_sound();
            self.update_following();
            self.publish();
        }
        self.following = None;
        self.stop_measuring();
        self.stop_playing();
        self.save();
    }

    fn handle(&mut self, command: Command) {
        match command {
            Command::Change(id, change) => {
                self.refused.remove(&id);
                if let Change::Volume(level) = change
                    && self.config.preferences.own_volume
                {
                    let Some(speaker) = self.found.iter_mut().find(|f| f.id == id) else {
                        // It has just gone, and will come back with a volume of its own.
                        return;
                    };
                    if let Some(own) = &mut speaker.volume {
                        own.level = level.clamp(0.0, 1.0);
                        if own.muted && level > 0.0 {
                            own.muted = false;
                            self.next_turn = now() + UNMUTE_SECONDS;
                        }
                        self.turned.insert(id, own.clone());
                        return;
                    }
                }
                self.config.speakers.entry(id).or_default().change(change);
                self.unsaved = true;
                if change == Change::Enabled(true) {
                    // An older version's volume is to be merged before the speaker plays.
                    self.next_scan = 0.0;
                }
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
            Command::Prefer(preferences) => {
                let old = std::mem::replace(&mut self.config.preferences, preferences);
                self.unsaved = true;
                if (old.own_volume, old.extra_speakers) != (preferences.own_volume, preferences.extra_speakers) {
                    // What Syncly itself turned down may have to move into the speakers' own volume.
                    self.next_scan = 0.0;
                }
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
        // Kept even if the sound server does not answer, because speakers may be playing without it.
        let result = self.scan_with(&system);
        self.system = Some(system);
        result
    }

    fn scan_with(&mut self, system: &System) -> Result<()> {
        system.allow_extra_speakers(self.config.preferences.extra_speakers);
        self.found = system.speakers()?;
        self.microphones = system.microphones()?;
        self.default_microphone = system.default_microphone();
        for speaker in &mut self.found {
            if let Some(turned) = self.turned.get(&speaker.id) {
                speaker.volume = Some(turned.clone());
            }
            if let Some(known) = self.config.speakers.get_mut(&speaker.id)
                && known.name != speaker.name
            {
                known.name = speaker.name.clone();
                self.unsaved = true;
            }
        }
        if self.config.preferences.own_volume {
            self.merge_volumes(system);
        }
        Ok(())
    }

    /// Move what Syncly itself turned down into the speakers' own volume. That was the only way in older
    /// versions, and can still be chosen.
    fn merge_volumes(&mut self, system: &System) {
        for speaker in &mut self.found {
            let Some(own) = &mut speaker.volume else { continue };
            let known = self.config.speakers.get_mut(&speaker.id).filter(|k| k.enabled && k.volume < 1.0);
            let Some(old) = known.map(|k| std::mem::replace(&mut k.volume, 1.0)) else { continue };
            // Saved first, so that it can never be done twice.
            let mut done = self.config.save(&self.options.config_path).is_ok();
            if done {
                // The sound of Syncly's old slider went with its square, a system's goes with the cube.
                let merged = Volume { level: own.level * old.powf(2.0 / 3.0), ..own.clone() };
                done = system.set_volume(&speaker.id, &merged).is_ok();
                if done {
                    *own = merged;
                    self.turned.remove(&speaker.id);
                }
            }
            if !done {
                self.config.speakers.entry(speaker.id.clone()).or_default().volume = old;
                self.unsaved = true;
            }
        }
    }

    /// Pass on the latest position of each volume slider that was moved.
    fn turn_volumes(&mut self) {
        let Some(system) = self.system.as_ref().filter(|_| now() >= self.next_turn) else { return };
        for (id, volume) in std::mem::take(&mut self.turned) {
            self.next_turn = now() + TURN_SECONDS;
            if let Err(e) = system.set_volume(&id, &volume) {
                log::warn!("could not change the volume of {id}: {e:#}");
            }
        }
    }

    /// Whether this speaker is to be lined up with the others.
    fn takes_part(&self, id: &str) -> bool {
        self.config.speakers.get(id).is_some_and(|s| s.line_up)
    }

    /// What to tell somebody who wants to measure a speaker that cannot be heard.
    fn too_quiet(&self) -> Option<String> {
        let Preferences { own_volume, check_volume: true, .. } = self.config.preferences else { return None };
        let measured = |id: &String| self.open.contains_key(id) && self.takes_part(id);
        self.found.iter().filter(|f| measured(&f.id)).find_map(|speaker| {
            let volume = speaker.volume.as_ref()?;
            if volume.muted {
                let how = if own_volume { "Move its volume slider" } else { "Unmute it in the sound settings" };
                return Some(format!("{} is muted. {how}, then line up again", speaker.name));
            }
            let percent = volume.level * 100.0;
            (volume.level < INAUDIBLE)
                .then(|| format!("{} is turned down to {percent:.0} %. Turn it up, then line up again", speaker.name))
        })
    }

    /// Open what should be playing, close what should not, and pass on settings.
    fn update_speakers(&mut self) {
        let before = self.open.len();
        for (id, open) in &self.open {
            // The sound server says at once when a speaker cannot be opened. One that Syncly connects itself
            // only shows it by never starting.
            let failed = open.failed.load(Ordering::Relaxed);
            if failed && open.direct && !open.control.locked.load(Ordering::Relaxed) {
                let why = "It does not accept sound. Another device may be playing on it".to_owned();
                self.refused.insert(id.clone(), (why, now() + RETRY_SECONDS));
            }
        }
        self.open.retain(|id, open| {
            let enabled = self.config.speakers.get(id).is_some_and(|s| s.enabled);
            // A speaker can move between the sound server and a place of its own.
            let present = self.found.iter().any(|f| f.id == *id && f.direct == open.direct);
            enabled && present && !open.failed.load(Ordering::Relaxed)
        });
        if self.open.len() < before {
            self.withdraw_notice(About::LinedUp);
            self.withdraw_notice(About::Unsettled);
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
                        self.notice.take_if(|n| matches!(n.about, About::LinedUp | About::Unsettled));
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
                open.control.set_live(open.live_ms as f32);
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
            self.spare = 0.0;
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
            // It says so again after the speakers have been lined up.
            capture::State::Unwanted if self.measuring.is_none() => {
                self.wanted = None;
                self.stop_playing();
                let text = "Stopped, because another output was chosen for this computer's sound";
                // What came of lining up meanwhile still matters.
                self.notice = Some(match self.notice.take().filter(|n| n.problem) {
                    Some(notice) => Notice { text: format!("{text}. {}", notice.text), ..notice },
                    None => Notice { text: text.to_owned(), problem: false, about: About::Other },
                });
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
        let slowest = self.open.values().map(|o| o.latency.seconds).fold(0.0, f64::max);
        // Somebody may have to play earlier than without any delay. Then all others have to wait.
        let delay =
            |(id, o): (&String, &Open)| o.live_ms + self.config.speakers.get(id).map_or(0.0, |s| f64::from(s.delay_ms));
        let early = -self.open.iter().map(delay).fold(0.0, f64::min) / 1000.0;
        (slowest + early + MARGIN_SECONDS + self.spare).clamp(0.1, MAX_HEADROOM_SECONDS)
    }

    /// Sound can only be played once it has been captured. Outputs that keep asking for it earlier
    /// than it arrives push everything back by what was missing. A single hiccup or a pause does not
    /// count, because the delay this adds stays until the source is started again.
    fn update_headroom(&mut self) {
        for open in self.open.values_mut() {
            let measured = open.control.device_latency_us.load(Ordering::Relaxed) as f64 / 1e6;
            let before = open.latency.longer_since;
            open.latency.update(measured, now(), open.since);
            if before.is_none() && open.latency.longer_since.is_some() {
                let usual = open.latency.seconds * 1000.0;
                log::info!(
                    "a speaker suddenly needs its sound {:.0} instead of {usual:.0} ms ahead",
                    measured * 1000.0
                );
            }
        }
        // Whoever does is short of sound, but not because it arrives late.
        let starved =
            self.open.values().map(|o| (o.control.starved.swap(0, Ordering::Relaxed), o.latency.longer_since));
        let starved = starved.filter(|(_, longer)| longer.is_none()).map(|(frames, _)| frames).max().unwrap_or(0);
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
                self.spare += (wanted - self.needed_headroom()).max(0.0);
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
        let chosen = self.config.microphone.as_ref().and_then(by_id);
        chosen.or_else(|| by_id(self.default_microphone.as_ref()?)).or(self.microphones.first())
    }

    fn start_measuring(&mut self) -> Result<()> {
        if self.measuring.is_some() {
            return Ok(());
        }
        let speakers: Vec<String> = self.open.keys().filter(|id| self.takes_part(id)).cloned().collect();
        let connections = self.connections(&speakers);
        if speakers.len() < 2 {
            bail!("Turn on at least two speakers to line up first");
        }
        if let Some(text) = self.too_quiet() {
            self.notice = Some(Notice { text, problem: true, about: About::TooQuiet });
            return Ok(());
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
        let microphone = microphone.id.clone();
        self.measuring = Some(Measuring {
            speakers,
            connections,
            microphone,
            began: now(),
            _microphone: stream,
            microphone_failed,
            recording,
            plan: None,
            times: vec![],
            usable: None,
            fresh: false,
            pause: (0.0, 0.0),
        });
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
        if self.connections(&m.speakers) != m.connections {
            self.stop_measuring();
            self.complain(anyhow::anyhow!("A speaker reconnected while it was being measured. Try again"));
            return;
        }

        let open: Vec<&Open> = m.speakers.iter().map(|id| &self.open[id]).collect();
        match &m.plan {
            None => {
                let (_, ready_at) = self.settling(m);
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
                if !m.times.is_empty() {
                    let mut recording = m.recording.lock().unwrap();
                    *recording = Recording::new(recording.rate);
                }
                *self.shared.plan.lock().unwrap() = Some(plan.clone());
                self.measuring.as_mut().unwrap().plan = Some((plan, now(), end));
            }
            Some((_, began, end)) if now() >= *end => {
                let line = self.shared.clock.get();
                let headroom = self.shared.headroom.load(Ordering::Relaxed) as f64;
                let trails: Vec<_> = open.iter().map(|o| &o.control.trail).collect();
                let recording = m.recording.lock().unwrap();
                let silent = recording.samples.iter().all(|s| *s == 0.0);
                let (plan, ..) = m.plan.as_ref().unwrap();
                let played = chirps_played(plan, &trails, line, headroom);
                let lags = measure(plan, &plan.intended(line, headroom), &recording);
                let speakers = m.speakers.clone();
                let lineup = delays(&lags).map(|_| LinedUp {
                    lineup: Arc::new(LineUp::new(
                        speakers.clone(),
                        m.microphone.clone(),
                        plan.clone(),
                        played,
                        recording.clone(),
                    )),
                    // Chirps are played in full, whatever Syncly's own volume is.
                    loudness: speakers.iter().map(|id| self.system_loudness(id)).collect(),
                    connections: m.connections.clone(),
                });
                drop(recording);
                let fresh = m.fresh || began - self.newest(m) < FRESH * self.options.settle_seconds;
                let mut times = m.times.clone();
                times.push(lags.clone());
                let sure = settled(&times, fresh);
                log::info!("line-up {}: {lags:?}, connected lately: {fresh}, reliable: {sure}", times.len());
                let repeat = self.config.preferences.repeat_chirps && !silent && !sure && worth_repeating(&times);
                let m = self.measuring.as_mut().unwrap();
                let usable = lineup.map(|lineup| (lags.clone(), lineup)).or_else(|| m.usable.take());
                if repeat {
                    let pause = (now(), now() + PAUSE * self.options.settle_seconds);
                    (m.times, m.usable, m.fresh, m.pause, m.plan) = (times, usable, fresh, pause, None);
                    return;
                }
                self.stop_measuring();
                if silent {
                    self.complain(anyhow::anyhow!(SILENT_MICROPHONE));
                } else {
                    let doubt = doubt(&times, sure, fresh);
                    let (lags, lineup) = usable.map_or((lags, None), |(lags, lineup)| (lags, Some(lineup)));
                    self.apply(&speakers, &lags, doubt);
                    if let Some(lineup) = lineup {
                        self.lineup = Some(lineup);
                        self.whereabouts.clear();
                        self.common_ms = 0.0;
                        self.open.values_mut().for_each(|o| o.live_ms = 0.0);
                        self.put_back = None;
                    }
                }
            }
            Some(_) => {}
        }
    }

    /// When the last of the speakers was opened.
    fn newest(&self, m: &Measuring) -> f64 {
        m.speakers.iter().filter_map(|id| self.open.get(id)).map(|o| o.since).fold(0.0, f64::max)
    }

    /// From when to when the speakers are given time before the chirps.
    fn settling(&self, m: &Measuring) -> (f64, f64) {
        if m.times.is_empty() { (m.began, m.began.max(self.newest(m) + self.options.settle_seconds)) } else { m.pause }
    }

    /// Take over the delays that line the speakers up, or explain why there are none. `doubt`: why they may not be
    /// right for long.
    fn apply(&mut self, speakers: &[String], lags: &[Lag], doubt: Option<&str>) {
        let delays = delays(lags);
        let mut problems = vec![];
        for (i, (id, lag)) in speakers.iter().zip(lags).enumerate() {
            log::info!("{id}: {lag:?}");
            let level = self.found.iter().find(|f| f.id == *id).and_then(|f| f.volume.as_ref()).map(|v| v.level);
            let quiet = level.filter(|l| *l < QUIET);
            let quiet = quiet.map_or(String::new(), |l| format!(", which is turned down to {:.0} %,", l * 100.0));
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
                        "The microphone did not hear {}{}. Turn it up, move the computer closer, or leave it out under \
                         Adjust by hand.",
                        settings.name,
                        quiet.trim_end_matches(',')
                    ));
                    open.timing = Timing::NotHeard;
                }
                (Lag::Unsteady, None) => {
                    problems.push(format!(
                        "{}{quiet} kept changing its timing. Its connection may be weak, or the room too loud.",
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
            let (text, problem, about) = match doubt {
                None => (format!("{who} speakers are lined up. They were {apart:.0} ms apart."), false, About::LinedUp),
                Some(why) => (format!("{who} speakers are lined up for now. {why}"), true, About::Unsettled),
            };
            Notice { text, problem, about }
        } else {
            problems.push("Nothing was changed. Line up again when that is fixed.".to_owned());
            Notice { text: problems.join(" "), problem: true, about: About::Other }
        });
    }

    /// How loud the system makes a speaker, as a factor. It goes with the cube of its volume.
    fn system_loudness(&self, id: &str) -> f64 {
        let own = self.found.iter().find(|f| f.id == id).and_then(|f| f.volume.as_ref());
        own.map_or(1.0, |v| if v.muted { 0.0 } else { f64::from(v.level).powi(3) })
    }

    /// The same for what music is played with. It also goes with the square of Syncly's own volume.
    fn loudness(&self, id: &str) -> f64 {
        self.system_loudness(id) * self.config.speakers.get(id).map_or(1.0, |s| f64::from(s.volume).powi(2))
    }

    fn connections(&self, speakers: &[String]) -> Vec<usize> {
        speakers.iter().filter_map(|id| self.open.get(id)).map(|open| open.index).collect()
    }

    /// Notice whether there is anything to hear in the music.
    fn update_sound(&mut self) {
        let sounds = match self.playing {
            Some(Playing::Beat(_)) => true,
            Some(Playing::Computer(_)) => {
                // Up to where it should be by now. What has not arrived counts as silence.
                let end = self.source_frame() as i64;
                (end - RATE as i64..end).step_by(16).any(|f| self.shared.ring.get(f).iter().any(|s| s.abs() > SILENCE))
            }
            _ => false,
        };
        if sounds {
            self.sound_at = now();
        }
    }

    /// The microphone the speakers were lined up with, unless another has been chosen since. A headset that is
    /// plugged in and becomes the system's favourite is no choice.
    fn microphone_to_follow_with(&self, lineup: &LineUp) -> Option<&Device> {
        let same = self.microphones.iter().find(|m| m.id == lineup.microphone);
        same.filter(|_| self.config.microphone.is_none())
            .or_else(|| self.microphone_in_use().filter(|m| m.id == lineup.microphone))
    }

    /// The speakers to be kept together now, or why there are none and whether that is as it should be.
    fn to_follow(&self) -> std::result::Result<Vec<String>, (&'static str, Together)> {
        let Some(LinedUp { lineup, .. }) = &self.lineup else {
            return Err(("Line the speakers up once, then this begins by itself", Together::Fine));
        };
        if lineup.too_patchy() {
            return Err((
                "Some of the chirps were lost on the way. Line up again, then this begins",
                Together::Problem,
            ));
        }
        if self.microphone_to_follow_with(lineup).is_none() {
            return Err(("Line up again to use this microphone", Together::Problem));
        }
        let plays = |id: &String| {
            let open = self.open.get(id);
            open.is_some_and(|o| o.control.locked.load(Ordering::Relaxed)) && self.loudness(id) > 1e-4
        };
        // It would be taken for one of the others.
        if self.open.keys().any(|id| !lineup.speakers.contains(id) && self.takes_part(id) && plays(id)) {
            return Err(("Line up again to include the new speaker", Together::Problem));
        }
        let speakers: Vec<String> =
            lineup.speakers.iter().filter(|id| self.takes_part(id) && plays(id)).cloned().collect();
        if speakers.len() < 2 {
            return Err(("Needs two of the speakers that were lined up", Together::Fine));
        }
        if speakers.len() > live::MOST {
            return Err(("Works with up to four speakers", Together::Problem));
        }
        if self.wanted.is_none() {
            return Err(("Begins when you press Start and play something", Together::Fine));
        }
        if self.measuring.is_some() || now() - self.sound_at > PAUSE_SECONDS {
            return Err(("Begins when music plays", Together::Fine));
        }
        Ok(speakers)
    }

    /// Listen while music plays, and put back speakers that slip.
    fn update_following(&mut self) {
        let preferences = self.config.preferences;
        let wanted = self.to_follow().ok().filter(|_| preferences.live_sync);
        if let Some(f) = &self.following {
            let over = f.microphone_failed.load(Ordering::Relaxed) || f.listener.torn();
            let others = Some(&f.speakers) != wanted.as_ref() || f.connections != self.connections(&f.speakers);
            if over || others {
                self.following = None;
                self.follow_again_at = now() + if over { LISTEN_AGAIN_SECONDS } else { 0.5 };
            }
        }
        let Some(speakers) = wanted else { return };
        if self.following.is_none() {
            if now() >= self.follow_again_at {
                self.following = self.follow(speakers).map_err(|e| log::warn!("could not listen: {e:#}")).ok();
                self.follow_again_at = now() + LISTEN_AGAIN_SECONDS;
            }
            return;
        }

        let loudness: Vec<f64> = speakers.iter().map(|id| self.loudness(id)).collect();
        let f = self.following.as_mut().expect("just checked");
        if f.act_ms != preferences.live_from_ms {
            f.act_ms = preferences.live_from_ms;
            f.listener.act_from(f64::from(f.act_ms));
        }
        for (i, (new, old)) in loudness.iter().zip(&mut f.loudness).enumerate() {
            if (new / *old - 1.0).abs() > 0.02 {
                f.listener.louder(i, new / *old);
                *old = *new;
            }
        }
        if let Some(whereabouts) = f.listener.whereabouts() {
            self.whereabouts.extend(f.connections.iter().copied().zip(whereabouts.late_ms));
            self.common_ms = whereabouts.common_ms;
        }
        let moves: Vec<_> = f.listener.moves().collect();
        let all_in_place = f.listener.all_in_place();
        if all_in_place {
            f.together_at = Some(now());
        }
        for change in &moves {
            let id = &speakers[change.speaker];
            let Some(open) = self.open.get_mut(id) else { continue };
            open.live_ms += change.by_ms;
            log::info!("{id}: {:?}, {:+.2} ms, {:+.2} ms in all", change.why, change.by_ms, open.live_ms);
            if matches!(change.why, Why::Slipped | Why::Crept) {
                let name = self.config.speakers.get(id).map_or(id.clone(), |s| s.name.clone());
                let steps = self.put_back.take().filter(|(who, _, when)| *who == name && now() - when < STEPS_SECONDS);
                let so_far = steps.map_or(0.0, |(_, ms, _)| ms);
                self.put_back = Some((name, so_far + change.by_ms, now()));
            } else if change.why == Why::Undo && change.by_ms.abs() > TOLD_MS {
                self.put_back = None;
            }
        }
        if !moves.is_empty() {
            // At once, or a speaker that is to play earlier would run dry first.
            let needed = (self.needed_headroom() * RATE) as i64;
            self.shared.headroom.fetch_max(needed, Ordering::Relaxed);
            for id in &speakers {
                self.open[id].control.set_live(self.open[id].live_ms as f32);
            }
        }
        if all_in_place {
            // Also those that reconnected and were lined up again by this.
            for id in &speakers {
                self.open.get_mut(id).expect("being followed").timing = Timing::Measured;
            }
        }
    }

    fn follow(&self, speakers: Vec<String>) -> Result<Following> {
        let lined_up = self.lineup.as_ref().context("The speakers are not lined up")?;
        let LinedUp { lineup, loudness: loud_then, connections: then } = lined_up;
        let place = |id: &String| lineup.speakers.iter().position(|s| s == id).expect("one of them");
        let which: Vec<usize> = speakers.iter().map(place).collect();
        let controls: Vec<_> = speakers.iter().map(|id| self.open[id].control.clone()).collect();
        let corrected: Vec<f64> = speakers.iter().map(|id| self.open[id].live_ms).collect();
        let connections = self.connections(&speakers);
        // Where each speaker was when it was last followed, or else where the line-up left it. One that has
        // reconnected can be anywhere.
        let late = |(connection, place): (&usize, &usize)| {
            let last = self.whereabouts.get(connection).copied().flatten();
            last.or((then[*place] == *connection).then_some(0.0))
        };
        let late_ms = connections.iter().zip(&which).map(late).collect();
        let before = Whereabouts { common_ms: self.common_ms, late_ms };
        log::debug!("beginning with {before:?}");
        let loudness: Vec<f64> = speakers.iter().map(|id| self.loudness(id)).collect();
        let louder: Vec<f64> = loudness.iter().zip(&which).map(|(now, w)| now / loud_then[*w].max(1e-6)).collect();
        let act_ms = self.config.preferences.live_from_ms;
        let microphone = self.microphone_to_follow_with(lineup);

        let mut listener = None;
        let (shared, lineup) = (self.shared.clone(), lineup.clone());
        let start = |rate: f64| {
            let begin = move || {
                let room = lineup.room()?;
                log::info!("the microphone's clock is off by {:.0} ppm", room.clock_error * 1e6);
                let act_ms = f64::from(act_ms);
                let mut session = Session::new(room, &which, controls, shared, rate, act_ms, &corrected, now());
                louder.iter().enumerate().for_each(|(i, factor)| session.louder(i, *factor));
                session.expect(before);
                Some(session)
            };
            let (started, ear) = Listener::start(begin);
            listener = Some(started);
            Box::new(move |samples: &[f32], channels: usize| {
                let mono = samples.chunks_exact(channels).map(|f| f.iter().sum::<f32>() / channels as f32);
                ear.heard(mono.collect(), now());
            }) as audio::Receive
        };
        let microphone = microphone.context("There is no microphone")?;
        let microphone_failed = Arc::new(AtomicBool::new(false));
        let stream = audio::record(&microphone.id, start, microphone_failed.clone())?;
        log::info!("listening to {} speakers while they play", speakers.len());
        let listener = listener.context("The microphone did not start")?;
        Ok(Following {
            listener,
            speakers,
            connections,
            loudness,
            since: now(),
            together_at: None,
            act_ms,
            _microphone: stream,
            microphone_failed,
        })
    }

    /// What to say about keeping the speakers together.
    fn live(&self) -> Option<(String, Together)> {
        use Together::{Fine, Problem, Unsure};
        if !self.config.preferences.live_sync {
            return None;
        }
        let Some(f) = &self.following else {
            let (why, how) = self.to_follow().err().unwrap_or(("Opening the microphone", Fine));
            return Some((why.to_owned(), how));
        };
        if f.listener.deaf() {
            return Some(("The microphone hears nothing at all. Check that it is not muted".to_owned(), Problem));
        }
        // Whoever has just been put back is not lost.
        let put_back = self.put_back.as_ref().filter(|(.., when)| *when > f.since);
        let known_at = put_back.map_or(f.since, |(.., when)| *when).max(f.together_at.unwrap_or(0.0));
        let unknown = f.speakers.iter().find(|id| self.open.get(*id).is_some_and(|o| o.timing != Timing::Measured));
        if let Some(id) = unknown.filter(|_| now() - known_at > FIND_SECONDS) {
            let name = self.config.speakers.get(id).map_or(id.as_str(), |s| s.name.as_str());
            return Some((format!("{name} could not be found in the music. Line up again"), Problem));
        }
        if f.listener.failed() >= ROOM_CHANGED {
            return Some(("The room sounds different than before. Line up again".to_owned(), Problem));
        }
        if now() - known_at > RECOGNISE_SECONDS {
            let text = "The music does not tell where every speaker is. If there is an echo, line up again";
            return Some((text.to_owned(), Unsure));
        }
        if f.together_at.is_none() && put_back.is_none() {
            return Some(("Listening for the speakers".to_owned(), Fine));
        }
        let what = format!("Keeping {} speakers together", f.speakers.len());
        let text = match self.put_back.as_ref().filter(|(_, ms, _)| ms.abs() > TOLD_MS) {
            Some((name, ms, when)) => {
                let minutes = ((now() - when) / 60.0) as u32;
                let ago = if minutes == 0 { "just now".to_owned() } else { format!("{minutes} min ago") };
                format!("{what}. Put {name} back by {:.0} ms, {ago}", ms.abs())
            }
            None => what,
        };
        Some((text, Fine))
    }

    /// The speaker whose chirp should be heard now.
    fn chirping(&self) -> Option<&String> {
        let m = self.measuring.as_ref()?;
        let (plan, ..) = m.plan.as_ref()?;
        let headroom = self.shared.headroom.load(Ordering::Relaxed) as f64;
        let turn = turn_at(plan, self.shared.clock.get().frame_at(now()) - headroom)?;
        // They take turns in this order.
        m.speakers.get(turn % m.speakers.len())
    }

    fn publish(&self) {
        let live = self.live();
        let finds = |id: &String| {
            let known = self.lineup.as_ref().is_some_and(|l| l.lineup.speakers.contains(id));
            known && live.as_ref().is_some_and(|(_, how)| *how != Together::Problem)
        };
        let chirping = self.chirping();
        let mut speakers: Vec<SpeakerView> = self
            .found
            .iter()
            .map(|f| {
                let mut settings = self.config.speakers.get(&f.id).cloned().unwrap_or_default();
                settings.name = f.name.clone();
                if let Some(own) = f.volume.as_ref().filter(|_| self.config.preferences.own_volume) {
                    settings.volume = own.level.min(1.0);
                }
                let muted = f.volume.as_ref().is_some_and(|v| v.muted);
                let open = self.open.get(&f.id);
                let state = match (open, self.refused.get(&f.id)) {
                    _ if !settings.enabled => State::Off,
                    (Some(o), _) if o.control.locked.load(Ordering::Relaxed) => State::Ready,
                    (None, Some((why, _))) => State::Failed(why.clone()),
                    _ => State::Starting,
                };
                let timing = open.map_or(Timing::Unknown, |o| o.timing);
                let finding = timing == Timing::Unknown && finds(&f.id);
                SpeakerView {
                    id: f.id.clone(),
                    bluetooth: f.bluetooth,
                    settings,
                    state,
                    timing,
                    muted,
                    finding,
                    own_volume: f.volume.is_some(),
                    chirping: chirping == Some(&f.id),
                }
            })
            .collect();
        let away = self.config.speakers.iter().filter(|(id, s)| s.enabled && !self.found.iter().any(|f| f.id == **id));
        speakers.extend(away.map(|(id, settings)| SpeakerView {
            id: id.clone(),
            bluetooth: true,
            settings: settings.clone(),
            state: State::Away,
            timing: Timing::Unknown,
            muted: false,
            finding: false,
            own_volume: false,
            chirping: false,
        }));

        let measuring = self.measuring.as_ref().map(|m| {
            let portion = |from: f64, to: f64| ((now() - from) / (to - from).max(0.001)).clamp(0.0, 1.0) as f32;
            match &m.plan {
                None => {
                    let (from, to) = self.settling(m);
                    let again = "Not settled yet. Listening again soon";
                    let text = if m.times.is_empty() { "Letting the speakers settle" } else { again };
                    (text.to_owned(), portion(from, to))
                }
                Some((_, start, end)) => {
                    let again = "Listening once more to be sure. Keep quiet";
                    let text = if m.times.is_empty() { "Listening to each speaker. Keep quiet" } else { again };
                    (text.to_owned(), portion(*start, *end))
                }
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
            preferences: self.config.preferences,
            live,
        };
    }
}

const SILENT_MICROPHONE: &str = if cfg!(target_os = "macos") {
    "The microphone recorded only silence. Allow Syncly under System Settings, Privacy & Security, Microphone, then \
     measure again"
} else {
    "The microphone recorded only silence. Check that it is not muted, then measure again"
};

const STILL_SETTLING: &str = "Their timing still changes, as it does after connecting. Line up again in a few minutes.";
const NOT_HEARD_LATER: &str = "But then the microphone stopped hearing one of them. Turn it up and line up again.";
const DISAGREE: &str = "The measurements did not agree well. If you hear an echo, line up again when it is quieter.";

/// Why the speakers may not stay together, if so, once the chirps are not repeated any more. If they were played only
/// once, that was enough, or repeating is turned off.
fn doubt(times: &[Vec<Lag>], sure: bool, fresh: bool) -> Option<&'static str> {
    match times {
        _ if sure => None,
        [] | [_] => None,
        [.., last] if last.contains(&Lag::NotHeard) => Some(NOT_HEARD_LATER),
        _ if fresh => Some(STILL_SETTLING),
        _ => Some(DISAGREE),
    }
}

/// Whether playing the chirps again may help. A speaker that the microphone does not hear twice in a row is too
/// quiet, or away.
fn worth_repeating(times: &[Vec<Lag>]) -> bool {
    let missed = |time: &&Vec<Lag>| time.contains(&Lag::NotHeard);
    times.len() < TIMES && times.iter().rev().take_while(missed).count() < 2
}

fn open_speaker(speaker: &Device, shared: Arc<Shared>, index: usize) -> Result<Open> {
    let control = Arc::new(Control::default());
    let failed = Arc::new(AtomicBool::new(false));
    let renderer_control = control.clone();
    let start = move |rate| {
        let mut renderer = Renderer::new(shared, renderer_control, index, rate);
        Box::new(move |block: &mut [f32], heard_at| renderer.render(block, heard_at)) as audio::Render
    };
    let stream = audio::play(&speaker.id, start, failed.clone())?;
    Ok(Open {
        _stream: stream,
        control,
        failed,
        index,
        since: now(),
        latency: Latency::default(),
        timing: Timing::Unknown,
        direct: speaker.direct,
        live_ms: 0.0,
    })
}

/// Whose turn it is to chirp at this frame of the timeline, if the chirps are under way.
fn turn_at(plan: &Plan, frame: f64) -> Option<usize> {
    let begun = |turn: &usize| plan.frame(*turn) as f64 <= frame;
    (0..plan.turns()).rev().find(begun).filter(|_| frame < plan.end() as f64)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_chirps_are_repeated_only_while_that_may_help() {
        let measured = Lag::Measured { ms: 5.0, spread_ms: 0.9 };
        let [good, missed, unsteady] = [measured, Lag::NotHeard, Lag::Unsteady].map(|lag| vec![measured, lag]);
        let again = |times: &[&Vec<Lag>]| worth_repeating(&times.iter().map(|t| (*t).clone()).collect::<Vec<_>>());
        assert!(again(&[&good]) && again(&[&missed]) && again(&[&unsteady, &unsteady]));
        assert!(!again(&[&missed, &missed]) && !again(&[&good, &missed, &missed]));
        assert!(again(&[&missed, &good, &missed]));
        assert!(!again(&[&good; TIMES]) && again(&[&good; TIMES - 1]));
    }

    #[test]
    fn why_a_line_up_is_in_doubt_is_said_as_it_is() {
        let measured = Lag::Measured { ms: 5.0, spread_ms: 0.9 };
        let [good, missed, unsteady] = [measured, Lag::NotHeard, Lag::Unsteady].map(|lag| vec![measured, lag]);
        assert_eq!(doubt(&[good.clone(), good.clone()], true, true), None);
        assert_eq!(doubt(&[good.clone()], false, true), None, "repeating is turned off");
        assert_eq!(doubt(&[good.clone(), missed.clone(), missed], false, true), Some(NOT_HEARD_LATER));
        assert_eq!(doubt(&[good.clone(), unsteady], false, true), Some(STILL_SETTLING));
        assert_eq!(doubt(&[good.clone(), good], false, false), Some(DISAGREE));
    }

    #[test]
    fn a_speaker_that_is_disappearing_does_not_make_the_others_wait() {
        let mut latency = Latency::default();
        // While it is being opened, whatever it says counts.
        for (t, seconds) in [(100.1, 0.09), (100.5, 0.31), (103.0, 0.26)] {
            latency.update(seconds, t, 100.0);
            assert_eq!(latency.seconds, seconds);
        }
        // Later it wavers a little.
        latency.update(0.27, 120.0, 100.0);
        assert_eq!(latency.seconds, 0.27);
        // As a real one did when it was switched off: it took twelve seconds to go.
        for tenth in 0..120 {
            latency.update(0.61, 130.0 + f64::from(tenth) * 0.1, 100.0);
            assert_eq!(latency.seconds, 0.27);
        }
        assert!(latency.longer_since.is_some());
        // Back to normal, and nothing of that is remembered.
        latency.update(0.26, 143.0, 100.0);
        assert_eq!(latency, Latency { seconds: 0.26, longer_since: None });
        // If it lasts, it is true.
        latency.update(0.5, 200.0, 100.0);
        latency.update(0.5, 214.0, 100.0);
        assert_eq!(latency.seconds, 0.26);
        latency.update(0.5, 215.1, 100.0);
        assert_eq!(latency, Latency { seconds: 0.5, longer_since: None });
    }

    #[test]
    fn it_is_known_whose_turn_it_is() {
        let plan = Plan::new(1000, vec![4, 7]);
        let last = plan.turns() - 1;
        assert_eq!(turn_at(&plan, 1000.0), None, "first comes the sound that wakes them");
        for turn in 0..=last {
            let start = plan.frame(turn) as f64;
            assert_eq!(turn_at(&plan, start), Some(turn));
            // The one that really sounds, as the speaker with this index plays it.
            let sounds = |speaker| (0..4000).any(|i| plan.sample(speaker, plan.frame(turn) + i).abs() > 0.01);
            assert_eq!((sounds(4), sounds(7)), (turn % 2 == 0, turn % 2 == 1));
        }
        assert_eq!(turn_at(&plan, plan.end() as f64 - 1.0), Some(last));
        assert_eq!(turn_at(&plan, plan.end() as f64), None);
    }
}
