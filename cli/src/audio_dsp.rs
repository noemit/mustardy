//! Pure-Rust audio decoding (via `symphonia`), O(1)-RAM RMS envelope analysis,
//! sample-accurate trimming with micro-fades, podcast DSP normalization
//! (80 Hz HPF + windowed dynaudnorm + ITU-R BS.1770-4 -16 LUFS + -1.5 dBTP limiter),
//! and zero-FFmpeg WAV writing.

use std::f64::consts::PI;
use std::fs::File;
use std::io::{BufWriter, Write};
use std::path::Path;
use std::process::{Command, Stdio};

use symphonia::core::audio::SampleBuffer;
use symphonia::core::codecs::{DecoderOptions, CODEC_TYPE_NULL};
use symphonia::core::errors::Error as SymphoniaError;
use symphonia::core::formats::FormatOptions;
use symphonia::core::io::MediaSourceStream;
use symphonia::core::meta::MetadataOptions;
use symphonia::core::probe::Hint;

use crate::ffmpeg::{audio_codec_args_for_path, is_mp4_like, Seg};
use crate::{AudioEnvelope, CoreError, CoreResult};

const MAX_IN_MEMORY_SAMPLES: usize = 200_000_000;

#[derive(Debug, Clone)]
pub struct DecodedAudio {
    pub samples: Vec<f32>,
    pub sample_rate: u32,
    pub channels: usize,
}

type SymphoniaHandle = (
    Box<dyn symphonia::core::formats::FormatReader>,
    u32,
    Box<dyn symphonia::core::codecs::Decoder>,
    u32,
    usize,
);

fn open_symphonia(path: &str) -> Option<SymphoniaHandle> {
    let file = File::open(path).ok()?;
    let mss = MediaSourceStream::new(Box::new(file), Default::default());
    let mut hint = Hint::new();
    if let Some(ext) = Path::new(path).extension().and_then(|e| e.to_str()) {
        hint.with_extension(ext);
    }
    let probed = symphonia::default::get_probe()
        .format(
            &hint,
            mss,
            &FormatOptions::default(),
            &MetadataOptions::default(),
        )
        .ok()?;
    let format = probed.format;
    let track = format
        .tracks()
        .iter()
        .find(|t| t.codec_params.codec != CODEC_TYPE_NULL && t.codec_params.sample_rate.is_some())?;
    let track_id = track.id;
    let sr = track.codec_params.sample_rate?;
    let channels = track
        .codec_params
        .channels
        .map(|c| c.count())
        .unwrap_or(1)
        .max(1);
    let decoder = symphonia::default::get_codecs()
        .make(&track.codec_params, &DecoderOptions::default())
        .ok()?;
    Some((format, track_id, decoder, sr, channels))
}

/// Stream-decode audio in O(1) RAM and compute 20 ms RMS windows in dBFS.
/// Returns `None` if `symphonia` doesn't support the container/codec so the
/// caller can fall back to FFmpeg.
pub fn decode_audio_envelope_native(path: &str) -> Option<AudioEnvelope> {
    let (mut format, track_id, mut decoder, sr, default_ch) = open_symphonia(path)?;
    let hop_samples = ((sr as f64 * 0.02).round() as usize).max(1);
    let hop = hop_samples as f64 / sr as f64;

    let mut dbs = Vec::new();
    let mut sum_sq = 0.0f64;
    let mut count = 0usize;
    let mut sample_buf: Option<SampleBuffer<f32>> = None;

    loop {
        let packet = match format.next_packet() {
            Ok(p) => p,
            Err(SymphoniaError::IoError(ref e))
                if e.kind() == std::io::ErrorKind::UnexpectedEof =>
            {
                break;
            }
            Err(SymphoniaError::ResetRequired) => return None,
            Err(_) => break,
        };
        if packet.track_id() != track_id {
            continue;
        }
        let decoded = match decoder.decode(&packet) {
            Ok(d) => d,
            Err(SymphoniaError::DecodeError(_)) => continue,
            Err(_) => break,
        };
        let spec = *decoded.spec();
        let ch = spec.channels.count().max(default_ch).max(1);
        let frames = decoded.frames();
        if frames == 0 {
            continue;
        }
        let buf = sample_buf.get_or_insert_with(|| SampleBuffer::<f32>::new(decoded.capacity() as u64, spec));
        if buf.capacity() < frames * ch {
            *buf = SampleBuffer::<f32>::new(decoded.capacity() as u64, spec);
        }
        buf.copy_interleaved_ref(decoded);
        let interleaved = buf.samples();

        for frame in interleaved.chunks_exact(ch) {
            let mono = if ch == 1 {
                frame[0] as f64
            } else {
                let mut s = 0.0f64;
                for &v in frame {
                    s += v as f64;
                }
                s / ch as f64
            };
            sum_sq += mono * mono;
            count += 1;
            if count == hop_samples {
                let rms = (sum_sq / hop_samples as f64).sqrt();
                dbs.push((20.0 * rms.max(1e-9).log10()) as f32);
                sum_sq = 0.0;
                count = 0;
            }
        }
    }

    if count > 0 {
        let rms = (sum_sq / count as f64).sqrt();
        dbs.push((20.0 * rms.max(1e-9).log10()) as f32);
    }

    if dbs.is_empty() {
        return None;
    }

    crate::log::debug(&format!(
        "native audio envelope: {} windows ({:.1} ms) of {}",
        dbs.len(),
        hop * 1000.0,
        Path::new(path)
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| path.to_string()),
    ));
    Some(AudioEnvelope { hop, dbs })
}

