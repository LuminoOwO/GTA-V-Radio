//! The radio itself: per-station live timelines, the voice mixer, and real-time renderers
//! that broadcast PCM to any number of listeners.

use crate::decode;
use crate::library::{Clip, Kind, Library, Station, C};
use crate::rng::Rng;
use crossbeam_channel::{bounded, Receiver, RecvTimeoutError, Sender, TrySendError};
use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

pub const BLOCK: usize = 1024; // frames per rendered block
const LEAD: f64 = 1.5; // seconds the renderer runs ahead of real time (= burst for new listeners)

pub fn wall() -> f64 {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs_f64()
}

// ----------------------------------------------------------------------------- schedule

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum SegKind {
    Song,
    Mix,
    Id,
    Dj,
    Ad,
    News,
    Show,
}

impl SegKind {
    pub fn tag(self) -> &'static str {
        match self {
            SegKind::Song => "SONG",
            SegKind::Mix => "MIX",
            SegKind::Id => "ID",
            SegKind::Dj => "DJ",
            SegKind::Ad => "AD",
            SegKind::News => "NEWS",
            SegKind::Show => "TALK",
        }
    }
}

#[derive(Clone, Debug)]
pub struct Seg {
    pub kind: SegKind,
    pub main: C,
    pub overlay: Option<C>,
    pub overlay_at: f64,
    pub start: f64,
    pub sid: u64,
}

impl Seg {
    fn new(kind: SegKind, main: C) -> Self {
        Seg { kind, main, overlay: None, overlay_at: 0.0, start: 0.0, sid: 0 }
    }
    pub fn dur(&self) -> f64 {
        self.main.dur()
    }
    pub fn end(&self) -> f64 {
        self.start + self.dur()
    }
}

/// Everything plays once before anything repeats.
struct Bag {
    items: Vec<C>,
    queue: Vec<usize>,
    last: Option<usize>,
}

impl Bag {
    fn new(items: &[C]) -> Self {
        Bag { items: items.to_vec(), queue: vec![], last: None }
    }
    fn some(&self) -> bool {
        !self.items.is_empty()
    }
    fn next(&mut self, rng: &mut Rng) -> C {
        if self.queue.is_empty() {
            self.queue = (0..self.items.len()).collect();
            rng.shuffle(&mut self.queue);
            if self.queue.len() > 1 && self.queue.last() == self.last.as_ref() {
                let n = self.queue.len() - 1;
                self.queue.swap(0, n);
            }
        }
        let i = self.queue.pop().unwrap();
        self.last = Some(i);
        self.items[i].clone()
    }
}

fn time_cat(t: f64) -> &'static str {
    use chrono::{Local, TimeZone, Timelike};
    let h = Local.timestamp_opt(t as i64, 0).single().map(|d| d.hour()).unwrap_or(12);
    match h {
        5..=11 => "MORNING",
        17..=20 => "EVENING",
        21..=23 | 0..=4 => "NIGHT",
        _ => "",
    }
}

/// An endless real-time schedule for one station. Runs whether or not anyone listens.
pub struct Timeline {
    st: Arc<Station>,
    ads_on: Arc<AtomicBool>,
    rng: Rng,
    segs: VecDeque<Seg>,
    pending: VecDeque<Seg>,
    t: f64,
    next_id: u64,
    // state
    since_break: usize,
    break_every: usize,
    part_idx: usize,
    started: bool,
    songs: Bag,
    ids: Bag,
    general: Bag,
    solo: Bag,
    to_ad: Bag,
    to_news: Bag,
    ads: Bag,
    news: Bag,
    shows: Bag,
    time: HashMap<String, Bag>,
}

