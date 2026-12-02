//! LAN streaming: a small HTTP server that serves every station in several formats.
//!
//!   /                         tiny web player (quality + station buttons)
//!   /stations                 plain HTML page with all stations and stream links
//!   /status.json              what's on every station right now
//!   /playlist/<format>.m3u    all stations as one playlist (switch stations in your player)
//!   /stream/<station>/<format>

use crate::engine::{Block, Radio};
use crate::library::fmt_time;
use std::collections::HashMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};
use std::thread::JoinHandle;
use std::time::Duration;

// ----------------------------------------------------------------------------- formats

#[derive(Clone, Copy, Debug)]
pub enum Codec {
    Flac,
    Wav,
    Mp3(u32),
    /// Encoded by an external ffmpeg (only offered if ffmpeg + the encoder are installed).
    Ffmpeg { encoder: &'static str, args: &'static [&'static str], fmt: &'static str, opus: bool },
}

#[derive(Clone, Copy, Debug)]
pub struct Format {
    pub id: &'static str,
    pub label: &'static str,
    pub mime: &'static str,
    pub codec: Codec,
}

impl Format {
    pub fn ext(&self) -> &'static str {
        match self.codec {
            Codec::Flac => "flac",
            Codec::Wav => "wav",
            Codec::Mp3(_) => "mp3",
            Codec::Ffmpeg { encoder: "libopus", .. } => "opus",
            Codec::Ffmpeg { encoder: "libvorbis", .. } => "ogg",
            Codec::Ffmpeg { .. } => "aac",
        }
    }
    fn icy(&self) -> bool {
        matches!(self.codec, Codec::Mp3(_)) || self.mime == "audio/aac"
    }
}

const fn ff(id: &'static str, label: &'static str, mime: &'static str, encoder: &'static str, args: &'static [&'static str], fmt: &'static str, opus: bool) -> Format {
    Format { id, label, mime, codec: Codec::Ffmpeg { encoder, args, fmt, opus } }
}

pub const ALL_FORMATS: &[Format] = &[
    Format { id: "flac", label: "FLAC (lossless, 16-bit)", mime: "audio/flac", codec: Codec::Flac },
    Format { id: "wav", label: "WAV (uncompressed PCM, 16-bit)", mime: "audio/wav", codec: Codec::Wav },
    Format { id: "mp3-320", label: "MP3 320 kbps", mime: "audio/mpeg", codec: Codec::Mp3(320) },
    Format { id: "mp3-256", label: "MP3 256 kbps", mime: "audio/mpeg", codec: Codec::Mp3(256) },
    Format { id: "mp3-192", label: "MP3 192 kbps", mime: "audio/mpeg", codec: Codec::Mp3(192) },
    Format { id: "mp3-128", label: "MP3 128 kbps", mime: "audio/mpeg", codec: Codec::Mp3(128) },
    Format { id: "mp3-96", label: "MP3 96 kbps", mime: "audio/mpeg", codec: Codec::Mp3(96) },
    Format { id: "mp3-64", label: "MP3 64 kbps", mime: "audio/mpeg", codec: Codec::Mp3(64) },
    Format { id: "mp3-32", label: "MP3 32 kbps", mime: "audio/mpeg", codec: Codec::Mp3(32) },
    ff("opus-256", "Opus 256 kbps", "audio/ogg", "libopus", &["-b:a", "256k", "-vbr", "constrained"], "ogg", true),
    ff("opus-160", "Opus 160 kbps", "audio/ogg", "libopus", &["-b:a", "160k", "-vbr", "constrained"], "ogg", true),
    ff("opus-128", "Opus 128 kbps", "audio/ogg", "libopus", &["-b:a", "128k", "-vbr", "constrained"], "ogg", true),
    ff("opus-96", "Opus 96 kbps", "audio/ogg", "libopus", &["-b:a", "96k", "-vbr", "constrained"], "ogg", true),
    ff("opus-64", "Opus 64 kbps", "audio/ogg", "libopus", &["-b:a", "64k", "-vbr", "constrained"], "ogg", true),
    ff("opus-32", "Opus 32 kbps", "audio/ogg", "libopus", &["-b:a", "32k", "-vbr", "constrained"], "ogg", true),
    ff("vorbis-q8", "Ogg Vorbis q8 (~256 kbps)", "audio/ogg", "libvorbis", &["-q:a", "8"], "ogg", false),
    ff("vorbis-q6", "Ogg Vorbis q6 (~192 kbps)", "audio/ogg", "libvorbis", &["-q:a", "6"], "ogg", false),
    ff("vorbis-q4", "Ogg Vorbis q4 (~128 kbps)", "audio/ogg", "libvorbis", &["-q:a", "4"], "ogg", false),
    ff("vorbis-q2", "Ogg Vorbis q2 (~96 kbps)", "audio/ogg", "libvorbis", &["-q:a", "2"], "ogg", false),
    ff("aac-256", "AAC 256 kbps", "audio/aac", "aac", &["-b:a", "256k"], "adts", false),
    ff("aac-192", "AAC 192 kbps", "audio/aac", "aac", &["-b:a", "192k"], "adts", false),
    ff("aac-128", "AAC 128 kbps", "audio/aac", "aac", &["-b:a", "128k"], "adts", false),
    ff("aac-64", "AAC 64 kbps", "audio/aac", "aac", &["-b:a", "64k"], "adts", false),
];

