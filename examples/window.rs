//! Opens the window with made-up speakers, to look at it and click through it. Nothing is played, recorded or
//! connected, and no settings are read or saved.
//!
//! `cargo run --example window -- [playing | first | none | trouble | many] [dark | light]`

use std::time::{Duration, Instant};

use eframe::egui::{self, Theme, ViewportBuilder};
use syncly::audio::Device;
use syncly::config::{self, Change};
use syncly::engine::{Command, INAUDIBLE, Notice, Source, SpeakerView, State, Timing, Together, View};
use syncly::ui::{Panel, set_style};

const SETTLE_SECONDS: f32 = 1.5;
const LISTEN_SECONDS: f32 = 4.5;
const CONNECT_SECONDS: f32 = 1.3;
/// How long a speaker that came back takes to find its place in the music.
const FIND_SECONDS: f32 = 5.0;
/// What each speaker is held back by once lined up.
const DELAYS: [f32; 8] = [0.0, 138.0, 66.0, 91.0, 24.0, 173.0, 57.0, 212.0];

fn main() -> eframe::Result {
    let words: Vec<String> = std::env::args().skip(1).collect();
    let is = |word: &str| words.iter().any(|w| w == word);
    let scenes = ["playing", "first", "none", "trouble", "many"];
    if let Some(word) = words.iter().find(|w| !scenes.contains(&w.as_str()) && *w != "dark" && *w != "light") {
        eprintln!("\"{word}\" is not known. Choose one of {}, and dark or light", scenes.join(", "));
        std::process::exit(2);
    }
    let scene = scenes.into_iter().find(|scene| is(scene)).unwrap_or("playing");
    let theme = if is("dark") { Some(Theme::Dark) } else { is("light").then_some(Theme::Light) };
    let viewport = ViewportBuilder::default()
        .with_app_id("syncly-example")
        .with_inner_size([920.0, 536.0])
        .with_min_inner_size([420.0, 400.0]);
    let show = move |cc: &eframe::CreationContext| {
        set_style(&cc.egui_ctx);
        if let Some(theme) = theme {
            cc.egui_ctx.set_theme(theme);
        }
        Ok(Box::new(Example { panel: Panel::default(), pretend: Pretend::new(scene) }) as Box<dyn eframe::App>)
    };
    eframe::run_native(
        "Syncly (made-up speakers)",
        eframe::NativeOptions { viewport, ..Default::default() },
        Box::new(show),
    )
}

struct Example {
    panel: Panel,
    pretend: Pretend,
}

impl eframe::App for Example {
    fn ui(&mut self, ui: &mut egui::Ui, _: &mut eframe::Frame) {
        self.pretend.go_on();
        for command in self.panel.draw(ui, self.pretend.view.clone()) {
            self.pretend.handle(command);
        }
        ui.ctx().request_repaint_after(Duration::from_millis(100));
    }
}

/// Answers like the engine would, but only changes what is shown.
struct Pretend {
    view: View,
    began: Instant,
    measuring_since: Option<Instant>,
    started: Option<Instant>,
    /// When each speaker was turned on.
    turned_on: Vec<Option<Instant>>,
    /// Which speakers have been lined up, and can find their place again.
    known: Vec<bool>,
    put_back: Option<String>,
}

