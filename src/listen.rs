//! Listens to the speakers while they play: brings together what the microphone hears, what every speaker
//! was playing at that moment, and the `Follower` that compares them.

use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread::JoinHandle;
use std::time::Duration;

use crate::calibrate::{Plan, Recording, Room, learn};
use crate::live::{Follower, Move, SLOW_RATE, Whereabouts};
use crate::pace::Pace;
use crate::renderer::{Block, Channel, Control, Shared};
use crate::ring::{RATE, Ring};
use crate::signal::Reader;

/// A line-up that worked: the recording of it, and what is needed to make sense of the recording.
pub struct LineUp {
    /// Ids of the speakers in the plan's order.
    pub speakers: Vec<String>,
    /// Id of the microphone.
    pub microphone: String,
    pub plan: Arc<Plan>,
    /// When each chirp was played.
    pub played: Vec<f64>,
    pub recording: Recording,
    learned: OnceLock<Option<Room>>,
}

impl LineUp {
    pub fn new(
        speakers: Vec<String>,
        microphone: String,
        plan: Arc<Plan>,
        played: Vec<f64>,
        recording: Recording,
    ) -> Self {
        Self { speakers, microphone, plan, played, recording, learned: OnceLock::new() }
    }

    /// What the speakers sound like here. Working it out takes a moment, the first time.
    pub fn room(&self) -> Option<&Room> {
        self.learned.get_or_init(|| learn(&self.plan, &self.played, &self.recording)).as_ref()
    }

    /// Whether it has turned out that the speakers cannot be followed by this, although it lined them up.
    pub fn too_patchy(&self) -> bool {
        self.learned.get().is_some_and(Option::is_none)
    }
}

/// One speaker's sound, worked out again from the timeline and the speaker's trail.
struct Tracked {
    control: Arc<Control>,
    /// Next block of the trail to read.
    next: usize,
    /// The latest block read. What it played becomes known with the one after it.
    block: Option<Block>,
    pace: Pace,
    /// How many samples at 16 kHz have been handed over.
    made: usize,
    /// All corrections so far in ms, and whether the latest has yet to be played.
    live_ms: f64,
    waiting: bool,
    asked_at: f64,
    /// Until when it is known what it played.
    until: f64,
}

pub struct Session {
    follower: Follower,
    shared: Arc<Shared>,
    speakers: Vec<Tracked>,
    reader: Reader,
    /// When this session began, in seconds. The follower counts from there.
    zero: f64,
    /// Until when the microphone has been heard.
    heard_until: f64,
    /// When it last gave anything but zeros.
    sounded_at: f64,
    /// Whether it is not known well at the moment when a speaker plays what.
    unsure: bool,
    torn: bool,
    #[cfg(feature = "keep")]
    tape: Option<crate::keep::Tape>,
}

/// If a speaker or the microphone is this far behind the others, it has gone or was replaced.
const GONE_SECONDS: f64 = 5.0;
/// Even a quiet room is not silent for this long.
const DEAF_SECONDS: f64 = 10.0;
/// If a move is not played within this time, it is not waited for any longer.
const MOVE_SECONDS: f64 = 5.0;

impl Session {
    /// Follow the speakers with these controls, which have these places in the line-up.
    /// `microphone_rate`: its samples per second. `corrected`: see `Follower::new`.
    pub fn new(
        room: &Room,
        which: &[usize],
        controls: Vec<Arc<Control>>,
        shared: Arc<Shared>,
        microphone_rate: f64,
        act_ms: f64,
        corrected: &[f64],
        now: f64,
    ) -> Self {
        let speakers = controls.into_iter().zip(corrected).map(|(control, live_ms)| {
            // What was played before helps to know the pace.
            let next = control.trail.oldest();
            let pace = Pace::default();
            Tracked {
                control,
                next,
                block: None,
                pace,
                made: 0,
                live_ms: *live_ms,
                waiting: false,
                asked_at: now,
                until: now,
            }
        });
        Self {
            follower: Follower::new(room, which, microphone_rate, act_ms, corrected),
            speakers: speakers.collect(),
            reader: Reader::new(7_500.0 / RATE),
            zero: now,
            heard_until: now,
            sounded_at: now,
            unsure: false,
            #[cfg(feature = "keep")]
            tape: crate::keep::Tape::begin(room, which, microphone_rate, act_ms, corrected),
            shared,
            torn: false,
        }
    }

    /// A block from the microphone that arrived at `now`.
    pub fn heard(&mut self, samples: &[f32], now: f64) {
        self.heard_until = self.heard_until.max(now);
        if samples.iter().any(|s| s.abs() > 1e-6) {
            self.sounded_at = self.heard_until;
        }
        #[cfg(feature = "keep")]
        self.tape.iter_mut().for_each(|tape| tape.heard(samples, now - self.zero));
        self.follower.heard(samples, now - self.zero);
    }

    pub fn louder(&mut self, speaker: usize, factor: f64) {
        #[cfg(feature = "keep")]
        self.tape.iter_mut().for_each(|tape| tape.louder(speaker, factor));
        self.follower.louder(speaker, factor);
    }

    /// Whether the microphone has given nothing but zeros for a while.
    pub fn deaf(&self) -> bool {
        self.heard_until - self.sounded_at > DEAF_SECONDS
    }

    /// What is known from before, see `Follower::expect`.
    pub fn expect(&mut self, before: Whereabouts) {
        #[cfg(feature = "keep")]
        self.tape.iter_mut().for_each(|tape| tape.expect(&before));
        self.follower.expect(before);
    }

    /// Leave slips smaller than this alone.
    pub fn act_from(&mut self, ms: f64) {
        self.follower.act_from(ms);
    }

    /// Whether some of what was played is no longer known, so that this session is of no more use.
    pub fn torn(&self) -> bool {
        self.torn
    }

    pub fn follower(&self) -> &Follower {
        &self.follower
    }