/// Formats usable on this machine (ffmpeg-based ones only if ffmpeg has that encoder).
pub fn formats() -> &'static [Format] {
    static F: OnceLock<Vec<Format>> = OnceLock::new();
    F.get_or_init(|| {
        let encoders = Command::new("ffmpeg")
            .args(["-hide_banner", "-encoders"])
            .stderr(Stdio::null())
            .output()
            .map(|o| String::from_utf8_lossy(&o.stdout).to_string())
            .unwrap_or_default();
        ALL_FORMATS
            .iter()
            .filter(|f| match f.codec {
                Codec::Ffmpeg { encoder, .. } => encoders.split_whitespace().any(|w| w == encoder),
                _ => true,
            })
            .copied()
            .collect()
    })
}

pub fn find_format(id: &str) -> Option<Format> {
    formats().iter().find(|f| f.id == id).copied()
}

/// Stream path ending in the station's name, so players show that instead of the format:
/// /stream/radio-los-santos/mp3-128/Radio%20Los%20Santos.mp3
pub fn stream_path(slug: &str, name: &str, f: &Format) -> String {
    let enc: String = name
        .bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => (b as char).to_string(),
            _ => format!("%{b:02X}"),
        })
        .collect();
    format!("/stream/{slug}/{}/{enc}.{}", f.id, f.ext())
}

// ----------------------------------------------------------------------------- encoders

trait Encoder {
    fn header(&mut self) -> Vec<u8> {
        Vec::new()
    }
    fn encode(&mut self, pcm: &[f32], out: &mut Vec<u8>) -> Result<(), String>;
}

fn to_i16(x: f32) -> i16 {
    (x.clamp(-1.0, 1.0) * 32767.0).round() as i16
}

struct WavEnc {
    rate: u32,
}

impl Encoder for WavEnc {
    fn header(&mut self) -> Vec<u8> {
        let mut h = Vec::with_capacity(44);
        let byte_rate = self.rate * 4;
        h.extend(b"RIFF");
        h.extend(0xFFFF_FFFFu32.to_le_bytes()); // unknown length: it's a live stream
        h.extend(b"WAVEfmt ");
        h.extend(16u32.to_le_bytes());
        h.extend(1u16.to_le_bytes()); // PCM
        h.extend(2u16.to_le_bytes());
        h.extend(self.rate.to_le_bytes());
        h.extend(byte_rate.to_le_bytes());
        h.extend(4u16.to_le_bytes());
        h.extend(16u16.to_le_bytes());
        h.extend(b"data");
        h.extend(0xFFFF_FFFFu32.to_le_bytes());
        h
    }
    fn encode(&mut self, pcm: &[f32], out: &mut Vec<u8>) -> Result<(), String> {
        out.reserve(pcm.len() * 2);
        for &s in pcm {
            out.extend(to_i16(s).to_le_bytes());
        }
        Ok(())
    }
}

struct FlacEnc {
    cfg: flacenc::error::Verified<flacenc::config::Encoder>,
    info: flacenc::component::StreamInfo,
    header: Vec<u8>,
    fb: flacenc::source::FrameBuf,
    pend: Vec<i32>,
    frame: usize,
}

const FLAC_BLOCK: usize = 4096;

