//! The window.

use std::process::Command as Process;
use std::time::{Duration, Instant};

use eframe::egui::{
    self, Align, Button, CentralPanel, Color32, ComboBox, CornerRadius, DragValue, Frame, Layout, Margin, ProgressBar,
    Response, RichText, ScrollArea, Slider, Stroke, Ui, Vec2,
};

use crate::config::{Change, MAX_DELAY_MS};
use crate::engine::{Command, Engine, Source, SpeakerView, State, Timing, View};
use crate::renderer::Channel;

const ACCENT: Color32 = Color32::from_rgb(38, 110, 220);
const GOOD: Color32 = Color32::from_rgb(40, 150, 90);
const BAD: Color32 = Color32::from_rgb(205, 85, 40);

pub struct Window {
    engine: Engine,
    panel: Panel,
}

impl Window {
    pub fn new(ctx: &egui::Context, engine: Engine) -> Self {
        set_style(ctx);
        Self { engine, panel: Panel::default() }
    }
}

impl eframe::App for Window {
    fn ui(&mut self, ui: &mut Ui, _: &mut eframe::Frame) {
        for command in self.panel.draw(ui, self.engine.view()) {
            self.engine.send(command);
        }
        // The engine changes on its own, and the level meter moves.
        ui.ctx().request_repaint_after(Duration::from_millis(100));
    }
}

/// Everything in the window, separate from the engine so it can be tested.
#[derive(Default)]
pub struct Panel {
    /// Settings just changed here, shown until the engine has caught up.
    edits: Vec<(String, Change, Instant)>,
}

impl Panel {
    pub fn draw(&mut self, ui: &mut Ui, mut view: View) -> Vec<Command> {
        self.edits.retain(|(_, _, when)| when.elapsed() < Duration::from_millis(300));
        for (id, change, _) in &self.edits {
            if let Some(speaker) = view.speakers.iter_mut().find(|s| s.id == *id) {
                speaker.settings.change(*change);
            }
        }
        let mut commands = vec![];
        let frame = Frame::central_panel(ui.style()).inner_margin(Margin::same(18));
        CentralPanel::default().frame(frame).show(ui, |ui| {
            ScrollArea::vertical().auto_shrink(false).show(ui, |ui| {
                ui.spacing_mut().item_spacing.y = 12.0;
                notice(ui, &view);
                source(ui, &view, &mut commands);
                self.speakers(ui, &view, &mut commands);
                line_up(ui, &view, &mut commands);
            });
        });
        commands
    }

