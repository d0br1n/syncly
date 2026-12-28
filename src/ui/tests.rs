use eframe::egui::accesskit::{Role, Toggled};
use eframe::egui::{Key, Modifiers, MouseWheelSource, MouseWheelUnit, Theme, TouchPhase};
use egui_kittest::Harness;
use egui_kittest::kittest::{NodeT, Queryable};

use super::screen::{Screen, pause};
use super::words::status;
use super::*;
use crate::audio::Device;
use crate::engine::Notice;

pub fn speaker(name: &str, enabled: bool, state: State, timing: Timing) -> SpeakerView {
    let settings = crate::config::Speaker { name: name.into(), enabled, ..Default::default() };
    let id = name.to_lowercase();
    SpeakerView {
        id,
        bluetooth: true,
        settings,
        state,
        timing,
        muted: false,
        finding: false,
        own_volume: true,
        chirping: false,
    }
}

pub fn microphone(name: &str) -> Device {
    Device { id: name.to_lowercase(), name: name.into(), bluetooth: false, volume: None, direct: false }
}

/// This many speakers, lined up and playing.
pub fn playing(names: &[&str]) -> View {
    let speakers = names.iter().map(|name| speaker(name, true, State::Ready, Timing::Measured)).collect();
    View { speakers, source: Some(Source::Computer), level: 0.5, ..View::default() }
}

struct Test {
    view: View,
    panel: Panel,
    sent: Vec<Command>,
}

type Shown = Harness<'static, Test>;

const WINDOW: [f32; 2] = [920.0, 536.0];

fn show_in(size: [f32; 2], view: View) -> Shown {
    show_with(size, 0.25, view)
}

/// With this many seconds between two pictures.
fn show_with(size: [f32; 2], seconds: f32, view: View) -> Shown {
    Harness::builder()
        .with_step_dt(seconds)
        .with_size(size)
        .with_context_setup(set_style)
        .with_max_steps(20)
        .build_ui_state(
            |ui, test: &mut Test| {
                // Without the margin that the harness adds.
                let all = ui.ctx().content_rect();
                let mut ui = ui.new_child(UiBuilder::new().max_rect(all));
                ui.set_clip_rect(all);
                test.sent.extend(test.panel.draw(&mut ui, test.view.clone()));
            },
            Test { view, panel: Panel::default(), sent: vec![] },
        )
}

fn show(view: View) -> Shown {
    show_in(WINDOW, view)
}

/// The one control with this name. A panel may have the same name as the button that opens it.
fn control<'a>(harness: &'a Shown, label: &'a str) -> egui_kittest::Node<'a> {
    let is_control = |role| !matches!(role, Role::Label | Role::Dialog);
    let mut found = harness.query_all_by_label(label).filter(|node| is_control(node.accesskit_node().role()));
    let control = found.next().unwrap_or_else(|| panic!("there is no {label:?}"));
    assert!(found.next().is_none(), "there are two of {label:?}");
    control
}

fn press(harness: &mut Shown, label: &str) {
    // The settings are longer than the window is high.
    control(harness, label).scroll_to_me();
    harness.run_steps(4);
    control(harness, label).click();
    harness.run_steps(4);
}

fn sent(harness: &mut Shown) -> Vec<Command> {
    std::mem::take(&mut harness.state_mut().sent)
}

/// The same with the keyboard, which also reaches what is covered or scrolled away.
fn press_key(harness: &mut Shown, label: &str) {
    control(harness, label).focus();
    harness.run_steps(4);
    harness.key_press(Key::Enter);
    harness.run_steps(4);
}

/// Shows the view, clicks the control with this label, and returns the commands that gave.
fn click(view: View, label: &str) -> Vec<Command> {
    let mut harness = show(view);
    press(&mut harness, label);
    sent(&mut harness)
}

fn says(harness: &Shown, text: &str) -> bool {
    harness.query_all_by_label(text).next().is_some()
}

fn roll(harness: &mut Shown, at: Pos2, lines: f32) {
    harness.hover_at(at);
    let (unit, source) = (MouseWheelUnit::Line, MouseWheelSource::Unknown);
    let (phase, modifiers) = (TouchPhase::Move, Modifiers::NONE);
    harness.event(Event::MouseWheel { unit, delta: vec2(0.0, lines), phase, source, modifiers });
    harness.step();
}

#[test]
fn a_speaker_is_turned_on_and_off() {
    let view = View { speakers: vec![speaker("JBL", false, State::Off, Timing::Unknown)], ..View::default() };
    let commands = click(view, "Play on JBL");
    let [Command::Change(id, change)] = &commands[..] else { panic!("{} commands", commands.len()) };
    assert_eq!((id.as_str(), *change), ("jbl", Change::Enabled(true)));
    let commands = click(playing(&["JBL"]), "Play on JBL");
    assert!(matches!(commands[..], [Command::Change(_, Change::Enabled(false))]));
}