/// Appends a VORBIS_COMMENT block (TITLE, ALBUM) to a FLAC header that ends with STREAMINFO.
fn flac_header_with_title(mut h: Vec<u8>, title: &str) -> Vec<u8> {
    if h.len() < 8 || &h[..4] != b"fLaC" {
        return h;
    }
    // walk the metadata blocks, clear the "last block" flag on the final one
    let mut pos = 4;
    loop {
        if pos + 4 > h.len() {
            return h;
        }
        let last = h[pos] & 0x80 != 0;
        let len = u32::from_be_bytes([0, h[pos + 1], h[pos + 2], h[pos + 3]]) as usize;
        if last {
            h[pos] &= 0x7F;
            break;
        }
        pos += 4 + len;
    }
    let mut body = Vec::new();
    let vendor = b"gta-radio";
    body.extend((vendor.len() as u32).to_le_bytes());
    body.extend(vendor);
    let comments = [format!("TITLE={title}"), "ALBUM=GTA V Radio".to_string()];
    body.extend((comments.len() as u32).to_le_bytes());
    for c in &comments {
        body.extend((c.len() as u32).to_le_bytes());
        body.extend(c.as_bytes());
    }
    h.push(0x80 | 4); // last block, type VORBIS_COMMENT
    h.extend(&(body.len() as u32).to_be_bytes()[1..]);
    h.extend(body);
    h
}

fn flac_bytes<T: flacenc::component::BitRepr>(x: &T) -> Vec<u8> {
    let mut sink = flacenc::bitsink::MemSink::<u8>::new();
    x.write(&mut sink).expect("FLAC serialization");
    sink.into_inner()
}

impl FlacEnc {
    fn new(rate: u32, title: &str) -> Result<Self, String> {
        use flacenc::error::Verify;
        let cfg = flacenc::config::Encoder::default().into_verified().map_err(|e| format!("{e:?}"))?;
        let mut stream = flacenc::component::Stream::new(rate as usize, 2, 16).map_err(|e| format!("{e:?}"))?;
        stream.stream_info_mut().set_block_sizes(FLAC_BLOCK, FLAC_BLOCK).map_err(|e| format!("{e:?}"))?;
        let header = flac_header_with_title(flac_bytes(&stream), title);
        Ok(FlacEnc {
            cfg,
            info: stream.stream_info().clone(),
            header,
            fb: flacenc::source::FrameBuf::with_size(2, FLAC_BLOCK).map_err(|e| format!("{e:?}"))?,
            pend: Vec::new(),
            frame: 0,
        })
    }
}

impl Encoder for FlacEnc {
    fn header(&mut self) -> Vec<u8> {
        self.header.clone()
    }
    fn encode(&mut self, pcm: &[f32], out: &mut Vec<u8>) -> Result<(), String> {
        use flacenc::source::Fill;
        self.pend.extend(pcm.iter().map(|&s| to_i16(s) as i32));
        while self.pend.len() >= FLAC_BLOCK * 2 {
            self.fb.fill_interleaved(&self.pend[..FLAC_BLOCK * 2]).map_err(|e| format!("{e:?}"))?;
            let frame = flacenc::encode_fixed_size_frame(&self.cfg, &self.fb, self.frame % (1 << 31), &self.info)
                .map_err(|e| format!("{e:?}"))?;
            out.extend(flac_bytes(&frame));
            self.pend.drain(..FLAC_BLOCK * 2);
            self.frame += 1;
        }
        Ok(())
    }
}

struct Mp3Enc {
    enc: mp3lame_encoder::Encoder,
    buf: Vec<i16>,
    id3: Vec<u8>,
}

/// Minimal ID3v2.3 tag: TIT2 (title) + TALB (album), UTF-16 with BOM.
fn id3_tag(title: &str) -> Vec<u8> {
    let frame = |id: &[u8; 4], text: &str| {
        let mut data = vec![1u8, 0xFF, 0xFE]; // encoding: UTF-16, little-endian BOM
        for u in text.encode_utf16() {
            data.extend(u.to_le_bytes());
        }
        let mut f = id.to_vec();
        f.extend((data.len() as u32).to_be_bytes());
        f.extend([0, 0]);
        f.extend(data);
        f
    };
    let mut frames = frame(b"TIT2", title);
    frames.extend(frame(b"TALB", "GTA V Radio"));
    let n = frames.len() as u32;
    let mut t = b"ID3\x03\x00\x00".to_vec();
    t.extend([(n >> 21) as u8 & 0x7F, (n >> 14) as u8 & 0x7F, (n >> 7) as u8 & 0x7F, n as u8 & 0x7F]);
    t.extend(frames);
    t
}