impl Timeline {
    pub fn new(st: Arc<Station>, lib: &Library, now: f64, seed: u64, ads_on: Arc<AtomicBool>) -> Self {
        let mut rng = Rng::new(seed);
        let t = if st.kind == Kind::Continuous {
            let total: f64 = st.parts.iter().map(|p| p.dur()).sum::<f64>().max(1.0);
            now - now.rem_euclid(total) // wall-clock aligned: the mix is "live"
        } else {
            now - rng.range(30.0, 1500.0) // join somewhere mid-programme
        };
        let every = rng.int(2, 4);
        Timeline {
            songs: Bag::new(&st.songs),
            ids: Bag::new(&st.ids),
            general: Bag::new(&st.general),
            solo: Bag::new(&st.solo),
            to_ad: Bag::new(&st.to_ad),
            to_news: Bag::new(&st.to_news),
            ads: Bag::new(&lib.ads),
            news: Bag::new(&lib.news),
            shows: Bag::new(&st.shows),
            time: st.time.iter().map(|(k, v)| (k.clone(), Bag::new(v))).collect(),
            st,
            ads_on,
            rng,
            segs: VecDeque::new(),
            pending: VecDeque::new(),
            t,
            next_id: seed.wrapping_mul(1_000_003) % 1_000_000_000 * 1000,
            since_break: 0,
            break_every: every,
            part_idx: 0,
            started: false,
        }
    }

    fn fill(&mut self, until: f64) {
        while self.t <= until {
            if self.pending.is_empty() {
                self.produce();
            }
            let mut seg = self.pending.pop_front().unwrap();
            self.next_id += 1;
            seg.sid = self.next_id;
            seg.start = self.t;
            self.t += seg.dur();
            self.segs.push_back(seg);
        }
        while self.segs.len() > 3 && self.segs[1].end() < until - 3600.0 {
            self.segs.pop_front();
        }
    }

    pub fn at(&mut self, t: f64) -> Seg {
        self.fill(t + 5.0);
        self.segs.iter().find(|s| s.start <= t && t < s.end()).unwrap_or(self.segs.back().unwrap()).clone()
    }

    pub fn after(&mut self, sid: u64) -> Seg {
        let end = self.segs.iter().find(|s| s.sid == sid).map(|s| s.end()).unwrap_or(self.t);
        self.fill(end + 5.0);
        self.segs.iter().find(|s| s.sid > sid).unwrap_or(self.segs.back().unwrap()).clone()
    }

    /// Upcoming items from time `t` (for display).
    pub fn upcoming(&mut self, t: f64, n: usize) -> Vec<Seg> {
        let mut out = vec![self.at(t)];
        while out.len() < n {
            let s = self.after(out.last().unwrap().sid);
            out.push(s);
        }
        out
    }

    fn produce(&mut self) {
        match self.st.kind {
            Kind::Continuous => {
                let p = self.st.parts[self.part_idx % self.st.parts.len()].clone();
                self.part_idx += 1;
                self.pending.push_back(Seg::new(SegKind::Mix, p));
            }
            Kind::Talk => {
                if !self.started && self.ids.some() {
                    self.started = true;
                    let id = self.ids.next(&mut self.rng);
                    self.pending.push_back(Seg::new(SegKind::Id, id));
                    return;
                }
                self.started = true;
                let show = self.shows.next(&mut self.rng);
                self.pending.push_back(Seg::new(SegKind::Show, show));
                self.ad_break(); // ends with a station ID
            }
            Kind::Music => self.produce_music(),
        }
    }

    fn ad_break(&mut self) {
        if !self.ads_on.load(Ordering::Relaxed) {
            // Ad breaks switched off: just a station ID between programmes.
            if self.ids.some() {
                self.pending.push_back(Seg::new(SegKind::Id, self.ids.next(&mut self.rng)));
            }
            return;
        }
        let r = &mut self.rng;
        if self.news.some() && self.to_news.some() && r.chance(0.35) {
            self.pending.push_back(Seg::new(SegKind::Dj, self.to_news.next(r)));
            self.pending.push_back(Seg::new(SegKind::News, self.news.next(r)));
        } else {
            if self.to_ad.some() {
                self.pending.push_back(Seg::new(SegKind::Dj, self.to_ad.next(r)));
            }
            if self.ads.some() {
                for _ in 0..r.int(1, 3) {
                    self.pending.push_back(Seg::new(SegKind::Ad, self.ads.next(r)));
                }
            }
        }
        if self.ids.some() {
            self.pending.push_back(Seg::new(SegKind::Id, self.ids.next(&mut self.rng)));
        }
    }