    /// To be called regularly, until it returns `None`.
    pub fn think(&mut self) -> Option<Move> {
        let mut unsure = None;
        for (i, speaker) in self.speakers.iter_mut().enumerate() {
            let mut blocks = vec![];
            let oldest = speaker.control.trail.oldest();
            self.torn |= speaker.next < oldest && speaker.block.is_some();
            speaker.next = speaker.next.max(oldest);
            while let Some(block) = speaker.control.trail.block(speaker.next) {
                speaker.next += 1;
                speaker.pace.add(&block);
                speaker.until = speaker.until.max(block.heard_at);
                if speaker.waiting && (block.live_ms - speaker.live_ms).abs() < 0.01 {
                    speaker.waiting = false;
                    self.follower.made(i, block.heard_at - self.zero);
                    #[cfg(feature = "keep")]
                    self.tape.iter_mut().for_each(|tape| tape.made(i, block.heard_at - self.zero));
                }
                blocks.push(block);
            }
            if blocks.is_empty() {
                continue;
            }
            if speaker.made == 0 {
                speaker.pace.begin();
            }
            let Some((start, pace)) = speaker.pace.line else { continue };
            let channel = speaker.control.channel();
            let mut sound = vec![];
            for block in blocks {
                if let Some(played) = speaker.block.replace(block) {
                    loop {
                        let time = self.zero + speaker.made as f64 / SLOW_RATE;
                        let sample = (time - start) / pace;
                        if sample >= block.sample {
                            break;
                        }
                        let frame = played.frame + (sample - played.sample) * played.step;
                        sound.push(self.reader.at(frame, |f| mixed(&self.shared.ring, f, channel)));
                        speaker.made += 1;
                    }
                }
            }
            #[cfg(feature = "keep")]
            self.tape.iter_mut().for_each(|tape| tape.played(i, &sound));
            self.follower.played(i, sound);
            let forgotten = speaker.waiting && speaker.until > speaker.asked_at + MOVE_SECONDS;
            if forgotten {
                log::debug!("speaker {i} was not moved in time");
                speaker.waiting = false;
            }
            if forgotten || !speaker.pace.steady() {
                unsure = unsure.max(Some(speaker.made));
            }
        }
        let ends = || self.speakers.iter().map(|s| s.until).chain([self.heard_until]);
        self.torn |= ends().fold(f64::INFINITY, f64::min) < ends().fold(0.0, f64::max) - GONE_SECONDS;
        // So much is lost again and again that nothing can be made of it.
        self.torn |= self.heard_until - self.zero > self.follower.heard_until() + GONE_SECONDS;
        if self.torn {
            let late = |t: f64| (ends().fold(0.0, f64::max) - t) * 1000.0;
            let speakers: Vec<i64> = self.speakers.iter().map(|s| late(s.until) as i64).collect();
            log::debug!("lost touch: speakers {speakers:?} ms behind, microphone {:.0} ms", late(self.heard_until));
            return None;
        }
        if unsure.is_some() != self.unsure {
            self.unsure = unsure.is_some();
            let what = if self.unsure { "not known well when speakers play what, waiting" } else { "timing is steady" };
            log::debug!("{what}");
        }
        let taken_back = unsure.and_then(|made| self.follower.unsure(made as f64 / SLOW_RATE));
        #[cfg(feature = "keep")]
        if let (Some(tape), Some(made)) = (&mut self.tape, unsure) {
            tape.unsure(made as f64 / SLOW_RATE);
        }
        let change = taken_back.or_else(|| self.follower.think());
        #[cfg(feature = "keep")]
        self.tape.iter_mut().for_each(|tape| tape.thought(change.as_ref()));
        let change = change?;
        self.speakers[change.speaker].live_ms += change.by_ms;
        self.speakers[change.speaker].waiting = true;
        self.speakers[change.speaker].asked_at = self.speakers[change.speaker].until;
        Some(change)
    }
}

/// What a speaker makes of a frame. Both halves of a stereo speaker stand in the same place.
fn mixed(ring: &Ring, frame: i64, channel: Channel) -> f32 {
    let [left, right] = ring.get(frame);
    match channel {
        Channel::Left => left,
        Channel::Right => right,
        Channel::Stereo | Channel::Mono => (left + right) * 0.5,
    }
}

enum Input {
    Sound(Vec<f32>, f64),
    Louder(usize, f64),
    ActFrom(f64),
}

impl Input {
    fn give(self, session: &mut Session) {
        match self {
            Input::Sound(samples, time) => session.heard(&samples, time),
            Input::Louder(speaker, factor) => session.louder(speaker, factor),
            Input::ActFrom(ms) => session.act_from(ms),
        }
    }
}

/// Passes on what the microphone hears.
pub struct Ear(mpsc::Sender<Input>);

impl Ear {
    pub fn heard(&self, samples: Vec<f32>, now: f64) {
        let _ = self.0.send(Input::Sound(samples, now));
    }
}

/// How it is going, for the window.
#[derive(Default)]
struct Progress {
    found: AtomicBool,
    in_place: AtomicBool,
    failed: AtomicU32,
    torn: AtomicBool,
    deaf: AtomicBool,
    whereabouts: Mutex<Option<Whereabouts>>,
}

/// However the thread ends, nobody is to think that it still listens.
struct Ended(Arc<Progress>);

impl Drop for Ended {
    fn drop(&mut self) {
        self.0.torn.store(true, Ordering::Relaxed);
    }
}

