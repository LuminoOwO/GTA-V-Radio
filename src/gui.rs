//! A plain window: pick the export, import, start/stop the stream server, see what's on.

use crate::engine::Radio;
use crate::library::{self, Library, Progress};
use crate::stream::{self, Server};
use crate::{index_path, Settings};
use eframe::egui;
use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;

pub fn run(data: PathBuf, settings: Settings) {
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default().with_inner_size([900.0, 640.0]).with_title("GTA V Radio"),
        ..Default::default()
    };
    let _ = eframe::run_native("GTA V Radio", options, Box::new(move |_cc| Ok(Box::new(Gui::new(data, settings)))));
}

struct Gui {
    data: PathBuf,
    s: Settings,
    lib: Option<Arc<Library>>,
    lib_error: String,
    loading: Option<JoinHandle<Result<Library, String>>>,
    load_status: Arc<Mutex<String>>,
    import: Option<(Arc<Progress>, JoinHandle<Result<(usize, u64), String>>)>,
    server: Option<Server>,
    log: Vec<String>,
}

impl Gui {
    fn new(data: PathBuf, s: Settings) -> Self {
        let mut g = Gui {
            data,
            s,
            lib: None,
            lib_error: String::new(),
            loading: None,
            load_status: Arc::new(Mutex::new(String::new())),
            import: None,
            server: None,
            log: vec![],
        };
        g.load_library();
        g
    }

    fn say(&mut self, m: impl Into<String>) {
        let m = m.into();
        let t = chrono::Local::now().format("%H:%M:%S");
        self.log.push(format!("{t}  {m}"));
        if self.log.len() > 200 {
            self.log.remove(0);
        }
    }

    fn load_library(&mut self) {
        if self.loading.is_some() {
            return;
        }
        let dir = self.s.library_dir(&self.data);
        let idx = index_path(&self.data);
        let st = self.load_status.clone();
        *st.lock().unwrap() = "Loading library...".into();
        self.loading = Some(std::thread::spawn(move || Library::load(&dir, &idx, |m| *st.lock().unwrap() = m)));
    }

    fn start_server(&mut self) {
        let Some(lib) = self.lib.clone() else { return };
        let radio = Radio::new(lib, self.s.pairs_stereo, self.s.ads);
        match Server::start(radio, &self.s.bind, self.s.port) {
            Ok(srv) => {
                for u in srv.base_urls() {
                    self.say(format!("Streaming on {u}/"));
                }
                self.server = Some(srv);
            }
            Err(e) => self.say(e),
        }
    }

    fn stop_server(&mut self) {
        if let Some(s) = self.server.take() {
            s.stop();
            self.say("Server stopped");
        }
    }

    fn poll(&mut self) {
        if self.loading.as_ref().map(|h| h.is_finished()).unwrap_or(false) {
            match self.loading.take().unwrap().join() {
                Ok(Ok(lib)) => {
                    self.say(format!(
                        "Library: {} stations, {} ads, {} news ({:.1} GB, {} Hz)",
                        lib.stations.len(),
                        lib.ads.len(),
                        lib.news.len(),
                        lib.bytes as f64 / 1e9,
                        lib.rate
                    ));
                    self.lib = Some(Arc::new(lib));
                    self.lib_error.clear();
                    if self.s.autostart && self.server.is_none() {
                        self.start_server();
                    }
                }
                Ok(Err(e)) => {
                    self.lib = None;
                    self.lib_error = e;
                }
                Err(_) => self.lib_error = "Library loading crashed".into(),
            }
        }
        if self.import.as_ref().map(|(_, h)| h.is_finished()).unwrap_or(false) {
            let (_, h) = self.import.take().unwrap();
            match h.join() {
                Ok(Ok((n, b))) => {
                    self.say(format!("Imported {n} files ({:.1} GB)", b as f64 / 1e9));
                    self.load_library();
                }
                Ok(Err(e)) => self.say(format!("Import failed: {e}")),
                Err(_) => self.say("Import crashed"),
            }
        }
    }

    fn url(&self, base: &str, slug: &str) -> String {
        let name = self.lib.as_ref().and_then(|l| l.stations.iter().find(|s| s.slug == slug)).map(|s| s.name.clone()).unwrap_or_default();
        match stream::find_format(&self.s.format) {
            Some(f) => format!("{base}{}", stream::stream_path(slug, &name, &f)),
            None => format!("{base}/stream/{slug}/{}", self.s.format),
        }
    }
}

impl eframe::App for Gui {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        self.poll();
        ui.ctx().request_repaint_after(Duration::from_millis(500));
        let busy = self.import.is_some() || self.loading.is_some();

