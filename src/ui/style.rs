//! Colours, letters and motion.

use std::sync::{Arc, LazyLock};

use eframe::egui::epaint::text::{LayoutJob, TextFormat};
use eframe::egui::style::ScrollStyle;
use eframe::egui::{
    self, Align, Color32, CornerRadius, FontData, FontDefinitions, FontFamily, FontId, Galley, Id, Stroke, TextStyle,
    Ui, Vec2,
};

/// The colours of the window. Blue means fine or do this, orange means look here, grey the rest.
#[derive(Clone, Copy)]
pub struct Kit {
    pub ground: Color32,
    /// Lies on the ground.
    pub panel: Color32,
    /// A key from top to bottom, and its lower edge.
    pub key: [Color32; 2],
    pub edge: Color32,
    /// Around things that would not stand out otherwise.
    pub rim: Color32,
    pub line: Color32,
    pub ink: Color32,
    pub dim: Color32,
    pub accent: [Color32; 2],
    pub accent_edge: Color32,
    /// Blue and orange to read, and orange to fill.
    pub say: Color32,
    pub warn: Color32,
    pub warn_fill: Color32,
    pub track: Color32,
    pub knob: Color32,
    /// The volume from quiet to loud.
    pub volume: [Color32; 2],
    /// How much brighter a key gets under the pointer.
    pub glow: f32,
}

const LIGHT: Kit = Kit {
    ground: hex(0xe6e9ec),
    panel: hex(0xf7f8f9),
    key: [hex(0xffffff), hex(0xedf0f2)],
    edge: hex(0xb9c0c7),
    rim: Color32::from_rgba_premultiplied(3, 5, 6, 41),
    line: hex(0xd8dde2),
    ink: hex(0x1a1d21),
    dim: hex(0x555d66),
    accent: [hex(0x2263d3), hex(0x1b56bd)],
    accent_edge: hex(0x123f8e),
    say: hex(0x1a57c2),
    warn: hex(0x9a4304),
    warn_fill: hex(0xdd7423),
    track: hex(0xcdd3d9),
    knob: hex(0xffffff),
    volume: [hex(0xa9c3ee), hex(0x1a57c2)],
    glow: 0.05,
};

const DARK: Kit = Kit {
    ground: hex(0x17181a),
    panel: hex(0x202225),
    key: [hex(0x373b40), hex(0x2d3034)],
    edge: hex(0x0a0b0c),
    rim: Color32::TRANSPARENT,
    line: hex(0x303439),
    ink: hex(0xf2f3f4),
    dim: hex(0xa7adb5),
    accent: [hex(0x2f72e4), hex(0x2866cf)],
    accent_edge: hex(0x173f86),
    say: hex(0x86b4ff),
    warn: hex(0xffb077),
    warn_fill: hex(0xee873a),
    track: hex(0x3d4248),
    knob: hex(0xf4f5f6),
    volume: [hex(0x2a4372), hex(0x6ea3ff)],
    glow: 0.14,
};

const fn hex(rgb: u32) -> Color32 {
    let [_, r, g, b] = rgb.to_be_bytes();
    Color32::from_rgb(r, g, b)
}

pub fn kit(ui: &Ui) -> Kit {
    if ui.visuals().dark_mode { DARK } else { LIGHT }
}

impl Kit {
    /// The same colours, faded into the ground by this much.
    pub fn faded(mut self, by: f32) -> Self {
        let ground = self.ground;
        let fade = |color: &mut Color32| *color = color.lerp_to_gamma(ground, by);
        self.rim = self.rim.gamma_multiply(1.0 - by);
        let pairs = self.key.iter_mut().chain(&mut self.accent).chain(&mut self.volume);
        let others = [&mut self.edge, &mut self.ink, &mut self.dim, &mut self.accent_edge, &mut self.say];
        let more = [&mut self.warn, &mut self.warn_fill, &mut self.track, &mut self.knob];
        pairs.chain(others).chain(more).for_each(fade);
        self
    }
}

pub fn brighter(color: Color32, by: f32) -> Color32 {
    let [r, g, b, a] = color.to_array();
    let [r, g, b] = [r, g, b].map(|v| (f32::from(v) * by).round().min(f32::from(a)) as u8);
    Color32::from_rgba_premultiplied(r, g, b, a)
}

