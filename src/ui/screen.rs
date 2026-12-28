//! Draws the window into memory, for pictures and measurements. Nothing appears on the screen.

use std::collections::HashMap;
use std::path::Path;
use std::time::Duration;

use eframe::egui::epaint::{ImageData, Mesh, Primitive, Vertex};
use eframe::egui::{Context, Event, FullOutput, Pos2, RawInput, Rect, TextureId, Theme, Ui, Vec2, ViewportId, pos2};

pub struct Screen {
    pub ctx: Context,
    pub size: Vec2,
    pub scale: f32,
    pub time: f64,
    textures: HashMap<TextureId, ([usize; 2], Vec<[f32; 4]>)>,
}

impl Screen {
    pub fn new(size: impl Into<Vec2>, scale: f32, theme: Theme) -> Self {
        let ctx = Context::default();
        super::set_style(&ctx);
        ctx.set_theme(theme);
        Self { ctx, size: size.into(), scale, time: 0.0, textures: HashMap::new() }
    }

    /// Draws once, `seconds` after the last time.
    pub fn frame(&mut self, seconds: f64, events: Vec<Event>, draw: impl FnMut(&mut Ui)) -> FullOutput {
        self.time += seconds;
        let mut input = RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, self.size)),
            time: Some(self.time),
            focused: true,
            events,
            ..Default::default()
        };
        input.viewports.entry(ViewportId::ROOT).or_default().native_pixels_per_point = Some(self.scale);
        let mut output = self.ctx.run_ui(input, draw);
        for (id, changes) in output.textures_delta.set.drain() {
            for change in changes {
                let ImageData::Color(image) = change.image;
                let pixels = image.pixels().iter().map(|c| c.to_array().map(|v| f32::from(v) / 255.0));
                match change.pos {
                    None => drop(self.textures.insert(id, (image.resolution(), pixels.collect()))),
                    Some([left, top]) => {
                        let (size, texture) = self.textures.get_mut(&id).expect("a part of a known texture");
                        for (i, pixel) in pixels.enumerate() {
                            texture[(top + i / image.resolution()[0]) * size[0] + left + i % image.resolution()[0]] =
                                pixel;
                        }
                    }
                }
            }
        }
        output.textures_delta.clear();
        output
    }

    fn pixels(&self) -> [usize; 2] {
        [self.size.x, self.size.y].map(|v| (v * self.scale).round() as usize)
    }

    /// Saves what was drawn as a PPM file.
    pub fn save(&self, output: FullOutput, path: &Path) {
        let [wide, high] = self.pixels();
        let mut file = format!("P6 {wide} {high} 255\n").into_bytes();
        let picture = self.picture(output);
        file.extend(picture.iter().flatten().map(|v| (v * 255.0).round().clamp(0.0, 255.0) as u8));
        std::fs::write(path, file).unwrap();
    }

    /// The pixels that were drawn, line by line, from 0 to 1.
    pub fn picture(&self, output: FullOutput) -> Vec<[f32; 3]> {
        let [wide, high] = self.pixels();
        let mut pixels = vec![[0.0_f32; 3]; wide * high];
        for part in self.ctx.tessellate(output.shapes, output.pixels_per_point) {
            let Primitive::Mesh(mesh) = part.primitive else { continue };
            let clip = part.clip_rect * self.scale;
            let clip = [clip.left(), clip.top(), clip.right(), clip.bottom()].map(|v| v.round().max(0.0) as usize);
            self.paint(&mesh, [clip[0], clip[1], clip[2].min(wide), clip[3].min(high)], wide, &mut pixels);
        }
        pixels
    }

    fn paint(&self, mesh: &Mesh, [left, top, right, bottom]: [usize; 4], wide: usize, pixels: &mut [[f32; 3]]) {
        let texture = &self.textures[&mesh.texture_id];
        for corners in mesh.triangles() {
            let mut corners = corners.map(|i| mesh.vertices[i as usize]);
            let at = |v: &Vertex| (v.pos.to_vec2() * self.scale).to_pos2();
            let area = edge(at(&corners[0]), at(&corners[1]), at(&corners[2]));
            if area == 0.0 {
                continue;
            }
            if area < 0.0 {
                corners.swap(1, 2);
            }
            let [a, b, c] = [at(&corners[0]), at(&corners[1]), at(&corners[2])];
            let bounds = Rect::from_points(&[a, b, c]);
            let first = |v: f32, least: usize| ((v - 0.5).ceil().max(0.0) as usize).max(least);
            let last = |v: f32, most: usize| ((v + 0.5).ceil().max(0.0) as usize).min(most);
            for y in first(bounds.top(), top)..last(bounds.bottom(), bottom) {
                for x in first(bounds.left(), left)..last(bounds.right(), right) {
                    let p = pos2(x as f32 + 0.5, y as f32 + 0.5);
                    // A pixel on an edge two triangles share belongs to only one of them.
                    let inside = |from: Pos2, to: Pos2| {
                        let side = edge(from, to, p);
                        side > 0.0 || side == 0.0 && (to.y < from.y || to.y == from.y && to.x > from.x)
                    };
                    if !(inside(a, b) && inside(b, c) && inside(c, a)) {
                        continue;
                    }
                    let shares = [edge(b, c, p), edge(c, a, p), edge(a, b, p)].map(|v| v / area.abs());
                    let mut color = [0.0; 4];
                    let mut uv = Vec2::ZERO;
                    for (corner, share) in corners.iter().zip(shares) {
                        uv += corner.uv.to_vec2() * share;
                        for (sum, v) in color.iter_mut().zip(corner.color.to_array()) {
                            *sum += f32::from(v) / 255.0 * share;
                        }
                    }
                    let texel = sample(texture, uv);
                    let pixel = &mut pixels[y * wide + x];
                    for i in 0..3 {
                        pixel[i] = color[i] * texel[i] + pixel[i] * (1.0 - color[3] * texel[3]);
                    }
                }
            }
        }
    }
}

/// How long until the window wants to be drawn again.
pub fn pause(output: &FullOutput) -> Duration {
    output.viewport_output[&ViewportId::ROOT].repaint_delay
}

fn edge(a: Pos2, b: Pos2, p: Pos2) -> f32 {
    (b.x - a.x) * (p.y - a.y) - (b.y - a.y) * (p.x - a.x)
}

fn sample((size, texture): &([usize; 2], Vec<[f32; 4]>), uv: Vec2) -> [f32; 4] {
    let at = uv * Vec2::new(size[0] as f32, size[1] as f32) - Vec2::splat(0.5);
    let (x, y) = (at.x.floor(), at.y.floor());
    let get = |x: f32, y: f32| {
        let clamped = |v: f32, size: usize| v.clamp(0.0, size as f32 - 1.0) as usize;
        texture[clamped(y, size[1]) * size[0] + clamped(x, size[0])]
    };
    let (right, down) = (at.x - x, at.y - y);
    let corners = [get(x, y), get(x + 1.0, y), get(x, y + 1.0), get(x + 1.0, y + 1.0)];
    let shares = [(1.0 - right) * (1.0 - down), right * (1.0 - down), (1.0 - right) * down, right * down];
    std::array::from_fn(|i| corners.iter().zip(shares).map(|(corner, share)| corner[i] * share).sum())
}
