//! The window.

mod controls;
#[cfg(test)]
mod cost;
mod icons;
#[cfg(target_os = "macos")]
mod macos;
#[cfg(test)]
mod pictures;
#[cfg(test)]
mod screen;
mod style;
#[cfg(test)]
mod tests;
mod words;

use std::process::Command as Process;
use std::sync::Arc;
use std::time::Duration;

use eframe::egui::{
    self, Align, CentralPanel, Color32, Event, Frame, Galley, Id, Popup, Pos2, Rect, Response, ScrollArea, Sense,
    Stroke, StrokeKind, Ui, UiBuilder, UiKind, UiStackInfo, Vec2, pos2, vec2,
};

use crate::config::{Change, LIVE_FROM_MS, MAX_DELAY_MS, Preferences};
use crate::engine::{Command, Engine, Source, SpeakerView, State, Timing, Together, View};
use crate::renderer::Channel;
use controls::{Key, Light, Part, Quiet, Sheet, Side, Slide, choice, close, lamp, news, ring, switch};
pub use style::set_style;
use style::{
    EMPTY, HEADING, HEADLINE, SMALL, SMALL_STRONG, STRONG_TEXT, SUBTITLE, TEXT, TITLE, glide_on, kit, lay, moves, now,
    set_motion,
};
use words::{Next, Tone};

/// The left half, with the big button.
const STAGE_WIDTH: f32 = 312.0;
/// In a narrower window the two halves are above each other.
const STACK_BELOW: f32 = 700.0;
/// Between a speaker and the next one, and how narrow one can be.
const GAP: f32 = 12.0;
const STRIP_WIDTH: std::ops::RangeInclusive<f32> = 112.0..=210.0;
/// Without a sound for this long, there is nothing playing.
const SILENT_SECONDS: f64 = 1.5;
/// The computer's sound is silent below this.
const SILENCE: f32 = 0.0005;
/// Another press of the big button or a speaker's key this soon belongs to a double click. By then it already does the
/// opposite.
const DOUBLE_CLICK_SECONDS: f64 = 0.5;
const DOUBLE_CLICK_POINTS: f32 = 6.0;
/// How long the tick is shown after lining up, and the good news about it.
const TICK_SECONDS: f64 = 1.9;
const NEWS_SECONDS: f64 = 6.5;

pub struct Window {
    engine: Engine,
    panel: Panel,
}

impl Window {
    pub fn new(ctx: &egui::Context, engine: Engine) -> Self {
        set_style(ctx);
        let panel = Panel::new(open_bluetooth_settings);
        #[cfg(target_os = "macos")]
        let panel = Panel { wheel_is_turned_round: Some(macos::wheel_is_turned_round), ..panel };
        Self { engine, panel }
    }
}

impl eframe::App for Window {
    fn ui(&mut self, ui: &mut Ui, _: &mut eframe::Frame) {
        for command in self.panel.draw(ui, self.engine.view()) {
            self.engine.send(command);
        }
        // The engine changes on its own. Whatever moves asks to be drawn sooner.
        ui.ctx().request_repaint_after(Duration::from_millis(100));
    }
}

/// Everything in the window, separate from the engine so it can be tested.
#[derive(Default)]
pub struct Panel {
    /// How many commands have been given. The engine counts how many it has carried out, see `View::handled`.
    given: u64,
    /// What was changed here, and by which command. Shown as if it were so until the engine has carried that out,
    /// which can take seconds while it opens or closes a speaker.
    edits: Vec<(String, Change, u64)>,
    preferred: Option<(Preferences, u64)>,
    asked: Vec<(Command, u64)>,
    /// Stop has been pressed, but it still plays.
    stopping: bool,
    /// When the big button was last pressed, and the key of which speaker.
    pressed_at: Option<f64>,
    switched: Option<(String, Option<Pos2>, f64)>,
    /// Where the slider for `live_from_ms` is while it is being dragged.
    live_from_ms: Option<f32>,
    settings_open: bool,
    /// Whoever opened a panel with the keyboard goes on inside it, at this control.
    go_inside: Option<Id>,
    /// `None` until there are any.
    others_open: Option<bool>,
    /// The speaker being adjusted by hand, and whether that is still open.
    adjusted: String,
    adjusting: bool,
    was_measuring: bool,
    lined_up_at: Option<f64>,
    silent_since: Option<f64>,
    /// How loud the halo round the button is, 0 to 1.
    halo: f32,
    /// Opens the system's Bluetooth settings.
    open_bluetooth: Option<fn()>,
    /// Whether a wheel that is turned up is reported as going down.
    wheel_is_turned_round: Option<fn() -> bool>,
}

impl Panel {
    pub fn new(open_bluetooth: fn()) -> Self {
        Self { open_bluetooth: Some(open_bluetooth), ..Self::default() }
    }