    fn produce_music(&mut self) {
        if self.since_break >= self.break_every && (self.ads.some() || self.news.some()) {
            self.ad_break();
            self.since_break = 0;
            self.break_every = self.rng.int(2, 4);
        } else {
            let x = self.rng.f64();
            let tc = time_cat(self.t);
            let r = &mut self.rng;
            if x < 0.35 && self.ids.some() {
                self.pending.push_back(Seg::new(SegKind::Id, self.ids.next(r)));
            } else if x < 0.50 && self.general.some() {
                self.pending.push_back(Seg::new(SegKind::Dj, self.general.next(r)));
            } else if x < 0.62 && self.time.get(tc).map(|b| b.some()).unwrap_or(false) {
                let c = self.time.get_mut(tc).unwrap().next(r);
                self.pending.push_back(Seg::new(SegKind::Dj, c));
            } else if x < 0.67 && self.solo.some() {
                self.pending.push_back(Seg::new(SegKind::Dj, self.solo.next(r)));
            }
        }
        let song = self.songs.next(&mut self.rng);
        let key = song.paths[0]
            .parent()
            .and_then(|p| p.file_name())
            .map(|s| s.to_string_lossy().to_ascii_uppercase())
            .unwrap_or_default();
        let mut seg = Seg::new(SegKind::Song, song);
        if let Some(intros) = self.st.intros.get(&key) {
            if !intros.is_empty() && self.rng.chance(0.5) {
                let i = self.rng.int(0, intros.len() - 1);
                seg.overlay = Some(intros[i].clone());
                seg.overlay_at = self.rng.range(0.8, 2.5);
            }
        }
        self.pending.push_back(seg);
        self.since_break += 1;
    }
}

// ----------------------------------------------------------------------------- mixer

#[derive(Clone, Copy, PartialEq, Eq)]
enum Role {
    Music,
    Speech,
    Overlay,
}

struct Voice {
    rx: Receiver<Vec<f32>>,
    head: Vec<f32>,
    hpos: usize,
    delay: usize, // frames of silence before the voice starts
    gain: f32,
    target: f32,
    role: Role,
    eof: bool,
}

impl Voice {
    fn new(clip: &Clip, offset: f64, delay_secs: f64, role: Role, rate: u32, pairs_stereo: bool) -> Self {
        Voice {
            rx: decode::spawn(clip, offset, rate, pairs_stereo),
            head: Vec::new(),
            hpos: 0,
            delay: (delay_secs.max(0.0) * rate as f64) as usize,
            gain: if offset > 0.05 { 0.0 } else { 1.0 }, // fade in when joining mid-clip
            target: 1.0,
            role,
            eof: false,
        }
    }

    fn audible(&self) -> bool {
        self.delay == 0 && !self.done() && self.target > 0.0
    }

    fn done(&self) -> bool {
        (self.eof && self.hpos >= self.head.len()) || (self.target == 0.0 && self.gain <= 0.0)
    }

    /// Fill `out` (n stereo frames). Waits up to `wait` for the decoder if it lags.
    fn read(&mut self, out: &mut [f32], wait: Duration) {
        out.fill(0.0);
        let n = out.len() / 2;
        let mut pos = 0;
        if self.delay > 0 {
            let d = self.delay.min(n);
            self.delay -= d;
            pos = d;
        }
        let deadline = Instant::now() + wait;
        while pos < n && !self.eof {
            if self.hpos >= self.head.len() {
                let left = deadline.saturating_duration_since(Instant::now());
                match self.rx.recv_timeout(left) {
                    Ok(c) => {
                        self.head = c;
                        self.hpos = 0;
                    }
                    Err(RecvTimeoutError::Disconnected) => self.eof = true,
                    Err(RecvTimeoutError::Timeout) => break, // underrun: leave silence
                }
                continue;
            }
            let take = (n - pos).min((self.head.len() - self.hpos) / 2);
            out[pos * 2..(pos + take) * 2].copy_from_slice(&self.head[self.hpos..self.hpos + take * 2]);
            self.hpos += take * 2;
            pos += take;
        }
    }
}

