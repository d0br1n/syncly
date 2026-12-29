//! What the window is made of. These parts are told where they are, and know nothing about the layout or
//! about speakers.

use std::f32::consts::TAU;
use std::ops::RangeInclusive;
use std::sync::Arc;

use eframe::egui::accesskit::{self, Action, ActionData, Live, Orientation};
use eframe::egui::emath::GuiRounding;
use eframe::egui::epaint::{Mesh, RectShape};
use eframe::egui::{
    Align, Area, Color32, CornerRadius, CursorIcon, Event, EventFilter, Galley, Id, Key as Button, MouseWheelSource,
    MouseWheelUnit, Order, Pos2, Rect, Response, Role, Sense, Shadow, Shape, Stroke, StrokeKind, Ui, UiBuilder, Vec2,
    WidgetInfo, pos2, vec2,
};

use super::icons::{self, Icon, icon, tick, turned};
use super::style::{
    Between, Font, SMALL, SMALL_STRONG, STRONG_TEXT, TEXT, TINY, brighter, glide, glide_on, kit, lay, now, since_change,
};

const PRESS: f32 = 0.08;
const QUICK: f32 = 0.15;
const SOFT: f32 = 0.2;
const CLOSE_RING: f32 = 0.5;
/// How much of its colour a key loses that cannot be used.
const FADE: f32 = 0.55;

/// Finds out what the mouse and keyboard do with a control.
fn touch(ui: &mut Ui, id: Id, rect: Rect, sense: Sense, enabled: bool) -> Response {
    let response = if enabled {
        ui.interact(rect, id, sense)
    } else {
        ui.new_child(UiBuilder::new().max_rect(rect).disabled()).interact(rect, id, sense)
    };
    if response.gained_focus() {
        ui.scroll_to_rect(rect.expand(16.0), None);
    }
    response
}

fn is_down(ui: &Ui, response: &Response) -> bool {
    let keys = || ui.input(|i| i.key_down(Button::Space) || i.key_down(Button::Enter));
    response.is_pointer_button_down_on() || response.has_focus() && keys()
}

/// Shows which control the keyboard acts on.
fn show_focus(ui: &Ui, response: &Response, rect: Rect, radius: f32) {
    if response.has_focus() {
        let stroke = Stroke::new(2.0, kit(ui).say);
        ui.painter().rect_stroke(rect.expand(3.0), radius + 3.0, stroke, StrokeKind::Outside);
    }
}

pub fn snap(ui: &Ui, rect: Rect) -> Rect {
    rect.round_to_pixels(ui.pixels_per_point())
}

/// The points around a rounded rectangle, and which way is out.
fn outline(rect: Rect, radius: f32) -> Vec<(Pos2, Vec2)> {
    let radius = radius.min(rect.width() / 2.0).min(rect.height() / 2.0).max(0.0);
    let inner = rect.shrink(radius);
    let steps = (radius.sqrt() * 2.5).ceil().max(1.0) as u16;
    let corners = [inner.right_bottom(), inner.left_bottom(), inner.left_top(), inner.right_top()];
    let corner = |(quarter, center): (u8, Pos2)| {
        (0..=steps).map(move |step| {
            let out = Vec2::angled((f32::from(quarter) + f32::from(step) / f32::from(steps)) * TAU / 4.0);
            (center + out * radius, out)
        })
    };
    (0..4).zip(corners).flat_map(corner).collect()
}

/// A rounded rectangle that goes from one colour at the top to another at the bottom.
fn plate(ui: &Ui, rect: Rect, radius: f32, [top, bottom]: [Color32; 2]) {
    let color = |y: f32| top.lerp_to_gamma(bottom, ((y - rect.top()) / rect.height()).clamp(0.0, 1.0));
    let soft = 0.5 / ui.pixels_per_point();
    let mut mesh = Mesh::default();
    mesh.colored_vertex(rect.center(), color(rect.center().y));
    let points = outline(rect, radius);
    let count = points.len() as u32;
    for (i, (at, out)) in (0..).zip(points) {
        mesh.colored_vertex(at - out * soft, color(at.y));
        mesh.colored_vertex(at + out * soft, Color32::TRANSPARENT);
        let [here, next] = [i, (i + 1) % count].map(|i| 1 + 2 * i);
        mesh.add_triangle(0, here, next);
        mesh.add_triangle(here, here + 1, next);
        mesh.add_triangle(next, here + 1, next + 1);
    }
    ui.painter().add(Shape::mesh(mesh));
}