    pub fn draw(&mut self, ui: &mut Ui, mut view: View) -> Vec<Command> {
        // A key that is held down repeats itself. That is meant for the arrows, and not for pressing a button over
        // and over.
        let again = |e: &Event| matches!(e, Event::Key { key: egui::Key::Space | egui::Key::Enter, repeat: true, .. });
        ui.input_mut(|i| i.events.retain(|e| !again(e)));

        let rolls = |e: &Event| matches!(e, Event::MouseWheel { .. });
        let turned_round = self.wheel_is_turned_round.filter(|_| ui.input(|i| i.events.iter().any(rolls)));
        controls::set_wheel_turned_round(ui, turned_round.is_some_and(|ask| ask()));

        let open = |command: &u64| *command > view.handled;
        self.edits.retain(|(.., command)| open(command));
        self.preferred.take_if(|(_, command)| !open(command));
        self.asked.retain(|(_, command)| open(command));
        for (id, change, _) in &self.edits {
            if let Some(speaker) = view.speakers.iter_mut().find(|s| s.id == *id) {
                as_if_changed(speaker, *change);
            }
        }
        if let Some((preferences, _)) = self.preferred {
            view.preferences = preferences;
        }
        let plays = view.source.is_some();
        for (command, _) in &self.asked {
            match command {
                Command::Play(source) => {
                    (view.source, view.waiting) = (*source, *source == Some(Source::Computer));
                }
                Command::CancelMeasuring => {
                    view.measuring = None;
                    view.speakers.iter_mut().for_each(|s| s.chirping = false);
                }
                _ => {}
            }
        }
        self.stopping = plays && view.source.is_none() && view.measuring.is_none();
        set_motion(ui.ctx(), view.preferences.animations);
        self.notice_changes(ui, &view);

        let mut commands = vec![];
        self.keyboard(ui, &view, &mut commands);
        let ground = Frame::NONE.fill(kit(ui).ground);
        CentralPanel::default().frame(ground).show(ui, |ui| {
            ui.spacing_mut().item_spacing = Vec2::ZERO;
            let window = ui.max_rect();
            let right = if window.width() < STACK_BELOW {
                ScrollArea::vertical().id_salt("all").auto_shrink(false).show(ui, |ui| {
                    let above = self.stage(ui, &view, 0.0, &mut commands).height();
                    self.speakers(ui, &view, window.height() - above, true, &mut commands);
                });
                window
            } else {
                let (left, right) = window.split_left_right_at_x(window.left() + STAGE_WIDTH);
                let half = |ui: &mut Ui, rect: Rect, draw: &mut dyn FnMut(&mut Ui)| {
                    let color = if rect == left { kit(ui).ground } else { kit(ui).panel };
                    let mut ui = ui.new_child(on_color(color).max_rect(rect).id_salt(("half", rect == left)));
                    ScrollArea::vertical().auto_shrink(false).show(&mut ui, draw);
                };
                half(ui, left, &mut |ui| {
                    self.stage(ui, &view, window.height(), &mut commands);
                });
                half(ui, right, &mut |ui| self.speakers(ui, &view, window.height(), false, &mut commands));
                right.with_min_x(right.left() + 1.0)
            };
            self.by_hand(ui, &view, right, &mut commands);
            self.settings(ui, &view, window, &mut commands);
        });
        controls::wheel_moves_the_rest(ui);
        self.given += commands.len() as u64;
        commands
    }

    fn notice_changes(&mut self, ui: &Ui, view: &View) {
        let now = now(ui);
        let measuring = view.measuring.is_some();
        if !view.notice.as_ref().is_some_and(|n| n.lined_up()) {
            self.lined_up_at = None;
        } else if self.was_measuring && !measuring {
            self.lined_up_at = Some(now);
        }
        self.was_measuring = measuring;

        let listening = view.source == Some(Source::Computer) && !view.waiting && words::ready(view) > 0;
        if listening && view.level < SILENCE {
            self.silent_since.get_or_insert(now);
        } else {
            self.silent_since = None;
        }

        let others = view.speakers.iter().filter(|s| !s.bluetooth);
        if self.others_open.is_none() && others.clone().next().is_some() {
            self.others_open = Some(others.clone().any(|s| s.settings.enabled));
        }
        if !view.speakers.iter().any(|s| s.id == self.adjusted) {
            self.adjusting = false;
        }
    }

    /// Seconds since the speakers were lined up from here.
    fn since_lined_up(&self, ui: &Ui) -> f64 {
        self.lined_up_at.map_or(f64::INFINITY, |when| now(ui) - when)
    }

    fn keyboard(&mut self, ui: &Ui, view: &View, commands: &mut Vec<Command>) {
        if Popup::is_any_open(ui.ctx()) {
            return;
        }
        if ui.input(|i| i.key_pressed(egui::Key::Escape)) {
            if self.settings_open {
                self.settings_open = false;
            } else {
                self.adjusting = false;
            }
        }
        let free = ui.memory(|m| m.focused()).is_none();
        if free && view.measuring.is_none() && ui.input(|i| i.key_pressed(egui::Key::Space)) {
            self.start_or_stop(ui, view, commands);
        }
    }

    /// What the big button does.
    fn start_or_stop(&mut self, ui: &Ui, view: &View, commands: &mut Vec<Command>) {
        let now = now(ui);
        if self.pressed_at.replace(now).is_some_and(|before| now - before < DOUBLE_CLICK_SECONDS) {
            return;
        }
        if view.measuring.is_some() {
            self.ask(Command::CancelMeasuring, commands);
        } else if view.source.is_some() {
            self.ask(Command::Play(None), commands);
        } else if words::any_on(view) {
            self.ask(Command::Play(Some(Source::Computer)), commands);
        }
    }

    fn ask(&mut self, command: Command, commands: &mut Vec<Command>) {
        commands.push(command.clone());
        self.asked.push((command, self.given + commands.len() as u64));
    }

    /// The big button and what is going on. Returns where that is.
    fn stage(&mut self, ui: &mut Ui, view: &View, height: f32, commands: &mut Vec<Command>) -> Rect {
        let kit = kit(ui);
        let silent = self.silent_since.is_some_and(|when| now(ui) - when >= SILENT_SECONDS);
        let (headline, line, line_tone) = if self.stopping {
            ("Stopping".to_owned(), "This computer gets its sound back".to_owned(), Tone::Plain)
        } else {
            words::headline(view, silent)
        };
        let headline = lay(ui, &headline, HEADLINE, 272.0, usize::MAX, Align::Center);
        let line = lay(ui, &line, TEXT, 264.0, usize::MAX, Align::Center);
        let (hint, hint_tone) = words::hint(view, self.since_lined_up(ui) > NEWS_SECONDS);
        let hint = lay(ui, hint, SMALL, 244.0, usize::MAX, Align::Center);
        let hint_height = hint.size().y.max(35.1);
        let needed = 264.0 + headline.size().y + 3.0 + line.size().y + 14.0 + 34.0 + 10.0 + hint_height + 14.0;

        let size = vec2(ui.available_width(), needed.max(height));
        let (area, _) = ui.allocate_exact_size(size, Sense::hover());
        let center = area.center().x;
        let top = area.top();
        self.top_buttons(ui, view, Rect::from_center_size(pos2(center, top + 27.0), vec2(284.0, 30.0)), commands);
        self.big_button(ui, view, pos2(center, top + 150.0), commands);
        let color = |tone| match tone {
            Tone::Plain => kit.dim,
            Tone::Fine => kit.say,
            Tone::Look => kit.warn,
        };
        let below = news(ui, Id::unique("headline"), pos2(center, top + 264.0), &headline, kit.ink).bottom();
        news(ui, Id::unique("line"), pos2(center, below + 3.0), &line, color(line_tone));
        let key =
            Rect::from_center_size(pos2(center, area.bottom() - 14.0 - hint_height - 10.0 - 17.0), vec2(244.0, 34.0));
        self.line_up_key(ui, view, key, commands);
        news(ui, Id::unique("hint"), pos2(center, key.bottom() + 10.0), &hint, color(hint_tone));
        area
    }