/// A session on a thread of its own. Ends when dropped.
pub struct Listener {
    inputs: mpsc::Sender<Input>,
    moves: mpsc::Receiver<Move>,
    progress: Arc<Progress>,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl Listener {
    /// `begin` makes the session, which takes a moment.
    pub fn start(begin: impl FnOnce() -> Option<Session> + Send + 'static) -> (Self, Ear) {
        let (inputs, inbox) = mpsc::channel::<Input>();
        let (outbox, moves) = mpsc::channel();
        let (progress, stop) = (Arc::new(Progress::default()), Arc::new(AtomicBool::new(false)));
        let (report, stopping) = (progress.clone(), stop.clone());
        let work = move || {
            let ended = Ended(report);
            let report = &ended.0;
            let Some(mut session) = begin() else { return };
            while !stopping.load(Ordering::Relaxed) {
                match inbox.recv_timeout(Duration::from_millis(100)) {
                    Ok(input) => input.give(&mut session),
                    Err(RecvTimeoutError::Timeout) => {}
                    Err(RecvTimeoutError::Disconnected) => break,
                }
                // All of it before thinking, in case the computer was busy.
                inbox.try_iter().for_each(|input| input.give(&mut session));
                while let Some(change) = session.think() {
                    let _ = outbox.send(change);
                }
                report.found.store(session.follower().found(), Ordering::Relaxed);
                report.in_place.store(session.follower().all_in_place(), Ordering::Relaxed);
                report.failed.store(session.follower().failed(), Ordering::Relaxed);
                report.deaf.store(session.deaf(), Ordering::Relaxed);
                if let Some(whereabouts) = session.follower().whereabouts() {
                    *report.whereabouts.lock().unwrap() = Some(whereabouts);
                }
                report.torn.store(session.torn(), Ordering::Relaxed);
            }
        };
        let thread = std::thread::Builder::new().name("listener".into()).spawn(work).expect("a thread can be started");
        let ear = Ear(inputs.clone());
        (Self { inputs, moves, progress, stop, thread: Some(thread) }, ear)
    }

    pub fn moves(&self) -> impl Iterator<Item = Move> + '_ {
        self.moves.try_iter()
    }

    pub fn louder(&self, speaker: usize, factor: f64) {
        let _ = self.inputs.send(Input::Louder(speaker, factor));
    }

    pub fn act_from(&self, ms: f64) {
        let _ = self.inputs.send(Input::ActFrom(ms));
    }

    /// Whether the speakers have been recognised in what the microphone hears.
    pub fn found(&self) -> bool {
        self.progress.found.load(Ordering::Relaxed)
    }

    /// Whether every speaker has been heard where it should be for a while.
    pub fn all_in_place(&self) -> bool {
        self.progress.in_place.load(Ordering::Relaxed)
    }

    /// Whether the microphone gives nothing but zeros.
    pub fn deaf(&self) -> bool {
        self.progress.deaf.load(Ordering::Relaxed)
    }

    /// Where the speakers were when that was last known, to begin the next session with.
    pub fn whereabouts(&self) -> Option<Whereabouts> {
        self.progress.whereabouts.lock().unwrap().clone()
    }

    /// Suspicions in a row that did not prove right.
    pub fn failed(&self) -> u32 {
        self.progress.failed.load(Ordering::Relaxed)
    }

    pub fn torn(&self) -> bool {
        self.progress.torn.load(Ordering::Relaxed)
    }
}

impl Drop for Listener {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

#[cfg(test)]
mod tests {

    use super::*;
    use crate::calibrate::{delays, measure};
    use crate::live::Why;
    use crate::sim::{Rng, Room as Simulated, Speaker};

    const MICROPHONE_PPM: f64 = 45.0;

    fn three_brands() -> Vec<Speaker> {
        let echoes = |list: &[(f64, f64)]| list.iter().map(|(ms, gain)| (ms / 1000.0, *gain)).collect();
        vec![
            Speaker {
                hidden: 0.040,
                ppm: 80.0,
                misreported: 0.005,
                echoes: echoes(&[(4.1, 0.6), (11.3, 0.5), (23.0, 0.3), (37.7, 0.2)]),
                ..Speaker::default()
            },
            Speaker {
                hidden: 0.215,
                ppm: -60.0,
                rate: 44_100.0,
                reported: 0.12,
                level: 0.5,
                misreported: 0.006,
                echoes: echoes(&[(6.2, 0.9), (17.4, 0.6), (29.0, 0.35), (44.5, 0.2)]),
                ..Speaker::default()
            },
            Speaker {
                hidden: 0.330,
                level: 0.7,
                misreported: 0.004,
                echoes: echoes(&[(2.9, 0.4), (9.4, 0.7), (33.3, 0.3)]),
                ..Speaker::default()
            },
        ]
    }

    /// Something like music: chords that change, a melody, a bass, and a beat with noise in it.
    struct Band {
        rng: Rng,
        noise: f64,
        /// Techno instead, with this hi-hat.
        hat: Option<Vec<f64>>,
    }

    /// From one hi-hat in techno to the next.
    const SIXTEENTH: f64 = 0.104;

    impl Band {
        /// A machine plays: the same hi-hat and the same bass note again and again, and now and then a chord.
        fn techno(hat: &[f64], t: f64) -> [f32; 2] {
            let (count, since) = ((t / SIXTEENTH) as usize, t % SIXTEENTH);
            let hit = hat.get((since * RATE) as usize).copied().unwrap_or(0.0);
            let bass: f64 =
                (1..24).map(|k| (std::f64::consts::TAU * 55.0 * f64::from(k) * since).sin() / f64::from(k)).sum();
            let since_chord = t % (16.0 * SIXTEENTH);
            let root = [440.0, 392.0, 523.3, 587.3][count / 16 % 4];
            let chord: f64 = [1.0, 1.19, 1.5].iter().map(|k| (std::f64::consts::TAU * k * root * t).sin()).sum();
            let chord = 0.02 * chord * (-since_chord * 6.0).exp();
            let both = 0.3 * hit * [1.0, 0.7, 0.9, 0.7][count % 4] + 0.1 * bass * (-since * 12.0).exp();
            [(both + chord) as f32, (both + 0.7 * chord) as f32]
        }

        fn frame(&mut self, n: usize) -> [f32; 2] {
            let t = n as f64 / RATE;
            if let Some(hat) = &self.hat {
                return Self::techno(hat, t);
            }
            let tone =
                |hz: f64| (std::f64::consts::TAU * hz * t).sin() + 0.4 * (std::f64::consts::TAU * 3.0 * hz * t).sin();
            let bar = (t / 2.0) as usize;
            let root = [220.0, 174.6, 261.6, 196.0][bar % 4];
            let note = [2.0, 2.5, 3.0, 4.0, 3.0, 2.25, 5.0, 3.75][(t * 4.0) as usize * 5 % 8] * root;
            let since_beat = t % 0.5;
            self.noise = 0.35 * self.noise + (self.rng.uniform() - 0.5);
            let drum = (-since_beat * 28.0).exp() * self.noise;
            let chord = 0.05 * (tone(root) + tone(root * 1.26) + tone(root * 1.5));
            let melody = 0.09 * tone(note) * (-(t * 4.0 % 1.0) * 2.0).exp();
            [(chord + melody + 0.5 * drum) as f32, (chord + 0.6 * melody + 0.4 * drum) as f32]
        }
    }

