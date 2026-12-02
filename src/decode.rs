//! File decoding (symphonia), channel mapping, resampling, and background decode threads.

use crate::library::Clip;
use crossbeam_channel::{bounded, Receiver};
use std::fs::File;
use std::path::Path;
use symphonia::core::codecs::audio::{AudioDecoder, AudioDecoderOptions};
use symphonia::core::formats::probe::Hint;
use symphonia::core::formats::{FormatOptions, FormatReader, SeekMode, SeekTo, TrackType};
use symphonia::core::io::MediaSourceStream;
use symphonia::core::meta::MetadataOptions;
use symphonia::core::units::Time;

pub const CHUNK: usize = 4096; // frames per chunk sent from decoder threads

pub struct FileDecoder {
    format: Box<dyn FormatReader>,
    decoder: Box<dyn AudioDecoder>,
    track_id: u32,
    #[allow(dead_code)]
    pub rate: u32,
    pub channels: usize,
    skip: u64, // frames still to discard after a seek
    scratch: Vec<f32>,
}

impl FileDecoder {
    pub fn open(path: &Path, offset_secs: f64) -> Result<Self, String> {
        let file = File::open(path).map_err(|e| format!("{}: {e}", path.display()))?;
        let mss = MediaSourceStream::new(Box::new(file), Default::default());
        let mut hint = Hint::new();
        if let Some(e) = path.extension().and_then(|e| e.to_str()) {
            hint.with_extension(e);
        }
        let format = symphonia::default::get_probe()
            .probe(&hint, mss, FormatOptions::default(), MetadataOptions::default())
            .map_err(|e| e.to_string())?;
        let track = format.default_track(TrackType::Audio).ok_or("no audio track")?;
        let track_id = track.id;
        let params = track.codec_params.as_ref().and_then(|p| p.audio()).ok_or("not audio")?.clone();
        let tb = track.time_base;
        let rate = params.sample_rate.ok_or("unknown rate")?;
        let channels = params.channels.as_ref().map(|c| c.count()).unwrap_or(2).max(1);
        let decoder = symphonia::default::get_codecs()
            .make_audio_decoder(&params, &AudioDecoderOptions::default())
            .map_err(|e| e.to_string())?;
        let mut d = FileDecoder { format, decoder, track_id, rate, channels, skip: 0, scratch: Vec::new() };

        if offset_secs > 0.01 {
            let want = (offset_secs * rate as f64) as u64;
            let time = Time::try_from_secs_f64(offset_secs).unwrap_or(Time::ZERO);
            match d.format.seek(SeekMode::Accurate, SeekTo::Time { time, track_id: Some(track_id) }) {
                Ok(seeked) => {
                    // Convert the timestamp difference into frames using the track time base.
                    let diff = (seeked.required_ts.get() - seeked.actual_ts.get()).max(0) as f64;
                    let frames = match tb {
                        Some(tb) => diff * tb.numer.get() as f64 / tb.denom.get() as f64 * rate as f64,
                        None => diff,
                    };
                    d.skip = frames.round() as u64;
                    d.decoder.reset();
                }
                Err(_) => d.skip = want, // fall back to decoding and discarding
            }
        }
        Ok(d)
    }

    /// Next block of interleaved samples in the file's own channel layout. None = end of file.
    pub fn next_chunk(&mut self) -> Option<Vec<f32>> {
        loop {
            let packet = match self.format.next_packet() {
                Ok(Some(p)) => p,
                Ok(None) | Err(_) => return None,
            };
            if packet.track_id != self.track_id {
                continue;
            }
            let buf = match self.decoder.decode(&packet) {
                Ok(b) => b,
                Err(symphonia::core::errors::Error::DecodeError(_)) => continue,
                Err(_) => return None,
            };
            buf.copy_to_vec_interleaved(&mut self.scratch);
            let ch = self.channels;
            let frames = self.scratch.len() / ch;
            if self.skip >= frames as u64 {
                self.skip -= frames as u64;
                continue;
            }
            let start = self.skip as usize * ch;
            self.skip = 0;
            return Some(self.scratch[start..].to_vec());
        }
    }
}