    fn top_buttons(&mut self, ui: &mut Ui, view: &View, row: Rect, commands: &mut Vec<Command>) {
        let enabled = view.source.is_none() && words::any_on(view);
        let beat = Quiet { enabled, ..Quiet::new(Id::unique("beat"), "Test beat", &icons::KNOCK) };
        let beat = beat.show(ui, row.left_center(), Align::LEFT);
        if beat.on_hover_text("A steady knock. It makes any echo easy to hear").clicked() {
            self.ask(Command::Play(Some(Source::Beat)), commands);
        }
        let settings = Quiet::new(Id::unique("settings"), "Settings", &icons::SLIDERS);
        let settings = Quiet { lit: self.settings_open, ..settings }.show(ui, row.right_center(), Align::RIGHT);
        ui.ctx().accesskit_node_builder(settings.id, |node| node.set_expanded(self.settings_open));
        if settings.clicked() {
            self.settings_open = !self.settings_open;
            let by_keyboard = self.settings_open && settings.has_focus();
            self.go_inside = by_keyboard.then(|| Id::unique("close settings"));
        }
    }

    fn big_button(&mut self, ui: &mut Ui, view: &View, center: Pos2, commands: &mut Vec<Command>) {
        self.draw_halo(ui, view, center);
        draw_ring(ui, view, center);

        let measuring = view.measuring.is_some();
        let playing = view.source.is_some();
        let (word, tip) = if measuring {
            ("Cancel", "Stop lining up")
        } else if playing {
            ("Stop", "Give the computer its normal sound back (Space)")
        } else {
            ("Start", "Play this computer’s sound on the speakers (Space)")
        };
        let enabled = measuring || playing || words::any_on(view);
        let next = words::next(view, self.since_lined_up(ui) < TICK_SECONDS);
        let key = Key {
            main: next == Some(Next::Start) || !enabled,
            enabled,
            radius: 70.0,
            depth: 4.0,
            ..Key::new(Id::unique("big"), Rect::from_center_size(center, Vec2::splat(140.0)), word)
        };
        let waiting = playing && !measuring && view.waiting;
        let key = key.show(ui, |ui, face, ink| {
            let share = style::since_change(ui, Id::unique("symbol"), &(word, waiting), 0.24);
            let at = face.center() - vec2(0.0, 12.0);
            let (size, color) = (26.0 * (0.7 + 0.3 * share), ink.gamma_multiply(share));
            let painter = ui.painter();
            if waiting {
                let turns = if moves(ui) { (now(ui) / 0.9).fract() } else { 0.0 };
                icons::wait(painter, at, size, turns as f32, color);
                if moves(ui) {
                    ui.ctx().request_repaint_after(Duration::from_millis(33));
                }
            } else if measuring {
                icons::icon(painter, &icons::CROSS, at, size, color);
            } else if playing {
                icons::stop(painter, at, size * 24.0 / 26.0, color);
            } else {
                icons::start(painter, at, size, color);
            }
            let text = lay(ui, word, SUBTITLE, 140.0, 1, Align::Center);
            painter.galley(face.center() + vec2(0.0, 5.0), text, ink);
        });
        if key.on_hover_text(tip).clicked() {
            self.start_or_stop(ui, view, commands);
        }
    }

    /// A soft disc behind the button that grows with the sound.
    fn draw_halo(&mut self, ui: &Ui, view: &View, center: Pos2) {
        let heard = view.measuring.is_none() && !view.waiting && words::ready(view) > 0;
        let loudness = match view.source.filter(|_| heard) {
            Some(Source::Computer) if view.level >= SILENCE => view.level.clamp(0.0, 1.0).sqrt(),
            Some(Source::Beat) => 0.35,
            _ => 0.0,
        };
        if moves(ui) {
            let seconds = ui.input(|i| i.unstable_dt).min(0.1);
            self.halo += (loudness - self.halo) * (1.0 - (-seconds / 0.07).exp());
            if (self.halo - loudness).abs() < 0.004 {
                self.halo = loudness;
            }
            // The engine tells the loudness 20 times per second. Drawing more often would cost more than it shows.
            if self.halo != loudness || loudness > 0.0 && view.source == Some(Source::Computer) {
                ui.ctx().request_repaint_after(Duration::from_millis(50));
            }
        } else {
            self.halo = if loudness > 0.0 { 0.55 } else { 0.0 };
        }
        if self.halo > 0.0 {
            let color = kit(ui).accent[0].gamma_multiply(self.halo * 0.34);
            ui.painter().circle_filled(center, 72.0 * (0.96 + 0.3 * self.halo), color);
        }
    }

    fn line_up_key(&mut self, ui: &mut Ui, view: &View, rect: Rect, commands: &mut Vec<Command>) {
        let seconds = self.since_lined_up(ui);
        let (measuring, ticked) = (view.measuring.as_ref(), seconds < TICK_SECONDS);
        let next = words::next(view, ticked) == Some(Next::LineUp);
        let enabled = words::several(view) || measuring.is_some();
        let word = match measuring {
            Some((step, _)) if step.starts_with("Listening") => "Listening",
            Some(_) => "Getting ready",
            None if ticked => "Lined up",
            None if next || !enabled => "Line up speakers",
            None => "Line up again",
        };
        let key = Key { main: next || !enabled, enabled, ..Key::new(Id::unique("line up"), rect, word) };
        let key = key.show(ui, |ui, face, ink| {
            if ticked && measuring.is_none() {
                let share = if moves(ui) { (seconds / 0.3).min(1.0) } else { 1.0 };
                if share < 1.0 {
                    ui.ctx().request_repaint();
                }
                return controls::done(ui, face, word, share as f32, ink);
            }
            if let Some((_, share)) = measuring {
                controls::fill_key(ui, face, 9.0, *share);
            }
            controls::center(ui, face, word, STRONG_TEXT, ink);
        });
        if let Some((_, share)) = measuring {
            ui.ctx().accesskit_node_builder(key.id, |node| node.set_value(format!("{:.0} %", share * 100.0)));
        }
        if key.clicked() && measuring.is_none() && !ticked {
            commands.push(Command::Measure);
        }
    }