#[test]
fn lining_up_needs_two_working_speakers() {
    let with = |second| View {
        speakers: vec![
            speaker("JBL", true, State::Ready, Timing::Unknown),
            speaker("Bose", true, second, Timing::Unknown),
        ],
        ..View::default()
    };
    assert!(click(with(State::Away), "Line up speakers").is_empty());
    assert!(says(&show(with(State::Away)), "Waiting for a second speaker"));
    assert!(matches!(click(with(State::Ready), "Line up speakers")[..], [Command::Measure]));
    let alone = View { speakers: with(State::Off).speakers[..1].to_vec(), ..View::default() };
    assert!(says(&show(alone), "Turn on two or more speakers first"));
}

#[test]
fn only_a_connected_speaker_has_a_volume_to_change() {
    let failed = || State::Failed("The connection was refused".into());
    let words = [
        "Switch it on or bring it closer. It joins in by itself.",
        "The connection was refused. Trying again shortly.",
    ];
    for (state, fader, why) in [
        (State::Off, true, None),
        (State::Ready, true, None),
        (State::Starting, true, None),
        (State::Away, false, Some(words[0])),
        (failed(), false, Some(words[1])),
    ] {
        let on = state != State::Off;
        let view = View { speakers: vec![speaker("JBL", on, state, Timing::Unknown)], ..View::default() };
        let harness = show(view);
        assert_eq!(says(&harness, "JBL volume"), fader);
        for text in words {
            assert_eq!(says(&harness, text), why == Some(text), "{text}");
        }
    }
}

#[test]
fn a_speaker_says_how_it_is() {
    let mut view = playing(&["JBL", "Bose"]);
    let mut is = |change: &dyn Fn(&mut SpeakerView), text: &str, tone: Tone| {
        change(&mut view.speakers[0]);
        assert_eq!(status(&view.speakers[0], &view), (text, tone));
    };
    is(&|_| {}, "Lined up", Tone::Fine);
    is(&|s| s.muted = true, "Muted", Tone::Look);
    is(&|s| (s.muted, s.timing) = (false, Timing::Unknown), "Needs lining up", Tone::Look);
    is(&|s| s.timing = Timing::NotHeard, "Not heard by the microphone", Tone::Look);
    is(&|s| s.timing = Timing::Unsteady, "Timing kept changing", Tone::Look);
    is(&|s| (s.finding, s.timing) = (true, Timing::Unknown), "Finding its place", Tone::Plain);
    is(&|s| s.settings.line_up = false, "Not lined up with the others", Tone::Plain);
    is(&|s| s.state = State::Failed("Broken".into()), "Not working", Tone::Look);
    is(&|s| s.state = State::Starting, "Connecting", Tone::Plain);
    is(&|s| s.state = State::Away, "Not connected", Tone::Plain);
    is(&|s| s.state = State::Off, "Off", Tone::Plain);
    // Nothing is looked for before the music plays.
    view.speakers[0] = SpeakerView { finding: true, ..speaker("JBL", true, State::Ready, Timing::Unknown) };
    view.source = None;
    assert_eq!(status(&view.speakers[0], &view).0, "Will line up with the music");
    // With nothing to be lined up with.
    view.speakers.pop();
    view.speakers[0].finding = false;
    assert_eq!(status(&view.speakers[0], &view), ("On", Tone::Plain));
}

#[test]
fn a_speaker_can_be_left_out_of_lining_up() {
    let speakers = ["JBL", "Bose", "AirPods"].map(|name| speaker(name, true, State::Ready, Timing::Unknown));
    let mut view = View { speakers: speakers.to_vec(), ..View::default() };
    view.speakers[2].settings.line_up = false;
    assert_eq!(status(&view.speakers[0], &view).0, "Needs lining up");
    assert_eq!(status(&view.speakers[2], &view).0, "Not lined up with the others");
    assert!(matches!(click(view.clone(), "Line up speakers")[..], [Command::Measure]));
    view.speakers[1].settings.line_up = false;
    assert!(click(view, "Line up speakers").is_empty(), "one alone cannot be lined up");
}

#[test]
fn settings_can_be_changed() {
    let changed = |open: &[&str], label| {
        let mut harness = show(View::default());
        open.iter().for_each(|label| press(&mut harness, label));
        press(&mut harness, label);
        match &sent(&mut harness)[..] {
            [Command::Prefer(preferences)] => *preferences,
            commands => panic!("{label}: {} commands", commands.len()),
        }
    };
    let normal = Preferences::default();
    let own = "Volume sliders move the speaker’s own volume";
    assert_eq!(changed(&["Settings"], own), Preferences { own_volume: false, ..normal });
    let check = "Check volumes before lining up";
    assert_eq!(changed(&["Settings"], check), Preferences { check_volume: false, ..normal });
    let repeat = "Repeat the chirps until two results agree";
    assert_eq!(changed(&["Settings"], repeat), Preferences { repeat_chirps: false, ..normal });
    assert_eq!(changed(&["Settings"], "Animations"), Preferences { animations: false, ..normal });
    if cfg!(target_os = "linux") {
        let extra = "Allow more than two Bluetooth speakers";
        assert_eq!(changed(&["Settings"], extra), Preferences { extra_speakers: false, ..normal });
    }
    assert_eq!(changed(&[], LIVE_TITLE), Preferences { live_sync: true, ..normal });
}