    struct Evening {
        room: Simulated,
        band: Band,
        time: f64,
        pushed: usize,
        /// The music is paused.
        silent: bool,
        live_ms: Vec<f64>,
        lineup: LineUp,
        noise: f64,
        /// Where the microphone's next sample is from, and what it has not handed over yet.
        recorded: f64,
        waiting: Vec<(Vec<f32>, f64)>,
        /// Until then the computer is too busy to take the microphone's sound.
        busy_until: f64,
        /// So many seconds of the microphone's sound get lost next.
        loses: f64,
        /// How long the engine takes to pass on a move, and what it has yet to pass on.
        engine_seconds: f64,
        ordered: Vec<(f64, Move)>,
    }

    impl Evening {
        /// Speakers that have just been lined up, with music about to start.
        fn begin(speakers: Vec<Speaker>, seed: u64) -> Self {
            let _ = env_logger::try_init();
            let noise = 0.004;
            let mut room = Simulated::new(speakers, seed);
            room.run(8.0, |_, _, _| {});
            let plan = room.play_plan(8.5);
            let end = plan.end() as f64 / RATE + 1.0;
            room.run(end, |_, _, _| {});
            let recording = room.record(8.1, end - 0.4, MICROPHONE_PPM, noise);
            *room.shared.plan.lock().unwrap() = None;
            let played = room.chirps_played(&plan);
            let lags = measure(&plan, &room.chirps_intended(&plan), &recording);
            for (speaker, delay) in room.speakers.iter().zip(delays(&lags).expect("all are heard")) {
                speaker.1.set(delay as f32, 1.0, Default::default());
            }
            let ids = (0..room.speakers.len()).map(|i| i.to_string()).collect();
            let lineup = LineUp::new(ids, "mic".into(), plan, played, recording);
            let time = end.ceil();
            let start = (time * RATE) as usize - 48_000;
            room.shared.ring.restart_at(start as i64);
            room.remember = true;
            let mut evening = Self {
                live_ms: vec![0.0; room.speakers.len()],
                room,
                band: Band { rng: Rng::new(seed), noise: 0.0, hat: None },
                time,
                pushed: start,
                silent: false,
                lineup,
                noise,
                recorded: 0.0,
                waiting: vec![],
                busy_until: 0.0,
                loses: 0.0,
                engine_seconds: 0.0,
                ordered: vec![],
            };
            evening.play(time + 1.0);
            evening
        }

        /// The same, listened to for long enough that everybody is known to be in place.
        fn in_place(speakers: Vec<Speaker>, seed: u64) -> (Self, Session) {
            let mut evening = Self::begin(speakers, seed);
            let mut session = evening.session();
            for _ in 0..12 {
                assert_eq!(evening.listen(&mut session, 2.0), vec![], "nothing has happened yet");
                if session.follower().all_in_place() {
                    return (evening, session);
                }
            }
            panic!("the speakers were not recognised");
        }

        /// Music goes on until `until`, without anybody listening.
        fn play(&mut self, until: f64) {
            while self.pushed < (until * RATE) as usize + 24_000 {
                let [left, right] = if self.silent { [0.0; 2] } else { self.band.frame(self.pushed) };
                self.room.shared.ring.push(left, right);
                self.pushed += 1;
            }
            self.room.run(until, |_, _, _| {});
            self.time = until;
        }

        fn session_of(&mut self, which: &[usize]) -> Session {
            self.recorded = self.time - 0.3;
            self.waiting.clear();
            let learned = self.lineup.room().expect("the line-up worked");
            let controls = which.iter().map(|s| self.room.speakers[*s].1.clone()).collect();
            let corrected: Vec<f64> = which.iter().map(|s| self.live_ms[*s]).collect();
            Session::new(learned, which, controls, self.room.shared.clone(), RATE, 2.5, &corrected, self.time)
        }

        fn session(&mut self) -> Session {
            self.session_of(&(0..self.room.speakers.len()).collect::<Vec<_>>())
        }

        /// Play and listen for this long, following what the session says. Returns that.
        fn listen(&mut self, session: &mut Session, seconds: f64) -> Vec<(f64, Move)> {
            let mut moves = vec![];
            let until = self.time + seconds;
            while self.time < until - 0.01 {
                self.play(self.time + 0.25);
                self.recorded += std::mem::take(&mut self.loses);
                // Sound reaches the app a little after it was made.
                let heard = self.room.record(self.recorded, self.time - 0.3, MICROPHONE_PPM, self.noise);
                for block in heard.samples.chunks(960) {
                    self.recorded += block.len() as f64 / (RATE * (1.0 + MICROPHONE_PPM * 1e-6));
                    self.waiting.push((block.to_vec(), self.recorded + 0.03));
                }
                if self.time >= self.busy_until {
                    for (block, arrives) in std::mem::take(&mut self.waiting) {
                        session.heard(&block, arrives.max(self.busy_until));
                        while let Some(change) = session.think() {
                            println!("  {:.2} s: {change:?}", self.time);
                            self.ordered.push((self.time + self.engine_seconds, change));
                            moves.push((self.time, change));
                        }
                    }
                }
                for (_, change) in self.ordered.extract_if(.., |(due, _)| *due <= self.time) {
                    self.live_ms[change.speaker] += change.by_ms;
                    self.room.speakers[change.speaker].1.set_live(self.live_ms[change.speaker] as f32);
                }
            }
            moves
        }

        /// Whatever has happened: nobody was moved for good, and a real slip is still found.
        fn still_works(&mut self, session: &mut Session, who: usize) {
            let before = self.live_ms.clone();
            let moves = self.listen(session, 15.0);
            assert!(slipped(&moves).is_empty(), "{moves:?}");
            assert!(session.follower().all_in_place(), "after {:.0} s", self.time);
            self.room.speakers[who].0.hidden += 0.014;
            self.listen(session, 18.0);
            for (s, (now, before)) in self.live_ms.iter().zip(before).enumerate() {
                let wanted = if s == who { -14.0 } else { 0.0 };
                // Shortly after a stall it is not known better when a speaker plays what.
                assert!((now - before - wanted).abs() < 2.0, "{:?}", self.live_ms);
            }
        }
    }