    /// The speakers, and below them what keeps them together.
    fn speakers(&mut self, ui: &mut Ui, view: &View, height: f32, stacked: bool, commands: &mut Vec<Command>) {
        let kit = kit(ui);
        let open = self.others_open == Some(true);
        let (bluetooth, others): (Vec<_>, Vec<_>) = view.speakers.iter().partition(|s| s.bluetooth);
        let shown: Vec<_> =
            bluetooth.iter().chain(others.iter().filter(|s| open || s.settings.enabled)).copied().collect();

        let width = ui.available_width() - 41.0;
        let row = Row::new(ui, view, &shown, width);
        let foot = Foot::new(ui, view, width);
        let row_height = if shown.is_empty() { 180.0 } else { row.least_height() };
        let size = vec2(ui.available_width(), (52.0 + row_height + 16.0 + foot.height).max(height));
        let (area, _) = ui.allocate_exact_size(size, Sense::hover());
        ui.painter().rect_filled(area, 0.0, kit.panel);
        let line = Stroke::new(1.0, kit.line);
        if stacked {
            ui.painter().hline(area.x_range(), area.top() + 0.5, line);
        } else {
            ui.painter().vline(area.left() + 0.5, area.y_range(), line);
        }
        let inside = Rect::from_min_max(area.min + vec2(21.0, 12.0), area.max - vec2(20.0, 16.0));

        let middle = inside.top() + 16.0;
        let title = lay(ui, "Speakers", HEADING, width, 1, Align::LEFT);
        let at = pos2(inside.left(), middle - title.size().y / 2.0);
        controls::words(ui, Id::unique("speakers"), at, &title, kit.ink);
        let mut end = pos2(inside.right() + 9.0, middle);
        let add = Quiet::new(Id::unique("add"), "Add a speaker", &icons::PLUS).show(ui, end, Align::RIGHT);
        end.x = add.rect.left() - 4.0;
        let mut connect = add.on_hover_text("Opens this computer’s Bluetooth settings").clicked();
        if !others.is_empty() {
            let key = Quiet::new(Id::unique("others"), "Other outputs", &icons::DOWN);
            if (Quiet { opens: Some(open), ..key }).show(ui, end, Align::RIGHT).clicked() {
                self.others_open = Some(!open);
            }
        }

        let foot_top = area.bottom() - foot.height;
        let middle =
            Rect::from_min_max(pos2(inside.left(), inside.top() + 40.0), pos2(inside.right(), foot_top - 16.0));
        self.strips(ui, view, &shown, &row, middle, stacked, commands);
        let left = Rect::from_min_max(
            pos2(middle.left() + row.width_of(shown.len()), middle.top() - 8.0),
            pos2(middle.right(), foot_top),
        );
        if bluetooth.is_empty() && left.width() >= 240.0 {
            connect |= nothing_connected(ui, left, words::next(view, false) == Some(Next::Connect));
        }
        if let Some(open) = self.open_bluetooth.filter(|_| connect) {
            open();
        }
        let foot_area = Rect::from_min_max(pos2(inside.left(), foot_top), inside.max);
        self.foot(ui, view, &foot, foot_area, commands);
    }

    /// The speakers side by side. If there are too many, they can be scrolled.
    #[expect(clippy::too_many_arguments)]
    fn strips(
        &mut self,
        ui: &mut Ui,
        view: &View,
        shown: &[&SpeakerView],
        row: &Row,
        area: Rect,
        stacked: bool,
        commands: &mut Vec<Command>,
    ) {
        if shown.is_empty() {
            return;
        }
        // The scroll bar is below the speakers, and their edges need a little room.
        let room = Rect::from_min_max(area.min - vec2(2.0, 0.0), area.max + vec2(2.0, 13.0));
        let mut ui = ui.new_child(on_color(kit(ui).panel).max_rect(room).id_salt("strips"));
        // The wheel moves them sideways, unless it is needed to scroll the window.
        ui.style_mut().always_scroll_the_only_direction = !stacked;
        ScrollArea::horizontal().auto_shrink(false).show(&mut ui, |ui| {
            let size = vec2(row.width_of(shown.len()) - GAP + 4.0, room.height());
            let (all, _) = ui.allocate_exact_size(size, Sense::hover());
            for (i, speaker) in (0_u8..).zip(shown) {
                let left = all.left() + 2.0 + f32::from(i) * (row.width + GAP);
                let strip = Rect::from_min_size(pos2(left, area.top()), vec2(row.width, area.height()));
                self.strip(ui, view, speaker, row, usize::from(i), strip, commands);
            }
        });
    }