/// What a hollow looks like: dark along its upper edge.
fn hollow(ui: &Ui, rect: Rect, radius: f32, strength: f32) {
    let soft = 0.5 / ui.pixels_per_point();
    let mut mesh = Mesh::default();
    let points = outline(rect, radius);
    let count = points.len() as u32;
    for (i, (at, out)) in (0..).zip(points) {
        let dark = strength * (0.22 - 0.78 * out.y).max(0.0);
        mesh.colored_vertex(at + out * soft, Color32::TRANSPARENT);
        mesh.colored_vertex(at - out * soft, Color32::from_black_alpha((dark * 255.0) as u8));
        mesh.colored_vertex(at - out * 5.0, Color32::TRANSPARENT);
        let [here, next] = [i, (i + 1) % count].map(|i| 3 * i);
        for ring in 0..2 {
            mesh.add_triangle(here + ring, here + ring + 1, next + ring);
            mesh.add_triangle(next + ring, here + ring + 1, next + ring + 1);
        }
    }
    ui.painter().add(Shape::mesh(mesh));
}

fn shadow(ui: &Ui, rect: Rect, radius: f32, down: i8, blur: u8, color: Color32) {
    let shadow = Shadow { offset: [0, down], blur, spread: 0, color };
    ui.painter().add(shadow.as_shape(rect, CornerRadius::same(radius.min(255.0) as u8)));
}

/// A key that goes down when it is pressed.
pub struct Key<'a> {
    pub id: Id,
    pub rect: Rect,
    /// What a screen reader calls it.
    pub name: &'a str,
    /// Blue, because it is the next step.
    pub main: bool,
    pub enabled: bool,
    /// Stays down while on.
    pub latch: Option<bool>,
    pub radius: f32,
    /// How far it goes down.
    pub depth: f32,
}

impl<'a> Key<'a> {
    pub fn new(id: Id, rect: Rect, name: &'a str) -> Self {
        Self { id, rect, name, main: false, enabled: true, latch: None, radius: 9.0, depth: 2.0 }
    }

    /// `face` draws what is on the key, in the given place and colour.
    pub fn show(self, ui: &mut Ui, face: impl FnOnce(&mut Ui, Rect, Color32)) -> Response {
        let Self { id, rect, name, main, enabled, latch, radius, depth } = self;
        let response = touch(ui, id, rect, Sense::click(), enabled);
        response.widget_info(|| WidgetInfo { selected: latch, ..WidgetInfo::labeled(Role::Button, enabled, name) });
        let plain = kit(ui);
        let fade = glide_on(ui, id.with("off"), !enabled, SOFT) * FADE;
        let kit = plain.faded(fade);
        let main = glide_on(ui, id.with("main"), main, QUICK);
        let pressed = glide_on(ui, id.with("pressed"), is_down(ui, &response), PRESS);
        let latched = glide_on(ui, id.with("latched"), latch == Some(true), PRESS);
        let hovered = glide_on(ui, id.with("hovered"), response.hovered(), QUICK);
        let down = pressed.max(latched);

        let rect = snap(ui, rect);
        let round = depth > 2.0;
        let up = (1.0 - pressed * 0.8) * (1.0 - latched) * (1.0 - fade / FADE);
        let dark = if round { 51.0 } else { 31.0 };
        let shade = Color32::from_black_alpha((dark * up) as u8);
        let blue = Color32::from_rgb(20, 60, 140).gamma_multiply(0.28 * up);
        let (drop, blur) = if round { (10, 36) } else { (4, 14) };
        shadow(ui, rect, radius, drop, blur, shade.between(blue, main));
        ui.painter().rect_filled(rect.translate(vec2(0.0, depth)), radius, kit.edge.between(kit.accent_edge, main));
        let bright = 1.0 + plain.glow * hovered;
        let bright = bright.between(0.94, pressed);
        let fill = |i: usize| {
            let key = kit.key[i].between(kit.key[1], latched);
            brighter(key.between(kit.accent[i], main), bright)
        };
        let place = rect.translate(vec2(0.0, depth * down));
        plate(ui, place, radius, [fill(0), fill(1)]);
        if latched > 0.0 {
            hollow(ui, place, radius, 0.22 * latched);
        }
        let ink = plain.ink.between(Color32::WHITE, main).between(plain.ground, fade);
        face(ui, place, ink);
        show_focus(ui, &response, place, radius);
        response
    }

    pub fn show_text(self, ui: &mut Ui, text: &str, font: Font) -> Response {
        self.show(ui, |ui, face, ink| center(ui, face, text, font, ink))
    }
}

/// One line of text in the middle of `rect`.
pub fn center(ui: &Ui, rect: Rect, text: &str, font: Font, color: Color32) {
    let galley = lay(ui, text, font, rect.width(), 1, Align::LEFT);
    ui.painter().galley(rect.center() - galley.size() / 2.0, galley, color);
}