    /// The two speakers that are always there.
    fn two_brands() -> Vec<Speaker> {
        three_brands()[..2].to_vec()
    }

    fn slipped(moves: &[(f64, Move)]) -> Vec<&(f64, Move)> {
        moves.iter().filter(|(_, m)| m.why == Why::Slipped).collect()
    }

    fn slips(speakers: Vec<Speaker>, who: usize, slip_ms: f64) {
        let (mut evening, mut session) = Evening::in_place(speakers, 20 + who as u64);
        let start = evening.time;
        evening.room.speakers[who].0.hidden += slip_ms / 1000.0;
        let moves = evening.listen(&mut session, 18.0);
        assert!(moves.iter().all(|(_, m)| m.speaker == who && m.why != Why::Undo), "{moves:?}");
        assert!((evening.live_ms[who] + slip_ms).abs() < 1.0, "corrected by {} ms", evening.live_ms[who]);
        let took = slipped(&moves)[0].0 - start;
        println!("  put right after {took:.1} s");
        assert!(took < 12.0);
    }

    #[test]
    fn a_speaker_that_slips_is_put_back_and_the_others_are_left_alone() {
        slips(three_brands(), 1, 14.0);
        slips(two_brands(), 1, -21.0);
    }

    #[test]
    fn large_and_small_slips_are_put_back() {
        slips(three_brands(), 0, -38.0);
        slips(three_brands(), 2, 6.0);
        slips(two_brands(), 0, 9.0);
    }

    #[test]
    fn earlier_corrections_are_remembered_and_a_slip_in_between_is_found() {
        let mut evening = Evening::begin(three_brands(), 41);
        // It slipped and was corrected, then the music stopped and started again.
        evening.room.speakers[1].0.hidden += 0.018;
        evening.live_ms[1] = -18.0;
        evening.room.speakers[1].1.set_live(-18.0);
        evening.play(evening.time + 2.0);
        let mut session = evening.session();
        assert_eq!(evening.listen(&mut session, 12.0), vec![], "it is where it belongs");
        // Another one reconnected during a break, and lags differently now.
        evening.room.speakers[2].0.hidden += 0.047;
        evening.play(evening.time + 2.0);
        let mut before = session.follower().whereabouts().unwrap();
        before.late_ms[2] = None;
        let mut session = evening.session();
        session.expect(before);
        let moves = evening.listen(&mut session, 20.0);
        assert!(moves.iter().all(|(_, m)| m.speaker == 2 && m.why != Why::Undo), "{moves:?}");
        assert!((evening.live_ms[2] + 47.0).abs() < 1.0, "corrected by {} ms", evening.live_ms[2]);
    }

    #[test]
    fn very_large_corrections_do_not_end_it() {
        let mut evening = Evening::begin(three_brands(), 42);
        evening.live_ms = vec![-140.0, -400.0, 0.0];
        let mut session = evening.session();
        evening.listen(&mut session, 8.0);
    }

    #[test]
    fn what_moves_all_speakers_alike_is_no_slip() {
        let (mut evening, mut session) = Evening::in_place(three_brands(), 31);
        evening.room.speakers.iter_mut().for_each(|s| s.0.hidden += 0.012);
        assert_eq!(evening.listen(&mut session, 16.0), vec![]);
    }

    /// Soon after, only one of them can be made out.
    #[test]
    fn nor_is_it_when_the_others_can_hardly_be_heard_any_more() {
        let mut speakers = three_brands();
        speakers[0].level = 1.0;
        speakers[1..].iter_mut().for_each(|s| s.level = 0.2);
        let mut evening = Evening::begin(speakers, 33);
        let mut session = evening.session();
        evening.listen(&mut session, 25.0);
        evening.room.speakers.iter_mut().for_each(|s| s.0.hidden -= 0.023);
        let mut moves = evening.listen(&mut session, 5.0);
        evening.room.speakers[1..].iter_mut().for_each(|s| s.0.level *= 0.1);
        moves.extend(evening.listen(&mut session, 50.0));
        assert!(moves.iter().all(|(_, m)| m.by_ms.abs() < 3.0), "{moves:?}");
    }

    #[test]
    fn hand_trims_and_louder_speakers_are_no_slips_either() {
        let (mut evening, mut session) = Evening::in_place(three_brands(), 32);
        let lineup = &evening.lineup;
        let intended = evening.room.chirps_intended(&lineup.plan);
        let delay = delays(&measure(&lineup.plan, &intended, &lineup.recording));
        evening.room.speakers[0].1.set(delay.unwrap()[0] as f32 + 9.0, 1.0, Default::default());
        assert_eq!(evening.listen(&mut session, 10.0), vec![], "somebody wants it like this");
        evening.room.speakers[2].0.level *= 0.6;
        session.louder(2, 0.6);
        assert_eq!(evening.listen(&mut session, 10.0), vec![]);
    }

    fn turned_up(speakers: Vec<Speaker>, who: usize, by: f64) {
        let (mut evening, mut session) = Evening::in_place(speakers, 60 + who as u64);
        evening.room.speakers[who].0.level *= by;
        let moves = evening.listen(&mut session, 25.0);
        assert!(slipped(&moves).is_empty(), "{moves:?}");
        evening.still_works(&mut session, 0);
    }

    #[test]
    fn a_speaker_turned_up_with_its_own_buttons_has_not_slipped() {
        turned_up(three_brands(), 0, 3.0);
        turned_up(two_brands(), 1, 3.0);
    }

    #[test]
    fn nor_has_another_that_is_turned_up_or_down() {
        turned_up(three_brands(), 2, 3.0);
        turned_up(two_brands(), 0, 0.4);
    }