    #[expect(clippy::too_many_arguments)]
    fn strip(
        &mut self,
        ui: &mut Ui,
        view: &View,
        speaker: &SpeakerView,
        row: &Row,
        place: usize,
        rect: Rect,
        commands: &mut Vec<Command>,
    ) {
        let kit = kit(ui);
        let id = Id::unique(("speaker", &speaker.id));
        let settings = &speaker.settings;
        let rect = controls::snap(ui, rect);
        ui.painter().rect(rect, 14.0, kit.ground, Stroke::new(1.0, kit.line), StrokeKind::Inside);
        let inside = rect.shrink2(vec2(row.margin, 14.0));

        let (name, status, tone) = &row.texts[place];
        let below = controls::words(ui, id.with("name"), inside.min - vec2(0.0, 0.5), name, kit.ink).bottom() + 4.0;
        let (light, color) = match (&speaker.state, tone) {
            (_, Tone::Look) => (Light::Look, kit.warn),
            (State::Off | State::Away, _) => (Light::Dark, kit.dim),
            (State::Starting, _) => (Light::Half, kit.dim),
            _ if view.measuring.is_some() && settings.line_up && !speaker.chirping => (Light::Half, kit.dim),
            (_, Tone::Fine) => (Light::Fine, kit.say),
            _ => (Light::Fine, kit.dim),
        };
        lamp(ui, id.with("lamp"), pos2(inside.left() + 7.0, below + SMALL.line / 2.0), light);
        news(ui, id.with("status"), pos2(inside.left() + 20.0, below), status, color);

        let keys = inside.with_min_y(inside.bottom() - 34.0);
        let on = settings.enabled;
        let name = format!("Play on {}", settings.name);
        let key = Key::new(id.with("on"), keys.with_max_x(keys.right() - 46.0), &name);
        let key = Key { latch: Some(on), ..key };
        let key = key.show(ui, |ui, face, ink| {
            let text = lay(ui, if on { "On" } else { "Off" }, STRONG_TEXT, face.width(), 1, Align::LEFT);
            let left = face.center().x - (8.0 + 8.0 + text.size().x) / 2.0;
            let light = if on { Light::Fine } else { Light::Dark };
            lamp(ui, id.with("power"), pos2(left + 4.0, face.center().y), light);
            ui.painter().galley(pos2(left + 16.0, face.center().y - text.size().y / 2.0), text, ink);
        });
        if key.clicked() {
            // Off and on again would cost a speaker its place among the others. And if one is not shown any more once it
            // is off, another one has moved under the mouse.
            let (now, at) = (now(ui), key.interact_pointer_pos());
            let before = self.switched.replace((speaker.id.clone(), at, now));
            let again = before.is_some_and(|(id, place, when)| {
                let same_place = place.zip(at).is_some_and(|(a, b)| a.distance(b) < DOUBLE_CLICK_POINTS);
                now - when < DOUBLE_CLICK_SECONDS && (id == speaker.id || same_place)
            });
            if !again {
                self.change(speaker, Change::Enabled(!on), commands);
            }
        }
        let name = format!("Adjust {} by hand", settings.name);
        let key = Key::new(id.with("by hand"), keys.with_min_x(keys.right() - 38.0), &name);
        let key = key.show(ui, |ui, face, ink| icons::icon(ui.painter(), &icons::SLIDERS, face.center(), 18.0, ink));
        let open = self.adjusting && self.adjusted == speaker.id;
        ui.ctx().accesskit_node_builder(key.id, |node| node.set_expanded(open));
        let key = key.on_hover_text("Adjust by hand");
        if key.clicked() {
            self.adjusting = !open;
            self.adjusted.clone_from(&speaker.id);
            self.go_inside = (!open && key.has_focus()).then(|| Id::unique("close adjusting"));
        }

        let middle = Rect::from_min_max(
            pos2(inside.left(), inside.top() + row.names_height + 10.0),
            pos2(inside.right(), keys.top() - 10.0),
        );
        let why = match &speaker.state {
            State::Away => "Switch it on or bring it closer. It joins in by itself.".to_owned(),
            State::Failed(why) => format!("{}. Trying again shortly.", why.trim_end_matches('.')),
            _ => return self.volume(ui, view, speaker, id, middle, commands),
        };
        let rows = (middle.height() / SMALL.line) as usize;
        let text = lay(ui, &why, SMALL, middle.width(), rows, Align::LEFT);
        let at = pos2(middle.left(), middle.center().y - text.size().y / 2.0);
        controls::words(ui, id.with("why"), at, &text, kit.dim);
    }

    fn volume(
        &mut self,
        ui: &mut Ui,
        view: &View,
        speaker: &SpeakerView,
        id: Id,
        area: Rect,
        commands: &mut Vec<Command>,
    ) {
        let faded = glide_on(ui, id.with("faded"), !speaker.settings.enabled, 0.2) * 0.55;
        let mut percent = speaker.settings.volume * 100.0;
        let slide = Slide {
            id: id.with("volume"),
            name: &format!("{} volume", speaker.settings.name),
            range: 0.0..=100.0,
            step: 1.0,
            key_step: 2.0,
        };
        let warn = speaker.settings.enabled && speaker.muted || words::too_quiet(speaker, view);
        let fader = area.with_max_y(area.bottom() - SUBTITLE.line - 10.0);
        if slide.show_upright(ui, fader, warn, faded, &mut percent).changed() {
            self.change(speaker, Change::Volume(percent / 100.0), commands);
        }
        let number = lay(ui, &format!("{percent:.0} %"), SUBTITLE, area.width(), 1, Align::Center);
        let at = pos2(area.center().x, area.bottom() - SUBTITLE.line);
        ui.painter().galley(at, number, kit(ui).faded(faded).ink);
    }

    /// What keeps the speakers together, and the microphone that is used for it.
    fn foot(&mut self, ui: &mut Ui, view: &View, foot: &Foot, area: Rect, commands: &mut Vec<Command>) {
        let kit = kit(ui);
        ui.painter().hline(area.x_range(), area.top() + 0.5, Stroke::new(1.0, kit.line));
        let area = area.with_min_y(area.top() + 15.0);
        let (left, right) = if foot.wide {
            (area.with_max_x(area.right() - 234.0), area.with_min_x(area.right() - 206.0))
        } else {
            (area.with_max_y(area.top() + foot.text_height()), area.with_min_y(area.bottom() - 58.0))
        };

        let text = Rect::from_center_size(left.center(), vec2(left.width(), foot.text_height()));
        ui.painter().galley(text.min - vec2(0.0, 1.0), foot.title.clone(), kit.ink);
        let color = match view.live {
            Some((_, Together::Fine)) if view.source.is_some() && words::several(view) => kit.say,
            Some((_, Together::Problem)) => kit.warn,
            _ => kit.dim,
        };
        news(ui, Id::unique("live"), text.min + vec2(0.0, foot.title.size().y + 0.5), &foot.live, color);
        let knob = Rect::from_center_size(pos2(text.right() - 19.0, text.center().y), vec2(38.0, 22.0));
        let on = view.preferences.live_sync;
        if switch(ui, Id::unique("live sync"), text, knob, on, LIVE_TITLE).clicked() {
            self.prefer(Preferences { live_sync: !on, ..view.preferences }, commands);
        }

        let title = lay(ui, "Microphone", STRONG_TEXT, right.width(), 1, Align::LEFT);
        let top = right.center().y - 29.0;
        ui.painter().galley(pos2(right.left(), top - 0.5), title, kit.ink);
        let key = Rect::from_min_size(pos2(right.left(), top + 24.0), vec2(right.width(), 34.0));
        let current = view.microphones.iter().find(|m| Some(&m.id) == view.microphone.as_ref());
        let shown = current.map_or("None found", |m| m.name.as_str());
        let some = !view.microphones.is_empty();
        let key = controls::picker(ui, Id::unique("microphone"), key, "Microphone", shown, some);
        Popup::menu(&key).gap(5.0).width(right.width() - 14.0).show(|ui| {
            ui.set_min_width(right.width() - 14.0);
            ui.spacing_mut().button_padding = vec2(8.0, 5.0);
            for m in &view.microphones {
                if ui.selectable_label(Some(m) == current, &m.name).clicked() {
                    commands.push(Command::Microphone(m.id.clone()));
                }
            }
        });
    }