impl Mp3Enc {
    fn new(rate: u32, kbps: u32, title: &str) -> Result<Self, String> {
        use mp3lame_encoder::{Bitrate::*, Builder, Quality};
        let br = match kbps {
            320 => Kbps320,
            256 => Kbps256,
            192 => Kbps192,
            160 => Kbps160,
            128 => Kbps128,
            96 => Kbps96,
            64 => Kbps64,
            _ => Kbps32,
        };
        let mut b = Builder::new().ok_or("LAME init failed")?;
        b.set_num_channels(2).map_err(|e| format!("{e:?}"))?;
        b.set_sample_rate(rate).map_err(|e| format!("{e:?}"))?;
        b.set_brate(br).map_err(|e| format!("{e:?}"))?;
        b.set_quality(Quality::NearBest).map_err(|e| format!("{e:?}"))?;
        Ok(Mp3Enc { enc: b.build().map_err(|e| format!("{e:?}"))?, buf: Vec::new(), id3: id3_tag(title) })
    }
}

impl Encoder for Mp3Enc {
    fn header(&mut self) -> Vec<u8> {
        self.id3.clone()
    }
    fn encode(&mut self, pcm: &[f32], out: &mut Vec<u8>) -> Result<(), String> {
        self.buf.clear();
        self.buf.extend(pcm.iter().map(|&s| to_i16(s)));
        out.reserve(mp3lame_encoder::max_required_buffer_size(self.buf.len() / 2));
        self.enc
            .encode_to_vec(mp3lame_encoder::InterleavedPcm(&self.buf), out)
            .map_err(|e| format!("{e:?}"))?;
        Ok(())
    }
}

struct FfEnc {
    child: Child,
    stdin: Option<ChildStdin>,
    rx: crossbeam_channel::Receiver<Vec<u8>>,
}

impl FfEnc {
    fn new(rate: u32, encoder: &str, args: &[&str], fmt: &str, opus: bool, title: &str) -> Result<Self, String> {
        let mut cmd = Command::new("ffmpeg");
        cmd.args(["-hide_banner", "-loglevel", "error", "-f", "f32le", "-ar", &rate.to_string(), "-ac", "2", "-i", "pipe:0"]);
        cmd.args(["-c:a", encoder]).args(args);
        if opus && rate != 48000 {
            cmd.args(["-ar", "48000"]); // Opus only runs at 48 kHz
        }
        cmd.args(["-metadata", &format!("title={title}"), "-metadata", "album=GTA V Radio"]);
        cmd.args(["-flush_packets", "1", "-f", fmt, "pipe:1"]);
        let mut child = cmd
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|e| format!("ffmpeg: {e}"))?;
        let mut stdout = child.stdout.take().unwrap();
        let (tx, rx) = crossbeam_channel::unbounded();
        std::thread::spawn(move || {
            let mut buf = vec![0u8; 16384];
            while let Ok(n) = stdout.read(&mut buf) {
                if n == 0 || tx.send(buf[..n].to_vec()).is_err() {
                    break;
                }
            }
        });
        Ok(FfEnc { stdin: child.stdin.take(), child, rx })
    }
}

impl Encoder for FfEnc {
    fn encode(&mut self, pcm: &[f32], out: &mut Vec<u8>) -> Result<(), String> {
        let bytes: Vec<u8> = pcm.iter().flat_map(|s| s.to_le_bytes()).collect();
        self.stdin.as_mut().ok_or("closed")?.write_all(&bytes).map_err(|e| e.to_string())?;
        while let Ok(b) = self.rx.try_recv() {
            out.extend(b);
        }
        Ok(())
    }
}