    #[test]
    fn a_volume_that_does_what_nobody_expects_does_no_harm() {
        let (mut evening, mut session) = Evening::in_place(three_brands(), 63);
        // The system says eight times as loud, but it is not.
        session.louder(1, 8.0);
        evening.room.speakers[1].0.level *= 2.5;
        let moves = evening.listen(&mut session, 25.0);
        assert!(slipped(&moves).is_empty(), "{moves:?}");
        assert!(session.follower().all_in_place());
        // A slip may not be clear enough now, but then nobody is moved.
        evening.room.speakers[2].0.hidden += 0.014;
        evening.listen(&mut session, 30.0);
        let [first, second, third] = evening.live_ms[..] else { unreachable!() };
        assert!(first == 0.0 && second == 0.0, "{:?}", evening.live_ms);
        assert!(third.abs() < 2.0 || (third + 14.0).abs() < 2.0, "{third}");
    }

    /// The device stops for a moment and says so. The renderer makes up for it by itself.
    fn stalls(speakers: Vec<Speaker>, who: usize, by_ms: f64) {
        let (mut evening, mut session) = Evening::in_place(speakers, 70 + who as u64);
        evening.room.speakers[who].0.reported += by_ms / 1000.0;
        let moves = evening.listen(&mut session, 15.0);
        assert!(slipped(&moves).is_empty(), "{by_ms} ms: {moves:?}");
        evening.still_works(&mut session, who);
    }

    #[test]
    fn a_device_that_stalls_is_not_moved_the_wrong_way() {
        stalls(three_brands(), 0, 15.0);
        stalls(two_brands(), 1, 25.0);
    }

    #[test]
    fn nor_is_one_that_stalls_briefly_or_long() {
        stalls(three_brands(), 1, 10.0);
        stalls(three_brands(), 2, 90.0);
        stalls(two_brands(), 0, 5.0);
    }

    fn pauses(speakers: Vec<Speaker>, seconds: &[f64]) {
        let (mut evening, mut session) = Evening::in_place(speakers, 80);
        for pause in seconds {
            println!("pause of {pause} s");
            evening.silent = true;
            evening.listen(&mut session, *pause);
            evening.silent = false;
            evening.still_works(&mut session, 1);
        }
    }

    #[test]
    fn a_pause_does_not_confuse_it() {
        pauses(three_brands(), &[4.75, 5.0, 9.25]);
    }

    #[test]
    fn nor_with_two_speakers() {
        pauses(two_brands(), &[1.0, 6.25, 8.5]);
    }

    #[test]
    fn music_may_begin_later() {
        for wait in [6.0, 8.25] {
            let mut evening = Evening::begin(three_brands(), 81);
            evening.silent = true;
            evening.play(evening.time + 2.0);
            let mut session = evening.session();
            assert_eq!(evening.listen(&mut session, wait), vec![]);
            assert!(!session.follower().found(), "there was nothing to hear");
            evening.silent = false;
            evening.still_works(&mut session, 0);
        }
    }

    #[test]
    fn sound_that_arrives_all_at_once_is_not_lost() {
        let (mut evening, mut session) = Evening::in_place(three_brands(), 90);
        for busy in [0.6, 1.2, 2.1] {
            evening.busy_until = evening.time + busy;
            evening.still_works(&mut session, 2);
        }
    }

    #[test]
    fn a_move_counts_only_once_it_was_made() {
        let (mut evening, mut session) = Evening::in_place(two_brands(), 91);
        evening.engine_seconds = 3.0;
        evening.room.speakers[1].0.hidden += 0.014;
        let moves = evening.listen(&mut session, 30.0);
        let [(tried, trial), (corrected, slip), ..] = moves[..] else { panic!("{moves:?}") };
        assert_eq!((trial.why, slip.why), (Why::Trial, Why::Slipped));
        assert!(corrected - tried > 5.0, "nobody could have heard the trial yet: {moves:?}");
        assert!((evening.live_ms[1] + 14.0).abs() < 1.0, "{:?}", evening.live_ms);
    }

    #[test]
    fn two_stalls_in_a_row_are_not_corrected_the_wrong_way() {
        let (mut evening, mut session) = Evening::in_place(three_brands(), 97);
        for by in [0.02, 0.01] {
            evening.room.speakers[0].0.reported += by;
            let moves = evening.listen(&mut session, 6.0);
            assert!(slipped(&moves).is_empty(), "{moves:?}");
        }
        let moves = evening.listen(&mut session, 25.0);
        assert!(slipped(&moves).is_empty(), "{moves:?}");
        evening.still_works(&mut session, 0);
    }

    #[test]
    fn a_microphone_that_keeps_losing_sound_ends_it() {
        let (_, mut session) = Evening::in_place(two_brands(), 98);
        let begin = session.zero + 30.0;
        for n in 0..1000 {
            // 30 ms are lost every 0.6 s.
            let lost = (n / 30) as f64 * 0.03;
            session.heard(&[0.01; 960], begin + n as f64 * 0.02 + lost);
            for speaker in &mut session.speakers {
                speaker.until = begin + n as f64 * 0.02 + lost;
            }
            session.think();
        }
        assert!(session.torn());
    }

    #[test]
    fn a_speaker_that_creeps_away_is_brought_back_unnoticed() {
        for (speakers, who, noise) in [(two_brands(), 0, 0.03), (three_brands(), 1, 0.01)] {
            let (mut evening, mut session) = Evening::in_place(speakers, 110 + who as u64);
            evening.noise = noise;
            let mut moves = vec![];
            for _ in 0..70 {
                // By 5.6 ms in a bit more than a minute.
                evening.room.speakers[who].0.hidden += 8e-5;
                moves.extend(evening.listen(&mut session, 1.0));
            }
            moves.extend(evening.listen(&mut session, 40.0));
            assert!(moves.iter().all(|(_, m)| m.why == Why::Crept && m.by_ms.abs() < 1.6), "{moves:?}");
            // Whether it is brought back or another follows it is all the same.
            let late = |s: usize| evening.live_ms[s] + if s == who { 5.6 } else { 0.0 };
            for other in (0..evening.live_ms.len()).filter(|s| *s != who) {
                assert!((late(who) - late(other)).abs() < 3.0, "corrected by {:?} ms", evening.live_ms);
            }
        }
    }