    fn by_hand(&mut self, ui: &mut Ui, view: &View, half: Rect, commands: &mut Vec<Command>) {
        let Some(speaker) = view.speakers.iter().find(|s| s.id == self.adjusted) else { return };
        let mut area = half.shrink(12.0);
        area.min.y = area.min.y.max(area.bottom() - 279.0);
        let sheet = Sheet {
            id: Id::unique("by hand"),
            name: "Adjust by hand",
            open: self.adjusting,
            rect: area,
            within: half,
            from: Side::Below,
        };
        sheet.show(ui, |ui, area| {
            ScrollArea::vertical().auto_shrink(false).show(ui, |ui| {
                let (all, _) = ui.allocate_exact_size(vec2(area.width(), 279.0), Sense::hover());
                self.by_hand_inside(ui, speaker, all.shrink2(vec2(18.0, 0.0)), commands);
            });
        });
    }

    fn by_hand_inside(&mut self, ui: &mut Ui, speaker: &SpeakerView, area: Rect, commands: &mut Vec<Command>) {
        let kit = kit(ui);
        let settings = &speaker.settings;
        let id = Id::unique(("by hand", &speaker.id));
        let mut top = area.top() + 10.0;
        let text = |ui: &Ui, salt: &str, at: Pos2, text: &Arc<Galley>, color| {
            controls::words(ui, id.with(salt), at, text, color);
        };
        let name = lay(ui, &settings.name, SUBTITLE, area.width() - 40.0, 1, Align::LEFT);
        text(ui, "name", pos2(area.left(), top + 15.0 - name.size().y / 2.0), &name, kit.ink);
        let cross = pos2(area.right() - 7.0, top + 15.0);
        let cross = close(ui, Id::unique("close adjusting"), cross, "Close adjusting");
        self.go_inside(ui, &cross);
        if cross.clicked() {
            self.adjusting = false;
        }
        top += 34.0;

        let title = lay(ui, "Hold it back", STRONG_TEXT, area.width(), 1, Align::LEFT);
        text(ui, "hold", pos2(area.left(), top), &title, kit.ink);
        let number_top = top;
        top += title.size().y + 0.5;
        let about = "If you hear this speaker before the others, hold it back a little.";
        let about = lay(ui, about, SMALL, area.width(), 1, Align::LEFT);
        text(ui, "about", pos2(area.left(), top), &about, kit.dim);
        top += about.size().y + 4.5;
        let slide = Slide {
            id: id.with("delay"),
            name: &format!("Hold {} back", settings.name),
            range: 0.0..=MAX_DELAY_MS,
            step: 1.0,
            key_step: 1.0,
        };
        let rail = Rect::from_min_size(pos2(area.left() + 10.0, top), vec2(area.width() - 20.0, 24.0));
        let mut delay = settings.delay_ms;
        let mut changed = slide.show(ui, rail, &mut delay).changed();
        top += 30.5;
        let width = (area.width() - 24.0) / 4.0;
        for (i, (label, step)) in (0_u8..).zip([("−5 ms", -5.0), ("−1 ms", -1.0), ("+1 ms", 1.0), ("+5 ms", 5.0)]) {
            let rect = Rect::from_min_size(pos2(area.left() + f32::from(i) * (width + 8.0), top), vec2(width, 28.0));
            if (Key { radius: 7.0, ..Key::new(id.with(label), rect, label) })
                .show_text(ui, label, SMALL_STRONG)
                .clicked()
            {
                delay = (delay + step).clamp(0.0, MAX_DELAY_MS);
                changed = true;
            }
        }
        top += 40.0;
        let number = lay(ui, &format!("{delay:.0} ms"), TEXT, area.width(), 1, Align::RIGHT);
        text(ui, "delay number", pos2(area.right(), number_top), &number, kit.ink);
        if changed {
            self.change(speaker, Change::Delay(delay), commands);
        }

        let title = lay(ui, "Plays", STRONG_TEXT, area.width(), 1, Align::LEFT);
        text(ui, "plays", pos2(area.left(), top), &title, kit.ink);
        top += title.size().y + 8.0;
        let channels = [Channel::Stereo, Channel::Left, Channel::Right, Channel::Mono].map(|c| (c, name_of(c)));
        let rect = Rect::from_min_size(pos2(area.left(), top), vec2(area.width(), 32.0));
        if let Some(channel) = choice(ui, id.with("channel"), rect, &channels, settings.channel) {
            self.change(speaker, Change::Channel(channel), commands);
        }
        top += 44.0;

        let on = settings.line_up;
        let about = "Turn off for headphones. The microphone cannot hear them.";
        let row = Rect::from_min_max(pos2(area.left(), top), area.max);
        if setting(ui, id.with("line up"), row, "Include when lining up", about, on, true).1 {
            self.change(speaker, Change::LineUp(!on), commands);
        }
    }

    fn settings(&mut self, ui: &mut Ui, view: &View, window: Rect, commands: &mut Vec<Command>) {
        let area = window.with_min_x(window.left().max(window.right() - 380.0));
        let sheet = Sheet {
            id: Id::unique("settings panel"),
            name: "Settings",
            open: self.settings_open,
            rect: area,
            within: window,
            from: Side::Right,
        };
        sheet.show(ui, |ui, area| {
            ScrollArea::vertical().auto_shrink(false).show(ui, |ui| self.settings_inside(ui, view, area, commands));
        });
    }