#[test]
fn two_quick_changes_of_the_settings_both_count() {
    let mut harness = show(View::default());
    press(&mut harness, "Settings");
    press(&mut harness, "Animations");
    press(&mut harness, "Check volumes before lining up");
    let Some(Command::Prefer(last)) = sent(&mut harness).pop() else { panic!() };
    assert!(!last.animations && !last.check_volume);
}

#[test]
fn start_and_stop() {
    let mut view = View { speakers: vec![speaker("JBL", true, State::Ready, Timing::Unknown)], ..View::default() };
    assert!(matches!(click(view.clone(), "Start")[..], [Command::Play(Some(Source::Computer))]));
    assert!(matches!(click(view.clone(), "Test beat")[..], [Command::Play(Some(Source::Beat))]));
    view.source = Some(Source::Computer);
    assert!(click(view.clone(), "Test beat").is_empty());
    assert!(matches!(click(view, "Stop")[..], [Command::Play(None)]));
    assert!(click(View::default(), "Start").is_empty(), "nothing to play on");
}

#[test]
fn space_starts_and_stops_when_nothing_has_the_focus() {
    let hit = |view: View, focus: Option<&str>| {
        let mut harness = show(view);
        if let Some(label) = focus {
            harness.get_by_label(label).focus();
            harness.run_steps(2);
        }
        harness.key_press(Key::Space);
        harness.run_steps(3);
        sent(&mut harness)
    };
    let mut view = playing(&["JBL", "Bose"]);
    assert!(matches!(hit(view.clone(), None)[..], [Command::Play(None)]));
    // A control that has the focus is what is pressed instead.
    assert!(matches!(hit(view.clone(), Some("Play on Bose"))[..], [Command::Change(_, Change::Enabled(false))]));
    view.source = None;
    assert!(matches!(hit(view.clone(), None)[..], [Command::Play(Some(Source::Computer))]));
    view.measuring = Some(("Listening to each speaker. Keep quiet".into(), 0.4));
    assert!(hit(view, None).is_empty());
    assert!(hit(View::default(), None).is_empty(), "nothing to play on");
}

#[test]
fn escape_closes_what_is_open() {
    let mut harness = show(playing(&["JBL"]));
    let is_open = |harness: &Shown| (says(harness, "Close settings"), says(harness, "Close adjusting"));
    press(&mut harness, "Adjust JBL by hand");
    press(&mut harness, "Settings");
    assert_eq!(is_open(&harness), (true, true));
    harness.key_press(Key::Escape);
    harness.run_steps(4);
    assert_eq!(is_open(&harness), (false, true));
    harness.key_press(Key::Escape);
    harness.run_steps(4);
    assert_eq!(is_open(&harness), (false, false));
    // The buttons that open them close them too, and so do their crosses.
    for (open, close) in [("Settings", "Close settings"), ("Adjust JBL by hand", "Close adjusting")] {
        for close in [open, close] {
            press_key(&mut harness, open);
            assert_ne!(is_open(&harness), (false, false));
            press_key(&mut harness, close);
            assert_eq!(is_open(&harness), (false, false));
        }
    }
    assert!(sent(&mut harness).is_empty());
}

#[test]
fn lining_up_is_cancelled_with_the_big_button() {
    let measuring = Some(("Listening to each speaker. Keep quiet".to_owned(), 0.4));
    let view = View { measuring, ..playing(&["JBL", "Bose"]) };
    assert!(matches!(click(view.clone(), "Cancel")[..], [Command::CancelMeasuring]));
    assert!(click(view.clone(), "Listening").is_empty());
    let harness = show(view);
    assert_eq!(harness.get_by_label("Listening").value().as_deref(), Some("40 %"));
    assert!(says(&harness, "Listening to each speaker. Keep quiet"));
    assert!(says(&harness, "Keep quiet. Each speaker chirps in turn"));
    assert!(!says(&harness, "Stop") && !says(&harness, "Start"));
}

fn button_says(harness: &Shown, text: &str) -> bool {
    harness.query_all_by_label(text).any(|node| node.accesskit_node().role() == Role::Button)
}

#[test]
fn a_tick_is_only_shown_after_lining_up_worked() {
    let after = |notice: Option<Notice>| {
        let measuring = Some(("Listening to each speaker. Keep quiet".to_owned(), 0.9));
        let mut harness = show(View { measuring, ..playing(&["JBL", "Bose"]) });
        let view = &mut harness.state_mut().view;
        (view.measuring, view.notice) = (None, notice);
        harness.run_steps(2);
        harness
    };
    let news = "Both speakers are lined up. They were 41 ms apart.";
    let mut harness = after(Some(Notice::new(news, false, true)));
    assert!(button_says(&harness, "Lined up") && says(&harness, news));
    // A while later everything is back to normal.
    harness.run_steps(40);
    assert!(says(&harness, "Line up again") && !says(&harness, news));

    let off = Notice::new("Lining up was stopped because a speaker was turned off", false, false);
    let failed = Notice::new("The microphone stopped while measuring. Try again", true, false);
    for notice in [None, Some(off), Some(failed)] {
        assert!(!button_says(&after(notice), "Lined up"));
    }
}