    /// Moved by a sixteenth note, techno sounds nearly the same.
    fn a_strict_beat(seed: u64) {
        let mut evening = Evening::begin(three_brands(), seed);
        let mut rng = Rng::new(seed);
        let hat = (0..2_400).map(|i| (rng.uniform() - 0.5) * (-f64::from(i) / 700.0).exp()).collect();
        evening.band.hat = Some(hat);
        let mut session = evening.session();
        evening.listen(&mut session, 25.0);
        // Nobody is exactly in place all the time, and it is loud in the room.
        for (noise, who, by_ms) in [
            (0.05, 0, 0.5),
            (0.1, 0, -0.5),
            (0.05, 1, 0.7),
            (0.1, 1, -0.7),
            (0.2, 2, 0.5),
            (0.05, 2, -0.5),
            (0.1, 0, -0.7),
        ] {
            evening.noise = noise;
            evening.room.speakers[who].0.hidden += by_ms / 1000.0;
            let moves = evening.listen(&mut session, 7.0);
            assert!(moves.iter().all(|(_, m)| m.by_ms.abs() < 3.0), "noise {noise}: {moves:?}");
        }
    }

    #[test]
    fn a_strict_beat_does_not_move_anybody_by_a_note() {
        a_strict_beat(162);
    }

    /// Two speakers in place, the first of them so quiet that it is hardly heard.
    fn hardly_heard(level: f64, noise: f64, seed: u64) -> (Evening, Session) {
        let mut speakers = two_brands();
        speakers[0].level = level;
        speakers[1].level = 1.0;
        let mut evening = Evening::begin(speakers, seed);
        evening.noise = noise;
        let mut session = evening.session();
        evening.listen(&mut session, 25.0);
        (evening, session)
    }

    /// After how many seconds the second speaker is put right, which is off by `slip_ms`. Now and then something
    /// else happens meanwhile.
    fn put_right(
        evening: &mut Evening,
        session: &mut Session,
        slip_ms: f64,
        meanwhile: impl Fn(&mut Evening, usize),
    ) -> f64 {
        let start = evening.time;
        for second in 0..120 {
            meanwhile(evening, second);
            evening.listen(session, 1.0);
            if (evening.live_ms[1] + slip_ms - evening.live_ms[0]).abs() < 3.0 {
                println!("put right after {:.0} s", evening.time - start);
                return evening.time - start;
            }
        }
        panic!("not corrected: {:?}", evening.live_ms);
    }

    /// As it was with two real speakers: "one is 40 ms early" and "both are 40 ms early" are almost the same when hardly
    /// anything is heard of the other.
    #[test]
    fn a_slip_is_made_good_although_the_other_speaker_is_hardly_heard() {
        for (seed, level, noise) in [(150, 0.12, 0.02), (151, 0.08, 0.02), (152, 0.12, 0.05), (153, 0.2, 0.08)] {
            let (mut evening, mut session) = hardly_heard(level, noise, seed);
            evening.room.speakers[1].0.hidden -= 0.040;
            assert!(put_right(&mut evening, &mut session, -40.0, |_, _| ()) < 60.0);
        }
    }

    #[test]
    fn nor_does_it_matter_that_it_is_a_smaller_one() {
        let (mut evening, mut session) = hardly_heard(0.12, 0.02, 1);
        evening.room.speakers[1].0.hidden -= 0.015;
        put_right(&mut evening, &mut session, -15.0, |_, _| ());
    }

    /// Guests arrive: it gets louder in the room and stays so.
    #[test]
    fn a_slip_is_found_although_it_got_louder_in_the_room() {
        let (mut evening, mut session) = hardly_heard(0.5, 0.004, 172);
        evening.noise = 0.2;
        let moves = evening.listen(&mut session, 20.0);
        assert!(slipped(&moves).is_empty(), "{moves:?}");
        evening.room.speakers[1].0.hidden -= 0.040;
        put_right(&mut evening, &mut session, -40.0, |_, _| ());
    }

    /// It is so loud for a minute that nothing can be made out.
    #[test]
    fn a_slip_is_found_once_it_is_quieter_again() {
        let (mut evening, mut session) = hardly_heard(0.2, 0.02, 4);
        evening.noise = 1.0;
        evening.room.speakers[1].0.hidden -= 0.040;
        put_right(&mut evening, &mut session, -40.0, |evening, second| {
            if second == 55 {
                evening.noise = 0.02;
            }
        });
    }

    /// The microphone loses a little sound again and again.
    #[test]
    fn a_slip_is_found_although_the_microphone_hiccups() {
        let (mut evening, mut session) = hardly_heard(0.15, 0.02, 52);
        evening.loses = 0.012;
        evening.listen(&mut session, 5.0);
        evening.room.speakers[1].0.hidden -= 0.040;
        put_right(&mut evening, &mut session, -40.0, |evening, second| {
            if second % 25 == 24 {
                evening.loses = 0.012;
            }
        });
    }

    /// All speakers seem to be early then.
    #[test]
    fn lost_sound_is_no_slip() {
        for loses in [0.005, 0.008, 0.011, 0.030] {
            let (mut evening, mut session) = hardly_heard(0.12, 0.02, 3);
            evening.loses = loses;
            let moves = evening.listen(&mut session, 60.0);
            assert!(moves.iter().all(|(_, m)| m.by_ms.abs() < 3.0), "{loses} s: {moves:?}");
        }
    }

    #[test]
    fn a_very_quiet_speaker_is_not_pushed_away() {
        for seed in [303, 304] {
            let mut speakers = two_brands();
            speakers[1].level *= 0.3;
            let mut evening = Evening::begin(speakers, seed);
            let mut session = evening.session();
            session.act_from(3.0);
            for _ in 0..110 {
                evening.listen(&mut session, 1.0);
                let apart = evening.live_ms[1] - evening.live_ms[0];
                // It may be mistaken by a little, but not again and again.
                assert!(apart.abs() < 5.0, "nothing has happened, but they are {apart} ms apart at {} s", evening.time);
            }
        }
    }

    /// The music stops, and goes on later.
    fn begins_again(evening: &mut Evening, session: Session, gone: Option<usize>) -> (Session, f64) {
        let mut before = session.follower().whereabouts().expect("they were found");
        if let Some(who) = gone {
            before.late_ms[who] = None;
        }
        evening.play(evening.time + 3.0);
        let mut session = evening.session();
        session.expect(before);
        for seconds in 1..=20 {
            assert!(evening.listen(&mut session, 1.0).is_empty(), "nobody has moved");
            if session.follower().found() {
                return (session, f64::from(seconds));
            }
        }
        panic!("the speakers were not recognised");
    }