/// Shows how far something has come, on a key.
pub fn fill_key(ui: &Ui, face: Rect, radius: f32, share: f32) {
    let done = Rect::from_min_max(face.min, pos2(face.left() + face.width() * share, face.bottom()));
    let painter = ui.painter().with_clip_rect(ui.clip_rect().intersect(done));
    painter.rect_filled(face, radius, Color32::from_white_alpha(51));
}

/// A tick that is being drawn, and a word.
pub fn done(ui: &Ui, face: Rect, text: &str, share: f32, ink: Color32) {
    let galley = lay(ui, text, STRONG_TEXT, face.width(), 1, Align::LEFT);
    let left = face.center().x - (20.0 + 8.0 + galley.size().x) / 2.0;
    tick(ui.painter(), pos2(left + 10.0, face.center().y), 20.0, 5.0 / 3.0, share, ink);
    let at = pos2(left + 28.0, face.center().y - galley.size().y / 2.0);
    ui.painter().galley(at, galley, ink.gamma_multiply(share));
}

/// A button without a body, for what is not needed often.
pub struct Quiet<'a> {
    pub id: Id,
    pub text: &'a str,
    pub icon: Option<&'a Icon>,
    /// The icon comes after the text, and is turned upside down while this is on.
    pub opens: Option<bool>,
    /// What it opened is still there.
    pub lit: bool,
    pub enabled: bool,
}

impl<'a> Quiet<'a> {
    pub fn new(id: Id, text: &'a str, icon: &'a Icon) -> Self {
        Self { id, text, icon: Some(icon), opens: None, lit: false, enabled: true }
    }

    /// Shows it with its left or right end at `at`, and halfway up.
    pub fn show(self, ui: &mut Ui, at: Pos2, end: Align) -> Response {
        let kit = kit(ui);
        let text = lay(ui, self.text, TEXT, f32::INFINITY, 1, Align::LEFT);
        let icon_width = if self.icon.is_some() { 26.0 } else { 0.0 };
        let size = vec2(text.size().x + icon_width + 18.0, 30.0);
        let left = if end == Align::RIGHT { at.x - size.x } else { at.x };
        let rect = Rect::from_min_size(pos2(left, at.y - 15.0), size);
        let response = touch(ui, self.id, rect, Sense::click(), self.enabled);
        response.widget_info(|| WidgetInfo::labeled(Role::Button, self.enabled, self.text));
        if let Some(open) = self.opens {
            ui.ctx().accesskit_node_builder(self.id, |node| node.set_expanded(open));
        }
        let lit = glide_on(ui, self.id.with("lit"), response.hovered() || self.lit, QUICK);
        let pressed = glide_on(ui, self.id.with("pressed"), is_down(ui, &response), PRESS);
        let fade = glide_on(ui, self.id.with("off"), !self.enabled, SOFT) * 0.6;
        let color = kit.dim.between(kit.ink, lit).between(kit.ground, fade);
        let body = rect.shrink2(rect.size() * 0.015 * pressed);
        ui.painter().rect_filled(body, 7.0, Color32::from_rgb(128, 138, 150).gamma_multiply(0.16 * lit));
        let mut x = rect.left() + 9.0;
        if let Some(shape) = self.icon {
            let turns = self.opens.map_or(0.0, |open| glide_on(ui, self.id.with("open"), open, SOFT) / 2.0);
            let middle = if self.opens.is_some() { rect.right() - 18.0 } else { x + 9.0 };
            turned(ui.painter(), shape, pos2(middle, rect.center().y), 18.0, turns, color);
            if self.opens.is_none() {
                x += icon_width;
            }
        }
        ui.painter().galley(pos2(x, rect.center().y - text.size().y / 2.0), text, color);
        show_focus(ui, &response, rect.shrink(3.0), 5.0);
        response
    }
}

/// A square button that closes something.
pub fn close(ui: &mut Ui, id: Id, center: Pos2, name: &str) -> Response {
    let rect = Rect::from_center_size(center, Vec2::splat(30.0));
    let response = touch(ui, id, rect, Sense::click(), true);
    response.widget_info(|| WidgetInfo::labeled(Role::Button, true, name));
    let kit = kit(ui);
    let lit = glide_on(ui, id.with("lit"), response.hovered(), QUICK);
    ui.painter().rect_filled(rect, 7.0, Color32::from_rgb(128, 138, 150).gamma_multiply(0.16 * lit));
    icon(ui.painter(), &icons::CROSS, center, 18.0, kit.dim.between(kit.ink, lit));
    show_focus(ui, &response, rect.shrink(3.0), 5.0);
    response.on_hover_text("Close (Esc)")
}

