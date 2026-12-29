//! Pictures of the window in every state, drawn without opening it. Run with
//! `SYNCLY_PICTURES=<folder> cargo test --lib ui::pictures -- --ignored`.

use std::path::Path;

use eframe::egui::{Key, Modifiers, Theme};

use super::screen::Screen;
use super::tests::{microphone, playing, speaker};
use super::*;
use crate::engine::Notice;

const NAMES: [&str; 8] = [
    "Bose SoundLink Mini",
    "JBL Flip 6",
    "Sony SRS-XB100",
    "Built-in Audio",
    "Marshall Emberton II",
    "Xiaomi Sound Pocket",
    "Beoplay A1",
    "Harman Kardon Onyx",
];

/// These speakers with the volumes of the design, lined up and playing.
fn view(count: usize) -> View {
    let mut view = playing(&NAMES[..count]);
    for (speaker, percent) in view.speakers.iter_mut().zip([72.0, 64.0, 55.0, 60.0, 48.0, 81.0, 35.0, 66.0]) {
        speaker.settings.volume = percent / 100.0;
        speaker.bluetooth = speaker.settings.name != "Built-in Audio";
    }
    view.microphones = vec![microphone("Built-in Microphone"), microphone("USB Microphone")];
    view.microphone = Some(view.microphones[0].id.clone());
    view.level = 0.12;
    view.preferences.live_sync = true;
    view.live = Some((format!("Keeping {count} speakers together"), Together::Fine));
    view
}

struct Shot<'a> {
    name: &'a str,
    size: [f32; 2],
    /// What was shown just before.
    before: Option<View>,
    view: View,
    open: &'a dyn Fn(&mut Panel),
}

fn shot(name: &str, view: View) -> Shot<'_> {
    Shot { name, size: [920.0, 536.0], before: None, view, open: &|_| {} }
}

fn take(folder: &Path, shot: &Shot, theme: Theme) {
    let mut screen = Screen::new(shot.size, 1.5, theme);
    let mut panel = Panel::default();
    for view in shot.before.iter().chain([&shot.view]) {
        screen.frame(0.1, vec![], |ui| drop(panel.draw(ui, view.clone())));
    }
    (shot.open)(&mut panel);
    // Until everything has come to rest.
    let mut draw = |seconds| screen.frame(seconds, vec![], |ui| drop(panel.draw(ui, shot.view.clone())));
    let seconds = if shot.name == "silent" { 0.2 } else { 0.05 };
    for _ in 0..19 {
        draw(seconds);
    }
    let output = draw(seconds);
    let tone = if theme == Theme::Dark { "dark" } else { "light" };
    screen.save(output, &folder.join(format!("{}-{tone}.ppm", shot.name)));
}

fn off(name: &str) -> SpeakerView {
    speaker(name, false, State::Off, Timing::Unknown)
}

