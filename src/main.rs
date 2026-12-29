use std::time::{Duration, Instant};

use eframe::egui::{self, ViewportBuilder, ViewportCommand};
use syncly::config::Config;
use syncly::engine::{Engine, Options};
use syncly::only_copy::is_the_only_copy;
use syncly::ui::Window;

/// How often to look whether the other copy has gone.
const LOOK_AGAIN: Duration = Duration::from_millis(500);

fn main() -> anyhow::Result<()> {
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("warn,syncly=info,pulseaudio=off"))
        .init();
    let options = eframe::NativeOptions {
        viewport: ViewportBuilder::default()
            .with_app_id("syncly")
            .with_inner_size([920.0, 536.0])
            .with_min_inner_size([420.0, 400.0]),
        ..Default::default()
    };
    let show = |cc: &eframe::CreationContext| Ok(Box::new(App::new(&cc.egui_ctx)?) as Box<dyn eframe::App>);
    eframe::run_native("Syncly", options, Box::new(show)).map_err(|e| anyhow::anyhow!("{e}"))
}

struct App {
    /// `None` while another copy is open.
    window: Option<Window>,
    looked: Instant,
}

impl App {
    fn new(ctx: &egui::Context) -> anyhow::Result<Self> {
        Ok(Self { window: open(ctx)?, looked: Instant::now() })
    }
}

/// The window with its engine, unless another copy is open.
fn open(ctx: &egui::Context) -> anyhow::Result<Option<Window>> {
    if !is_the_only_copy(&Config::default_path().with_file_name("running.lock")) {
        return Ok(None);
    }
    // Being asked to quit must close the window properly, so the sound output is given back.
    let closing = ctx.clone();
    ctrlc::set_handler(move || closing.send_viewport_cmd(ViewportCommand::Close))?;
    Ok(Some(Window::new(ctx, Engine::start(Options::default()))))
}

impl eframe::App for App {
    fn ui(&mut self, ui: &mut egui::Ui, frame: &mut eframe::Frame) {
        if self.window.is_none() && self.looked.elapsed() >= LOOK_AGAIN {
            self.looked = Instant::now();
            self.window = open(ui.ctx()).unwrap_or_else(|e| {
                log::warn!("could not open the window: {e:#}");
                None
            });
        }
        if let Some(window) = &mut self.window {
            return window.ui(ui, frame);
        }
        egui::CentralPanel::default().show(ui, |ui| {
            ui.heading("Syncly is already open");
            ui.label("Use the window that is already there. If you have just closed it, this one opens in a moment.");
        });
        ui.ctx().request_repaint_after(LOOK_AGAIN);
    }
}