/// A switch in `rect`, which also reacts to a click anywhere in `area`.
pub fn switch(ui: &mut Ui, id: Id, area: Rect, rect: Rect, on: bool, name: &str) -> Response {
    let response = touch(ui, id, area, Sense::click(), true);
    response.widget_info(|| WidgetInfo::selected(Role::Switch, true, on, name));
    let kit = kit(ui);
    let rect = snap(ui, rect);
    let at = glide_on(ui, id.with("on"), on, 0.18);
    let held = glide_on(ui, id.with("pressed"), is_down(ui, &response), 0.1);
    let hovered = glide_on(ui, id.with("hovered"), response.hovered(), QUICK);
    let fill = brighter(kit.track.between(kit.accent[0], at), 1.0 + 0.08 * hovered);
    ui.painter().rect_filled(rect, rect.height() / 2.0, fill);
    hollow(ui, rect, rect.height() / 2.0, 0.1 * (1.0 - at));
    let knob = vec2(18.0 + 3.0 * held, 18.0);
    let left = rect.left() + 2.0 + (rect.width() - 4.0 - knob.x) * at;
    let knob = Rect::from_min_size(pos2(left, rect.top() + 2.0), knob);
    shadow(ui, knob, 9.0, 1, 5, Color32::from_black_alpha(80));
    ui.painter().rect_filled(knob, 9.0, kit.knob);
    // The tick is drawn once the knob has almost arrived.
    let drawn = ((glide_on(ui, id.with("tick"), on, 0.28) - 0.8) / 0.2).clamp(0.0, 1.0);
    if on {
        tick(ui.painter(), knob.center() + vec2(0.0, 0.2), 12.5, 2.0, drawn, kit.accent[0]);
    }
    show_focus(ui, &response, rect, rect.height() / 2.0);
    response
}

/// Several choices side by side. Returns the one that was just picked.
pub fn choice<T: Copy + PartialEq>(ui: &mut Ui, id: Id, rect: Rect, options: &[(T, &str)], chosen: T) -> Option<T> {
    let kit = kit(ui);
    ui.painter().rect_filled(rect, 9.0, kit.track);
    let rect = rect.shrink(3.0);
    let width = |text: &str| lay(ui, text, SMALL_STRONG, f32::INFINITY, 1, Align::LEFT).size().x;
    let widths: Vec<f32> = options.iter().map(|(_, text)| width(text)).collect();
    let gaps = 3.0 * (options.len() - 1) as f32;
    let spare = (rect.width() - gaps - widths.iter().sum::<f32>()) / options.len() as f32;
    let mut left = rect.left();
    let places: Vec<Rect> = widths
        .iter()
        .map(|width| {
            let place = Rect::from_min_size(pos2(left, rect.top()), vec2(width + spare, rect.height()));
            left = place.right() + 3.0;
            place
        })
        .collect();
    if let Some(i) = options.iter().position(|(option, _)| *option == chosen) {
        let left = glide(ui, id.with("left"), places[i].left() - rect.left(), QUICK) + rect.left();
        let width = glide(ui, id.with("width"), places[i].width(), QUICK);
        let place = Rect::from_min_size(pos2(left, rect.top()), vec2(width, rect.height()));
        shadow(ui, place, 6.0, 1, 5, Color32::from_black_alpha(64));
        ui.painter().rect_filled(place, 6.0, kit.key[0]);
    }
    let mut picked = None;
    for ((option, text), place) in options.iter().zip(places) {
        let on = *option == chosen;
        let response = touch(ui, id.with(*text), place, Sense::click(), true);
        response.widget_info(|| WidgetInfo::selected(Role::RadioButton, true, on, *text));
        center(ui, place, text, if on { SMALL_STRONG } else { SMALL }, kit.ink);
        show_focus(ui, &response, place.shrink(3.0), 3.0);
        if response.clicked() {
            picked = Some(*option);
        }
    }
    picked
}

/// What the wheel is acting on, and when it last moved. A roll that began by moving the page must not change a
/// volume that happens to pass under the pointer.
type Roll = Option<(Option<Id>, f64)>;

/// How far the wheel of a mouse was turned, up being more. Fingers on a touchpad only ever move the page: they coast
/// after they have been lifted, and most systems let them push the page and not the view of it, so on a fader up
/// would be down.
fn wheel_steps(ui: &Ui) -> f32 {
    let step = |event: &Event| match event {
        Event::MouseWheel { unit: MouseWheelUnit::Line, delta, source, modifiers, .. } if modifiers.is_none() => {
            let is_wheel = match source {
                MouseWheelSource::Wheel => true,
                MouseWheelSource::Trackpad | MouseWheelSource::Momentum => false,
                // X11 gives lines for both. A wheel moves by whole ones, or a fine one by 120ths of a line, and
                // fingers by anything.
                MouseWheelSource::Unknown => ((f64::from(delta.y) * 120.0).round() / 120.0) as f32 == delta.y,
            };
            if is_wheel { delta.y } else { 0.0 }
        }
        _ => 0.0,
    };
    let steps: f32 = ui.input(|i| i.events.iter().map(step).sum());
    let turned_round = ui.data(|data| data.get_temp(Id::unique("wheel turned round"))).unwrap_or(false);
    if turned_round { -steps } else { steps }
}

