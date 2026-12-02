//! Importing the radio sounds from an export, and indexing them into stations.

use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::UNIX_EPOCH;

pub const AUDIO_EXT: &[&str] = &["flac", "wav", "ogg", "mp3"];

/// Display names, in roughly the order of the in-game radio wheel.
pub const STATIONS: &[(&str, &str)] = &[
    ("RADIO_01_CLASS_ROCK", "Los Santos Rock Radio"),
    ("RADIO_02_POP", "Non-Stop-Pop FM"),
    ("RADIO_03_HIPHOP_NEW", "Radio Los Santos"),
    ("RADIO_04_PUNK", "Channel X"),
    ("RADIO_05_TALK_01", "West Coast Talk Radio"),
    ("RADIO_06_COUNTRY", "Rebel Radio"),
    ("RADIO_07_DANCE_01", "Soulwax FM"),
    ("RADIO_08_MEXICAN", "East Los FM"),
    ("RADIO_09_HIPHOP_OLD", "West Coast Classics"),
    ("RADIO_11_TALK_02", "Blaine County Radio"),
    ("RADIO_12_REGGAE", "Blue Ark"),
    ("RADIO_13_JAZZ", "WorldWide FM"),
    ("RADIO_14_DANCE_02", "FlyLo FM"),
    ("RADIO_15_MOTOWN", "The Lowdown 91.1"),
    ("RADIO_16_SILVERLAKE", "Radio Mirror Park"),
    ("RADIO_17_FUNK", "Space 103.2"),
    ("RADIO_18_90S_ROCK", "Vinewood Boulevard Radio"),
];

fn is_audio(p: &Path) -> bool {
    p.extension()
        .and_then(|e| e.to_str())
        .map(|e| AUDIO_EXT.contains(&e.to_ascii_lowercase().as_str()))
        .unwrap_or(false)
}

fn audio_files(dir: &Path) -> Vec<PathBuf> {
    let mut v: Vec<PathBuf> = fs::read_dir(dir)
        .map(|rd| rd.flatten().map(|e| e.path()).filter(|p| p.is_file() && is_audio(p)).collect())
        .unwrap_or_default();
    v.sort();
    v
}

fn subdirs(dir: &Path) -> Vec<PathBuf> {
    let mut v: Vec<PathBuf> = fs::read_dir(dir)
        .map(|rd| rd.flatten().map(|e| e.path()).filter(|p| p.is_dir()).collect())
        .unwrap_or_default();
    v.sort();
    v
}

fn walk(dir: &Path, out: &mut Vec<PathBuf>) {
    for d in subdirs(dir) {
        walk(&d, out);
    }
    out.extend(audio_files(dir));
}