    fn speakers(&mut self, ui: &mut Ui, view: &View, commands: &mut Vec<Command>) {
        ui.horizontal(|ui| {
            ui.heading("Speakers");
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if ui.button("Bluetooth settings").on_hover_text("Connect or remove speakers").clicked() {
                    open_bluetooth_settings();
                }
            });
        });
        let (bluetooth, others): (Vec<_>, Vec<_>) = view.speakers.iter().partition(|s| s.bluetooth);
        if bluetooth.is_empty() {
            card(ui, |ui| {
                ui.label(
                    "No Bluetooth speakers are connected. Connect them in Bluetooth settings and they appear here.",
                );
            });
        }
        let several = ready(view) > 1;
        for speaker in bluetooth {
            self.speaker(ui, speaker, several, commands);
        }
        if !others.is_empty() {
            egui::CollapsingHeader::new("Other outputs").default_open(others.iter().any(|s| s.settings.enabled)).show(
                ui,
                |ui| {
                    for speaker in others {
                        self.speaker(ui, speaker, several, commands);
                    }
                },
            );
        }
    }

    fn speaker(&mut self, ui: &mut Ui, speaker: &SpeakerView, several: bool, commands: &mut Vec<Command>) {
        let mut settings = speaker.settings.clone();
        card(ui, |ui| {
            ui.horizontal(|ui| {
                ui.checkbox(&mut settings.enabled, RichText::new(&settings.name).size(16.0).strong());
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    let (text, color) = status(speaker, several);
                    ui.label(RichText::new(text).color(color.unwrap_or(ui.visuals().weak_text_color())));
                });
            });
            if !settings.enabled {
                return;
            }
            if let State::Failed(why) = &speaker.state {
                ui.label(RichText::new(format!("{why}. Trying again shortly.")).color(BAD));
            }
            ui.horizontal(|ui| {
                let mut percent = settings.volume * 100.0;
                if slider(ui, "Volume", &mut percent, 100.0, " %").changed() {
                    settings.volume = percent / 100.0;
                }
            });
            egui::CollapsingHeader::new("Adjust by hand").id_salt(&speaker.id).show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.spacing_mut().slider_width = 95.0;
                    slider(ui, "Delay", &mut settings.delay_ms, MAX_DELAY_MS, " ms")
                        .on_hover_text("If you hear this speaker before the others, add delay");
                    for (label, step) in [("−5", -5.0), ("−1", -1.0), ("+1", 1.0), ("+5", 5.0)] {
                        if ui.small_button(label).clicked() {
                            settings.delay_ms = (settings.delay_ms + step).clamp(0.0, MAX_DELAY_MS);
                        }
                    }
                });
                ui.horizontal(|ui| {
                    let label = row_label(ui, "Plays");
                    let picker = ComboBox::from_id_salt((&speaker.id, "channel")).selected_text(name(settings.channel));
                    let picker = picker.show_ui(ui, |ui| {
                        for channel in [Channel::Stereo, Channel::Left, Channel::Right, Channel::Mono] {
                            ui.selectable_value(&mut settings.channel, channel, name(channel));
                        }
                    });
                    picker.response.labelled_by(label.id);
                });
            });
        });
        let old = &speaker.settings;
        let changes = [
            (settings.enabled != old.enabled).then_some(Change::Enabled(settings.enabled)),
            (settings.volume != old.volume).then_some(Change::Volume(settings.volume)),
            (settings.delay_ms != old.delay_ms).then_some(Change::Delay(settings.delay_ms)),
            (settings.channel != old.channel).then_some(Change::Channel(settings.channel)),
        ];
        for change in changes.into_iter().flatten() {
            self.edits.push((speaker.id.clone(), change, Instant::now()));
            commands.push(Command::Change(speaker.id.clone(), change));
        }
    }
}

fn notice(ui: &mut Ui, view: &View) {
    if let Some(notice) = &view.notice {
        let color = if notice.problem { BAD } else { GOOD };
        Frame::new()
            .fill(color.gamma_multiply(0.15))
            .stroke(Stroke::new(1.0, color))
            .corner_radius(CornerRadius::same(8))
            .inner_margin(Margin::same(12))
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.label(&notice.text);
            });
    }
}

fn source(ui: &mut Ui, view: &View, commands: &mut Vec<Command>) {
    card(ui, |ui| {
        let any = view.speakers.iter().any(|s| s.settings.enabled);
        ui.horizontal(|ui| {
            ui.vertical(|ui| {
                ui.label(RichText::new("This computer's sound").size(16.0).strong());
                ui.label(match view.source {
                    Some(_) if ready(view) == 0 => "Waiting for a speaker to connect",
                    Some(Source::Computer) if view.waiting && cfg!(target_os = "macos") => {
                        "If macOS asks to record system audio, allow it"
                    }
                    Some(Source::Computer) if view.waiting => "Starting",
                    Some(Source::Computer) => "Playing on your speakers",
                    Some(Source::Beat) => "Playing the test beat",
                    None if any => "Playing normally",
                    None => "Turn on a speaker below to begin",
                });
            });
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if view.source.is_some() {
                    if ui.add(big_button("Stop", ui.visuals().widgets.inactive.bg_fill, None)).clicked() {
                        commands.push(Command::Play(None));
                    }
                } else {
                    let start = big_button("Start", ACCENT, Some(Color32::WHITE));
                    if ui.add_enabled(any, start).clicked() {
                        commands.push(Command::Play(Some(Source::Computer)));
                    }
                    if ui.add_enabled(any, Button::new("Test beat")).clicked() {
                        commands.push(Command::Play(Some(Source::Beat)));
                    }
                }
            });
        });
        if view.source == Some(Source::Computer) && !view.waiting && ready(view) > 0 {
            ui.add(ProgressBar::new(view.level.clamp(0.0, 1.0).sqrt()).desired_height(6.0).fill(GOOD));
            if view.level < 0.0005 {
                let hint = if cfg!(target_os = "macos") {
                    "No sound yet. Play something. If this stays, allow Syncly under System Settings, Privacy & \
                     Security, Screen & System Audio Recording, then quit and reopen it."
                } else {
                    "No sound yet. Play something in any app."
                };
                ui.label(RichText::new(hint).weak());
            }
        }
    });
}