/// Decode an entire audio track to interleaved `f32` PCM in memory.
/// Returns `None` for unsupported codecs or very large files (> 200M samples).
pub fn decode_audio_f32_native(path: &str) -> Option<DecodedAudio> {
    let (mut format, track_id, mut decoder, sr, channels) = open_symphonia(path)?;
    if let Some(n_frames) = format
        .tracks()
        .iter()
        .find(|t| t.id == track_id)
        .and_then(|t| t.codec_params.n_frames)
    {
        if (n_frames as usize).saturating_mul(channels) > MAX_IN_MEMORY_SAMPLES {
            return None;
        }
    }

    let mut samples = Vec::new();
    let mut sample_buf: Option<SampleBuffer<f32>> = None;

    loop {
        let packet = match format.next_packet() {
            Ok(p) => p,
            Err(SymphoniaError::IoError(ref e))
                if e.kind() == std::io::ErrorKind::UnexpectedEof =>
            {
                break;
            }
            Err(SymphoniaError::ResetRequired) => return None,
            Err(_) => break,
        };
        if packet.track_id() != track_id {
            continue;
        }
        let decoded = match decoder.decode(&packet) {
            Ok(d) => d,
            Err(SymphoniaError::DecodeError(_)) => continue,
            Err(_) => break,
        };
        let spec = *decoded.spec();
        let ch = spec.channels.count().max(channels).max(1);
        let frames = decoded.frames();
        if frames == 0 {
            continue;
        }
        if samples.len() + frames * ch > MAX_IN_MEMORY_SAMPLES {
            return None;
        }
        let buf = sample_buf.get_or_insert_with(|| SampleBuffer::<f32>::new(decoded.capacity() as u64, spec));
        if buf.capacity() < frames * ch {
            *buf = SampleBuffer::<f32>::new(decoded.capacity() as u64, spec);
        }
        buf.copy_interleaved_ref(decoded);
        samples.extend_from_slice(buf.samples());
    }

    if samples.is_empty() {
        return None;
    }

    Some(DecodedAudio {
        samples,
        sample_rate: sr,
        channels,
    })
}