        egui::CentralPanel::default().show(ui, |ui| {
            // --- Library ---------------------------------------------------------------
            ui.heading("Sound library");
            ui.horizontal(|ui| {
                ui.label("Exported sfx folder:");
                ui.add_enabled(!busy, egui::TextEdit::singleline(&mut self.s.source_dir).desired_width(420.0));
                if ui.add_enabled(!busy, egui::Button::new("Browse...")).clicked() {
                    if let Some(p) = rfd::FileDialog::new().set_title("Select the exported 'sfx' folder").pick_folder() {
                        self.s.source_dir = p.display().to_string();
                    }
                }
                let can_import = !busy && self.server.is_none() && !self.s.source_dir.trim().is_empty();
                if ui
                    .add_enabled(can_import, egui::Button::new("Import"))
                    .on_disabled_hover_text("Stop the server and choose a folder first")
                    .clicked()
                {
                    let src = PathBuf::from(self.s.source_dir.trim());
                    let dst = self.s.library_dir(&self.data);
                    let prog = Arc::new(Progress::default());
                    prog.running.store(true, Ordering::Relaxed);
                    let p2 = prog.clone();
                    self.s.save(&self.data);
                    self.say(format!("Importing from {}", src.display()));
                    self.import = Some((prog, std::thread::spawn(move || library::import(&src, &dst, &p2))));
                }
            });
            ui.label(format!("Library: {}", self.s.library_dir(&self.data).display()));
            if let Some((p, _)) = &self.import {
                ui.add(egui::ProgressBar::new(p.fraction()).show_percentage());
                ui.horizontal(|ui| {
                    ui.label(p.message.lock().unwrap().clone());
                    if ui.button("Cancel").clicked() {
                        p.cancel.store(true, Ordering::Relaxed);
                    }
                });
            } else if self.loading.is_some() {
                ui.horizontal(|ui| {
                    ui.spinner();
                    ui.label(self.load_status.lock().unwrap().clone());
                });
            } else if let Some(lib) = &self.lib {
                ui.label(format!(
                    "{} stations, {} adverts, {} news bulletins, {:.1} GB",
                    lib.stations.len(),
                    lib.ads.len(),
                    lib.news.len(),
                    lib.bytes as f64 / 1e9
                ));
            } else if !self.lib_error.is_empty() {
                ui.label(&self.lib_error);
            }
            ui.separator();

            // --- Server -----------------------------------------------------------------
            ui.heading("Stream server");
            let running = self.server.is_some();
            ui.horizontal(|ui| {
                ui.label("Listen on");
                ui.add_enabled(!running, egui::TextEdit::singleline(&mut self.s.bind).desired_width(110.0));
                ui.label("port");
                ui.add_enabled(!running, egui::DragValue::new(&mut self.s.port).range(1..=65535));
                ui.add_enabled(!running, egui::Checkbox::new(&mut self.s.pairs_stereo, "Split mixes as L/R"))
                    .on_hover_text("WorldWide FM and FlyLo FM parts come as two files. On: left/right channels. Off: layer both.");
                if ui
                    .checkbox(&mut self.s.ads, "Ad breaks")
                    .on_hover_text("Adverts and news between songs/shows on every station. Takes effect at the next break.")
                    .changed()
                {
                    if let Some(srv) = &self.server {
                        srv.radio.ads.store(self.s.ads, Ordering::Relaxed);
                    }
                    self.s.save(&self.data);
                }
                ui.checkbox(&mut self.s.autostart, "Start automatically");
                if running {
                    if ui.button("Stop").clicked() {
                        self.stop_server();
                    }
                } else if ui.add_enabled(self.lib.is_some() && !busy, egui::Button::new("Start")).clicked() {
                    self.s.save(&self.data);
                    self.start_server();
                }
            });
            let bases = self.server.as_ref().map(|s| s.base_urls()).unwrap_or_default();
            if let Some(base) = bases.first() {
                ui.horizontal(|ui| {
                    ui.label("Web page:");
                    for b in &bases {
                        ui.hyperlink_to(format!("{b}/"), format!("{b}/"));
                    }
                });
                ui.horizontal(|ui| {
                    ui.label("Format:");
                    egui::ComboBox::from_id_salt("fmt")
                        .selected_text(self.s.format.clone())
                        .width(230.0)
                        .show_ui(ui, |ui| {
                            for f in stream::formats() {
                                ui.selectable_value(&mut self.s.format, f.id.to_string(), f.label);
                            }
                        });
                    let pl = format!("{base}/playlist/{}.m3u", self.s.format);
                    if ui.button("Copy playlist URL").on_hover_text(&pl).clicked() {
                        ui.ctx().copy_text(pl.clone());
                        self.say(format!("Copied {pl}"));
                    }
                    if ui.button("Open playlist").clicked() {
                        let _ = std::process::Command::new("xdg-open").arg(&pl).spawn();
                    }
                });
            }
            ui.separator();

            // --- Stations ----------------------------------------------------------------
            ui.heading("Stations");
            egui::ScrollArea::vertical().max_height(ui.available_height() - 110.0).show(ui, |ui| {
                let Some(lib) = self.lib.clone() else {
                    ui.label("Import your exported sounds to see the stations.");
                    return;
                };
                egui::Grid::new("stations").striped(true).num_columns(4).spacing([12.0, 4.0]).show(ui, |ui| {
                    ui.strong("Station");
                    ui.strong(if running { "On air" } else { "Contents" });
                    ui.strong("Listeners");
                    ui.strong("");
                    ui.end_row();
                    for (i, st) in lib.stations.iter().enumerate() {
                        ui.label(&st.name);
                        if let Some(srv) = &self.server {
                            let (seg, label, el) = srv.radio.now_playing(i);
                            ui.label(format!(
                                "{:4} {}  ({} / {})",
                                seg.kind.tag(),
                                label,
                                library::fmt_time(el),
                                library::fmt_time(seg.dur())
                            ));
                            ui.label(srv.radio.listeners[i].load(Ordering::Relaxed).to_string());
                            ui.horizontal(|ui| {
                                let u = self.url(&bases[0], &st.slug);
                                if ui.small_button("Copy URL").on_hover_text(&u).clicked() {
                                    ui.ctx().copy_text(u.clone());
                                }
                                if ui.small_button("Play").clicked() {
                                    let _ = std::process::Command::new("xdg-open").arg(&u).spawn();
                                }
                            });
                        } else {
                            ui.label(st.summary());
                            ui.label("-");
                            ui.label("");
                        }
                        ui.end_row();
                    }
                });
            });
            ui.separator();
            egui::ScrollArea::vertical().id_salt("log").stick_to_bottom(true).show(ui, |ui| {
                for l in &self.log {
                    ui.monospace(l);
                }
            });
        });
    }

    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        self.s.save(&self.data);
        self.stop_server();
    }
}