/// Views in which something different is to be done next.
fn all_kinds_of_views() -> Vec<View> {
    let mut views = vec![View::default()];
    let failed = State::Failed("Broken".into());
    for state in [State::Off, State::Starting, State::Ready, State::Away, failed] {
        for timing in [Timing::Unknown, Timing::Measured] {
            for source in [None, Some(Source::Computer)] {
                for measuring in [None, Some(("Letting the speakers settle".to_owned(), 0.3))] {
                    let speakers =
                        ["JBL", "Bose"].map(|name| speaker(name, state != State::Off, state.clone(), timing));
                    views.push(View { speakers: speakers.to_vec(), source, measuring, ..View::default() });
                }
            }
        }
    }
    views
}

#[test]
fn only_one_button_is_blue_at_a_time() {
    for theme in [Theme::Dark, Theme::Light] {
        for view in all_kinds_of_views() {
            let mut screen = Screen::new(WINDOW, 0.5, theme);
            let mut panel = Panel::default();
            let mut draw = |screen: &mut Screen| screen.frame(0.3, vec![], |ui| drop(panel.draw(ui, view.clone())));
            draw(&mut screen);
            let output = draw(&mut screen);
            let picture = screen.picture(output);
            // On each button, away from its text. One that cannot be used is a faded blue.
            let blue = |[x, y]: &[usize; 2]| {
                let [r, _, b] = picture[y / 2 * (WINDOW[0] / 2.0) as usize + x / 2];
                b > 0.7 && r < 0.4
            };
            let places = [[156, 90], [270, 455], [530, 275]];
            let count = places.iter().filter(|at| blue(at)).count();
            let next = words::next(&view, false);
            assert_eq!(count, usize::from(next.is_some()), "{theme:?} {next:?} {view:?}");
        }
    }
}

#[test]
fn the_next_step_is_the_right_one() {
    let mut view = View::default();
    assert_eq!(words::next(&view, false), Some(Next::Connect));
    view.speakers = vec![speaker("JBL", false, State::Off, Timing::Unknown); 2];
    assert_eq!(words::next(&view, false), None);
    view.speakers = vec![speaker("JBL", true, State::Ready, Timing::Unknown); 2];
    assert_eq!(words::next(&view, false), Some(Next::LineUp));
    // They will find their place once the music plays.
    view.speakers.iter_mut().for_each(|s| s.finding = true);
    assert_eq!(words::next(&view, false), Some(Next::Start));
    view.speakers.iter_mut().for_each(|s| s.timing = Timing::Measured);
    assert_eq!(words::next(&view, false), Some(Next::Start));
    assert_eq!(words::next(&view, true), Some(Next::LineUp), "the tick is blue already");
    view.source = Some(Source::Computer);
    assert_eq!(words::next(&view, false), None);
}

#[test]
fn a_speaker_that_is_too_quiet_says_so() {
    let quiet = "Too quiet to line up";
    let mut view = playing(&["JBL", "Bose"]);
    view.speakers[0].settings.volume = 0.13;
    assert!(says(&show(view.clone()), quiet));
    view.speakers[0].settings.volume = crate::engine::INAUDIBLE;
    assert!(!says(&show(view.clone()), quiet));
    view.speakers[0].settings.volume = 0.13;
    // Headphones may be as quiet as they like.
    view.speakers[0].settings.line_up = false;
    assert!(!says(&show(view.clone()), quiet));
    view.speakers[0].settings.line_up = true;
    // The chirps are not turned down by Syncly's own volume.
    view.preferences.own_volume = false;
    assert!(!says(&show(view.clone()), quiet));
    // Which is also what the slider moves when a speaker has none.
    view.preferences.own_volume = true;
    view.speakers[0].own_volume = false;
    assert!(!says(&show(view), quiet));
}

#[test]
fn the_speaker_that_is_listened_to_stands_out() {
    let mut view = playing(&["JBL", "Bose"]);
    view.measuring = Some(("Listening to each speaker. Keep quiet".into(), 0.4));
    assert_eq!(status(&view.speakers[1], &view), ("Lining up", Tone::Plain), "between two chirps");
    view.speakers[1].chirping = true;
    assert_eq!(status(&view.speakers[0], &view), ("Lining up", Tone::Plain));
    assert_eq!(status(&view.speakers[1], &view), ("Listening now", Tone::Fine));
    let harness = show(view);
    assert_eq!(harness.query_all_by_label("Listening now").count(), 1);
}