    fn settings_inside(&mut self, ui: &mut Ui, view: &View, area: Rect, commands: &mut Vec<Command>) {
        let kit = kit(ui);
        let top = ui.max_rect().top();
        let mut row = Rect::from_min_max(pos2(area.left() + 21.0, top + 14.0), area.max - vec2(20.0, 0.0));
        let title = lay(ui, "Settings", TITLE, row.width(), 1, Align::LEFT);
        let at = pos2(row.left(), row.top() + 15.0 - title.size().y / 2.0);
        controls::words(ui, Id::unique("settings title"), at, &title, kit.ink);
        let cross = pos2(row.right() - 9.0, row.top() + 15.0);
        let cross = close(ui, Id::unique("close settings"), cross, "Close settings");
        self.go_inside(ui, &cross);
        if cross.clicked() {
            self.settings_open = false;
        }
        row.min.y += 40.0;

        let mut new = view.preferences;
        let line = |ui: &Ui, row: &mut Rect| {
            ui.painter().hline(row.x_range(), row.top() + 0.5, Stroke::new(1.0, kit.line));
            row.min.y += 13.0;
        };
        line(ui, &mut row);
        self.slip(ui, &mut row, &mut new);
        let mut choice = |ui: &mut Ui, on: &mut bool, text: &str, about: &str| {
            line(ui, &mut row);
            let (used, clicked) = setting(ui, Id::unique(text), row, text, about, *on, false);
            *on ^= clicked;
            row.min.y = used.bottom() + 12.0;
        };
        choice(
            ui,
            &mut new.check_volume,
            "Check volumes before lining up",
            "Tells you when a speaker is muted or too quiet for the microphone.",
        );
        choice(
            ui,
            &mut new.repeat_chirps,
            "Repeat the chirps until two results agree",
            "Takes longer just after connecting.",
        );
        choice(
            ui,
            &mut new.own_volume,
            "Volume sliders move the speaker’s own volume",
            "The same volume as its buttons change. When off, Syncly only turns down what it sends.",
        );
        if cfg!(target_os = "linux") {
            choice(
                ui,
                &mut new.extra_speakers,
                "Allow more than two Bluetooth speakers",
                "Many Linux versions refuse the third one. Syncly then connects it itself, and only Syncly can play on \
                 it.",
            );
        }
        choice(
            ui,
            &mut new.animations,
            "Animations",
            "Buttons and lights move smoothly. Turn off to save a little power.",
        );
        ui.allocate_rect(Rect::from_min_max(pos2(area.left(), top), row.right_top()), Sense::hover());
        if new != view.preferences {
            self.prefer(new, commands);
        }
    }

    /// From which slip on a speaker is put back.
    fn slip(&mut self, ui: &mut Ui, row: &mut Rect, new: &mut Preferences) {
        const NAME: &str = "Put speakers back when they slip by";
        let kit = kit(ui);
        let mut from_ms = self.live_from_ms.unwrap_or(new.live_from_ms);
        let title = lay(ui, NAME, STRONG_TEXT, row.width() - 60.0, 2, Align::LEFT);
        ui.painter().galley(row.min - vec2(0.0, 1.0), title.clone(), kit.ink);
        let below = title.rows.len() as f32 * STRONG_TEXT.line + 5.0;
        let rail = Rect::from_min_size(row.min + vec2(8.0, below), vec2(row.width() - 16.0, 24.0));
        let slide = Slide { id: Id::unique("slip"), name: NAME, range: LIVE_FROM_MS, step: 0.5, key_step: 0.5 };
        let slider = slide.show(ui, rail, &mut from_ms);
        if slider.is_pointer_button_down_on() {
            self.live_from_ms = Some(from_ms);
        } else {
            // Only once it has been let go.
            self.live_from_ms = None;
            new.live_from_ms = from_ms;
        }
        let number = lay(ui, &format!("{from_ms:.1} ms"), TEXT, 60.0, 1, Align::RIGHT);
        controls::words(ui, Id::unique("slip number"), row.right_top() - vec2(0.0, 1.0), &number, kit.ink);
        let about = "Smaller slips are left alone. Used while speakers are kept together.";
        let about = lay(ui, about, SMALL, row.width() - 56.0, usize::MAX, Align::LEFT);
        controls::words(ui, Id::unique("slip about"), pos2(row.left(), rail.bottom() + 5.5), &about, kit.dim);
        row.min.y = rail.bottom() + 5.0 + about.rows.len() as f32 * SMALL.line + 12.0;
    }

    fn go_inside(&mut self, ui: &Ui, first: &Response) {
        // A panel is not visible yet when it is drawn for the first time.
        if self.go_inside == Some(first.id) && ui.is_visible() {
            first.request_focus();
            self.go_inside = None;
        }
    }

    fn change(&mut self, speaker: &SpeakerView, change: Change, commands: &mut Vec<Command>) {
        commands.push(Command::Change(speaker.id.clone(), change));
        self.edits.push((speaker.id.clone(), change, self.given + commands.len() as u64));
    }

    fn prefer(&mut self, new: Preferences, commands: &mut Vec<Command>) {
        commands.push(Command::Prefer(new));
        self.preferred = Some((new, self.given + commands.len() as u64));
    }
}

/// What a speaker will be like once the engine has carried this out.
fn as_if_changed(speaker: &mut SpeakerView, change: Change) {
    speaker.settings.change(change);
    match change {
        Change::Enabled(false) => {
            (speaker.state, speaker.timing) = (State::Off, Timing::Unknown);
            (speaker.muted, speaker.finding, speaker.chirping) = (false, false, false);
        }
        Change::Enabled(true) if speaker.state == State::Off => speaker.state = State::Starting,
        _ => {}
    }
}

/// How the speakers share the room, and their names and states.
struct Row {
    width: f32,
    margin: f32,
    texts: Vec<(Arc<Galley>, Arc<Galley>, Tone)>,
    /// The same for all, so that all faders are at the same height.
    names_height: f32,
}

impl Row {
    fn new(ui: &Ui, view: &View, shown: &[&SpeakerView], room: f32) -> Self {
        let (least, most) = (*STRIP_WIDTH.start(), *STRIP_WIDTH.end());
        let count = shown.len().max(1) as f32;
        let shared = (room - GAP * (count - 1.0)) / count;
        let width = if shared >= least {
            shared.min(most)
        } else {
            // The last one is cut in half, to show that there are more.
            let whole = ((room - least / 2.0) / (least + GAP)).floor().max(1.0);
            (room - GAP * whole) / (whole + 0.5)
        };
        let margin = if width < 150.0 { 10.0 } else { 14.0 };
        let inside = width - 2.0 * margin;
        let texts: Vec<_> = shown
            .iter()
            .map(|speaker| {
                let (status, tone) = words::status(speaker, view);
                let name = lay(ui, &speaker.settings.name, STRONG_TEXT, inside, 2, Align::LEFT);
                (name, lay(ui, status, SMALL, inside - 20.0, usize::MAX, Align::LEFT), tone)
            })
            .collect();
        let height = |(name, status, _): &(Arc<Galley>, Arc<Galley>, Tone)| name.size().y + 3.0 + status.size().y;
        let names_height = texts.iter().map(height).fold(40.0, f32::max);
        Self { width, margin, texts, names_height }
    }