static STRONG: LazyLock<FontFamily> = LazyLock::new(|| FontFamily::Name("strong".into()));

#[derive(Clone, Copy)]
pub struct Font {
    size: f32,
    strong: bool,
    /// Height of a line.
    pub line: f32,
}

const fn font(size: f32, strong: bool) -> Font {
    Font { size, strong, line: size * 1.35 }
}

pub const HEADLINE: Font = Font { size: 23.0, strong: true, line: 27.6 };
pub const TITLE: Font = font(18.0, true);
pub const EMPTY: Font = font(17.0, true);
pub const SUBTITLE: Font = font(16.0, true);
pub const HEADING: Font = font(15.0, true);
pub const STRONG_TEXT: Font = font(14.0, true);
pub const TEXT: Font = font(14.0, false);
pub const SMALL_STRONG: Font = font(13.0, true);
pub const SMALL: Font = font(13.0, false);
pub const TINY: Font = Font { size: 11.0, strong: false, line: 12.0 };

/// Lays out text without a colour yet, in lines of at most this width. A number stays with its unit.
pub fn lay(ui: &Ui, text: &str, font: Font, width: f32, rows: usize, align: Align) -> Arc<Galley> {
    let family = if font.strong { STRONG.clone() } else { FontFamily::Proportional };
    let format = TextFormat {
        font_id: FontId::new(font.size, family),
        line_height: Some(font.line),
        color: Color32::PLACEHOLDER,
        ..Default::default()
    };
    let text = text.replace(" ms", "\u{a0}ms").replace(" %", "\u{a0}%");
    let mut job = LayoutJob::single_section(text, format);
    job.wrap.max_width = width;
    job.wrap.max_rows = rows;
    job.wrap.break_anywhere = rows == 1;
    job.halign = align;
    ui.painter().layout_job(job)
}

/// Letters, colours and spacing of what egui draws itself.
pub fn set_style(ctx: &egui::Context) {
    let mut fonts = FontDefinitions::default();
    // Behind Figtree, for names in other scripts.
    let others = fonts.families[&FontFamily::Proportional].clone();
    let regular: &[u8] = include_bytes!("../../assets/fonts/Figtree-Regular.ttf");
    let strong: &[u8] = include_bytes!("../../assets/fonts/Figtree-SemiBold.ttf");
    for (name, family, data) in
        [("Figtree", FontFamily::Proportional, regular), ("Figtree SemiBold", STRONG.clone(), strong)]
    {
        fonts.font_data.insert(name.to_owned(), Arc::new(FontData::from_static(data)));
        fonts.families.insert(family, std::iter::once(name.to_owned()).chain(others.clone()).collect());
    }
    ctx.set_fonts(fonts);

    ctx.all_styles_mut(|style| {
        let kit = if style.visuals.dark_mode { DARK } else { LIGHT };
        for (name, font) in &mut style.text_styles {
            if *name != TextStyle::Monospace {
                *font = FontId::proportional(if *name == TextStyle::Heading { 18.0 } else { 13.0 });
            }
        }
        style.spacing.button_padding = Vec2::new(9.0, 6.0);
        style.spacing.scroll = ScrollStyle::floating();
        let visuals = &mut style.visuals;
        visuals.panel_fill = kit.ground;
        visuals.window_fill = kit.panel;
        visuals.window_stroke = Stroke::new(1.0, kit.line);
        visuals.selection.bg_fill = kit.accent[0];
        visuals.selection.stroke.color = Color32::WHITE;
        let widgets = &mut visuals.widgets;
        widgets.noninteractive.fg_stroke.color = kit.ink;
        widgets.inactive.fg_stroke.color = kit.dim;
        for widget in [&mut widgets.inactive, &mut widgets.hovered, &mut widgets.active] {
            widget.corner_radius = CornerRadius::same(6);
        }
        for widget in [&mut widgets.hovered, &mut widgets.active] {
            widget.fg_stroke.color = kit.ink;
            widget.weak_bg_fill = kit.line;
            widget.bg_stroke = Stroke::NONE;
        }
    });
}