#[test]
fn notices_are_shown_below_the_line_up_button() {
    let problem = "The microphone stopped while measuring. Try again";
    let mut view = playing(&["JBL", "Bose"]);
    assert!(says(&show(view.clone()), "Do it again if you move the computer or hear an echo"));
    view.notice = Some(Notice::new(problem, true, false));
    assert_eq!(words::hint(&view, false), (problem, Tone::Look));
    let harness = show(view.clone());
    let (notice, key) = (harness.get_by_label(problem).rect(), harness.get_by_label("Line up again").rect());
    assert!(notice.top() > key.bottom() && notice.bottom() < WINDOW[1]);
    let measuring = View { measuring: Some(("Letting the speakers settle".into(), 0.4)), ..view.clone() };
    assert_eq!(words::hint(&measuring, false), (problem, Tone::Look), "something else went wrong meanwhile");
    view.notice = Some(Notice::new("All 3 speakers are lined up", false, true));
    assert_eq!(words::hint(&view, false).1, Tone::Fine);
    // One that is too long for the window can be scrolled to, and covers nothing.
    let long = "The microphone did not hear Bose SoundLink Mini, which is turned down to 30 %. Turn it up, move the \
                computer closer, or leave it out under Adjust by hand. "
        .repeat(4);
    view.notice = Some(Notice::new(&long, true, false));
    let harness = show(view);
    let key = harness.get_by_label("Line up again").rect();
    assert!(harness.get_by_label(&long).rect().top() > key.bottom());
    assert!(key.top() > harness.get_by_label("Stop").rect().bottom());
}

#[test]
fn a_muted_speaker_can_be_brought_back() {
    let mut view = playing(&["JBL", "Bose"]);
    view.speakers[0].muted = true;
    let mut harness = show(view.clone());
    assert!(says(&harness, "Muted") && says(&harness, "JBL is muted. Move its slider"));
    harness.get_by_label("JBL volume").focus();
    harness.run_steps(2);
    harness.key_press(Key::ArrowDown);
    harness.run_steps(2);
    let sent = sent(&mut harness);
    assert!(matches!(sent[..], [Command::Change(_, Change::Volume(v))] if (v - 0.98).abs() < 1e-3), "{}", sent.len());
    // Then the slider does not reach what is muted.
    view.preferences.own_volume = false;
    assert!(says(&show(view), "JBL is muted. Unmute it in the sound settings"));
}

#[test]
fn other_outputs_are_shown_when_asked_for() {
    let output = |name, on| SpeakerView {
        bluetooth: false,
        ..speaker(name, on, if on { State::Ready } else { State::Off }, Timing::Unknown)
    };
    let mut view = playing(&["JBL"]);
    assert!(!says(&show(view.clone()), "Other outputs"), "there are none");
    view.speakers.extend([output("Built-in Audio", false), output("HDMI", false)]);
    let mut harness = show(view.clone());
    assert!(!says(&harness, "Built-in Audio volume"));
    press(&mut harness, "Other outputs");
    assert!(says(&harness, "Built-in Audio volume") && says(&harness, "HDMI volume"));
    press(&mut harness, "Other outputs");
    assert!(!says(&harness, "Built-in Audio volume"));
    // Open from the start if one is on, and that one stays.
    view.speakers[1] = output("Built-in Audio", true);
    let mut harness = show(view);
    assert!(says(&harness, "HDMI volume"));
    press(&mut harness, "Other outputs");
    assert!(says(&harness, "Built-in Audio volume") && !says(&harness, "HDMI volume"));
}

#[test]
fn without_speakers_there_is_one_thing_to_do() {
    let harness = show(View::default());
    assert!(says(&harness, "No Bluetooth speakers are connected") && says(&harness, "Open Bluetooth settings"));
    assert!(says(&harness, "Connect a speaker") && says(&harness, "Add a speaker"));
    assert_eq!(harness.get_by_label("Microphone").value().as_deref(), Some("None found"));
    // Something else to play on does not hide that no speaker is connected.
    let output = SpeakerView { bluetooth: false, ..speaker("HDMI", true, State::Ready, Timing::Unknown) };
    let harness = show(View { speakers: vec![output], ..View::default() });
    assert!(says(&harness, "HDMI volume") && says(&harness, "No Bluetooth speakers are connected"));
}

#[test]
fn the_bluetooth_settings_are_opened_from_two_places() {
    use std::sync::atomic::{AtomicU32, Ordering};
    static OPENED: AtomicU32 = AtomicU32::new(0);
    let mut harness = show(View::default());
    harness.state_mut().panel = Panel::new(|| {
        OPENED.fetch_add(1, Ordering::Relaxed);
    });
    press(&mut harness, "Open Bluetooth settings");
    press(&mut harness, "Add a speaker");
    assert_eq!(OPENED.load(Ordering::Relaxed), 2);
}