struct Mixer {
    voices: Vec<Voice>,
    duck: f32,
    rate: u32,
    tmp: Vec<f32>,
}

impl Mixer {
    fn render(&mut self, n: usize, wait: Duration) -> Vec<f32> {
        let talking = self.voices.iter().any(|v| v.role == Role::Overlay && v.audible());
        let duck_to = if talking { 0.35 } else { 1.0 };
        let secs = n as f32 / self.rate as f32;
        let d0 = self.duck;
        let dstep = secs / 0.6;
        self.duck = if (duck_to - d0).abs() <= dstep { duck_to } else { d0 + dstep * (duck_to - d0).signum() };
        let mut mix = vec![0f32; n * 2];
        self.tmp.resize(n * 2, 0.0);
        for v in &mut self.voices {
            v.read(&mut self.tmp, wait);
            let g0 = v.gain;
            let fstep = secs / 0.25;
            if v.gain != v.target {
                v.gain = if (v.target - v.gain).abs() <= fstep { v.target } else { v.gain + fstep * (v.target - v.gain).signum() };
            }
            let g1 = v.gain;
            let music = v.role == Role::Music;
            for i in 0..n {
                let f = i as f32 / n as f32;
                let mut g = g0 + (g1 - g0) * f;
                if music {
                    g *= d0 + (self.duck - d0) * f;
                }
                mix[i * 2] += self.tmp[i * 2] * g;
                mix[i * 2 + 1] += self.tmp[i * 2 + 1] * g;
            }
        }
        for s in &mut mix {
            *s = s.clamp(-1.0, 1.0);
        }
        self.voices.retain(|v| !v.done());
        mix
    }
}

// ----------------------------------------------------------------------------- broadcasting

pub type Block = Arc<Vec<f32>>;

struct HubInner {
    subs: Vec<Sender<Block>>,
    backlog: VecDeque<Block>,
}

pub struct Hub {
    inner: Mutex<HubInner>,
    backlog_blocks: usize,
    queue_blocks: usize,
}

impl Hub {
    fn new(rate: u32) -> Self {
        Hub {
            inner: Mutex::new(HubInner { subs: vec![], backlog: VecDeque::new() }),
            backlog_blocks: ((LEAD + 0.5) * rate as f64 / BLOCK as f64) as usize,
            // Each listener may fall up to ~45 s behind (phone screen off, network switch,
            // VPN re-route) before audio is skipped for it. ~16 MB per listener at most.
            queue_blocks: (45.0 * rate as f64 / BLOCK as f64) as usize,
        }
    }

    fn subscribe(&self) -> Receiver<Block> {
        let (tx, rx) = bounded(self.queue_blocks);
        let mut g = self.inner.lock().unwrap();
        for b in &g.backlog {
            let _ = tx.try_send(b.clone());
        }
        g.subs.push(tx);
        rx
    }

    fn broadcast(&self, b: Block) {
        let mut g = self.inner.lock().unwrap();
        g.backlog.push_back(b.clone());
        while g.backlog.len() > self.backlog_blocks {
            g.backlog.pop_front();
        }
        // Forget listeners that went away. A listener that is just slow (queue full) stays
        // connected and simply misses this block - the stream jumps ahead instead of dying.
        g.subs.retain(|s| !matches!(s.try_send(b.clone()), Err(TrySendError::Disconnected(_))));
    }

    fn count(&self) -> usize {
        self.inner.lock().unwrap().subs.len()
    }
}