impl Pretend {
    fn new(scene: &str) -> Self {
        let names = [
            "Bose SoundLink Mini",
            "JBL Flip 6",
            "Sony SRS-XB100",
            "Marshall Emberton II",
            "Xiaomi Sound Pocket",
            "Beoplay A1",
            "Harman Kardon Onyx",
        ];
        let count = match scene {
            "none" => 0,
            "many" => names.len(),
            _ => 3,
        };
        let lined_up = scene != "first";
        let mut speakers: Vec<_> = (0..count)
            .map(|i| {
                let volume = [0.72, 0.64, 0.55, 0.48, 0.81, 0.35, 0.66][i];
                let delay_ms = if lined_up { DELAYS[i] } else { 0.0 };
                let settings =
                    config::Speaker { name: names[i].into(), enabled: true, volume, delay_ms, ..Default::default() };
                let timing = if lined_up { Timing::Measured } else { Timing::Unknown };
                speaker(settings, true, State::Ready, timing)
            })
            .collect();
        if scene == "trouble" {
            speakers[0].muted = true;
            (speakers[1].state, speakers[1].timing) = (State::Away, Timing::Unknown);
            let why = "It does not accept sound. Another device may be playing on it";
            (speakers[2].state, speakers[2].timing) = (State::Failed(why.into()), Timing::Unknown);
        }
        let own = config::Speaker { name: "Built-in Audio".into(), volume: 0.6, ..Default::default() };
        speakers.push(speaker(own, false, State::Off, Timing::Unknown));

        let microphone =
            |name: &str| Device { id: name.into(), name: name.into(), bluetooth: false, volume: None, direct: false };
        let mut view = View { ..View::default() };
        view.microphones = vec![microphone("Built-in Microphone"), microphone("USB Microphone")];
        view.microphone = Some("Built-in Microphone".into());
        view.source = (!matches!(scene, "none" | "first")).then_some(Source::Computer);
        view.preferences.live_sync = true;
        let known = speakers.iter().map(|s| s.timing == Timing::Measured).collect();
        let turned_on = vec![None; speakers.len()];
        view.speakers = speakers;
        let mut pretend = Self {
            view,
            began: Instant::now(),
            measuring_since: None,
            started: None,
            turned_on,
            known,
            put_back: None,
        };
        pretend.go_on();
        pretend
    }

    fn handle(&mut self, command: Command) {
        self.view.handled += 1;
        match command {
            Command::Change(id, change) => self.change(&id, change),
            Command::Play(source) => {
                self.view.source = source;
                self.view.notice = None;
                self.started = (source == Some(Source::Computer)).then(Instant::now);
            }
            Command::Measure => {
                self.view.notice = self.too_quiet().map(|text| Notice::new(&text, true, false));
                if self.view.notice.is_none() {
                    self.measuring_since = Some(Instant::now());
                }
            }
            Command::CancelMeasuring => self.measuring_since = None,
            Command::Microphone(id) => self.view.microphone = Some(id),
            Command::Prefer(preferences) => self.view.preferences = preferences,
            Command::Quit => {}
        }
        self.go_on();
    }

    fn change(&mut self, id: &str, change: Change) {
        let own_volume = self.view.preferences.own_volume;
        let Some(i) = self.view.speakers.iter().position(|s| s.id == id) else { return };
        let speaker = &mut self.view.speakers[i];
        speaker.settings.change(change);
        match change {
            Change::Enabled(true) => {
                (speaker.state, speaker.timing) = (State::Starting, Timing::Unknown);
                self.turned_on[i] = Some(Instant::now());
                self.view.notice = None;
            }
            Change::Enabled(false) => {
                (speaker.state, speaker.timing, speaker.muted) = (State::Off, Timing::Unknown, false);
                if self.measuring_since.take().is_some() {
                    let text = "Lining up was stopped because a speaker was turned off";
                    self.view.notice = Some(Notice::new(text, false, false));
                }
            }
            Change::Volume(_) => {
                speaker.muted &= !own_volume;
                self.view.notice.take_if(|n| n.problem);
            }
            _ => {}
        }
    }

    fn too_quiet(&self) -> Option<String> {
        let preferences = self.view.preferences;
        if !preferences.check_volume {
            return None;
        }
        self.to_line_up().find_map(|s| {
            let config::Speaker { name, volume, .. } = &s.settings;
            if s.muted {
                Some(format!("{name} is muted. Move its volume slider, then line up again"))
            } else if preferences.own_volume && *volume < INAUDIBLE {
                Some(format!("{name} is turned down too far for the microphone. Turn it up, then line up again"))
            } else {
                None
            }
        })
    }

    fn to_line_up(&self) -> impl Iterator<Item = &SpeakerView> {
        self.view.speakers.iter().filter(|s| s.state == State::Ready && s.settings.line_up)
    }

    /// Lets time pass.
    fn go_on(&mut self) {
        let seconds = |when: Instant| when.elapsed().as_secs_f32();
        self.view.waiting = self.started.is_some_and(|when| seconds(when) < 0.7);
        for (i, speaker) in self.view.speakers.iter_mut().enumerate() {
            let Some(when) = self.turned_on[i] else { continue };
            if speaker.state == State::Starting && seconds(when) > CONNECT_SECONDS {
                speaker.state = State::Ready;
            }
            let finds = self.known[i] && self.view.preferences.live_sync && speaker.timing == Timing::Unknown;
            speaker.finding = speaker.state == State::Ready && finds;
            if speaker.finding && self.view.source.is_some() && seconds(when) > FIND_SECONDS {
                (speaker.timing, speaker.finding) = (Timing::Measured, false);
                self.put_back = Some(speaker.settings.name.clone());
            }
        }
        self.measure();
        let time = seconds(self.began);
        self.view.level = match self.view.source {
            Some(Source::Computer) if !self.view.waiting && self.measuring_since.is_none() => {
                let beat = (-(time % 0.517) / 0.19).exp();
                (0.32 + 0.42 * beat + 0.12 * (time * 1.2).sin() + 0.08 * (time * 4.7).sin()).max(0.0).powi(2)
            }
            _ => 0.0,
        };
        self.view.live = self.live();
    }