#[test]
fn a_speaker_is_adjusted_by_hand() {
    let mut view = playing(&["JBL", "Bose"]);
    view.speakers[1].settings.delay_ms = 61.0;
    let changed = |label: &str| {
        let mut harness = show(view.clone());
        press(&mut harness, "Adjust Bose by hand");
        press(&mut harness, label);
        match &sent(&mut harness)[..] {
            [Command::Change(id, change)] if id == "bose" => *change,
            commands => panic!("{label}: {} commands", commands.len()),
        }
    };
    assert_eq!(changed("−5 ms"), Change::Delay(56.0));
    assert_eq!(changed("−1 ms"), Change::Delay(60.0));
    assert_eq!(changed("+1 ms"), Change::Delay(62.0));
    assert_eq!(changed("+5 ms"), Change::Delay(66.0));
    assert_eq!(changed("Left"), Change::Channel(Channel::Left));
    assert_eq!(changed("Right"), Change::Channel(Channel::Right));
    assert_eq!(changed("Mixed"), Change::Channel(Channel::Mono));
    assert_eq!(changed("Include when lining up"), Change::LineUp(false));

    let mut harness = show(view);
    press(&mut harness, "Adjust Bose by hand");
    harness.get_by_label("Hold Bose back").focus();
    harness.run_steps(2);
    harness.key_press(Key::ArrowRight);
    harness.run_steps(2);
    assert!(matches!(sent(&mut harness)[..], [Command::Change(_, Change::Delay(62.0))]));
    // The same key of another speaker changes over to that one.
    press_key(&mut harness, "Adjust JBL by hand");
    assert!(says(&harness, "Hold JBL back"));
}

#[test]
fn how_far_slips_go_is_only_sent_once_let_go() {
    let mut harness = show(View::default());
    press(&mut harness, "Settings");
    let rail = harness.get_by_label("Put speakers back when they slip by").rect().shrink2(vec2(8.0, 0.0));
    harness.drag_at(pos2(rail.right() - 40.0, rail.center().y));
    harness.run_steps(2);
    harness.hover_at(rail.center());
    harness.run_steps(2);
    assert!(sent(&mut harness).is_empty());
    assert!(says(&harness, "11.5 ms"));
    harness.drop_at(rail.center());
    harness.run_steps(2);
    let commands = sent(&mut harness);
    let [Command::Prefer(new)] = &commands[..] else { panic!("{} commands", commands.len()) };
    assert_eq!(new.live_from_ms, 11.5);
}

#[test]
fn a_fader_follows_the_mouse_and_the_wheel() {
    let mut view = playing(&["JBL", "Bose"]);
    view.speakers[0].settings.volume = 0.5;
    let mut harness = show(view);
    let fader = harness.get_by_label("JBL volume").rect();
    // What it was changed to, after which the made-up engine says 50 % again.
    let volumes = |harness: &mut Shown| -> Vec<i32> {
        harness.state_mut().panel.edits.clear();
        let volume = |c: Command| match c {
            Command::Change(id, Change::Volume(v)) if id == "jbl" => (v * 100.0).round() as i32,
            _ => panic!("something else was changed"),
        };
        sent(harness).into_iter().map(volume).collect()
    };
    // Taking hold of it changes nothing, and it does not jump.
    let held = fader.center() + vec2(5.0, 6.0);
    harness.drag_at(held);
    harness.run_steps(2);
    assert!(volumes(&mut harness).is_empty());
    harness.hover_at(held - vec2(0.0, (fader.height() - 26.0) / 4.0));
    harness.run_steps(2);
    assert_eq!(volumes(&mut harness), [75]);
    harness.drop_at(held - vec2(0.0, (fader.height() - 26.0) / 4.0));
    harness.run_steps(4);
    assert!(volumes(&mut harness).is_empty());

    roll(&mut harness, fader.center(), 1.0);
    assert_eq!(volumes(&mut harness), [52]);
    roll(&mut harness, fader.center(), -2.0);
    assert_eq!(volumes(&mut harness), [46]);
}

#[test]
fn scrolling_past_a_fader_does_not_change_it() {
    let mut harness = show_with([420.0, 500.0], 0.05, playing(&["JBL", "Bose"]));
    let on_fader = |harness: &Shown| {
        let window = Rect::from_min_size(Pos2::ZERO, vec2(420.0, 500.0));
        harness.get_by_label("JBL volume").rect().intersect(window).center()
    };
    let top = |harness: &Shown| harness.get_by_label("JBL volume").rect().top();
    let before = top(&harness);
    roll(&mut harness, pos2(20.0, 300.0), -4.0);
    // Now the fader is under the pointer, but this still belongs to the roll that began beside it.
    let there = on_fader(&harness);
    roll(&mut harness, there, -1.0);
    harness.run_steps(20);
    assert!(sent(&mut harness).is_empty());
    let after = top(&harness);
    assert!(after < before - 100.0, "{before} to {after}");
    // A new one does change it, and leaves the page where it is.
    let there = on_fader(&harness);
    roll(&mut harness, there, -1.0);
    harness.run_steps(20);
    assert!(matches!(sent(&mut harness)[..], [Command::Change(..)]));
    assert_eq!(top(&harness), after);
}

#[test]
fn a_change_is_shown_until_the_engine_has_caught_up() {
    let mut harness = show(playing(&["JBL"]));
    let is_on = |harness: &Shown| harness.get_by_label("Play on JBL").accesskit_node().toggled() == Some(Toggled::True);
    assert!(is_on(&harness));
    press(&mut harness, "Play on JBL");
    assert!(!is_on(&harness), "the engine still says it is on");
    std::thread::sleep(Duration::from_millis(310));
    harness.run_steps(2);
    assert!(is_on(&harness), "the engine has the last word");
}