/// Any channel layout -> interleaved stereo.
pub fn to_stereo(x: &[f32], ch: usize) -> Vec<f32> {
    match ch {
        2 => x.to_vec(),
        1 => x.iter().flat_map(|&s| [s, s]).collect(),
        _ => x.chunks_exact(ch).flat_map(|f| [f[0], f[1]]).collect(),
    }
}

/// Mono downmix of any layout.
fn to_mono(x: &[f32], ch: usize) -> Vec<f32> {
    if ch == 1 {
        return x.to_vec();
    }
    x.chunks_exact(ch).map(|f| f.iter().sum::<f32>() / ch as f32).collect()
}

// ----------------------------------------------------------------------------- resampler

/// Streaming windowed-sinc resampler for interleaved stereo (Blackman window, 32 taps,
/// polyphase table with linear interpolation between phases).
pub struct Resampler {
    step: f64, // input frames per output frame
    pos: f64,  // read position in `buf` (frames)
    buf: Vec<f32>,
    table: Vec<f32>,
}

const HALF: usize = 16;
const PHASES: usize = 256;

impl Resampler {
    pub fn new(from: u32, to: u32) -> Self {
        let step = from as f64 / to as f64;
        let cutoff = (1.0 / step).min(1.0) * 0.97;
        let taps = 2 * HALF;
        let mut table = vec![0f32; (PHASES + 1) * taps];
        for p in 0..=PHASES {
            let frac = p as f64 / PHASES as f64;
            for j in 0..taps {
                // distance from output position to input tap j
                let x = frac + (HALF as f64 - 1.0) - j as f64;
                let sinc = if x.abs() < 1e-9 {
                    1.0
                } else {
                    (std::f64::consts::PI * cutoff * x).sin() / (std::f64::consts::PI * cutoff * x)
                };
                let w = {
                    let n = (x + HALF as f64) / (2.0 * HALF as f64); // 0..1 across the window
                    if (0.0..=1.0).contains(&n) {
                        0.42 - 0.5 * (2.0 * std::f64::consts::PI * n).cos() + 0.08 * (4.0 * std::f64::consts::PI * n).cos()
                    } else {
                        0.0
                    }
                };
                table[p * taps + j] = (cutoff * sinc * w) as f32;
            }
        }
        // Prime with HALF-1 frames of silence so the first output aligns with the first input.
        Resampler { step, pos: 0.0, buf: vec![0.0; (HALF - 1) * 2], table }
    }

    pub fn process(&mut self, input: &[f32], out: &mut Vec<f32>) {
        self.buf.extend_from_slice(input);
        let taps = 2 * HALF;
        let avail = self.buf.len() / 2;
        while (self.pos as usize) + taps < avail {
            let base = self.pos as usize;
            let frac = self.pos - base as f64;
            let pf = frac * PHASES as f64;
            let pi = pf as usize;
            let t = (pf - pi as f64) as f32;
            let (w0, w1) = (&self.table[pi * taps..(pi + 1) * taps], &self.table[(pi + 1) * taps..(pi + 2) * taps]);
            let (mut l, mut r) = (0f32, 0f32);
            for j in 0..taps {
                let w = w0[j] + (w1[j] - w0[j]) * t;
                l += self.buf[(base + j) * 2] * w;
                r += self.buf[(base + j) * 2 + 1] * w;
            }
            out.push(l);
            out.push(r);
            self.pos += self.step;
        }
        let drop = (self.pos as usize).min(avail);
        if drop > 8192 {
            self.buf.drain(..drop * 2);
            self.pos -= drop as f64;
        }
    }

    pub fn flush(&mut self, out: &mut Vec<f32>) {
        self.process(&vec![0.0; 2 * 2 * HALF], out);
    }
}

// ----------------------------------------------------------------------------- decode threads