impl Drop for FfEnc {
    fn drop(&mut self) {
        self.stdin.take();
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn make_encoder(f: &Format, rate: u32, title: &str) -> Result<Box<dyn Encoder>, String> {
    Ok(match f.codec {
        Codec::Wav => Box::new(WavEnc { rate }),
        Codec::Flac => Box::new(FlacEnc::new(rate, title)?),
        Codec::Mp3(k) => Box::new(Mp3Enc::new(rate, k, title)?),
        Codec::Ffmpeg { encoder, args, fmt, opus } => Box::new(FfEnc::new(rate, encoder, args, fmt, opus, title)?),
    })
}

// ----------------------------------------------------------------------------- ICY metadata

/// Inserts SHOUTcast/Icecast "StreamTitle" blocks every `metaint` bytes, so players show
/// what's on (VLC, mpv, foobar2000, ...).
struct IcyWriter<'a> {
    w: TcpStream,
    metaint: Option<usize>,
    left: usize,
    title: Box<dyn FnMut() -> String + 'a>,
    last: String,
}

impl IcyWriter<'_> {
    fn write(&mut self, mut data: &[u8]) -> std::io::Result<()> {
        let Some(mi) = self.metaint else { return self.w.write_all(data) };
        while !data.is_empty() {
            let n = self.left.min(data.len());
            self.w.write_all(&data[..n])?;
            data = &data[n..];
            self.left -= n;
            if self.left == 0 {
                let t = (self.title)();
                let meta = if t != self.last {
                    self.last = t.clone();
                    format!("StreamTitle='{}';", t.replace('\'', "\u{2019}"))
                } else {
                    String::new()
                };
                let mut m = meta.into_bytes();
                m.truncate(255 * 16);
                let blocks = m.len().div_ceil(16);
                m.resize(blocks * 16, 0);
                self.w.write_all(&[blocks as u8])?;
                self.w.write_all(&m)?;
                self.left = mi;
            }
        }
        Ok(())
    }
}

// ----------------------------------------------------------------------------- HTTP

pub struct Server {
    stop: Arc<AtomicBool>,
    pub radio: Arc<Radio>,
    pub port: u16,
    pub bind: String,
    thread: Option<JoinHandle<()>>,
}

impl Server {
    pub fn start(radio: Arc<Radio>, bind: &str, port: u16) -> Result<Server, String> {
        let listener = TcpListener::bind((bind, port)).map_err(|e| format!("Can't listen on {bind}:{port}: {e}"))?;
        listener.set_nonblocking(true).map_err(|e| e.to_string())?;
        let stop = Arc::new(AtomicBool::new(false));
        let (s2, r2) = (stop.clone(), radio.clone());
        let thread = std::thread::Builder::new()
            .name("http".into())
            .spawn(move || {
                while !s2.load(Ordering::SeqCst) {
                    match listener.accept() {
                        Ok((sock, _)) => {
                            let r = r2.clone();
                            let st = s2.clone();
                            std::thread::spawn(move || {
                                let _ = sock.set_nonblocking(false);
                                let _ = handle(sock, &r, &st);
                            });
                        }
                        Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                            std::thread::sleep(Duration::from_millis(50))
                        }
                        Err(_) => std::thread::sleep(Duration::from_millis(200)),
                    }
                }
            })
            .map_err(|e| e.to_string())?;
        Ok(Server { stop, radio, port, bind: bind.into(), thread: Some(thread) })
    }

    pub fn stop(mut self) {
        self.stop.store(true, Ordering::SeqCst);
        self.radio.shutdown();
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }

    /// URLs other devices on the LAN can use.
    pub fn base_urls(&self) -> Vec<String> {
        lan_ips(&self.bind).into_iter().map(|ip| format!("http://{ip}:{}", self.port)).collect()
    }
}

pub fn lan_ips(bind: &str) -> Vec<String> {
    if bind != "0.0.0.0" && bind != "::" {
        return vec![bind.to_string()];
    }
    let mut v: Vec<String> = local_ip_address::list_afinet_netifas()
        .unwrap_or_default()
        .into_iter()
        .filter(|(_, ip)| ip.is_ipv4() && !ip.is_loopback())
        .map(|(_, ip)| ip.to_string())
        .collect();
    v.sort();
    v.dedup();
    if v.is_empty() {
        v.push("127.0.0.1".into());
    }
    v
}

struct Request {
    method: String,
    path: String,
    headers: HashMap<String, String>,
}

fn read_request(sock: &TcpStream) -> Option<Request> {
    sock.set_read_timeout(Some(Duration::from_secs(10))).ok()?;
    let mut r = BufReader::new(sock.try_clone().ok()?);
    let mut line = String::new();
    r.read_line(&mut line).ok()?;
    let mut parts = line.split_whitespace();
    let method = parts.next()?.to_string();
    let path = parts.next()?.to_string();
    let mut headers = HashMap::new();
    for _ in 0..100 {
        let mut h = String::new();
        if r.read_line(&mut h).ok()? == 0 || h.trim().is_empty() {
            break;
        }
        if let Some((k, v)) = h.split_once(':') {
            headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_string());
        }
    }
    Some(Request { method, path, headers })
}