#[test]
fn silence_is_only_mentioned_after_a_while() {
    let hint = words::headline(&playing(&["JBL"]), true).1;
    assert!(hint.starts_with("No sound yet. Play something"));
    let mut harness = show(View { level: 0.0, ..playing(&["JBL"]) });
    harness.run_steps(8);
    assert!(says(&harness, &hint));
    harness.state_mut().view.level = 0.3;
    harness.run_steps(2);
    harness.state_mut().view.level = 0.0;
    harness.run_steps(2);
    assert!(!says(&harness, &hint), "that was only a pause");
}

#[test]
fn the_long_hint_of_a_mac_has_room() {
    // What is said there when no sound arrives, here in the place of another text.
    let hint = "No sound yet. Play something. If this stays, allow Syncly under System Settings, Privacy & Security, \
                Screen & System Audio Recording, then quit and reopen it.";
    let harness = show(View { measuring: Some((hint.into(), 0.5)), ..playing(&["JBL", "Bose"]) });
    let (hint, key) = (harness.get_by_label(hint).rect(), harness.get_by_label("Getting ready").rect());
    assert!(hint.bottom() < key.top() && key.bottom() < WINDOW[1] - 40.0, "{hint:?} {key:?}");
}

#[test]
fn nothing_keeps_moving_without_animations() {
    let mut view = playing(&["JBL", "Bose"]);
    view.preferences.animations = false;
    let never = |view: &View| {
        let mut screen = Screen::new(WINDOW, 1.0, Theme::Dark);
        let mut panel = Panel::default();
        // What egui itself needs to get going.
        for _ in 0..3 {
            screen.frame(0.1, vec![], |ui| drop(panel.draw(ui, view.clone())));
        }
        let louder = View { level: 0.9, ..view.clone() };
        let output = screen.frame(0.1, vec![], |ui| drop(panel.draw(ui, louder.clone())));
        assert_eq!(pause(&output), Duration::MAX, "{view:?}");
    };
    never(&view);
    never(&View { waiting: true, ..view.clone() });
    never(&View { measuring: Some(("Listening to each speaker. Keep quiet".into(), 0.5)), ..view.clone() });
    never(&View { source: None, ..view.clone() });
    never(&View { source: Some(Source::Beat), ..view.clone() });
    let mut changed = view.clone();
    changed.speakers[0].muted = true;
    never(&changed);
}

#[test]
fn the_halo_alone_is_drawn_20_times_per_second() {
    let mut screen = Screen::new(WINDOW, 1.0, Theme::Dark);
    let mut panel = Panel::default();
    let mut settled = |view: View| {
        for _ in 0..30 {
            screen.frame(0.05, vec![], |ui| drop(panel.draw(ui, view.clone())));
        }
        pause(&screen.frame(0.05, vec![], |ui| drop(panel.draw(ui, view.clone()))))
    };
    let view = playing(&["JBL", "Bose"]);
    assert_eq!(settled(view.clone()), Duration::from_millis(50));
    assert_eq!(settled(View { source: None, ..view }), Duration::MAX);
}

/// What can be done with these speakers, by the names a screen reader uses.
fn controls_for(names: &[&str]) -> Vec<String> {
    let always = ["Test beat", "Settings", "Start", "Line up again", "Add a speaker", LIVE_TITLE, "Microphone"];
    let mut all: Vec<String> = always.map(String::from).to_vec();
    for name in names {
        all.extend([format!("{name} volume"), format!("Play on {name}"), format!("Adjust {name} by hand")]);
    }
    all
}

fn at_rest(names: &[&str]) -> View {
    let microphones = vec![microphone("Built-in Microphone"), microphone("USB Microphone")];
    let microphone = Some(microphones[0].id.clone());
    View { source: None, microphones, microphone, ..playing(names) }
}

#[test]
fn every_control_can_be_reached_with_the_keyboard() {
    let names = ["JBL", "Bose", "Sony"];
    let mut harness = show(at_rest(&names));
    let mut left = controls_for(&names);
    for _ in 0..left.len() {
        harness.key_press(Key::Tab);
        harness.run_steps(2);
        left.retain(|label| !harness.get_by_label(label).is_focused());
    }
    assert!(left.is_empty(), "{left:?}");

    press(&mut harness, "Adjust JBL by hand");
    press(&mut harness, "Settings");
    for (label, role) in [
        ("Hold JBL back", Role::Slider),
        ("−5 ms", Role::Button),
        ("+1 ms", Role::Button),
        ("Left and right", Role::RadioButton),
        ("Mixed", Role::RadioButton),
        ("Include when lining up", Role::Switch),
        ("Close adjusting", Role::Button),
        ("Close settings", Role::Button),
        ("Put speakers back when they slip by", Role::Slider),
        ("Check volumes before lining up", Role::Switch),
        ("Volume sliders move the speaker’s own volume", Role::Switch),
        ("Animations", Role::Switch),
        (LIVE_TITLE, Role::Switch),
        ("JBL volume", Role::Slider),
        ("Play on JBL", Role::Button),
        ("Microphone", Role::ComboBox),
    ] {
        assert_eq!(harness.get_by_label(label).accesskit_node().role(), role, "{label}");
    }
}

