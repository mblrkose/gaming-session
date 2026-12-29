//! Off-screen capture of the window, for the README image.
//!
//! The window is created hidden, then asked to paint itself anyway
//! (`ViewportCommand::RequestPaintWhileHidden`) so nothing flashes on screen.
//! After the scans have landed and one more frame has been painted, egui's
//! screenshot callback returns the pixels; they are written as a PNG and the
//! process exits. No tray icon or hotkey is registered in this mode.

use std::sync::{Arc, Mutex};

use eframe::egui;

pub fn run(path: &str) -> eframe::Result {
    let out = path.to_string();
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size([980.0, 620.0])
            .with_visible(false)
            .with_title("Gaming Session")
            .with_app_id("gaming-session"),
        ..Default::default()
    };
    eframe::run_native(
        "Gaming Session",
        options,
        Box::new(move |cc| Ok(Box::new(Shooter::new(cc, out)))),
    )
}

struct Shooter {
    app: crate::app::App,
    out: String,
    started: std::time::Instant,
    asked: bool,
    image: Arc<Mutex<Option<Arc<egui::ColorImage>>>>,
}

impl Shooter {
    fn new(cc: &eframe::CreationContext<'_>, out: String) -> Self {
        Self {
            app: crate::app::App::demo(cc),
            out,
            started: std::time::Instant::now(),
            asked: false,
            image: Arc::new(Mutex::new(None)),
        }
    }
}

impl eframe::App for Shooter {
    fn logic(&mut self, ctx: &egui::Context, frame: &mut eframe::Frame) {
        eframe::App::logic(&mut self.app, ctx, frame);
    }

    fn ui(&mut self, ui: &mut egui::Ui, frame: &mut eframe::Frame) {
        // The real cursor is wherever the user left it and would hover a
        // button or pop a tooltip into the shot; drop the pointer state so the
        // frame renders as if the mouse were nowhere near the window.
        ui.ctx().input_mut(|i| {
            i.pointer = egui::PointerState::default();
        });
        eframe::App::ui(&mut self.app, ui, frame);

        let ctx = ui.ctx().clone();
        if let Some(img) = self.image.lock().ok().and_then(|g| g.clone()) {
            let (w, h) = (img.width(), img.height());
            let mut rgba = Vec::with_capacity(w * h * 4);
            for p in img.pixels() {
                rgba.extend_from_slice(&p.to_array());
            }
            let file = std::fs::File::create(&self.out).expect("create screenshot");
            let mut enc = png::Encoder::new(std::io::BufWriter::new(file), w as u32, h as u32);
            enc.set_color(png::ColorType::Rgba);
            enc.set_depth(png::BitDepth::Eight);
            let mut writer = enc.write_header().expect("png header");
            writer.write_image_data(&rgba).expect("png data");
            drop(writer);
            eprintln!("screenshot saved: {} ({w}x{h})", self.out);
            // App::logic cancels close requests to hide to the tray, so leave
            // through the process rather than a viewport close command.
            std::process::exit(0);
        }

        // Keep painting while hidden until the scans have arrived, then ask
        // egui for the pixels on a later frame so the list is populated.
        ctx.send_viewport_cmd(egui::ViewportCommand::RequestPaintWhileHidden);
        if !self.asked && self.started.elapsed() > std::time::Duration::from_millis(3000) {
            self.asked = true;
            let slot = Arc::clone(&self.image);
            ctx.request_screenshot(move |img| {
                if let Ok(mut g) = slot.lock() {
                    *g = Some(img);
                }
            });
        }
        ctx.request_repaint_after(std::time::Duration::from_millis(150));
    }
}