/// Slice kept segments, apply cut-boundary micro-fades, and optionally run
/// pure-Rust podcast DSP normalization.
pub fn trim_and_process_audio(
    audio: &DecodedAudio,
    keeps: &[Seg],
    total_duration: f64,
    crossfade_ms: f64,
    normalize: bool,
    normalize_amount: f64,
) -> Vec<f32> {
    let ch = audio.channels.max(1);
    let total_frames = audio.samples.len() / ch;
    let sr = audio.sample_rate.max(1) as f64;
    let fade_s = (crossfade_ms / 1000.0).clamp(0.0, 0.05);

    let est_frames: usize = keeps
        .iter()
        .map(|s| (((s.end - s.start).max(0.0) * sr).round() as usize) + 1)
        .sum();
    let mut out = Vec::with_capacity(est_frames * ch);

    for seg in keeps {
        let f0 = ((seg.start.max(0.0) * sr).round() as usize).min(total_frames);
        let f1 = ((seg.end.max(0.0) * sr).round() as usize).min(total_frames);
        if f1 <= f0 {
            continue;
        }
        let seg_frames = f1 - f0;
        let seg_start_idx = out.len();
        out.extend_from_slice(&audio.samples[f0 * ch..f1 * ch]);

        let dur = seg_frames as f64 / sr;
        if fade_s > 0.001 && dur > 0.03 {
            let f = fade_s.min(dur / 3.0);
            let fade_frames = ((f * sr).round() as usize).min(seg_frames / 2);
            if fade_frames > 0 {
                if seg.start > 0.02 {
                    for fi in 0..fade_frames {
                        let g = (fi as f32 + 0.5) / fade_frames as f32;
                        let base = seg_start_idx + fi * ch;
                        for c in 0..ch {
                            out[base + c] *= g;
                        }
                    }
                }
                if seg.end < total_duration - 0.02 {
                    for fi in 0..fade_frames {
                        let g = (fi as f32 + 0.5) / fade_frames as f32;
                        let frame_idx = seg_frames - 1 - fi;
                        let base = seg_start_idx + frame_idx * ch;
                        for c in 0..ch {
                            out[base + c] *= g;
                        }
                    }
                }
            }
        }
    }

    if normalize && !out.is_empty() {
        apply_podcast_dsp_in_place(&mut out, audio.sample_rate, ch, normalize_amount);
    }

    out
}

// ---------- Podcast DSP (80Hz HPF + dynaudnorm + BS.1770-4 -16 LUFS + -1.5 dBTP) ----------

#[derive(Clone, Copy)]
struct Biquad {
    b0: f64,
    b1: f64,
    b2: f64,
    a1: f64,
    a2: f64,
    z1: f64,
    z2: f64,
}

impl Biquad {
    #[inline]
    fn process(&mut self, x: f64) -> f64 {
        let y = self.b0 * x + self.z1;
        self.z1 = self.b1 * x - self.a1 * y + self.z2;
        self.z2 = self.b2 * x - self.a2 * y;
        y
    }

    fn highpass_80hz(sr: f64) -> Self {
        let w0 = 2.0 * PI * 80.0 / sr.max(1000.0);
        let cos_w0 = w0.cos();
        let alpha = w0.sin() / (2.0 * std::f64::consts::FRAC_1_SQRT_2);
        let a0 = 1.0 + alpha;
        Self {
            b0: ((1.0 + cos_w0) * 0.5) / a0,
            b1: -(1.0 + cos_w0) / a0,
            b2: ((1.0 + cos_w0) * 0.5) / a0,
            a1: (-2.0 * cos_w0) / a0,
            a2: (1.0 - alpha) / a0,
            z1: 0.0,
            z2: 0.0,
        }
    }

    /// ITU-R BS.1770-4 stage 1 high-shelf pre-filter (+4 dB @ ~1.5 kHz).
    fn k_weight_stage1(sr: f64) -> Self {
        let f0 = 1681.974450955533;
        let g = 3.999843853973347;
        let q = 0.7071752369554196;
        let k = (PI * f0 / sr).tan();
        let vh = 10.0f64.powf(g / 20.0);
        let vb = vh.powf(0.4996667741545416);
        let a0 = 1.0 + k / q + k * k;
        Self {
            b0: (vh + vb * k / q + k * k) / a0,
            b1: 2.0 * (k * k - vh) / a0,
            b2: (vh - vb * k / q + k * k) / a0,
            a1: 2.0 * (k * k - 1.0) / a0,
            a2: (1.0 - k / q + k * k) / a0,
            z1: 0.0,
            z2: 0.0,
        }
    }

    /// ITU-R BS.1770-4 stage 2 RLB high-pass filter (~38 Hz).
    fn k_weight_stage2(sr: f64) -> Self {
        let f0 = 38.13547087602444;
        let q = 0.5003270373238773;
        let k = (PI * f0 / sr).tan();
        let a0 = 1.0 + k / q + k * k;
        Self {
            b0: 1.0 / a0,
            b1: -2.0 / a0,
            b2: 1.0 / a0,
            a1: 2.0 * (k * k - 1.0) / a0,
            a2: (1.0 - k / q + k * k) / a0,
            z1: 0.0,
            z2: 0.0,
        }
    }
}

