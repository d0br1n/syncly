use std::fs::File;

use eframe::egui::{self, ViewportBuilder, ViewportCommand};
use syncly::config::Config;
use syncly::engine::{Engine, Options};
use syncly::ui::Window;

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
    // Two copies would each try to take over the computer's sound.
    let Some(_only) = only_copy() else {
        let show = |_: &eframe::CreationContext| Ok(Box::new(AlreadyOpen) as Box<dyn eframe::App>);
        return eframe::run_native("Syncly", options, Box::new(show)).map_err(|e| anyhow::anyhow!("{e}"));
    };
    let show = |cc: &eframe::CreationContext| {
        // Being asked to quit must close the window properly, so the sound output is given back.
        let ctx = cc.egui_ctx.clone();
        ctrlc::set_handler(move || ctx.send_viewport_cmd(ViewportCommand::Close))?;
        let engine = Engine::start(Options::default());
        Ok(Box::new(Window::new(&cc.egui_ctx, engine)) as Box<dyn eframe::App>)
    };
    eframe::run_native("Syncly", options, Box::new(show)).map_err(|e| anyhow::anyhow!("{e}"))
}

/// Holds a lock for as long as the returned file is open. `None` if another copy has it.
fn only_copy() -> Option<Option<File>> {
    let path = Config::default_path().with_file_name("running.lock");
    let file = std::fs::create_dir_all(path.parent()?).and_then(|()| File::create(&path));
    match file {
        Ok(file) => file.try_lock().is_ok().then_some(Some(file)),
        // Better to run without the check than not at all.
        Err(e) => {
            log::warn!("could not create {}: {e}", path.display());
            Some(None)
        }
    }
}

struct AlreadyOpen;

impl eframe::App for AlreadyOpen {
    fn ui(&mut self, ui: &mut egui::Ui, _: &mut eframe::Frame) {
        egui::CentralPanel::default().show(ui, |ui| {
            ui.heading("Syncly is already open");
            ui.label("Use the window that is already there.");
        });
    }
}