/// "mono_ad016_pisswasser" -> "Pisswasser", "collard_greens" -> "Collard Greens"
pub fn nice(name: &str) -> String {
    let mut s = name.to_string();
    let lower = s.to_ascii_lowercase();
    if let Some(r) = lower.strip_prefix("mono_") {
        s = s[s.len() - r.len()..].to_string();
    }
    let lower = s.to_ascii_lowercase();
    if lower.starts_with("ad") && lower[2..].chars().take_while(|c| c.is_ascii_digit()).count() > 0 {
        if let Some(i) = s.find('_') {
            s = s[i + 1..].to_string();
        }
    }
    s.split('_')
        .filter(|w| !w.is_empty())
        .map(|w| {
            let w = w.to_ascii_lowercase();
            let mut c = w.chars();
            match c.next() {
                Some(f) => f.to_ascii_uppercase().to_string() + c.as_str(),
                None => String::new(),
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

pub fn slug(name: &str) -> String {
    let mut s = String::new();
    for c in name.chars() {
        if c.is_ascii_alphanumeric() {
            s.push(c.to_ascii_lowercase());
        } else if !s.ends_with('-') && !s.is_empty() {
            s.push('-');
        }
    }
    s.trim_end_matches('-').to_string()
}

// ----------------------------------------------------------------------------- import

#[derive(Default)]
pub struct Progress {
    pub total_bytes: AtomicU64,
    pub done_bytes: AtomicU64,
    pub files: AtomicUsize,
    #[allow(dead_code)]
    pub running: AtomicBool,
    pub cancel: AtomicBool,
    pub message: Mutex<String>,
}

impl Progress {
    pub fn set_msg(&self, m: impl Into<String>) {
        *self.message.lock().unwrap() = m.into();
    }
    pub fn fraction(&self) -> f32 {
        let t = self.total_bytes.load(Ordering::Relaxed);
        if t == 0 {
            0.0
        } else {
            self.done_bytes.load(Ordering::Relaxed) as f32 / t as f32
        }
    }
}

/// Accepts the export root, its `sfx` folder, or any folder that directly holds RADIO_* folders.
pub fn find_sfx(src: &Path) -> Option<PathBuf> {
    let has_radio = |d: &Path| subdirs(d).iter().any(|p| file_name(p).starts_with("RADIO_"));
    if has_radio(src) {
        return Some(src.to_path_buf());
    }
    for cand in [src.join("sfx"), src.join("x64/audio/sfx")] {
        if has_radio(&cand) {
            return Some(cand);
        }
    }
    None
}

fn file_name(p: &Path) -> String {
    p.file_name().map(|s| s.to_string_lossy().to_string()).unwrap_or_default()
}

/// Copies only what the radio needs: RADIO_* folders and the radio static loop.
pub fn import(src: &Path, dst: &Path, prog: &Progress) -> Result<(usize, u64), String> {
    let sfx = find_sfx(src).ok_or_else(|| {
        format!("No RADIO_* folders found in {} (pick the exported 'sfx' folder or its parent)", src.display())
    })?;
    if sfx.canonicalize().ok() == dst.canonicalize().ok() {
        return Err("Source and library are the same folder".into());
    }
    prog.set_msg("Collecting files...");
    let mut files = Vec::new();
    for d in subdirs(&sfx) {
        if file_name(&d).starts_with("RADIO_") {
            walk(&d, &mut files);
        }
    }
    let mut resident = Vec::new();
    walk(&sfx.join("RESIDENT"), &mut resident);
    files.extend(resident.into_iter().filter(|p| file_name(p).to_ascii_uppercase().starts_with("RADIO_STATIC")));
    if files.is_empty() {
        return Err("No radio audio files found".into());
    }
    let total: u64 = files.iter().filter_map(|f| f.metadata().ok()).map(|m| m.len()).sum();
    prog.total_bytes.store(total, Ordering::Relaxed);
    prog.done_bytes.store(0, Ordering::Relaxed);
    let mut copied = 0usize;
    for f in &files {
        if prog.cancel.load(Ordering::Relaxed) {
            return Err("Import cancelled".into());
        }
        let rel = f.strip_prefix(&sfx).map_err(|e| e.to_string())?;
        let out = dst.join(rel);
        let size = f.metadata().map(|m| m.len()).unwrap_or(0);
        let same = out.metadata().map(|m| m.len() == size).unwrap_or(false);
        if !same {
            prog.set_msg(format!("Copying {}", rel.display()));
            if let Some(parent) = out.parent() {
                fs::create_dir_all(parent).map_err(|e| format!("{}: {e}", parent.display()))?;
            }
            let tmp = out.with_extension("part");
            fs::copy(f, &tmp).map_err(|e| format!("{}: {e}", f.display()))?;
            fs::rename(&tmp, &out).map_err(|e| e.to_string())?;
            copied += 1;
        }
        prog.files.fetch_add(1, Ordering::Relaxed);
        prog.done_bytes.fetch_add(size, Ordering::Relaxed);
    }
    prog.set_msg(format!("Imported {} files ({} new)", files.len(), copied));
    Ok((files.len(), total))
}

// ----------------------------------------------------------------------------- probing

#[derive(Clone, Serialize, Deserialize)]
struct FileInfo {
    frames: u64,
    rate: u32,
    channels: u16,
    mtime: u64,
    size: u64,
}

pub fn probe(path: &Path) -> Result<(u64, u32, u16), String> {
    use symphonia::core::formats::probe::Hint;
    use symphonia::core::formats::{FormatOptions, TrackType};
    use symphonia::core::io::MediaSourceStream;
    use symphonia::core::meta::MetadataOptions;

    let file = fs::File::open(path).map_err(|e| e.to_string())?;
    let mss = MediaSourceStream::new(Box::new(file), Default::default());
    let mut hint = Hint::new();
    if let Some(e) = path.extension().and_then(|e| e.to_str()) {
        hint.with_extension(e);
    }
    let mut format = symphonia::default::get_probe()
        .probe(&hint, mss, FormatOptions::default(), MetadataOptions::default())
        .map_err(|e| e.to_string())?;
    let track = format.default_track(TrackType::Audio).ok_or("no audio track")?;
    let params = track.codec_params.as_ref().and_then(|p| p.audio()).ok_or("not audio")?;
    let rate = params.sample_rate.ok_or("unknown sample rate")?;
    let channels = params.channels.as_ref().map(|c| c.count()).unwrap_or(2) as u16;
    let frames = match track.num_frames {
        Some(n) if n > 0 => n,
        _ => {
            // Count by reading packets (rare: only for formats without a length in the header).
            let id = track.id;
            let mut n = 0u64;
            while let Ok(Some(p)) = format.next_packet() {
                if p.track_id == id {
                    n += p.dur.get();
                }
            }
            n
        }
    };
    Ok((frames, rate, channels))
}

// ----------------------------------------------------------------------------- stations

#[derive(Clone, Debug)]
pub struct Clip {
    pub paths: Vec<PathBuf>, // 1 file, or 2 files that play together (split stereo / layers)
    pub frames: u64,
    pub rate: u32,
    #[allow(dead_code)]
    pub channels: Vec<u16>,
    pub label: String,
}

impl Clip {
    pub fn dur(&self) -> f64 {
        self.frames as f64 / self.rate.max(1) as f64
    }
}

pub type C = Arc<Clip>;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Kind {
    Music,
    Talk,
    Continuous,
}

#[derive(Debug)]
pub struct Station {
    pub key: String,
    pub name: String,
    pub slug: String,
    pub kind: Kind,
    pub songs: Vec<C>,
    pub intros: HashMap<String, Vec<C>>,
    pub ids: Vec<C>,
    pub general: Vec<C>,
    pub solo: Vec<C>,
    pub time: HashMap<String, Vec<C>>,
    pub to_ad: Vec<C>,
    pub to_news: Vec<C>,
    pub shows: Vec<C>,
    pub parts: Vec<C>,
}

impl Station {
    fn new(key: &str) -> Self {
        let name = STATIONS
            .iter()
            .find(|(k, _)| *k == key)
            .map(|(_, n)| n.to_string())
            .unwrap_or_else(|| nice(key.splitn(3, '_').last().unwrap_or(key)));
        Station {
            key: key.into(),
            slug: slug(&name),
            name,
            kind: Kind::Music,
            songs: vec![],
            intros: HashMap::new(),
            ids: vec![],
            general: vec![],
            solo: vec![],
            time: HashMap::new(),
            to_ad: vec![],
            to_news: vec![],
            shows: vec![],
            parts: vec![],
        }
    }

    pub fn summary(&self) -> String {
        match self.kind {
            Kind::Music => format!(
                "{} songs, {} DJ intros, {} IDs, {} DJ lines",
                self.songs.len(),
                self.intros.values().map(|v| v.len()).sum::<usize>(),
                self.ids.len(),
                self.general.len() + self.solo.len() + self.time.values().map(|v| v.len()).sum::<usize>()
            ),
            Kind::Talk => format!("{} shows, {} IDs", self.shows.len(), self.ids.len()),
            Kind::Continuous => {
                let secs: f64 = self.parts.iter().map(|p| p.dur()).sum();
                format!("continuous mix, {} part(s), {}", self.parts.len(), fmt_time(secs))
            }
        }
    }
}

pub fn fmt_time(s: f64) -> String {
    let s = s.max(0.0) as u64;
    if s >= 3600 {
        format!("{}:{:02}:{:02}", s / 3600, s / 60 % 60, s % 60)
    } else {
        format!("{}:{:02}", s / 60, s % 60)
    }
}

pub struct Library {
    #[allow(dead_code)]
    pub root: PathBuf,
    pub stations: Vec<Arc<Station>>,
    pub ads: Vec<C>,
    pub news: Vec<C>,
    pub static_clip: Option<C>,
    /// Engine sample rate: the rate most of the audio already has, so it isn't resampled.
    pub rate: u32,
    pub bytes: u64,
}

enum Slot {
    Intro(usize, String),
    General(usize),
    Time(usize, String),
    ToAd(usize),
    ToNews(usize),
    Id(usize),
    Solo(usize),
    Show(usize),
    Part(usize),
    Song(usize),
    Ad,
    News,
    Static,
}

impl Library {
    /// `index_path` caches durations/rates; it lives in the data folder so the library itself
    /// can be read-only (e.g. mounted into a container).
    pub fn load(root: &Path, index_path: &Path, status: impl Fn(String)) -> Result<Library, String> {
        if !root.is_dir() {
            return Err(format!("Library folder {} does not exist yet - import first", root.display()));
        }
        if find_sfx(root).as_deref() != Some(root) {
            if let Some(inner) = find_sfx(root) {
                // Accept the export root too (folder containing sfx/).
                return Library::load(&inner, index_path, status);
            }
        }
        let mut stations: Vec<Station> = Vec::new();
        let mut plan: Vec<(Slot, Vec<PathBuf>, String)> = Vec::new();

        for dir in subdirs(root) {
            let key = file_name(&dir);
            if !key.starts_with("RADIO_") || key == "RADIO_ADVERTS" || key == "RADIO_NEWS" {
                continue;
            }
            let si = stations.len();
            stations.push(Station::new(&key));
            for sub in subdirs(&dir) {
                let n = file_name(&sub).to_ascii_lowercase();
                let files = audio_files(&sub);
                if files.is_empty() {
                    continue;
                }
                let stem = |f: &PathBuf| f.file_stem().unwrap().to_string_lossy().to_ascii_uppercase();
                let strip_num = |s: String| {
                    let t = s.trim_end_matches(|c: char| c.is_ascii_digit());
                    t.strip_suffix('_').unwrap_or(&s).to_string()
                };
                let is_id = n.starts_with("id_") && n[3..].chars().all(|c| c.is_ascii_digit()) && n.len() > 3;
                match n.as_str() {
                    "intro" => {
                        for f in &files {
                            plan.push((Slot::Intro(si, strip_num(stem(f))), vec![f.clone()], "DJ intro".into()));
                        }
                    }
                    "general" => files.iter().for_each(|f| plan.push((Slot::General(si), vec![f.clone()], "DJ".into()))),
                    "time" => {
                        for f in &files {
                            plan.push((Slot::Time(si, strip_num(stem(f))), vec![f.clone()], "DJ".into()));
                        }
                    }
                    "to" => {
                        for f in &files {
                            let slot = if stem(f).contains("NEWS") { Slot::ToNews(si) } else { Slot::ToAd(si) };
                            plan.push((slot, vec![f.clone()], "DJ".into()));
                        }
                    }
                    _ if is_id => plan.push((Slot::Id(si), vec![files[0].clone()], "Station ID".into())),
                    _ if n.starts_with("mono_solo") => plan.push((Slot::Solo(si), vec![files[0].clone()], "DJ".into())),
                    _ if n.starts_with("mono_") => plan.push((Slot::Show(si), vec![files[0].clone()], nice(&n))),
                    _ if files.len() == 2 && files.iter().all(|f| stem(f).starts_with("0X")) => {
                        plan.push((Slot::Part(si), files.clone(), nice(&n)))
                    }
                    _ if files.len() == 1 => plan.push((Slot::Song(si), files.clone(), nice(&n))),
                    _ => {}
                }
            }
        }
        for sub in subdirs(&root.join("RADIO_ADVERTS")) {
            let n = file_name(&sub).to_ascii_lowercase();
            let core = n.strip_prefix("mono_").unwrap_or(&n);
            let is_ad = core.starts_with("ad") && core[2..].starts_with(|c: char| c.is_ascii_digit());
            if let (true, Some(f)) = (is_ad, audio_files(&sub).first().cloned()) {
                plan.push((Slot::Ad, vec![f], format!("Ad: {}", nice(&n))));
            }
        }
        for sub in subdirs(&root.join("RADIO_NEWS")) {
            if let Some(f) = audio_files(&sub).first().cloned() {
                plan.push((Slot::News, vec![f], "News".into()));
            }
        }
        let mut res = Vec::new();
        walk(&root.join("RESIDENT"), &mut res);
        if let Some(f) = res.into_iter().find(|p| file_name(p).to_ascii_uppercase().starts_with("RADIO_STATIC")) {
            plan.push((Slot::Static, vec![f], "static".into()));
        }

        // Probe everything (cached in index.json, keyed by relative path + size + mtime).
        let idx_path = index_path.to_path_buf();
        let mut index: BTreeMap<String, FileInfo> =
            fs::read_to_string(&idx_path).ok().and_then(|s| serde_json::from_str(&s).ok()).unwrap_or_default();
        let mut all: Vec<PathBuf> = plan.iter().flat_map(|(_, p, _)| p.clone()).collect();
        all.sort();
        all.dedup();
        let meta = |p: &Path| {
            let m = p.metadata().ok();
            let size = m.as_ref().map(|m| m.len()).unwrap_or(0);
            let mtime = m
                .and_then(|m| m.modified().ok())
                .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                .map(|d| d.as_secs())
                .unwrap_or(0);
            (size, mtime)
        };
        let rel = |p: &Path| p.strip_prefix(root).unwrap_or(p).to_string_lossy().to_string();
        let todo: Vec<PathBuf> = all
            .iter()
            .filter(|p| {
                let (size, mtime) = meta(p);
                index.get(&rel(p)).map(|i| i.size != size || i.mtime != mtime).unwrap_or(true)
            })
            .cloned()
            .collect();
        if !todo.is_empty() {
            status(format!("Indexing {} audio files...", todo.len()));
            let threads = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(4);
            let results: Mutex<Vec<(String, FileInfo)>> = Mutex::new(Vec::new());
            let next = AtomicUsize::new(0);
            std::thread::scope(|s| {
                for _ in 0..threads {
                    s.spawn(|| loop {
                        let i = next.fetch_add(1, Ordering::Relaxed);
                        let Some(p) = todo.get(i) else { break };
                        let (size, mtime) = meta(p);
                        let info = match probe(p) {
                            Ok((frames, rate, channels)) => FileInfo { frames, rate, channels, mtime, size },
                            Err(_) => FileInfo { frames: 0, rate: 0, channels: 0, mtime, size },
                        };
                        results.lock().unwrap().push((rel(p), info));
                    });
                }
            });
            for (k, v) in results.into_inner().unwrap() {
                index.insert(k, v);
            }
            if let Err(e) = fs::write(&idx_path, serde_json::to_string(&index).unwrap_or_default()) {
                status(format!("Could not save index {}: {e}", idx_path.display()));
            }
        }

        let mut lib = Library {
            root: root.to_path_buf(),
            stations: vec![],
            ads: vec![],
            news: vec![],
            static_clip: None,
            rate: 48000,
            bytes: 0,
        };
        let mut rate_weight: HashMap<u32, f64> = HashMap::new();
        for (slot, paths, label) in plan {
            let infos: Vec<&FileInfo> = paths.iter().filter_map(|p| index.get(&rel(p))).collect();
            if infos.len() != paths.len() || infos.iter().any(|i| i.frames == 0 || i.rate == 0) {
                continue;
            }
            lib.bytes += infos.iter().map(|i| i.size).sum::<u64>();
            let rate = infos[0].rate;
            let frames = infos.iter().map(|i| i.frames * rate as u64 / i.rate as u64).min().unwrap_or(0);
            let clip = Arc::new(Clip {
                paths,
                frames,
                rate,
                channels: infos.iter().map(|i| i.channels).collect(),
                label,
            });
            if clip.dur() < 0.05 {
                continue;
            }
            *rate_weight.entry(rate).or_default() += clip.dur();
            match slot {
                Slot::Intro(s, k) => stations[s].intros.entry(k).or_default().push(clip),
                Slot::General(s) => stations[s].general.push(clip),
                Slot::Time(s, k) => stations[s].time.entry(k).or_default().push(clip),
                Slot::ToAd(s) => stations[s].to_ad.push(clip),
                Slot::ToNews(s) => stations[s].to_news.push(clip),
                Slot::Id(s) => stations[s].ids.push(clip),
                Slot::Solo(s) => stations[s].solo.push(clip),
                Slot::Show(s) => stations[s].shows.push(clip),
                Slot::Part(s) => stations[s].parts.push(clip),
                Slot::Song(s) => stations[s].songs.push(clip),
                Slot::Ad => lib.ads.push(clip),
                Slot::News => lib.news.push(clip),
                Slot::Static => lib.static_clip = Some(clip),
            }
        }
        lib.rate = rate_weight
            .into_iter()
            .max_by(|a, b| a.1.partial_cmp(&b.1).unwrap())
            .map(|(r, _)| r)
            .unwrap_or(48000);

        for st in &mut stations {
            if st.parts.is_empty() && st.songs.len() == 1 && st.ids.is_empty() && st.intros.is_empty() {
                // A single long pre-mixed show (e.g. Soulwax FM, East Los FM).
                let mut c = (*st.songs[0]).clone();
                c.label = format!("{} mix", st.name);
                st.parts = vec![Arc::new(c)];
                st.songs.clear();
            }
            st.kind = if !st.parts.is_empty() {
                Kind::Continuous
            } else if !st.songs.is_empty() {
                Kind::Music
            } else {
                Kind::Talk
            };
        }
        stations.retain(|s| !s.songs.is_empty() || !s.shows.is_empty() || !s.parts.is_empty());
        let order = |k: &str| STATIONS.iter().position(|(x, _)| *x == k).unwrap_or(999);
        stations.sort_by_key(|s| order(&s.key));
        if stations.is_empty() {
            return Err("No playable stations in the library".into());
        }
        lib.stations = stations.into_iter().map(Arc::new).collect();
        Ok(lib)
    }
}