    fn measure(&mut self) {
        self.view.measuring = self.measuring_since.map(|when| {
            let time = when.elapsed().as_secs_f32();
            if time < SETTLE_SECONDS {
                ("Letting the speakers settle".to_owned(), time / SETTLE_SECONDS)
            } else {
                let share = ((time - SETTLE_SECONDS) / LISTEN_SECONDS).min(1.0);
                ("Listening to each speaker. Keep quiet".to_owned(), share)
            }
        });
        // They chirp in turn, five times round.
        let taking_part = self.to_line_up().count().max(1);
        let turn = self.measuring_since.map(|when| when.elapsed().as_secs_f32() - SETTLE_SECONDS).filter(|t| *t >= 0.0);
        let turn = turn.map(|time| (time / LISTEN_SECONDS * (5 * taking_part) as f32) as usize % taking_part);
        let ready = |s: &SpeakerView| s.state == State::Ready && s.settings.line_up;
        self.view.speakers.iter_mut().for_each(|s| s.chirping = false);
        if let Some(speaker) = turn.and_then(|turn| self.view.speakers.iter_mut().filter(|s| ready(s)).nth(turn)) {
            speaker.chirping = true;
        }
        let listened =
            self.view.measuring.as_ref().is_some_and(|(text, share)| text.starts_with("Li") && *share == 1.0);
        if !listened {
            return;
        }
        (self.view.measuring, self.measuring_since, self.put_back) = (None, None, None);
        let takes_part = |s: &SpeakerView| s.state == State::Ready && s.settings.line_up;
        let delays = self.view.speakers.iter().zip(DELAYS).filter(|(s, _)| takes_part(s)).map(|(_, delay)| delay);
        let least = delays.clone().fold(f32::INFINITY, f32::min);
        let apart = delays.clone().fold(0.0, f32::max) - least;
        let count = delays.count();
        for (i, speaker) in self.view.speakers.iter_mut().enumerate().filter(|(_, s)| takes_part(s)) {
            speaker.settings.delay_ms = DELAYS[i] - least;
            (speaker.timing, speaker.finding, speaker.chirping) = (Timing::Measured, false, false);
            self.known[i] = true;
        }
        let who = if count == 2 { "Both".to_owned() } else { format!("All {count}") };
        let text = format!("{who} speakers are lined up. They were {apart:.0} ms apart.");
        self.view.notice = Some(Notice::new(&text, false, true));
    }

    fn live(&self) -> Option<(String, Together)> {
        use Together::{Fine, Problem};
        let says = |text: &str, how| Some((text.to_owned(), how));
        let count = self.to_line_up().filter(|s| s.timing == Timing::Measured).count();
        if !self.view.preferences.live_sync {
            None
        } else if !self.known.contains(&true) {
            says("Line the speakers up once, then this begins by itself", Fine)
        } else if self.to_line_up().any(|s| s.timing == Timing::Unknown && !s.finding) {
            says("Line up again to include the new speaker", Problem)
        } else if count < 2 {
            says("Needs two of the speakers that were lined up", Fine)
        } else if self.view.source.is_none() {
            says("Begins when you press Start and play something", Fine)
        } else {
            let put_back = self.put_back.as_ref();
            let news = put_back.map_or(String::new(), |name| format!(". Put {name} back by 7 ms, just now"));
            Some((format!("Keeping {count} speakers together{news}"), Fine))
        }
    }
}

fn speaker(settings: config::Speaker, bluetooth: bool, state: State, timing: Timing) -> SpeakerView {
    SpeakerView {
        id: settings.name.clone(),
        bluetooth,
        settings,
        state,
        timing,
        muted: false,
        finding: false,
        own_volume: true,
        chirping: false,
    }
}