/// To be called before everything that reacts to the wheel. Some systems report a wheel that is turned up as going down.
pub fn set_wheel_turned_round(ui: &Ui, turned_round: bool) {
    ui.data_mut(|data| data.insert_temp(Id::unique("wheel turned round"), turned_round));
}

/// To be called after everything that reacts to the wheel: whatever is left moves the page.
pub fn wheel_moves_the_rest(ui: &Ui) {
    let now = now(ui);
    let rolls = ui.input(|i| i.events.iter().any(|e| matches!(e, Event::MouseWheel { .. })));
    ui.data_mut(|data| {
        let roll = data.get_temp_mut_or_default::<Roll>(Id::unique("roll"));
        if rolls && roll.is_none_or(|(_, when)| when < now) {
            *roll = Some((None, now));
        }
    });
}

/// Whole steps the wheel was turned over this control.
fn wheel(ui: &Ui, response: &Response) -> f32 {
    let steps = wheel_steps(ui);
    let now = now(ui);
    let roll = ui.data(|data| data.get_temp::<Roll>(Id::unique("roll"))).flatten();
    let owner = roll.filter(|(_, when)| now - when < 0.4).map(|(owner, _)| owner);
    let mine = owner == Some(Some(response.id));
    if !response.contains_pointer() || owner.is_some_and(|_| !mine) || steps == 0.0 && !mine {
        return 0.0;
    }
    // The page would go on gliding for a moment.
    ui.input_mut(|i| i.smooth_scroll_delta = Vec2::ZERO);
    if steps == 0.0 {
        return 0.0;
    }
    ui.data_mut(|data| {
        data.insert_temp::<Roll>(Id::unique("roll"), Some((Some(response.id), now)));
        let rest = data.get_temp_mut_or_default::<f32>(response.id.with("rest"));
        *rest += steps;
        let whole = rest.trunc();
        *rest -= whole;
        whole
    })
}

/// What a slider and a fader have in common.
pub struct Slide<'a> {
    pub id: Id,
    pub name: &'a str,
    pub range: RangeInclusive<f32>,
    /// Between two places, and for one press of an arrow key.
    pub step: f32,
    pub key_step: f32,
}

/// What is held is shown where it was put, whatever the value behind it says meanwhile.
#[derive(Clone, Copy)]
struct Held {
    /// From the pointer to the middle of the handle.
    offset: f32,
    value: f32,
}

