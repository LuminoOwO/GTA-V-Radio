//! GTA V Radio — rebuilds the GTA V radio stations from your own exported game audio and
//! streams them on your local network.

mod decode;
mod engine;
mod gui;
mod library;
mod rng;
mod stream;

use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::sync::Arc;

#[derive(Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    pub source_dir: String,
    pub bind: String,
    pub port: u16,
    pub pairs_stereo: bool,
    pub ads: bool,
    pub format: String,
    pub autostart: bool,
}

impl Default for Settings {
    fn default() -> Self {
        Settings {
            source_dir: String::new(),
            bind: "0.0.0.0".into(),
            port: 8000,
            pairs_stereo: true,
            ads: true,
            format: "mp3-192".into(),
            autostart: false,
        }
    }
}

impl Settings {
    pub fn load(data: &Path) -> Settings {
        std::fs::read_to_string(data.join("settings.json"))
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default()
    }
    pub fn save(&self, data: &Path) {
        let _ = std::fs::write(data.join("settings.json"), serde_json::to_string_pretty(self).unwrap_or_default());
    }
}

/// Portable by default: settings and the copied sounds live next to the executable.
/// Falls back to ~/.local/share/gta-radio if that folder isn't writable.
fn data_dir(arg: Option<String>) -> PathBuf {
    if let Some(d) = arg {
        let p = PathBuf::from(d);
        let _ = std::fs::create_dir_all(&p);
        return p;
    }
    if let Some(dir) = std::env::current_exe().ok().and_then(|e| e.parent().map(|p| p.to_path_buf())) {
        let probe = dir.join(".write-test");
        if std::fs::write(&probe, b"").is_ok() {
            let _ = std::fs::remove_file(probe);
            return dir;
        }
    }
    let base = std::env::var_os("XDG_DATA_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(std::env::var_os("HOME").unwrap_or_default()).join(".local/share"));
    let d = base.join("gta-radio");
    let _ = std::fs::create_dir_all(&d);
    d
}

pub fn library_dir(data: &Path) -> PathBuf {
    data.join("library")
}

const HELP: &str = "\
GTA V Radio - GTA V-style radio stations from your own exported game audio, streamed on your LAN.

Usage: gta-radio [options]

  (no options)          open the window
  --headless            run the stream server without a window
  --import <folder>     copy the radio sounds from an export (the 'sfx' folder or its parent)
  --port <n>            HTTP port (default 8000)
  --bind <address>      listen address (default 0.0.0.0 = all interfaces on this machine)
  --no-ads / --ads      turn ad and news breaks off / on (remembered)
  --pairs stereo|mix    how 2-file mix parts (WorldWide FM, FlyLo FM) are combined
  --data <folder>       where settings and the library live (default: next to the program)
  --list                list stations found in the library and exit
  --schedule <station>  print what's coming up on a station (number or name) and exit
  --render <secs> --station <n> --out <file.wav>   render a station to a WAV file
  -h, --help            this help
";

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let get = |k: &str| args.iter().position(|a| a == k).and_then(|i| args.get(i + 1)).cloned();
    let has = |k: &str| args.iter().any(|a| a == k);
    if has("-h") || has("--help") {
        print!("{HELP}");
        return;
    }
    let data = data_dir(get("--data"));
    let mut settings = Settings::load(&data);
    if let Some(p) = get("--port").and_then(|p| p.parse().ok()) {
        settings.port = p;
    }
    if let Some(b) = get("--bind") {
        settings.bind = b;
    }
    if has("--no-ads") {
        settings.ads = false;
    }
    if has("--ads") {
        settings.ads = true;
    }
    if let Some(m) = get("--pairs") {
        settings.pairs_stereo = m != "mix";
    }
    let libdir = library_dir(&data);

    if let Some(src) = get("--import") {
        let prog = library::Progress::default();
        let src = PathBuf::from(src);
        let done = std::sync::atomic::AtomicBool::new(false);
        let res = std::thread::scope(|s| {
            s.spawn(|| {
                while !done.load(std::sync::atomic::Ordering::Relaxed) {
                    eprint!("\r{:5.1}%  {:<70.70}", prog.fraction() * 100.0, prog.message.lock().unwrap().as_str());
                    std::thread::sleep(std::time::Duration::from_millis(250));
                }
            });
            let r = library::import(&src, &libdir, &prog);
            done.store(true, std::sync::atomic::Ordering::Relaxed);
            r
        });
        eprintln!();
        match res {
            Ok((n, bytes)) => {
                println!("Imported {n} files ({:.1} GB) into {}", bytes as f64 / 1e9, libdir.display());
                settings.source_dir = src.display().to_string();
            }
            Err(e) => {
                eprintln!("Import failed: {e}");
                std::process::exit(1);
            }
        }
    }
    settings.save(&data);

    let needs_lib = has("--headless") || has("--list") || get("--schedule").is_some() || get("--render").is_some();
    if !needs_lib {
        if has("--import") {
            return;
        }
        gui::run(data, settings);
        return;
    }

    let lib = match library::Library::load(&libdir, |m| eprintln!("{m}")) {
        Ok(l) => Arc::new(l),
        Err(e) => {
            eprintln!("{e}\nImport your exported sounds first: gta-radio --import /path/to/sfx");
            std::process::exit(1);
        }
    };
    let pick = |s: &str| -> usize {
        s.parse::<usize>()
            .ok()
            .map(|n| n.clamp(1, lib.stations.len()) - 1)
            .or_else(|| lib.stations.iter().position(|st| st.name.to_lowercase().contains(&s.to_lowercase())))
            .unwrap_or(0)
    };

    if has("--list") {
        println!(
            "{} stations, {} adverts, {} news, static: {}, engine rate {} Hz, {:.1} GB\n",
            lib.stations.len(),
            lib.ads.len(),
            lib.news.len(),
            if lib.static_clip.is_some() { "yes" } else { "no" },
            lib.rate,
            lib.bytes as f64 / 1e9
        );
        for (i, s) in lib.stations.iter().enumerate() {
            println!("{:2}. {:26} {}", i + 1, s.name, s.summary());
        }
        return;
    }
    if let Some(s) = get("--schedule") {
        let idx = pick(&s);
        let radio = engine::Radio::new(lib.clone(), settings.pairs_stereo, settings.ads);
        let items = radio.timelines[idx].lock().unwrap().upcoming(engine::wall(), 20);
        println!("{} - on air now, then upcoming:\n", lib.stations[idx].name);
        for seg in items {
            let t = chrono::DateTime::from_timestamp(seg.start as i64, 0)
                .map(|d| d.with_timezone(&chrono::Local).format("%H:%M:%S").to_string())
                .unwrap_or_default();
            let ov = if seg.overlay.is_some() { format!("   + DJ intro at {:.1}s", seg.overlay_at) } else { String::new() };
            println!("{t}  {:4} {:>8}  {}{ov}", seg.kind.tag(), library::fmt_time(seg.dur()), seg.main.label);
        }
        return;
    }
    if let Some(secs) = get("--render").and_then(|s| s.parse::<f64>().ok()) {
        let idx = pick(&get("--station").unwrap_or("1".into()));
        let out = get("--out").unwrap_or("gta-radio.wav".into());
        let pcm = engine::render_offline(lib.clone(), idx, secs, settings.pairs_stereo, settings.ads);
        let mut bytes = Vec::with_capacity(44 + pcm.len() * 2);
        let rate = lib.rate;
        let len = (pcm.len() * 2) as u32;
        bytes.extend(b"RIFF");
        bytes.extend((36 + len).to_le_bytes());
        bytes.extend(b"WAVEfmt ");
        bytes.extend(16u32.to_le_bytes());
        bytes.extend(1u16.to_le_bytes());
        bytes.extend(2u16.to_le_bytes());
        bytes.extend(rate.to_le_bytes());
        bytes.extend((rate * 4).to_le_bytes());
        bytes.extend(4u16.to_le_bytes());
        bytes.extend(16u16.to_le_bytes());
        bytes.extend(b"data");
        bytes.extend(len.to_le_bytes());
        for s in pcm {
            bytes.extend(((s.clamp(-1.0, 1.0) * 32767.0).round() as i16).to_le_bytes());
        }
        std::fs::write(&out, bytes).expect("write wav");
        println!("Wrote {out} ({secs:.0}s of {})", lib.stations[idx].name);
        return;
    }

    // --headless
    let radio = engine::Radio::new(lib.clone(), settings.pairs_stereo, settings.ads);
    let server = match stream::Server::start(radio, &settings.bind, settings.port) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("{e}");
            std::process::exit(1);
        }
    };
    println!("GTA V Radio: {} stations, streaming on:", lib.stations.len());
    for u in server.base_urls() {
        println!("  {u}/");
    }
    println!("Ad breaks: {}", if settings.ads { "on" } else { "off" });
    println!("Formats: {}", stream::formats().iter().map(|f| f.id).collect::<Vec<_>>().join(", "));
    println!("Press Ctrl+C to stop.");
    loop {
        std::thread::park();
    }
}