fn respond(mut sock: &TcpStream, status: &str, ctype: &str, body: &[u8], head_only: bool) -> std::io::Result<()> {
    write!(
        sock,
        "HTTP/1.0 {status}\r\nContent-Type: {ctype}\r\nContent-Length: {}\r\nConnection: close\r\nAccess-Control-Allow-Origin: *\r\n\r\n",
        body.len()
    )?;
    if !head_only {
        sock.write_all(body)?;
    }
    Ok(())
}

fn esc(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;")
}

fn json_str(s: &str) -> String {
    serde_json::to_string(s).unwrap_or_else(|_| "\"\"".into())
}

fn handle(sock: TcpStream, radio: &Arc<Radio>, stop: &AtomicBool) -> std::io::Result<()> {
    let Some(req) = read_request(&sock) else { return Ok(()) };
    let head = req.method == "HEAD";
    if req.method != "GET" && !head {
        return respond(&sock, "405 Method Not Allowed", "text/plain", b"GET only\n", false);
    }
    let path = req.path.split('?').next().unwrap_or("/").to_string();
    let query = req.path.split_once('?').map(|(_, q)| q.to_string()).unwrap_or_default();
    let host = req
        .headers
        .get("host")
        .cloned()
        .unwrap_or_else(|| format!("{}:{}", sock.local_addr().map(|a| a.ip().to_string()).unwrap_or_default(), sock.local_addr().map(|a| a.port()).unwrap_or(80)));
    let segs: Vec<&str> = path.trim_matches('/').split('/').filter(|s| !s.is_empty()).collect();
    let lib = &radio.lib;

    match segs.as_slice() {
        [] | ["index.html"] => {
            // Tiny player: pick a quality once, switch stations on the fly.
            let opts: String = formats()
                .iter()
                .map(|f| {
                    let sel = if f.id == "mp3-192" { " selected" } else { "" };
                    format!("<option value=\"{}\" data-ext=\"{}\"{sel}>{}</option>", f.id, f.ext(), esc(f.label))
                })
                .collect();
            let buttons: String = lib
                .stations
                .iter()
                .map(|st| format!("<button data-slug=\"{}\">{}</button>\n", st.slug, esc(&st.name)))
                .collect();
            let page = include_str!("player.html")
                .replace("{{FORMAT_OPTIONS}}", &opts)
                .replace("{{STATION_BUTTONS}}", &buttons);
            respond(&sock, "200 OK", "text/html; charset=utf-8", page.as_bytes(), head)
        }
        ["stations"] => {
            let mut h = String::from("<!DOCTYPE html>\n<html><head><meta charset=\"utf-8\"><title>GTA V Radio</title></head><body>\n<h1>GTA V Radio</h1>\n<p><a href=\"/\">player</a></p>\n");
            h += &format!("<p>{} stations. Playlists (open in VLC/mpv to switch stations): ", lib.stations.len());
            for f in ["flac", "mp3-192", "opus-128"] {
                if find_format(f).is_some() {
                    h += &format!("<a href=\"/playlist/{f}.m3u\">{f}</a> ");
                }
            }
            h += "</p>\n<table border=\"1\" cellpadding=\"4\">\n<tr><th>Station</th><th>On air</th><th>Listeners</th><th>Streams</th></tr>\n";
            for (i, st) in lib.stations.iter().enumerate() {
                let (seg, label, el) = radio.now_playing(i);
                h += &format!(
                    "<tr><td>{}</td><td>{} {} ({} / {})</td><td>{}</td><td>",
                    esc(&st.name),
                    seg.kind.tag(),
                    esc(&label),
                    fmt_time(el),
                    fmt_time(seg.dur()),
                    radio.listeners[i].load(Ordering::Relaxed)
                );
                for f in formats() {
                    h += &format!("<a href=\"{}\">{}</a> ", stream_path(&st.slug, &st.name, f), f.id);
                }
                h += "</td></tr>\n";
            }
            h += "</table>\n<h2>Formats</h2>\n<ul>\n";
            for f in formats() {
                h += &format!("<li><b>{}</b>: {}</li>\n", f.id, esc(f.label));
            }
            h += "</ul>\n</body></html>\n";
            respond(&sock, "200 OK", "text/html; charset=utf-8", h.as_bytes(), head)
        }
        ["health"] => respond(&sock, "200 OK", "text/plain", b"ok\n", head),
        ["status.json"] => {
            let mut j = String::from("[");
            for (i, st) in lib.stations.iter().enumerate() {
                let (seg, label, el) = radio.now_playing(i);
                if i > 0 {
                    j.push(',');
                }
                j += &format!(
                    "{{\"station\":{},\"slug\":{},\"kind\":{},\"now\":{},\"elapsed\":{:.1},\"duration\":{:.1},\"listeners\":{}}}",
                    json_str(&st.name),
                    json_str(&st.slug),
                    json_str(seg.kind.tag()),
                    json_str(&label),
                    el,
                    seg.dur(),
                    radio.listeners[i].load(Ordering::Relaxed)
                );
            }
            j.push(']');
            respond(&sock, "200 OK", "application/json", j.as_bytes(), head)
        }
        ["playlist", file] => {
            let fid = file.trim_end_matches(".m3u8").trim_end_matches(".m3u");
            let Some(f) = find_format(fid) else {
                return respond(&sock, "404 Not Found", "text/plain", b"unknown format\n", head);
            };
            let mut m = String::from("#EXTM3U\n");
            for st in &lib.stations {
                m += &format!("#EXTINF:-1,{}\nhttp://{host}{}\n", st.name, stream_path(&st.slug, &st.name, &f));
            }
            respond(&sock, "200 OK", "audio/x-mpegurl", m.as_bytes(), head)
        }
        ["stream", slug, fmt] | ["stream", slug, fmt, _] => {
            let fid = fmt.split('.').next().unwrap_or(fmt);
            let (Some(idx), Some(f)) = (radio.station_index(slug), find_format(fid)) else {
                return respond(&sock, "404 Not Found", "text/plain", b"unknown station or format\n", head);
            };
            stream_station(sock, radio, idx, f, &req, head, !query.contains("nostatic"), stop)
        }
        _ => respond(&sock, "404 Not Found", "text/plain", b"not found\n", head),
    }
}