impl Slide<'_> {
    fn share(&self, value: f32) -> f32 {
        ((value - self.range.start()) / (self.range.end() - self.range.start())).clamp(0.0, 1.0)
    }

    /// Follows the pointer from `from` to `to`, and the keyboard. Returns what to show.
    fn follow(&self, ui: &Ui, response: &mut Response, value: f32, [from, to]: [Pos2; 2], handle: f32) -> f32 {
        let (low, high) = (*self.range.start(), *self.range.end());
        let id = response.id.with("held");
        let along = (to - from).normalized();
        let length = (to - from).length();
        let mut new = value;
        if let Some(pointer) = response.interact_pointer_pos().filter(|_| response.is_pointer_button_down_on()) {
            let at = (pointer - from).dot(along);
            let place = self.share(value) * length;
            let grabbed = Held { offset: if (at - place).abs() < handle { place - at } else { 0.0 }, value };
            let held = ui.data(|d| d.get_temp::<Held>(id));
            let first = held.is_none();
            let mut held = held.unwrap_or(grabbed);
            let there = low + (at + held.offset) / length * (high - low);
            let there = ((there / self.step).round() * self.step).clamp(low, high);
            // Taking hold of the handle is not a change yet.
            let moved = if first { held.offset == 0.0 } else { true };
            if moved && (there - held.value).abs() > self.step * 0.51 {
                held.value = there;
                response.mark_changed();
            }
            ui.data_mut(|d| d.insert_temp(id, held));
            return held.value;
        }
        ui.data_mut(|d| d.remove::<Held>(id));

        if response.has_focus() {
            let arrows = EventFilter { horizontal_arrows: true, vertical_arrows: true, ..Default::default() };
            ui.memory_mut(|m| m.set_focus_lock_filter(response.id, arrows));
            let presses = |keys: [Button; 2]| ui.input(|i| keys.map(|k| i.num_presses(k)).iter().sum::<usize>());
            let more = presses([Button::ArrowRight, Button::ArrowUp]) as f32;
            new += (more - presses([Button::ArrowLeft, Button::ArrowDown]) as f32) * self.key_step;
        }
        ui.input(|i| {
            let asked = |action| i.num_accesskit_action_requests(response.id, action) as f32;
            new += (asked(Action::Increment) - asked(Action::Decrement)) * self.key_step;
            for request in i.accesskit_action_requests(response.id, Action::SetValue) {
                if let Some(ActionData::NumericValue(value)) = request.data {
                    new = value as f32;
                }
            }
        });
        new = new.clamp(low, high);
        if new != value {
            response.mark_changed();
        }
        new
    }

    /// Tells screen readers what it is.
    fn describe(&self, ui: &Ui, response: &Response, value: f32, orientation: Orientation) {
        response.widget_info(|| WidgetInfo::slider(true, f64::from(value), self.name));
        ui.ctx().accesskit_node_builder(response.id, |node: &mut accesskit::Node| {
            node.set_min_numeric_value(f64::from(*self.range.start()));
            node.set_max_numeric_value(f64::from(*self.range.end()));
            node.set_numeric_value_step(f64::from(self.key_step));
            node.set_orientation(orientation);
            for action in [Action::SetValue, Action::Increment, Action::Decrement] {
                node.add_action(action);
            }
        });
    }

    /// A plain slider. The value is what to show, and `changed` says whether that is new.
    pub fn show(self, ui: &mut Ui, rect: Rect, value: &mut f32) -> Response {
        let mut response = touch(ui, self.id, rect.expand2(vec2(8.0, 0.0)), Sense::drag(), true);
        let y = rect.center().y;
        let ends = [pos2(rect.left(), y), pos2(rect.right(), y)];
        *value = self.follow(ui, &mut response, *value, ends, 9.0);
        self.describe(ui, &response, *value, Orientation::Horizontal);

        let kit = kit(ui);
        let x = rect.left() + rect.width() * self.share(*value);
        let rail = snap(ui, Rect::from_x_y_ranges(rect.x_range(), y - 3.0..=y + 3.0));
        ui.painter().rect_filled(rail, 3.0, kit.track);
        ui.painter().rect_filled(rail.with_max_x(x), 3.0, kit.accent[0]);
        let size = 1.0 + 0.1 * self.near(ui, &response) + 0.18 * self.held(ui, &response);
        let knob = Rect::from_center_size(pos2(x, y), Vec2::splat(16.0 * size));
        shadow(ui, knob, 8.0, 1, 8, Color32::from_black_alpha(90));
        ui.painter().circle(knob.center(), 8.0 * size, kit.knob, Stroke::new(1.0, kit.rim));
        show_focus(ui, &response, knob, 8.0);
        grab(response)
    }

    fn near(&self, ui: &Ui, response: &Response) -> f32 {
        glide_on(ui, self.id.with("near"), response.hovered() || response.dragged(), 0.12)
    }

    fn held(&self, ui: &Ui, response: &Response) -> f32 {
        glide_on(ui, self.id.with("holding"), response.is_pointer_button_down_on(), 0.12)
    }

    /// An upright fader with its scale on the left, in the middle of `rect`. `warn` makes it orange, and
    /// `faded` takes its colour away.
    pub fn show_upright(self, ui: &mut Ui, rect: Rect, warn: bool, faded: f32, value: &mut f32) -> Response {
        const CAP: Vec2 = vec2(44.0, 26.0);
        let slot = Rect::from_center_size(rect.center(), vec2(CAP.x, rect.height()));
        let mut response = touch(ui, self.id, slot, Sense::drag(), true);
        let x = slot.center().x;
        let ends = [pos2(x, slot.bottom() - CAP.y / 2.0), pos2(x, slot.top() + CAP.y / 2.0)];
        let steps = wheel(ui, &response);
        let mut new = *value;
        if steps != 0.0 {
            new = (new + steps * self.key_step).clamp(*self.range.start(), *self.range.end());
        }
        new = self.follow(ui, &mut response, new, ends, CAP.y / 2.0);
        if new != *value && steps != 0.0 {
            response.mark_changed();
        }
        *value = new;
        self.describe(ui, &response, *value, Orientation::Vertical);

        let kit = kit(ui).faded(faded);
        for (i, mark) in (0_u8..).zip(["0", "25", "50", "75", "100"]) {
            let galley = lay(ui, mark, TINY, f32::INFINITY, 1, Align::RIGHT);
            let y = ends[0].lerp(ends[1], f32::from(i) / 4.0).y;
            let at = pos2(slot.left() - 8.0, y - galley.size().y / 2.0);
            ui.painter().galley(at, galley, kit.dim);
        }
        let y = ends[0].lerp(ends[1], self.share(*value)).y;
        let warn = glide_on(ui, self.id.with("warn"), warn, SOFT);
        let rail = snap(ui, Rect::from_x_y_ranges(x - 3.0..=x + 3.0, ends[1].y..=ends[0].y));
        ui.painter().rect_filled(rail, 3.0, kit.track);
        let [quiet, loud] = kit.volume.map(|color| color.between(kit.warn_fill, warn));
        let full = ui.painter().with_clip_rect(ui.clip_rect().intersect(rail.with_min_y(y)));
        let mut full_ui = ui.new_child(UiBuilder::new().max_rect(rail));
        full_ui.set_clip_rect(full.clip_rect());
        plate(&full_ui, rail, 3.0, [loud, quiet]);

        let size = 1.0 + 0.05 * self.near(ui, &response) + 0.05 * self.held(ui, &response);
        let cap = snap(ui, Rect::from_center_size(pos2(x, y), CAP * size));
        shadow(ui, cap, 6.0, 4, 14, Color32::from_black_alpha((56.0 * (1.0 - faded)) as u8));
        ui.painter().rect_filled(cap.translate(vec2(0.0, 2.0)), 6.0, kit.edge);
        ui.painter().rect_stroke(cap, 6.0, Stroke::new(1.0, kit.rim), StrokeKind::Outside);
        plate(ui, cap, 6.0, kit.key);
        let mark = Rect::from_center_size(cap.center(), vec2(cap.width() - 14.0, 2.0));
        ui.painter().rect_filled(snap(ui, mark), 1.0, kit.say.between(kit.warn_fill, warn));
        show_focus(ui, &response, cap, 6.0);
        grab(response)
    }
}

