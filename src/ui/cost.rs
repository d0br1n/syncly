//! What drawing costs. Run with `cargo test --lib ui::cost -- --ignored --nocapture`.

use std::time::Duration;

use eframe::egui::Theme;

use super::screen::{Screen, pause};
use super::tests::speaker;
use super::*;

/// Processor time of this thread, in ms.
fn busy_ms() -> f64 {
    let stat = std::fs::read_to_string("/proc/thread-self/schedstat").unwrap();
    stat.split(' ').next().unwrap().parse::<f64>().unwrap() / 1e6
}

/// Draws for a minute of made-up time, as often as the window would.
fn minute(name: &str, view: &View, polls: Duration) {
    let mut screen = Screen::new([920.0, 536.0], 1.0, Theme::Dark);
    let mut panel = Panel::default();
    let (mut frames, mut vertices, mut next) = (0, 0, 0.0);
    let mut began = 0.0;
    // The first second is left out: that is when fonts are prepared.
    while screen.time < 61.0 {
        let mut view = view.clone();
        let time = screen.time as f32;
        view.level *= 0.5 + 0.3 * (time * 12.0).sin() + 0.2 * (time * 3.1).sin();
        let output = screen.frame(next, vec![], |ui| drop(panel.draw(ui, view.clone())));
        // No screen shows more than 60 pictures per second.
        next = pause(&output).min(polls).as_secs_f64().max(1.0 / 60.0);
        let parts = screen.ctx.tessellate(output.shapes, output.pixels_per_point);
        if screen.time < 1.0 {
            began = busy_ms();
            continue;
        }
        frames += 1;
        for part in parts {
            if let egui::epaint::Primitive::Mesh(mesh) = part.primitive {
                vertices += mesh.vertices.len();
            }
        }
    }
    let spent = busy_ms() - began;
    println!(
        "{name:32} {:5.1} pictures/s  {:6.3} ms each  {:6.2} ms/s = {:.2} % of one core  {} vertices",
        f64::from(frames) / 60.0,
        spent / f64::from(frames),
        spent / 60.0,
        spent / 600.0,
        vertices / frames as usize,
    );
}

#[test]
#[ignore = "takes a while"]
fn cost() {
    let speakers = ["Bose SoundLink Mini", "JBL Flip 6", "Sony SRS-XB100"];
    let speakers = speakers.map(|name| speaker(name, true, State::Ready, Timing::Measured)).to_vec();
    let live = Some(("Keeping 3 speakers together".to_owned(), Together::Fine));
    let idle = View { speakers, live, ..View::default() };
    let playing = View { source: Some(Source::Computer), level: 0.6, ..idle.clone() };
    let measuring = View { measuring: Some(("Listening to each speaker. Keep quiet".into(), 0.4)), ..idle.clone() };
    let polls = Duration::from_millis(100);
    for (name, mut view) in [("playing", playing), ("idle", idle), ("lining up", measuring)] {
        for on in [true, false] {
            view.preferences.animations = on;
            minute(&format!("{name}, animations {}", if on { "on" } else { "off" }), &view, polls);
        }
    }
}