    fn width_of(&self, count: usize) -> f32 {
        count as f32 * (self.width + GAP)
    }

    fn least_height(&self) -> f32 {
        14.0 + self.names_height + 10.0 + 150.0 + 10.0 + SUBTITLE.line + 10.0 + 34.0 + 14.0
    }
}

const LIVE_TITLE: &str = "Keep them together while music plays";

/// What is fixed below the speakers.
struct Foot {
    title: Arc<Galley>,
    live: Arc<Galley>,
    /// The microphone is beside the switch, not below it.
    wide: bool,
    height: f32,
}

impl Foot {
    fn new(ui: &Ui, view: &View, width: f32) -> Self {
        let wide = width >= 480.0;
        let room = if wide { width - 234.0 } else { width } - 50.0;
        let live = view.live.as_ref().map_or(
            "Experimental. Listens to the music through the microphone and tries to put back a speaker that slips or has \
             reconnected. The microphone stays on while music plays. Nothing is recorded or sent.",
            |(text, _)| text,
        );
        let mut foot = Self {
            title: lay(ui, LIVE_TITLE, STRONG_TEXT, room, usize::MAX, Align::LEFT),
            live: lay(ui, live, SMALL, room, usize::MAX, Align::LEFT),
            wide,
            height: 0.0,
        };
        let text = foot.text_height();
        foot.height = 15.0 + if wide { text.max(58.0) } else { text + 14.0 + 58.0 } + 16.0;
        foot
    }

    fn text_height(&self) -> f32 {
        self.title.size().y + self.live.size().y
    }
}

/// A title with a line about it, and a switch beside the title or, if `tight`, beside both. Returns how much room
/// it took and whether it was clicked.
fn setting(ui: &mut Ui, id: Id, room: Rect, title: &str, about: &str, on: bool, tight: bool) -> (Rect, bool) {
    let kit = kit(ui);
    let name = lay(ui, title, STRONG_TEXT, room.width() - 56.0, usize::MAX, Align::LEFT);
    let about = lay(ui, about, SMALL, room.width() - 56.0, usize::MAX, Align::LEFT);
    // Exactly, because what is lost in rounding would add up from one setting to the next.
    let height = |text: &Galley, font: style::Font| text.rows.len() as f32 * font.line;
    let name_height = height(&name, STRONG_TEXT);
    let first = if tight { name_height } else { name_height.max(22.0) + 3.0 };
    let used = Rect::from_min_size(room.min, vec2(room.width(), first + height(&about, SMALL)));
    let beside = if tight { used.height() } else { first - 3.0 };
    ui.painter().galley(used.min + vec2(0.0, if tight { 0.0 } else { (beside - name_height) / 2.0 }), name, kit.ink);
    controls::words(ui, id.with("about"), used.min + vec2(0.0, first + 0.5), &about, kit.dim);
    let knob = Rect::from_center_size(pos2(used.right() - 19.0, used.top() + beside / 2.0), vec2(38.0, 22.0));
    (used, switch(ui, id, used, knob, on, title).clicked())
}

/// Returns whether to open the Bluetooth settings.
fn nothing_connected(ui: &mut Ui, area: Rect, main: bool) -> bool {
    let kit = kit(ui);
    let width = area.width().min(330.0);
    let title = lay(ui, "No Bluetooth speakers are connected", EMPTY, width, 2, Align::Center);
    let about = "Connect them in this computer’s Bluetooth settings and they appear here.";
    let about = lay(ui, about, TEXT, width, usize::MAX, Align::Center);
    let height = title.size().y + 4.0 + about.size().y + 16.0 + 38.0;
    let mut at = pos2(area.center().x, area.center().y - height / 2.0);
    at.y = controls::words(ui, Id::unique("none"), at, &title, kit.ink).bottom() + 4.0;
    at.y = controls::words(ui, Id::unique("none about"), at, &about, kit.dim).bottom() + 16.0;
    let text = "Open Bluetooth settings";
    let key = Rect::from_center_size(at + vec2(0.0, 19.0), vec2(191.0, 38.0));
    Key { main, ..Key::new(Id::unique("connect"), key, text) }.show_text(ui, text, STRONG_TEXT).clicked()
}

/// One arc for each speaker that is on. They close up once the speakers are lined up.
fn draw_ring(ui: &Ui, view: &View, center: Pos2) {
    let kit = kit(ui);
    let several = words::several(view);
    let together = view.measuring.is_none() && words::lost(view).is_empty();
    let on: Vec<_> = view.speakers.iter().filter(|s| s.settings.enabled).collect();
    let arcs: Vec<_> = on
        .iter()
        .map(|s| {
            let ready = s.state == State::Ready;
            let color = match words::status(s, view).1 {
                _ if s.chirping => kit.say,
                _ if view.measuring.is_some() => kit.track,
                Tone::Look => kit.warn_fill,
                _ if ready && view.source.is_some() && (s.timing == Timing::Measured || !several) => kit.accent[0],
                _ => kit.track,
            };
            let closed = on.len() == 1 || together && ready && s.settings.line_up;
            Part { id: Id::unique(("arc", &s.id)), color, closed, wide: s.chirping }
        })
        .collect();
    ring(ui, center, 94.0, &arcs);
}

/// Whatever is scrolled out of sight there fades into this colour.
fn on_color(color: Color32) -> UiBuilder {
    UiBuilder::new().ui_stack_info(UiStackInfo::new(UiKind::Frame).with_frame(Frame::NONE.fill(color)))
}

fn name_of(channel: Channel) -> &'static str {
    match channel {
        Channel::Stereo => "Left and right",
        Channel::Left => "Left",
        Channel::Right => "Right",
        Channel::Mono => "Mixed",
    }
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