fn grab(response: Response) -> Response {
    let held = response.is_pointer_button_down_on();
    response.on_hover_and_drag_cursor(if held { CursorIcon::Grabbing } else { CursorIcon::Grab })
}

/// A key that shows what is chosen and opens the list of choices.
pub fn picker(ui: &mut Ui, id: Id, rect: Rect, name: &str, shown: &str, enabled: bool) -> Response {
    let key = Key { enabled, ..Key::new(id, rect, name) };
    let response = key.show(ui, |ui, face, ink| {
        let text = lay(ui, shown, TEXT, face.width() - 46.0, 1, Align::LEFT);
        ui.painter().galley(pos2(face.left() + 12.0, face.center().y - text.size().y / 2.0), text, ink);
        icon(ui.painter(), &icons::DOWN, pos2(face.right() - 19.0, face.center().y), 18.0, kit(ui).dim);
    });
    ui.ctx().accesskit_node_builder(id, |node| {
        node.set_role(Role::ComboBox);
        node.set_value(shown);
    });
    response
}

#[derive(Clone, Copy, PartialEq)]
pub enum Light {
    Dark,
    /// Something is going on.
    Half,
    Fine,
    Look,
}

pub fn lamp(ui: &Ui, id: Id, center: Pos2, light: Light) {
    let kit = kit(ui);
    let (color, glow) = match light {
        Light::Dark => (kit.track, Color32::TRANSPARENT),
        Light::Half => (kit.dim, Color32::TRANSPARENT),
        Light::Fine => (kit.say, Color32::from_rgb(80, 140, 255).gamma_multiply(0.22)),
        Light::Look => (kit.warn_fill, Color32::from_rgb(238, 135, 58).gamma_multiply(0.22)),
    };
    ui.painter().circle_filled(center, 7.0, glide(ui, id.with("glow"), glow, SOFT));
    ui.painter().circle_filled(center, 4.0, glide(ui, id.with("lamp"), color, SOFT));
}

/// One part of the ring.
pub struct Part {
    pub id: Id,
    pub color: Color32,
    /// Reaches all the way to the next one.
    pub closed: bool,
    /// Drawn wider than the others.
    pub wide: bool,
}