    #[test]
    fn a_session_begins_where_the_last_one_ended() {
        let (mut evening, mut session) = Evening::in_place(two_brands(), 120);
        // Not enough to be corrected, and too much to be found where the line-up had it.
        evening.room.speakers[0].0.hidden += 0.0017;
        assert!(evening.listen(&mut session, 20.0).is_empty());
        let (mut session, seconds) = begins_again(&mut evening, session, None);
        println!("recognised after {seconds} s");
        assert!(seconds < 8.0);
        evening.still_works(&mut session, 1);
    }

    #[test]
    fn a_speaker_that_reconnected_is_put_right() {
        for (speakers, by) in [(two_brands(), 0.041), (three_brands(), -0.027)] {
            let (mut evening, session) = Evening::in_place(speakers, 130);
            // It lags differently, and nothing is left of earlier corrections.
            evening.room.speakers[1].0.hidden += by;
            let (mut session, _) = begins_again(&mut evening, session, Some(1));
            assert_eq!(session.follower().whereabouts().map(|w| w.late_ms[1]), Some(None), "it can be anywhere");
            let moves = evening.listen(&mut session, 25.0);
            assert!(moves.iter().all(|(_, m)| m.speaker == 1 && m.why != Why::Undo), "{moves:?}");
            assert!((evening.live_ms[1] + by * 1000.0).abs() < 1.5, "corrected by {} ms", evening.live_ms[1]);
        }
    }

    #[test]
    fn all_may_have_reconnected() {
        let (mut evening, session) = Evening::in_place(two_brands(), 140);
        let mut before = session.follower().whereabouts().unwrap();
        before.late_ms = vec![None, None];
        evening.room.speakers[0].0.hidden += 0.005;
        evening.room.speakers[1].0.hidden -= 0.018;
        let mut session = evening.session();
        session.expect(before);
        evening.listen(&mut session, 40.0);
        let apart = evening.live_ms[0] + 5.0 - (evening.live_ms[1] - 18.0);
        assert!(apart.abs() < 1.5, "{apart} ms apart: {:?}", evening.live_ms);
        assert!(session.follower().all_in_place());
    }

    #[test]
    fn a_speaker_that_comes_back_where_it_was_is_known_again() {
        let (mut evening, session) = Evening::in_place(three_brands(), 141);
        let (mut session, _) = begins_again(&mut evening, session, Some(2));
        assert!(!session.follower().all_in_place(), "it can be anywhere");
        let moves = evening.listen(&mut session, 25.0);
        assert!(moves.is_empty(), "{moves:?}");
        assert!(session.follower().all_in_place());
        assert!(session.follower().whereabouts().unwrap().late_ms[2].is_some());
    }

    #[test]
    fn nobody_is_called_in_place_who_is_elsewhere() {
        // As with a real microphone, that hears little of the music.
        for seed in [140, 142] {
            let (mut evening, session) = Evening::in_place(two_brands(), seed);
            evening.noise = 0.15;
            evening.room.speakers[1].0.hidden += 0.041;
            let mut before = session.follower().whereabouts().unwrap();
            before.late_ms[1] = None;
            let mut session = evening.session();
            session.expect(before);
            for _ in 0..60 {
                evening.listen(&mut session, 1.0);
                let apart = (evening.live_ms[1] + 41.0 - evening.live_ms[0]).abs();
                assert!(apart < 3.0 || !session.follower().all_in_place(), "{apart} ms apart at {} s", evening.time);
            }
        }
    }

    #[test]
    fn a_dead_microphone_is_noticed() {
        let (mut evening, mut session) = Evening::in_place(two_brands(), 143);
        assert!(!session.deaf());
        for n in 0..600 {
            session.heard(&[0.0; 960], evening.time + n as f64 * 0.02);
        }
        assert!(session.deaf());
        evening.time += 12.0;
        session.heard(&[0.001; 960], evening.time + 0.02);
        assert!(!session.deaf());
    }

    #[test]
    fn speakers_that_all_shake_for_a_moment_are_left_alone() {
        for seed in [95, 96] {
            let mut evening = Evening::begin(three_brands(), seed);
            let mut session = evening.session();
            evening.listen(&mut session, 6.0);
            for by in [0.004, -0.004] {
                for who in [0, 2, 1] {
                    evening.room.speakers[who].0.hidden += by;
                    evening.listen(&mut session, 0.5);
                }
                evening.listen(&mut session, 1.5);
            }
            let moves = evening.listen(&mut session, 20.0);
            assert!(evening.live_ms.iter().all(|ms| ms.abs() < 1.5), "{moves:?}");
        }
    }

    #[test]
    fn a_move_that_is_never_made_is_given_up() {
        let (mut evening, mut session) = Evening::in_place(two_brands(), 91);
        evening.engine_seconds = 7.0;
        evening.room.speakers[1].0.hidden += 0.014;
        let moves = evening.listen(&mut session, 16.0);
        let whys: Vec<Why> = moves.iter().map(|(_, m)| m.why).collect();
        assert!(whys.starts_with(&[Why::Trial, Why::Undo]), "{moves:?}");
        // Once the engine is well again, all is as if nothing had been.
        evening.engine_seconds = 0.0;
        evening.listen(&mut session, 45.0);
        // Of two speakers it does not matter which is moved.
        assert!((evening.live_ms[1] - evening.live_ms[0] + 14.0).abs() < 1.0, "{:?}", evening.live_ms);
    }

    #[test]
    fn a_speaker_that_has_gone_ends_it() {
        let (mut evening, mut session) = Evening::in_place(three_brands(), 92);
        evening.room.speakers[1].0.gone = true;
        evening.listen(&mut session, 8.0);
        assert!(session.torn());
    }

    /// Two are followed and a third plays along, too quiet to matter.
    #[test]
    fn a_quiet_stranger_does_no_harm() {
        let mut evening = Evening::begin(three_brands(), 93);
        evening.room.speakers[2].0.level = 0.03;
        let mut session = evening.session_of(&[0, 1]);
        evening.still_works(&mut session, 1);
    }
}