pub fn apply_podcast_dsp_in_place(
    samples: &mut [f32],
    sample_rate: u32,
    channels: usize,
    amount: f64,
) {
    let ch = channels.max(1);
    let sr = sample_rate.max(8000) as f64;
    let total_frames = samples.len() / ch;
    if total_frames == 0 {
        return;
    }

    // 1. 80 Hz high-pass filter
    let mut hpf: Vec<Biquad> = (0..ch).map(|_| Biquad::highpass_80hz(sr)).collect();
    for frame in samples.chunks_exact_mut(ch) {
        for (c, s) in frame.iter_mut().enumerate() {
            *s = hpf[c].process(*s as f64) as f32;
        }
    }

    // 2. Windowed dynamic normalizer (180 ms frames, Gaussian smoothing g=17, b=1)
    let a = if amount.is_finite() {
        amount.clamp(0.0, 1.0)
    } else {
        0.7
    };
    let max_gain = 5.0 + a * 11.0;
    let target_peak = 0.93f64;
    let noise_gate = 10.0f64.powf(-55.0 / 20.0); // -55 dBFS
    let win_frames = ((sr * 0.18).round() as usize).max(1);
    let num_windows = total_frames.div_ceil(win_frames);

    let mut raw_gains = Vec::with_capacity(num_windows);
    for w in 0..num_windows {
        let f0 = w * win_frames;
        let f1 = ((w + 1) * win_frames).min(total_frames);
        let mut peak = 0.0f64;
        for f in f0..f1 {
            let base = f * ch;
            for c in 0..ch {
                peak = peak.max((samples[base + c] as f64).abs());
            }
        }
        let g = if peak <= noise_gate {
            1.0
        } else {
            (target_peak / peak).clamp(1.0 / max_gain, max_gain)
        };
        raw_gains.push(g);
    }

    // Gaussian smoothing across 17-window kernel (radius = 8) with boundary padding (b=1)
    const RADIUS: isize = 8;
    const SIGMA: f64 = 3.0;
    let mut weights = [0.0f64; 17];
    let mut w_sum = 0.0;
    for (idx, w) in weights.iter_mut().enumerate() {
        let d = (idx as isize - RADIUS) as f64;
        *w = (-0.5 * (d / SIGMA) * (d / SIGMA)).exp();
        w_sum += *w;
    }
    for w in &mut weights {
        *w /= w_sum;
    }

    let mut smooth_gains = Vec::with_capacity(num_windows);
    for i in 0..num_windows {
        let mut acc = 0.0;
        for (k, &wt) in weights.iter().enumerate() {
            let j = (i as isize + k as isize - RADIUS).clamp(0, (num_windows - 1) as isize) as usize;
            acc += raw_gains[j] * wt;
        }
        // Never exceed local raw gain (prevents clipping transients)
        smooth_gains.push(acc.min(raw_gains[i]));
    }

    // Linearly interpolate gain per frame
    for w in 0..num_windows {
        let f0 = w * win_frames;
        let f1 = ((w + 1) * win_frames).min(total_frames);
        let g0 = smooth_gains[w];
        let g1 = smooth_gains[(w + 1).min(num_windows - 1)];
        let span = (f1 - f0).max(1) as f64;
        for (local, f) in (f0..f1).enumerate() {
            let t = local as f64 / span;
            let g = (g0 + (g1 - g0) * t) as f32;
            let base = f * ch;
            for c in 0..ch {
                samples[base + c] *= g;
            }
        }
    }

    // 3. Measure ITU-R BS.1770-4 integrated loudness and normalize to -16.0 LUFS
    let lufs = measure_integrated_lufs(samples, sample_rate, ch);
    if lufs.is_finite() && lufs > -60.0 {
        let gain_db = (-16.0 - lufs).clamp(-18.0, 24.0);
        let lin_gain = 10.0f64.powf(gain_db / 20.0) as f32;
        for s in samples.iter_mut() {
            *s *= lin_gain;
        }
    }

    // 4. Soft-knee true-peak limiter at -1.5 dBTP (~0.8414)
    let tp_limit = 10.0f32.powf(-1.5 / 20.0);
    let knee_start = tp_limit * 0.92;
    let knee_span = tp_limit - knee_start;
    for s in samples.iter_mut() {
        let abs = s.abs();
        if abs > knee_start {
            let excess = abs - knee_start;
            let compressed = knee_start + knee_span * (excess / (excess + knee_span));
            *s = s.signum() * compressed.min(tp_limit);
        }
    }
}