fn line_up(ui: &mut Ui, view: &View, commands: &mut Vec<Command>) {
    ui.heading("Line up");
    card(ui, |ui| {
        if let Some((step, progress)) = &view.measuring {
            ui.label(step);
            ui.add(ProgressBar::new(*progress).show_percentage().fill(ACCENT));
            if ui.button("Cancel").clicked() {
                commands.push(Command::CancelMeasuring);
            }
            return;
        }
        ui.label(
            "Bluetooth speakers all lag by different amounts. Syncly plays a chirp on each one, listens with the \
             microphone, and delays the faster ones to match. Do this where you will be listening, and again whenever \
             a speaker reconnects or you hear an echo.",
        );
        let ready = ready(view) >= 2;
        ui.horizontal(|ui| {
            if ui.add_enabled(ready, big_button("Line up speakers", ACCENT, Some(Color32::WHITE))).clicked() {
                commands.push(Command::Measure);
            }
            if !ready {
                let ticked = view.speakers.iter().filter(|s| s.settings.enabled).count();
                let why =
                    if ticked >= 2 { "Waiting for a second speaker" } else { "Turn on two or more speakers first" };
                ui.label(RichText::new(why).weak());
            }
        });
        ui.horizontal(|ui| {
            let label = ui.label("Microphone");
            let current = view.microphones.iter().find(|m| Some(&m.id) == view.microphone.as_ref());
            let shown = current.map_or("None found", |m| m.name.as_str());
            let picker = ComboBox::from_id_salt("microphone").selected_text(shown).width(260.0).truncate();
            let picker = picker.show_ui(ui, |ui| {
                for m in &view.microphones {
                    if ui.selectable_label(Some(m) == current, &m.name).clicked() {
                        commands.push(Command::Microphone(m.id.clone()));
                    }
                }
            });
            picker.response.labelled_by(label.id);
        });
    });
}

fn row_label(ui: &mut Ui, text: &str) -> Response {
    ui.add_sized([60.0, 20.0], egui::Label::new(text))
}

/// A slider from zero with its label in front and its value behind, both named for screen readers.
fn slider(ui: &mut Ui, text: &str, value: &mut f32, max: f32, unit: &str) -> Response {
    let label = row_label(ui, text);
    let slider = ui.add(Slider::new(value, 0.0..=max).show_value(false)).labelled_by(label.id);
    let number = DragValue::new(value).range(0.0..=max).fixed_decimals(0).suffix(unit);
    slider | ui.add(number).labelled_by(label.id)
}

fn ready(view: &View) -> usize {
    view.speakers.iter().filter(|s| s.state == State::Ready).count()
}

fn status(speaker: &SpeakerView, several: bool) -> (&'static str, Option<Color32>) {
    match (&speaker.state, speaker.timing) {
        (State::Off, _) => ("", None),
        (State::Starting, _) => ("Starting", None),
        (State::Away, _) => ("Not connected", None),
        (State::Failed(_), _) => ("Not working", Some(BAD)),
        (State::Ready, Timing::Measured) => ("Lined up", Some(GOOD)),
        (State::Ready, Timing::NotHeard) => ("Not heard by the microphone", Some(BAD)),
        (State::Ready, Timing::Unsteady) => ("Timing kept changing", Some(BAD)),
        (State::Ready, Timing::Unknown) if several => ("Needs lining up", Some(BAD)),
        (State::Ready, Timing::Unknown) => ("On", None),
    }
}

fn name(channel: Channel) -> &'static str {
    match channel {
        Channel::Stereo => "Left and right",
        Channel::Left => "Left only",
        Channel::Right => "Right only",
        Channel::Mono => "Both mixed together",
    }
}