/// Decodes `clip` from `offset` seconds on a background thread, as interleaved stereo at
/// `rate`. The channel closes at the end of the clip (or when the receiver is dropped).
pub fn spawn(clip: &Clip, offset: f64, rate: u32, pairs_as_stereo: bool) -> Receiver<Vec<f32>> {
    let (tx, rx) = bounded::<Vec<f32>>(12);
    let clip = clip.clone();
    std::thread::Builder::new()
        .name("decode".into())
        .spawn(move || {
            let mut rs = (clip.rate != rate).then(|| Resampler::new(clip.rate, rate));
            let send = |st: Vec<f32>, rs: &mut Option<Resampler>| -> bool {
                let data = match rs {
                    Some(r) => {
                        let mut o = Vec::with_capacity(st.len() * 2);
                        r.process(&st, &mut o);
                        o
                    }
                    None => st,
                };
                data.is_empty() || tx.send(data).is_ok()
            };
            if clip.paths.len() == 1 {
                let Ok(mut d) = FileDecoder::open(&clip.paths[0], offset) else { return };
                let mut acc: Vec<f32> = Vec::with_capacity(CHUNK * 2);
                while let Some(c) = d.next_chunk() {
                    acc.extend(to_stereo(&c, d.channels));
                    if acc.len() >= CHUNK * 2 {
                        if !send(std::mem::take(&mut acc), &mut rs) {
                            return;
                        }
                    }
                }
                if !acc.is_empty() && !send(acc, &mut rs) {
                    return;
                }
            } else {
                // Two streams that make up one programme (WorldWide FM / FlyLo FM parts).
                let (Ok(mut a), Ok(mut b)) =
                    (FileDecoder::open(&clip.paths[0], offset), FileDecoder::open(&clip.paths[1], offset))
                else {
                    return;
                };
                let lr = pairs_as_stereo && a.channels == 1 && b.channels == 1;
                let (mut qa, mut qb): (Vec<f32>, Vec<f32>) = (Vec::new(), Vec::new());
                let (mut ea, mut eb) = (false, false);
                loop {
                    // per-frame buffers: mono for L/R mode, stereo for layering
                    while !ea && qa.len() < CHUNK * if lr { 1 } else { 2 } {
                        match a.next_chunk() {
                            Some(c) => qa.extend(if lr { to_mono(&c, a.channels) } else { to_stereo(&c, a.channels) }),
                            None => ea = true,
                        }
                    }
                    while !eb && qb.len() < CHUNK * if lr { 1 } else { 2 } {
                        match b.next_chunk() {
                            Some(c) => qb.extend(if lr { to_mono(&c, b.channels) } else { to_stereo(&c, b.channels) }),
                            None => eb = true,
                        }
                    }
                    let n = qa.len().min(qb.len());
                    if n == 0 {
                        break;
                    }
                    let out: Vec<f32> = if lr {
                        qa[..n].iter().zip(&qb[..n]).flat_map(|(&l, &r)| [l, r]).collect()
                    } else {
                        qa[..n].iter().zip(&qb[..n]).map(|(x, y)| x + y).collect()
                    };
                    qa.drain(..n);
                    qb.drain(..n);
                    if !send(out, &mut rs) {
                        return;
                    }
                }
            }
            if let Some(mut r) = rs {
                let mut o = Vec::new();
                r.flush(&mut o);
                let _ = tx.send(o);
            }
        })
        .expect("spawn decoder");
    rx
}

/// Decode the first `secs` of a clip fully (used for the short static burst).
pub fn decode_head(clip: &Clip, secs: f64, rate: u32) -> Vec<f32> {
    let rx = spawn(clip, 0.0, rate, true);
    let want = (secs * rate as f64) as usize * 2;
    let mut out = Vec::new();
    while out.len() < want {
        match rx.recv() {
            Ok(c) => out.extend(c),
            Err(_) => break,
        }
    }
    out.truncate(want);
    out
}