// ----------------------------------------------------------------------------- radio

pub struct Radio {
    pub lib: Arc<Library>,
    pub timelines: Vec<Arc<Mutex<Timeline>>>,
    hubs: Vec<Arc<Hub>>,
    running: Vec<Arc<AtomicBool>>,
    pub listeners: Vec<Arc<AtomicUsize>>,
    pub pairs_stereo: bool,
    /// Global switch for ad/news breaks; can be flipped while running.
    #[allow(dead_code)] // flipped live by the GUI
    pub ads: Arc<AtomicBool>,
    pub static_burst: Vec<f32>,
    shutdown: Arc<AtomicBool>,
}

impl Radio {
    pub fn new(lib: Arc<Library>, pairs_stereo: bool, ads_on: bool) -> Arc<Radio> {
        let now = wall();
        let ads = Arc::new(AtomicBool::new(ads_on));
        let base = (now * 1000.0) as u64;
        let timelines = lib
            .stations
            .iter()
            .enumerate()
            .map(|(i, s)| Arc::new(Mutex::new(Timeline::new(s.clone(), &lib, now, base + i as u64 * 7919, ads.clone()))))
            .collect();
        let n = lib.stations.len();
        let static_burst = lib.static_clip.as_ref().map(|c| decode::decode_head(c, 0.45, lib.rate)).unwrap_or_default();
        Arc::new(Radio {
            hubs: (0..n).map(|_| Arc::new(Hub::new(lib.rate))).collect(),
            running: (0..n).map(|_| Arc::new(AtomicBool::new(false))).collect(),
            listeners: (0..n).map(|_| Arc::new(AtomicUsize::new(0))).collect(),
            timelines,
            pairs_stereo,
            ads,
            static_burst,
            lib,
            shutdown: Arc::new(AtomicBool::new(false)),
        })
    }

    pub fn rate(&self) -> u32 {
        self.lib.rate
    }

    pub fn station_index(&self, slug: &str) -> Option<usize> {
        self.lib.stations.iter().position(|s| s.slug == slug)
    }

    /// Subscribe to a station's PCM (stereo f32 at `rate()`), starting its renderer if needed.
    pub fn listen(self: &Arc<Self>, idx: usize) -> Receiver<Block> {
        let rx = self.hubs[idx].subscribe();
        if !self.running[idx].swap(true, Ordering::SeqCst) {
            let me = self.clone();
            std::thread::Builder::new()
                .name(format!("station-{idx}"))
                .spawn(move || me.render_loop(idx))
                .expect("spawn renderer");
        }
        rx
    }

    pub fn now_playing(&self, idx: usize) -> (Seg, String, f64) {
        let now = wall();
        let seg = self.timelines[idx].lock().unwrap().at(now);
        let mut label = seg.main.label.clone();
        if let Some(o) = &seg.overlay {
            let os = seg.start + seg.overlay_at;
            if now >= os && now < os + o.dur() {
                label.push_str(" (DJ intro)");
            }
        }
        (seg.clone(), label, now - seg.start)
    }

    pub fn shutdown(&self) {
        self.shutdown.store(true, Ordering::SeqCst);
    }