#[test]
fn the_keyboard_goes_on_in_the_panel_it_opened() {
    let mut harness = show(at_rest(&["JBL"]));
    for (open, close, next) in [
        ("Settings", "Close settings", "Put speakers back when they slip by"),
        ("Adjust JBL by hand", "Close adjusting", "Hold JBL back"),
    ] {
        press_key(&mut harness, open);
        assert!(harness.get_by_label(close).is_focused(), "{open}");
        harness.key_press(Key::Tab);
        harness.run_steps(2);
        assert!(harness.get_by_label(next).is_focused(), "{open}");
        harness.key_press(Key::Escape);
        harness.run_steps(4);
        assert!(!says(&harness, close));
    }
}

#[test]
fn a_screen_reader_knows_values_and_states() {
    let mut view = at_rest(&["JBL", "Bose"]);
    view.speakers[0].settings.volume = 0.64;
    let mut harness = show(view);
    let fader = harness.get_by_label("JBL volume");
    let node = fader.accesskit_node();
    assert!((node.numeric_value().unwrap() - 64.0).abs() < 0.01);
    assert_eq!((node.min_numeric_value(), node.max_numeric_value()), (Some(0.0), Some(100.0)));
    fader.increment_accesskit();
    harness.run_steps(2);
    harness.get_by_label("Bose volume").set_value_accesskit(30.0);
    harness.run_steps(2);
    let volume = |c| if let Command::Change(id, Change::Volume(v)) = c { (id, (v * 100.0).round()) } else { panic!() };
    let volumes: Vec<_> = sent(&mut harness).into_iter().map(volume).collect();
    assert_eq!(volumes, [("jbl".to_owned(), 66.0), ("bose".to_owned(), 30.0)]);
    assert_eq!(harness.get_by_label("Microphone").value().as_deref(), Some("Built-in Microphone"));
    assert!(!harness.get_by_label("Line up again").accesskit_node().is_disabled());
    harness.state_mut().view.speakers.pop();
    harness.run_steps(2);
    assert!(harness.get_by_label("Line up speakers").accesskit_node().is_disabled());
}

#[test]
fn a_microphone_is_chosen() {
    let mut harness = show(at_rest(&["JBL", "Bose"]));
    press(&mut harness, "Microphone");
    press(&mut harness, "USB Microphone");
    assert!(matches!(&sent(&mut harness)[..], [Command::Microphone(id)] if id == "usb microphone"));
    assert!(!says(&harness, "USB Microphone"), "the list is closed again");
}

#[test]
fn everything_fits_a_narrow_window() {
    let names = ["JBL", "Bose"];
    let mut harness = show_in([420.0, 400.0], at_rest(&names));
    for label in controls_for(&names) {
        let rect = harness.get_by_label(&label).rect();
        assert!(rect.left() >= 0.0 && rect.right() <= 420.0, "{label}: {rect:?}");
    }
    assert!(harness.get_by_label("Speakers").rect().top() > harness.get_by_label("Line up again").rect().bottom());
    // What is further down comes into view when the keyboard gets there.
    harness.get_by_label("Microphone").focus();
    harness.run_steps(4);
    assert!(harness.get_by_label("Microphone").rect().bottom() <= 400.0);
    press_key(&mut harness, "Settings");
    assert!(harness.get_by_label("Animations").rect().right() <= 420.0);
}

#[test]
fn more_speakers_than_fit_can_be_scrolled() {
    let names = ["Bose", "JBL", "Sony", "Marshall", "Xiaomi", "Beoplay", "Sonos", "Harman"];
    for count in [4, 5, 8] {
        let names = &names[..count];
        let mut harness = show(at_rest(names));
        let place = |harness: &Shown, name: &str| harness.get_by_label(&format!("Play on {name}")).rect();
        if count == 4 {
            assert!(place(&harness, names[3]).right() < 900.0);
            continue;
        }
        assert!(place(&harness, names[3]).right() < 890.0, "four can be seen: {:?}", place(&harness, names[3]));
        let half = place(&harness, names[4]);
        assert!(half.left() < 890.0 && half.right() > 890.0, "the fifth is cut: {half:?}");
        // The wheel moves them where there is no fader.
        let beside = pos2(place(&harness, names[1]).left(), 80.0);
        roll(&mut harness, beside, -30.0);
        harness.run_steps(8);
        let end = harness.get_by_label(&format!("Adjust {} by hand", names[count - 1])).rect();
        assert!(end.right() < 901.0, "{count}: {end:?}");
        assert!(sent(&mut harness).is_empty());
        // The keyboard brings back the first.
        harness.get_by_label("Play on Bose").focus();
        harness.run_steps(4);
        assert!(place(&harness, "Bose").left() >= 332.0);
    }
}

#[test]
fn names_do_not_shift_the_faders() {
    let names = ["A", "A speaker with a really very long name that nobody would want", "Колонка", "Ηχείο"];
    let harness = show(at_rest(&names));
    let faders: Vec<_> = names.iter().map(|name| harness.get_by_label(&format!("{name} volume")).rect()).collect();
    assert!(faders.iter().all(|f| f.y_range() == faders[0].y_range()));
}