pub fn log(msg: impl AsRef<str>) {
    println!("{}  {}", chrono::Local::now().format("%Y-%m-%d %H:%M:%S"), msg.as_ref());
}

struct ListenerGuard<'a> {
    count: &'a std::sync::atomic::AtomicUsize,
    who: String,
    start: std::time::Instant,
    bytes: u64,
    reason: String,
}
impl Drop for ListenerGuard<'_> {
    fn drop(&mut self) {
        let left = self.count.fetch_sub(1, Ordering::Relaxed) - 1;
        log(format!(
            "- {}  after {}, {:.1} MB, {}  ({left} left on station)",
            self.who,
            fmt_time(self.start.elapsed().as_secs_f64()),
            self.bytes as f64 / 1e6,
            self.reason
        ));
    }
}

fn why(e: &std::io::Error) -> String {
    use std::io::ErrorKind::*;
    match e.kind() {
        BrokenPipe | ConnectionReset | ConnectionAborted => "closed by the player".into(),
        TimedOut | WouldBlock => "player stopped receiving for 60 s".into(),
        _ => format!("network error: {e}"),
    }
}

#[allow(clippy::too_many_arguments)]
fn stream_station(
    sock: TcpStream,
    radio: &Arc<Radio>,
    idx: usize,
    f: Format,
    req: &Request,
    head: bool,
    with_static: bool,
    stop: &AtomicBool,
) -> std::io::Result<()> {
    let st = radio.lib.stations[idx].clone();
    let icy = f.icy() && req.headers.get("icy-metadata").map(|v| v.trim() == "1").unwrap_or(false);
    const METAINT: usize = 16000;
    let mut hdr = format!(
        "HTTP/1.0 200 OK\r\nContent-Type: {}\r\nCache-Control: no-cache, no-store\r\nConnection: close\r\nAccess-Control-Allow-Origin: *\r\nicy-name: {}\r\nicy-genre: GTA V Radio\r\nicy-pub: 0\r\n",
        f.mime, st.name
    );
    if let Codec::Mp3(k) = f.codec {
        hdr += &format!("icy-br: {k}\r\n");
    }
    let safe: String = st.name.chars().filter(|c| *c != '"' && !c.is_control()).collect();
    hdr += &format!("Content-Disposition: inline; filename=\"{safe}.{}\"\r\n", f.ext());
    if icy {
        hdr += &format!("icy-metaint: {METAINT}\r\n");
    }
    hdr += "\r\n";
    (&sock).write_all(hdr.as_bytes())?;
    if head {
        return Ok(());
    }
    sock.set_write_timeout(Some(Duration::from_secs(60))).ok();

    let rate = radio.rate();
    let mut enc = make_encoder(&f, rate, &st.name).map_err(std::io::Error::other)?;
    let peer = sock.peer_addr().map(|a| a.ip().to_string()).unwrap_or_else(|_| "?".into());
    let who = format!("{peer} {} [{}]", st.name, f.id);
    let now = radio.listeners[idx].fetch_add(1, Ordering::Relaxed) + 1;
    log(format!("+ {who}  ({now} on station)"));
    let mut guard = ListenerGuard {
        count: &radio.listeners[idx],
        who,
        start: std::time::Instant::now(),
        bytes: 0,
        reason: "closed by the player".into(),
    };
    let rx = radio.listen(idx);
    let name = st.name.clone();
    let r2 = radio.clone();
    let mut w = IcyWriter {
        w: sock,
        metaint: icy.then_some(METAINT),
        left: METAINT,
        title: Box::new(move || format!("{} - {}", name, r2.now_playing(idx).1)),
        last: String::new(),
    };

    let mut out = enc.header();
    // A short burst of the game's own radio static while "tuning in".
    if with_static && !radio.static_burst.is_empty() {
        let mut s = radio.static_burst.clone();
        let n = s.len() / 2;
        for i in 0..n {
            let g = 0.6 * (1.0 - (i as f32 / n as f32)).powf(1.5);
            s[i * 2] *= g;
            s[i * 2 + 1] *= g;
        }
        enc.encode(&s, &mut out).map_err(std::io::Error::other)?;
    }
    if let Err(e) = w.write(&out) {
        guard.reason = why(&e);
        return Err(e);
    }
    guard.bytes += out.len() as u64;
    // Send in batches (>= 8 KB or every 0.5 s) instead of one small packet per 21 ms block:
    // per-packet TCP/IP (+ VPN) headers would otherwise add ~40 kbit/s to every stream.
    const BATCH: usize = 8192;
    let mut pending: Vec<u8> = Vec::with_capacity(BATCH * 2);
    let mut last = std::time::Instant::now();
    loop {
        if stop.load(Ordering::SeqCst) {
            guard.reason = "server stopping".into();
            break;
        }
        let block: Block = match rx.recv_timeout(Duration::from_millis(250)) {
            Ok(b) => b,
            Err(crossbeam_channel::RecvTimeoutError::Timeout) => {
                if !pending.is_empty() && last.elapsed() > Duration::from_millis(500) {
                    if let Err(e) = w.write(&pending) {
                        guard.reason = why(&e);
                        return Err(e);
                    }
                    guard.bytes += pending.len() as u64;
                    pending.clear();
                    last = std::time::Instant::now();
                }
                continue;
            }
            Err(_) => {
                guard.reason = "station stopped".into();
                break;
            }
        };
        enc.encode(&block, &mut pending).map_err(std::io::Error::other)?;
        if pending.len() >= BATCH || (!pending.is_empty() && last.elapsed() > Duration::from_millis(500)) {
            if let Err(e) = w.write(&pending) {
                guard.reason = why(&e);
                return Err(e);
            }
            guard.bytes += pending.len() as u64;
            pending.clear();
            last = std::time::Instant::now();
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn flac_roundtrip() {
        for (name, kind) in [("sine", 0), ("noise", 1), ("silence", 2), ("loud", 3)] {
            let mut e = FlacEnc::new(32000, "Test Station").unwrap();
            let mut out = e.header();
            let mut seed = 1u64;
            for blk in 0..80 {
                let pcm: Vec<f32> = (0..1024 * 2)
                    .map(|i| {
                        let t = (blk * 1024 + i / 2) as f32 / 32000.0;
                        seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
                        match kind {
                            0 => (t * 440.0 * 6.283).sin() * 0.1,
                            1 => ((seed >> 33) as f32 / (1u64 << 31) as f32 - 0.5) * 0.5,
                            2 => 0.0,
                            _ => if (t * 100.0).sin() > 0.0 { 1.2 } else { -1.2 },
                        }
                    })
                    .collect();
                e.encode(&pcm, &mut out).unwrap();
            }
            let path = std::env::temp_dir().join(format!("gta_radio_flactest_{name}.flac"));
            std::fs::write(&path, out).unwrap();
        }
    }
}