/// Measure ITU-R BS.1770-4 integrated loudness in LUFS.
pub fn measure_integrated_lufs(samples: &[f32], sample_rate: u32, channels: usize) -> f64 {
    let ch = channels.max(1);
    let sr = sample_rate.max(8000) as f64;
    let total_frames = samples.len() / ch;
    let step = ((sr * 0.1).round() as usize).max(1); // 100 ms hop
    let block_frames = step * 4; // 400 ms block
    if total_frames < block_frames {
        return -70.0;
    }

    let mut s1: Vec<Biquad> = (0..ch).map(|_| Biquad::k_weight_stage1(sr)).collect();
    let mut s2: Vec<Biquad> = (0..ch).map(|_| Biquad::k_weight_stage2(sr)).collect();

    let num_hops = total_frames / step;
    let mut hop_energy = vec![0.0f64; num_hops];

    for (hi, he) in hop_energy.iter_mut().enumerate() {
        let f0 = hi * step;
        let f1 = f0 + step;
        let mut ch_sum = [0.0f64; 8];
        let active_ch = ch.min(8);
        for f in f0..f1 {
            let base = f * ch;
            for c in 0..active_ch {
                let y = s2[c].process(s1[c].process(samples[base + c] as f64));
                ch_sum[c] += y * y;
            }
        }
        let mut weighted = 0.0;
        for &cs in ch_sum.iter().take(active_ch) {
            weighted += cs / step as f64;
        }
        *he = weighted;
    }

    if num_hops < 4 {
        return -70.0;
    }

    let mut block_powers = Vec::with_capacity(num_hops - 3);
    let mut abs_sum = 0.0;
    let mut abs_cnt = 0usize;
    let abs_thresh_pow = 10.0f64.powf((-70.0 + 0.691) / 10.0);

    for i in 0..=num_hops - 4 {
        let p = (hop_energy[i] + hop_energy[i + 1] + hop_energy[i + 2] + hop_energy[i + 3]) * 0.25;
        block_powers.push(p);
        if p > abs_thresh_pow {
            abs_sum += p;
            abs_cnt += 1;
        }
    }

    if abs_cnt == 0 {
        return -70.0;
    }
    let rel_thresh_pow = (abs_sum / abs_cnt as f64) * 0.1; // -10 LU
    let mut rel_sum = 0.0;
    let mut rel_cnt = 0usize;
    for p in block_powers {
        if p > rel_thresh_pow && p > abs_thresh_pow {
            rel_sum += p;
            rel_cnt += 1;
        }
    }
    if rel_cnt == 0 {
        return -70.0;
    }
    -0.691 + 10.0 * (rel_sum / rel_cnt as f64).log10()
}

/// Write a standard 16-bit PCM RIFF/WAVE file directly in pure Rust (zero FFmpeg).
pub fn write_wav_pcm16(
    path: &Path,
    samples: &[f32],
    sample_rate: u32,
    channels: u16,
) -> CoreResult<()> {
    let ch = channels.max(1);
    let data_bytes = (samples.len() * 2) as u32;
    let file_size_minus_8 = 36u32.saturating_add(data_bytes);
    let byte_rate = sample_rate * ch as u32 * 2;
    let block_align = ch * 2;

    let file = File::create(path)?;
    let mut w = BufWriter::with_capacity(256 * 1024, file);
    w.write_all(b"RIFF")?;
    w.write_all(&file_size_minus_8.to_le_bytes())?;
    w.write_all(b"WAVE")?;
    w.write_all(b"fmt ")?;
    w.write_all(&16u32.to_le_bytes())?;
    w.write_all(&1u16.to_le_bytes())?; // PCM
    w.write_all(&ch.to_le_bytes())?;
    w.write_all(&sample_rate.to_le_bytes())?;
    w.write_all(&byte_rate.to_le_bytes())?;
    w.write_all(&block_align.to_le_bytes())?;
    w.write_all(&16u16.to_le_bytes())?;
    w.write_all(b"data")?;
    w.write_all(&data_bytes.to_le_bytes())?;

    let mut buf = Vec::with_capacity(16384);
    for &s in samples {
        let clamped = (s.clamp(-1.0, 1.0) * 32767.0).round() as i16;
        buf.extend_from_slice(&clamped.to_le_bytes());
        if buf.len() >= 16384 {
            w.write_all(&buf)?;
            buf.clear();
        }
    }
    if !buf.is_empty() {
        w.write_all(&buf)?;
    }
    w.flush()?;
    Ok(())
}

