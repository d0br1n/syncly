//! Small drawings, made of lines on a square of 24 by 24.

use std::f32::consts::TAU;

use eframe::egui::{Color32, Painter, Pos2, Rect, Shape, Stroke, Vec2, vec2};

/// Lines, and circles given by their centre and radius.
pub struct Icon(&'static [&'static [(f32, f32)]], &'static [(f32, f32, f32)]);

pub const SLIDERS: Icon = Icon(
    &[
        &[(4.0, 7.0), (12.6, 7.0)],
        &[(17.4, 7.0), (20.0, 7.0)],
        &[(4.0, 17.0), (6.6, 17.0)],
        &[(11.4, 17.0), (20.0, 17.0)],
    ],
    &[(15.0, 7.0, 2.4), (9.0, 17.0, 2.4)],
);
pub const DOWN: Icon = Icon(&[&[(6.0, 9.0), (12.0, 15.0), (18.0, 9.0)]], &[]);
pub const PLUS: Icon = Icon(&[&[(12.0, 5.0), (12.0, 19.0)], &[(5.0, 12.0), (19.0, 12.0)]], &[]);
pub const CROSS: Icon = Icon(&[&[(6.0, 6.0), (18.0, 18.0)], &[(18.0, 6.0), (6.0, 18.0)]], &[]);
pub const KNOCK: Icon =
    Icon(&[&[(4.0, 12.0), (7.0, 12.0), (9.0, 6.0), (13.0, 18.0), (16.0, 9.0), (17.5, 12.0), (20.0, 12.0)]], &[]);
const TICK: [(f32, f32); 3] = [(5.0, 12.5), (9.5, 17.0), (19.0, 7.5)];
/// What comes after the straight left side of the start symbol, whose corners are slightly round.
const START: [(f32, f32); 9] = [
    (8.0, 18.8),
    (8.4, 19.6),
    (9.4, 19.7),
    (20.5, 12.9),
    (21.0, 12.0),
    (20.5, 11.1),
    (9.4, 4.3),
    (8.4, 4.4),
    (8.0, 5.2),
];

fn place(center: Pos2, size: f32) -> impl Fn((f32, f32)) -> Pos2 {
    move |(x, y)| center + vec2(x - 12.0, y - 12.0) * size / 24.0
}

/// A line around a circle, with its middle at `radius`. By itself egui puts it outside.
pub fn circle(painter: &Painter, center: Pos2, radius: f32, stroke: Stroke) {
    painter.circle_stroke(center, radius - stroke.width / 2.0, stroke);
}

/// Lines with round ends and corners.
fn line(painter: &Painter, points: Vec<Pos2>, stroke: Stroke) {
    for point in &points {
        painter.circle_filled(*point, stroke.width / 2.0, stroke.color);
    }
    painter.add(Shape::line(points, stroke));
}

pub fn icon(painter: &Painter, icon: &Icon, center: Pos2, size: f32, color: Color32) {
    turned(painter, icon, center, size, 0.0, color);
}

/// Turned by this many whole turns.
pub fn turned(painter: &Painter, Icon(lines, circles): &Icon, center: Pos2, size: f32, turns: f32, color: Color32) {
    let place = place(center, size);
    let turn = |at: Pos2| center + eframe::egui::emath::Rot2::from_angle(turns * TAU) * (at - center);
    let stroke = Stroke::new(size / 12.0, color);
    for points in *lines {
        line(painter, points.iter().map(|p| turn(place(*p))).collect(), stroke);
    }
    for (x, y, radius) in *circles {
        circle(painter, turn(place((*x, *y))), radius * size / 24.0, stroke);
    }
}

/// A tick of which only a share has been drawn yet.
pub fn tick(painter: &Painter, center: Pos2, size: f32, width: f32, share: f32, color: Color32) {
    let [a, b, c] = TICK.map(place(center, size));
    let (first, second) = (a.distance(b), b.distance(c));
    let drawn = share * (first + second);
    if drawn <= 0.0 {
        return;
    }
    let mut points = vec![a, a.lerp(b, (drawn / first).min(1.0))];
    if drawn > first {
        points.push(b.lerp(c, (drawn - first) / second));
    }
    line(painter, points, Stroke::new(width, color));
}

pub fn start(painter: &Painter, center: Pos2, size: f32, color: Color32) {
    painter.add(Shape::convex_polygon(START.map(place(center, size)).to_vec(), color, Stroke::NONE));
}

pub fn stop(painter: &Painter, center: Pos2, size: f32, color: Color32) {
    painter.rect_filled(Rect::from_center_size(center, Vec2::splat(size * 14.0 / 24.0)), size / 8.0, color);
}

/// Three quarters of a circle, turned by this many whole turns.
pub fn wait(painter: &Painter, center: Pos2, size: f32, turns: f32, color: Color32) {
    let at = |i: u16| center + Vec2::angled((turns + f32::from(i) / 32.0 * 0.75) * TAU) * size * 9.0 / 24.0;
    line(painter, (0..=32).map(at).collect(), Stroke::new(size / 8.0, color));
}