/// Turns all motion on or off, that of egui's own controls too.
pub fn set_motion(ctx: &egui::Context, on: bool) {
    let seconds = if on { 0.1 } else { 0.0 };
    if ctx.global_style().animation_time != seconds {
        ctx.all_styles_mut(|style| {
            style.animation_time = seconds;
            style.scroll_animation = if on { Default::default() } else { egui::style::ScrollAnimation::none() };
        });
    }
}

pub fn moves(ui: &Ui) -> bool {
    ui.ctx().global_style().animation_time > 0.0
}

pub fn now(ui: &Ui) -> f64 {
    ui.input(|i| i.time)
}

/// Things that can be halfway between two others.
pub trait Between: Copy + PartialEq + Send + Sync + 'static {
    fn between(self, other: Self, share: f32) -> Self;
}

impl Between for f32 {
    fn between(self, other: Self, share: f32) -> Self {
        self + (other - self) * share
    }
}

impl Between for Color32 {
    fn between(self, other: Self, share: f32) -> Self {
        self.lerp_to_gamma(other, share)
    }
}

/// Where something is on its way to `to`. It starts fast and ends softly, and only asks to be drawn again
/// while it is under way.
pub fn glide<T: Between>(ui: &Ui, id: Id, to: T, seconds: f32) -> T {
    let (now, moves) = (now(ui), moves(ui));
    let (at, arrived) = ui.data_mut(|data| {
        let (from, goal, since) = data.get_temp_mut_or(id, (to, to, f64::NEG_INFINITY));
        let share = |since: f64| (((now - since) as f32) / seconds).clamp(0.0, 1.0);
        let place = |from: T, goal: T, share: f32| from.between(goal, 1.0 - (1.0 - share).powi(3));
        if *goal != to {
            (*from, *goal, *since) = (place(*from, *goal, share(*since)), to, now);
        }
        if !moves || share(*since) == 1.0 {
            (*from, *since) = (to, f64::NEG_INFINITY);
            return (to, true);
        }
        (place(*from, *goal, share(*since)), false)
    });
    if !arrived {
        ui.ctx().request_repaint();
    }
    at
}

/// The same for something that is on or off.
pub fn glide_on(ui: &Ui, id: Id, on: bool, seconds: f32) -> f32 {
    glide(ui, id, f32::from(u8::from(on)), seconds)
}

/// Goes from 0 to 1 each time `what` changes.
pub fn since_change<T: Clone + PartialEq + Send + Sync + 'static>(ui: &Ui, id: Id, what: &T, seconds: f32) -> f32 {
    let id = id.with("changes");
    let changes = ui.data_mut(|data| {
        let (known, changes) = data.get_temp_mut_or_insert_with(id, || (what.clone(), 0_u32));
        if known != what {
            *known = what.clone();
            *changes += 1;
        }
        *changes
    });
    // Counting up by one each time makes the way there the share.
    1.0 - (changes as f32 - glide(ui, id.with("shown"), changes as f32, seconds)).clamp(0.0, 1.0)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// How well two colours can be told apart, from 1 to 21, as defined for accessible web pages.
    fn contrast(a: Color32, b: Color32) -> f32 {
        let light = |color: Color32| {
            let [r, g, b, _] = egui::Rgba::from(color).to_array();
            0.2126 * r + 0.7152 * g + 0.0722 * b + 0.05
        };
        light(a).max(light(b)) / light(a).min(light(b))
    }

    #[test]
    fn all_text_can_be_read() {
        for kit in [LIGHT, DARK] {
            for text in [kit.ink, kit.dim, kit.say, kit.warn] {
                for ground in [kit.ground, kit.panel] {
                    assert!(contrast(text, ground) >= 4.5, "{text:?} on {ground:?}: {}", contrast(text, ground));
                }
            }
            for key in kit.key {
                assert!(contrast(kit.ink, key) >= 4.5 && contrast(kit.dim, key) >= 4.5, "{key:?}");
            }
            for key in kit.accent {
                assert!(contrast(Color32::WHITE, key) >= 4.5, "{key:?}: {}", contrast(Color32::WHITE, key));
            }
        }
    }
}