fn big_button(text: &str, fill: Color32, color: Option<Color32>) -> Button<'_> {
    let mut text = RichText::new(text).size(15.0).strong();
    if let Some(color) = color {
        text = text.color(color);
    }
    Button::new(text).fill(fill).min_size(Vec2::new(96.0, 34.0))
}

fn card(ui: &mut Ui, content: impl FnOnce(&mut Ui)) {
    Frame::new()
        .fill(ui.visuals().faint_bg_color)
        .stroke(ui.visuals().widgets.noninteractive.bg_stroke)
        .corner_radius(CornerRadius::same(10))
        .inner_margin(Margin::same(14))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.spacing_mut().item_spacing.y = 8.0;
            content(ui);
        });
}

fn set_style(ctx: &egui::Context) {
    ctx.all_styles_mut(|style| {
        style.spacing.button_padding = Vec2::new(12.0, 6.0);
        style.spacing.slider_width = 190.0;
        for font in style.text_styles.values_mut() {
            font.size *= 1.1;
        }
        for widget in
            [&mut style.visuals.widgets.inactive, &mut style.visuals.widgets.hovered, &mut style.visuals.widgets.active]
        {
            widget.corner_radius = CornerRadius::same(7);
        }
        // Plain text and unticked boxes are too faint by default.
        let (text, edge) = if style.visuals.dark_mode { (215, 110) } else { (45, 150) };
        style.visuals.widgets.noninteractive.fg_stroke.color = Color32::from_gray(text);
        style.visuals.widgets.inactive.bg_stroke = Stroke::new(1.0, Color32::from_gray(edge));
    });
}

fn open_bluetooth_settings() {
    let choices: &[&[&str]] = if cfg!(target_os = "macos") {
        &[&["open", "x-apple.systempreferences:com.apple.BluetoothSettings"]]
    } else {
        &[
            &["blueman-manager"],
            &["blueberry"],
            &["gnome-control-center", "bluetooth"],
            &["systemsettings", "kcm_bluetooth"],
        ]
    };
    let opened = choices.iter().any(|c| Process::new(c[0]).args(&c[1..]).spawn().is_ok());
    if !opened {
        log::warn!("no Bluetooth settings program was found");
    }
}

#[cfg(test)]
mod tests {
    use egui_kittest::Harness;
    use egui_kittest::kittest::Queryable;

    use super::*;

    fn speaker(name: &str, enabled: bool, state: State, timing: Timing) -> SpeakerView {
        let settings = crate::config::Speaker { name: name.into(), enabled, ..Default::default() };
        SpeakerView { id: name.to_lowercase(), bluetooth: true, settings, state, timing }
    }

    /// Shows the view, clicks the control with this label, and returns the commands that gave.
    fn click(view: View, label: &str) -> Vec<Command> {
        let state = (Panel::default(), Vec::new());
        let mut harness = Harness::builder().with_size([520.0, 900.0]).build_ui_state(
            |ui, (panel, sent): &mut (Panel, Vec<Command>)| sent.extend(panel.draw(ui, view.clone())),
            state,
        );
        harness.get_by_label(label).click();
        harness.run_steps(3);
        std::mem::take(&mut harness.state_mut().1)
    }

    #[test]
    fn ticking_a_speaker_turns_it_on() {
        let view = View { speakers: vec![speaker("JBL", false, State::Off, Timing::Unknown)], ..View::default() };
        let commands = click(view, "JBL");
        let [Command::Change(id, change)] = &commands[..] else { panic!("{} commands", commands.len()) };
        assert_eq!((id.as_str(), *change), ("jbl", Change::Enabled(true)));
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
        assert!(matches!(click(with(State::Ready), "Line up speakers")[..], [Command::Measure]));
    }

    #[test]
    fn start_and_stop() {
        let mut view = View { speakers: vec![speaker("JBL", true, State::Ready, Timing::Unknown)], ..View::default() };
        assert!(matches!(click(view.clone(), "Start")[..], [Command::Play(Some(Source::Computer))]));
        view.source = Some(Source::Computer);
        assert!(matches!(click(view, "Stop")[..], [Command::Play(None)]));
        assert!(click(View::default(), "Start").is_empty(), "nothing to play on");
    }
}