/// Pipe processed `f32` PCM (as `s16le`) into FFmpeg to encode `.m4a`/`.mp3`/`.flac`/`.ogg`.
pub fn encode_audio_pcm_to_file(
    ffmpeg: &str,
    samples: &[f32],
    sample_rate: u32,
    channels: usize,
    out_path: &Path,
) -> CoreResult<()> {
    let ch = channels.max(1);
    let mut args = vec![
        "-y".to_string(),
        "-hide_banner".to_string(),
        "-v".to_string(),
        "error".to_string(),
        "-f".to_string(),
        "s16le".to_string(),
        "-ar".to_string(),
        sample_rate.to_string(),
        "-ac".to_string(),
        ch.to_string(),
        "-i".to_string(),
        "pipe:0".to_string(),
    ];
    args.extend(audio_codec_args_for_path(out_path));
    if is_mp4_like(out_path) {
        args.extend(["-movflags".to_string(), "+faststart".to_string()]);
    }
    args.push(out_path.to_string_lossy().into_owned());

    let mut child = Command::new(ffmpeg)
        .args(&args)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| CoreError::coded("FFMPEG_MISSING", format!("spawn {ffmpeg}: {e}")))?;

    if let Some(stdin) = child.stdin.take() {
        let mut w = BufWriter::with_capacity(128 * 1024, stdin);
        let mut buf = Vec::with_capacity(16384);
        for &s in samples {
            let clamped = (s.clamp(-1.0, 1.0) * 32767.0).round() as i16;
            buf.extend_from_slice(&clamped.to_le_bytes());
            if buf.len() >= 16384 {
                if w.write_all(&buf).is_err() {
                    break;
                }
                buf.clear();
            }
        }
        if !buf.is_empty() {
            let _ = w.write_all(&buf);
        }
        let _ = w.flush();
    }

    let out = child
        .wait_with_output()
        .map_err(|e| CoreError::coded("FFMPEG_ERROR", format!("wait {ffmpeg}: {e}")))?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        return Err(CoreError::coded(
            "FFMPEG_ERROR",
            crate::ffmpeg::ffmpeg_error_line(&stderr),
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::silence;

    #[test]
    fn native_envelope_finds_same_silences_on_demo_mp4() {
        let demo = Path::new(env!("CARGO_MANIFEST_DIR")).join("demo.mp4");
        if !demo.is_file() {
            return;
        }
        let env = decode_audio_envelope_native(&demo.to_string_lossy()).expect("native envelope");
        assert!(
            env.dbs.len() >= 680 && env.dbs.len() <= 720,
            "got {} windows",
            env.dbs.len()
        );
        let analysis = silence::analyze_envelope(&env, 30.0, 0.9);
        assert_eq!(analysis.ranges.len(), 2);
        assert!(!analysis.stats.low_contrast);
    }

    #[test]
    fn podcast_dsp_hits_minus_16_lufs_and_respects_true_peak() {
        let sr = 48000u32;
        // 2 seconds of quiet 440Hz sine (-28 dBFS)
        let n = (sr * 2) as usize;
        let mut samples: Vec<f32> = (0..n)
            .map(|i| 0.04 * (2.0 * PI * 440.0 * i as f64 / sr as f64).sin() as f32)
            .collect();
        apply_podcast_dsp_in_place(&mut samples, sr, 1, 0.7);
        let lufs = measure_integrated_lufs(&samples, sr, 1);
        assert!((lufs - (-16.0)).abs() < 1.5, "lufs={lufs}");
        let peak = samples.iter().map(|s| s.abs()).fold(0.0f32, f32::max);
        let tp_limit = 10.0f32.powf(-1.4 / 20.0);
        assert!(peak <= tp_limit, "peak={peak} > {tp_limit}");
    }
}