#[test]
#[ignore = "writes files"]
fn pictures() {
    let folder = std::env::var("SYNCLY_PICTURES").expect("a folder to put them in");
    let folder = Path::new(&folder);
    std::fs::create_dir_all(folder).unwrap();
    let live = |text: &str, fine| Some((text.to_owned(), if fine { Together::Fine } else { Together::Problem }));
    let waiting = live("Begins when you press Start and play something", true);

    let mut none = View { speakers: vec![], source: None, live: waiting.clone(), ..view(0) };
    none.speakers.push(SpeakerView { bluetooth: false, ..off("Built-in Audio") });
    let one = View { live: live("Needs two of the speakers that were lined up", true), ..view(1) };
    let mut first = View { source: None, live: waiting, ..view(3) };
    first.speakers.iter_mut().for_each(|s| s.timing = Timing::Unknown);
    let mut lining = view(4);
    lining.measuring = Some(("Listening to each speaker. Keep quiet".into(), 0.42));
    lining.speakers.iter_mut().for_each(|s| s.timing = Timing::Unknown);
    lining.speakers[2].chirping = true;
    let mut lined = view(4);
    lined.notice = Some(Notice::new("All 4 speakers are lined up. They were 212 ms apart.", false, true));
    let mut trouble = View { live: live("Needs two of the speakers that were lined up", true), ..view(3) };
    trouble.speakers[0].muted = true;
    trouble.speakers[1].state = State::Away;
    let why = "It does not accept sound. Another device may be playing on it";
    trouble.speakers[2].state = State::Failed(why.into());
    let mut problem = View { live: live("Line the speakers up once, then this begins by itself", true), ..view(3) };
    problem.speakers.iter_mut().for_each(|s| s.timing = Timing::Unknown);
    problem.speakers[1].timing = Timing::NotHeard;
    let text = "The microphone did not hear JBL Flip 6, which is turned down to 30 %. Turn it up, move the computer \
                closer, or leave it out under Adjust by hand. Nothing was changed. Line up again when that is fixed.";
    problem.notice = Some(Notice::new(text, true, false));
    let mut unsettled = View { source: None, live: None, ..view(2) };
    unsettled.preferences.live_sync = false;
    unsettled.speakers.iter_mut().for_each(|s| s.timing = Timing::ForNow);
    let text = "Both speakers are lined up for now. Their timing still changes, as it does after connecting. Line up \
                again in a few minutes.";
    unsettled.notice = Some(Notice::new(text, true, false));
    let mut quiet = view(3);
    quiet.speakers[1].settings.volume = 0.13;
    let mut new = View { live: live("Line up again to include the new speaker", false), ..view(4) };
    new.speakers[3].timing = Timing::Unknown;
    let mut by_hand = view(4);
    by_hand.speakers[2].settings.delay_ms = 66.0;
    let mut one_off = View { live: None, ..view(3) };
    one_off.preferences.live_sync = false;
    one_off.speakers[2] = SpeakerView { ..off(NAMES[2]) };

    let shots = [
        shot("none", none),
        shot("one", one),
        shot("playing", view(3)),
        shot("first", first),
        shot("lining-up", lining.clone()),
        Shot { before: Some(lining), ..shot("lined-up", lined) },
        shot("trouble", trouble),
        shot("problem", problem),
        shot("unsettled", unsettled),
        shot("too-quiet", quiet),
        shot("new-speaker", new),
        Shot { open: &|p| (p.adjusted, p.adjusting) = (NAMES[2].to_lowercase(), true), ..shot("adjust", by_hand) },
        Shot { open: &|p| p.settings_open = true, ..shot("settings", view(3)) },
        shot("one-off", one_off),
        shot("silent", View { level: 0.0, ..view(3) }),
        shot("starting", View { waiting: true, ..view(3) }),
        Shot { size: [420.0, 760.0], ..shot("narrow", view(3)) },
        Shot { size: [420.0, 1010.0], ..shot("narrow-whole", view(3)) },
        Shot { size: [420.0, 760.0], open: &|p| p.settings_open = true, ..shot("narrow-settings", view(3)) },
        Shot { size: [920.0, 400.0], ..shot("low", view(3)) },
        shot("five", view(5)),
        shot("eight", view(8)),
        Shot { size: [1400.0, 800.0], ..shot("large", view(8)) },
    ];
    let only = std::env::var("SYNCLY_ONLY").unwrap_or_default();
    for shot in shots.iter().filter(|s| only.is_empty() || only.split(',').any(|name| name == s.name)) {
        for theme in [Theme::Dark, Theme::Light] {
            take(folder, shot, theme);
        }
    }

    // Under the mouse, pressed, and with the list of microphones open.
    let pressed = |at, pressed| {
        let (button, modifiers) = (egui::PointerButton::Primary, Modifiers::NONE);
        vec![Event::PointerMoved(at), Event::PointerButton { pos: at, button, pressed, modifiers }]
    };
    let microphone = pos2(800.0, 502.0);
    for (name, clicks) in [
        ("hovered", vec![vec![Event::PointerMoved(pos2(450.0, 185.0))]]),
        ("pressed", vec![pressed(pos2(156.0, 190.0), true)]),
        ("microphones", vec![pressed(microphone, true), pressed(microphone, false)]),
    ] {
        for theme in [Theme::Dark, Theme::Light] {
            let mut screen = Screen::new([920.0, 536.0], 1.5, theme);
            let mut panel = Panel::default();
            let still = vec![vec![]; 5];
            let mut output = None;
            for events in still.iter().chain(&clicks).chain(&still) {
                output = Some(screen.frame(0.1, events.clone(), |ui| drop(panel.draw(ui, view(3)))));
            }
            let tone = if theme == Theme::Dark { "dark" } else { "light" };
            screen.save(output.unwrap(), &folder.join(format!("{name}-{tone}.ppm")));
        }
    }

    // Where the keyboard is.
    let mut screen = Screen::new([920.0, 536.0], 1.5, Theme::Dark);
    let mut panel = Panel::default();
    let (key, physical_key, repeat, modifiers) = (Key::Tab, None, false, Modifiers::NONE);
    let tab = |pressed| Event::Key { key, physical_key, pressed, repeat, modifiers };
    for i in 0..9 {
        let events = if i > 0 { vec![tab(true), tab(false)] } else { vec![] };
        screen.frame(0.3, events, |ui| drop(panel.draw(ui, view(3))));
    }
    let output = screen.frame(0.3, vec![], |ui| drop(panel.draw(ui, view(3))));
    screen.save(output, &folder.join("keyboard-dark.ppm"));
}