/// A ring with a part for each of `arcs`.
pub fn ring(ui: &Ui, center: Pos2, radius: f32, arcs: &[Part]) {
    let arc = |from: f32, to: f32, color: Color32, width: f32| {
        if to > from {
            let steps = ((to - from) * 64.0).ceil().max(1.0);
            let at = |i: u16| center + Vec2::angled((from + (to - from) * f32::from(i) / steps - 0.25) * TAU) * radius;
            ui.painter().line((0..=steps as u16).map(at).collect(), Stroke::new(width, color));
        }
    };
    let part = 1.0 / arcs.len() as f32;
    let places: Vec<_> = (0_u8..)
        .zip(arcs)
        .map(|(i, a)| {
            let gap = if a.closed { 0.0 } else { 10.0 / 360.0 };
            let from = glide(ui, a.id.with("from"), part * f32::from(i) + gap, CLOSE_RING);
            let to = glide(ui, a.id.with("to"), part * f32::from(i + 1) - gap, CLOSE_RING);
            let width = glide(ui, a.id.with("width"), if a.wide { 9.0 } else { 6.0 }, 0.2);
            (from, to, glide(ui, a.id.with("color"), a.color, 0.25), width)
        })
        .collect();
    let one = places.windows(2).all(|two| two[0].2 == two[1].2 && two[1].0 - two[0].1 < 0.001);
    if let (true, Some((from, _, color, _)), Some((_, to, ..))) = (one, places.first(), places.last())
        && to - from > 0.999
    {
        // Without seams.
        icons::circle(ui.painter(), center, radius, Stroke::new(6.0, *color));
    } else {
        places.iter().for_each(|(from, to, color, width)| arc(*from, *to, *color, *width));
    }
}

/// Text that is read to those who cannot see it. Returns how much room it took.
pub fn words(ui: &Ui, id: Id, at: Pos2, text: &Arc<Galley>, color: Color32) -> Rect {
    let rect = text.rect.translate(at.to_vec2());
    let response = ui.interact(rect, id, Sense::hover());
    let plain = text.text().replace('\u{a0}', " ");
    response.widget_info(|| WidgetInfo::labeled(Role::Label, true, &plain));
    if text.elided {
        response.on_hover_text(plain);
    }
    ui.painter().galley(at, text.clone(), color);
    rect
}

/// The same for text that says what is going on. It fades in when it changes, and screen readers speak up.
pub fn news(ui: &Ui, id: Id, at: Pos2, text: &Arc<Galley>, color: Color32) -> Rect {
    let share = since_change(ui, id, &text.text().to_owned(), SOFT);
    let color = glide(ui, id.with("color"), color, SOFT);
    let rect = words(ui, id, at + vec2(0.0, 5.0 * (1.0 - share)), text, color.gamma_multiply(share));
    ui.ctx().accesskit_node_builder(id, |node| node.set_live(Live::Polite));
    rect
}

#[derive(Clone, Copy, PartialEq)]
pub enum Side {
    Right,
    Below,
}

/// A panel over part of the window, which slides in from the edge of `within` while it is open.
pub struct Sheet<'a> {
    pub id: Id,
    pub name: &'a str,
    pub open: bool,
    pub rect: Rect,
    pub within: Rect,
    pub from: Side,
}

impl Sheet<'_> {
    pub fn show(self, ui: &Ui, content: impl FnOnce(&mut Ui, Rect)) {
        let Self { id, name, open, rect, within, from } = self;
        let share = glide_on(ui, id.with("open"), open, 0.22);
        if share == 0.0 {
            return;
        }
        let away = match from {
            Side::Right => vec2(rect.width() + 20.0, 0.0),
            Side::Below => vec2(0.0, rect.height() + 30.0),
        };
        let rect = snap(ui, rect.translate(away * (1.0 - share)));
        let area = Area::new(id).order(Order::Middle).movable(false).constrain(false).fade_in(false);
        let area = area.interactable(open).fixed_pos(rect.min).default_size(rect.size());
        area.role(Role::Dialog).accessible_name(name).show(ui.ctx(), |ui| {
            let kit = kit(ui);
            // Nothing behind it can be reached.
            ui.allocate_rect(rect, Sense::hover());
            ui.set_clip_rect(within.intersect(ui.clip_rect()));
            let (radius, offset, dark) = match from {
                Side::Right => (0, [-14, 0], 52),
                Side::Below => (14, [0, -10], 66),
            };
            let shade = Shadow { offset, blur: 50, spread: 0, color: Color32::from_black_alpha(dark) };
            ui.painter().add(shade.as_shape(rect, radius));
            let line = Stroke::new(1.0, kit.line);
            // The line to the left of the settings is where they begin.
            let body = if from == Side::Right { rect.with_min_x(rect.left() + 1.0) } else { rect };
            ui.painter().add(RectShape::new(body, radius, kit.panel, line, StrokeKind::Outside));
            let mut inside = ui.new_child(UiBuilder::new().max_rect(rect));
            inside.set_clip_rect(rect.intersect(ui.clip_rect()));
            inside.spacing_mut().item_spacing = Vec2::ZERO;
            content(&mut inside, rect);
        });
    }
}