    fn render_loop(self: Arc<Self>, idx: usize) {
        let rate = self.rate();
        let hub = self.hubs[idx].clone();
        let tl = self.timelines[idx].clone();
        let t0 = wall();
        let mut frames: u64 = 0;
        let mut mixer = Mixer { voices: vec![], duck: 1.0, rate, tmp: vec![] };
        let mut scheduled: HashSet<u64> = HashSet::new();
        let mut idle_since: Option<Instant> = None;

        loop {
            if self.shutdown.load(Ordering::SeqCst) {
                break;
            }
            let vnow = t0 + frames as f64 / rate as f64;
            let real = wall();
            if vnow > real + LEAD {
                std::thread::sleep(Duration::from_secs_f64((vnow - real - LEAD).min(0.05)));
                // stop rendering when nobody has listened for a while
                let g = hub.inner.lock().unwrap();
                if g.subs.is_empty() {
                    let since = *idle_since.get_or_insert_with(Instant::now);
                    if since.elapsed() > Duration::from_secs(10) {
                        self.running[idx].store(false, Ordering::SeqCst);
                        return; // lock held: no one can subscribe between the check and here
                    }
                } else {
                    idle_since = None;
                }
                continue;
            }

            // Schedule voices for the current and next segment (virtual clock = rendered time).
            {
                let mut tl = tl.lock().unwrap();
                let cur = tl.at(vnow);
                if scheduled.insert(cur.sid) {
                    self.schedule(&mut mixer, &cur, vnow, vnow);
                }
                let nxt = tl.after(cur.sid);
                if nxt.start - vnow < 1.5 && scheduled.insert(nxt.sid) {
                    self.schedule(&mut mixer, &nxt, nxt.start, vnow);
                }
                if scheduled.len() > 64 {
                    scheduled.retain(|&s| s >= cur.sid);
                }
            }
            let ahead = (vnow - real).max(0.0);
            let wait = Duration::from_secs_f64((ahead - 0.2).clamp(0.0, 0.5));
            let block = mixer.render(BLOCK, wait);
            hub.broadcast(Arc::new(block));
            frames += BLOCK as u64;
        }
        self.running[idx].store(false, Ordering::SeqCst);
    }

    /// Start the voices for `seg`, heard from (virtual) time `at`, with the clock currently at `now`.
    fn schedule(&self, mixer: &mut Mixer, seg: &Seg, at: f64, now: f64) {
        let offset = (at - seg.start).max(0.0);
        if seg.dur() - offset < 0.2 {
            return;
        }
        let rate = self.rate();
        let role = if matches!(seg.kind, SegKind::Song | SegKind::Mix) { Role::Music } else { Role::Speech };
        mixer.voices.push(Voice::new(&seg.main, offset, seg.start.max(at) - now, role, rate, self.pairs_stereo));
        if let Some(o) = &seg.overlay {
            let os = seg.start + seg.overlay_at;
            if at < os + o.dur() - 0.5 {
                mixer.voices.push(Voice::new(o, (at - os).max(0.0), os.max(at) - now, Role::Overlay, rate, self.pairs_stereo));
            }
        }
    }
}

impl Drop for Radio {
    fn drop(&mut self) {
        self.shutdown.store(true, Ordering::SeqCst);
    }
}

/// Offline render (for tests / recording): n seconds of a station as fast as possible.
pub fn render_offline(lib: Arc<Library>, idx: usize, secs: f64, pairs_stereo: bool, ads: bool) -> Vec<f32> {
    let radio = Radio::new(lib, pairs_stereo, ads);
    let rate = radio.rate();
    let t0 = wall();
    let mut mixer = Mixer { voices: vec![], duck: 1.0, rate, tmp: vec![] };
    let mut scheduled = HashSet::new();
    let mut out = Vec::new();
    let total = (secs * rate as f64) as u64;
    let mut frames = 0u64;
    while frames < total {
        let vnow = t0 + frames as f64 / rate as f64;
        {
            let mut tl = radio.timelines[idx].lock().unwrap();
            let cur = tl.at(vnow);
            if scheduled.insert(cur.sid) {
                radio.schedule(&mut mixer, &cur, vnow, vnow);
            }
            let nxt = tl.after(cur.sid);
            if nxt.start - vnow < 1.5 && scheduled.insert(nxt.sid) {
                radio.schedule(&mut mixer, &nxt, nxt.start, vnow);
            }
        }
        out.extend(mixer.render(BLOCK, Duration::from_secs(5)));
        frames += BLOCK as u64;
    }
    out
}

#[allow(dead_code)]
pub fn listeners_total(r: &Radio) -> usize {
    r.hubs.iter().map(|h| h.count()).sum()
}
