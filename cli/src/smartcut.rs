//! Smart Cut (lossless H.264 stream-copy + parallel boundary re-encoding)
//! and pure-Rust `--fast-copy` for MP4/MOV files.

use std::fs::File;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Mutex;

use crate::audio_dsp;
use crate::ffmpeg::{ffmpeg_error_line, kept_segments, Seg};
use crate::mp4::{
    self, merge_avcc, replace_avcc_in_stsd, Mp4Index, OutputAudioTrack, OutputSample,
    OutputVideoTrack, TrackIndex,
};
use crate::{CoreError, CoreResult, ExportOptions, ExportPayload};

const PIXELS_720P: u64 = 1280 * 720;
const PIXELS_1080P: u64 = 1920 * 1080;
const PIXELS_1440P: u64 = 2560 * 1440;
const PIXELS_4K: u64 = 3840 * 2160;
const MIB: u64 = 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct EncodeSchedule {
    workers: usize,
    batch_size: usize,
    threads_per_worker: usize,
    threads_per_input: usize,
}

fn parse_meminfo_available_bytes(contents: &str) -> Option<u64> {
    let mut total_kib = None;
    for line in contents.lines() {
        if let Some(rest) = line.strip_prefix("MemAvailable:") {
            if let Some(kib) = rest
                .split_whitespace()
                .next()
                .and_then(|v| v.parse::<u64>().ok())
            {
                return Some(kib.saturating_mul(1024));
            }
        } else if let Some(rest) = line.strip_prefix("MemTotal:") {
            total_kib = rest
                .split_whitespace()
                .next()
                .and_then(|v| v.parse::<u64>().ok());
        }
    }
    total_kib.map(|kib| kib.saturating_mul(1024))
}

fn available_memory_bytes() -> Option<u64> {
    #[cfg(target_os = "linux")]
    {
        let contents = std::fs::read_to_string("/proc/meminfo").ok()?;
        parse_meminfo_available_bytes(&contents)
    }
    #[cfg(not(target_os = "linux"))]
    {
        None
    }
}

/// Choose safe worker count, per-process input batch size, and decoder/encoder thread
/// counts based on frame resolution, CPU count, and available memory.
fn choose_encode_schedule(
    width: u32,
    height: u32,
    job_count: usize,
    requested_jobs: usize,
    cpus: usize,
    avail_mem_bytes: Option<u64>,
) -> EncodeSchedule {
    let cpus = cpus.max(1);
    let pixels = (width as u64).saturating_mul(height as u64);
    let (batch_size, est_mib_per_input, max_auto_workers, max_output_threads): (
        usize,
        u64,
        usize,
        usize,
    ) = if pixels > PIXELS_4K {
        (1, 2560, 1, 4)
    } else if pixels > PIXELS_1440P {
        (1, 1536, cpus.div_ceil(4).clamp(1, 4), 4)
    } else if pixels > PIXELS_1080P {
        (1, 1024, cpus.div_ceil(2).clamp(1, 3), 4)
    } else if pixels > PIXELS_720P {
        (2, 256, cpus.clamp(1, 6), 4)
    } else {
        (4, 128, cpus.clamp(1, 6), 4)
    };

    let desired = if requested_jobs == 0 {
        max_auto_workers
    } else {
        requested_jobs.clamp(1, 8)
    };

    let est_mib_per_worker = est_mib_per_input.saturating_mul(batch_size as u64).max(1);
    let mem_workers = avail_mem_bytes.map(|bytes| {
        let avail_mib = bytes / MIB;
        let reserve_mib = if avail_mib <= 4096 {
            avail_mib / 2
        } else {
            2048
        };
        let budget_mib = avail_mib.saturating_sub(reserve_mib);
        (budget_mib / est_mib_per_worker).max(1) as usize
    });

    let max_batches = job_count.max(1).div_ceil(batch_size);
    let mut workers = desired.min(max_batches).max(1);
    if let Some(mw) = mem_workers {
        workers = workers.min(mw).max(1);
    }

    let total_streams = (workers * batch_size).max(1);
    let threads_per_worker = (cpus / total_streams).clamp(1, max_output_threads);
    let threads_per_input = threads_per_worker.clamp(1, 2);

    EncodeSchedule {
        workers,
        batch_size,
        threads_per_worker,
        threads_per_input,
    }
}

struct BoundaryEncodeParams<'a> {
    input: &'a str,
    edge_paths: &'a [PathBuf],
    frame_dur: f64,
    fps: f64,
    preset: &'a str,
    crf: u8,
    timescale: u32,
    enc_sps_id: u32,
    profile: Option<&'a str>,
    color_args: &'a [String],
    schedule: EncodeSchedule,
}

fn build_boundary_encode_args(
    params: &BoundaryEncodeParams<'_>,
    batch: &[(usize, f64, f64)],
) -> Vec<String> {
    let mut args = vec![
        "-y".to_string(),
        "-hide_banner".to_string(),
        "-v".to_string(),
        "error".to_string(),
    ];
    for &(_, start, _end) in batch {
        args.extend([
            "-threads".to_string(),
            params.schedule.threads_per_input.to_string(),
            "-ss".to_string(),
            format!("{start:.6}"),
            "-i".to_string(),
            params.input.to_string(),
        ]);
    }
    for (local_i, &(enc_idx, start, end)) in batch.iter().enumerate() {
        let dur = (end - start).max(params.frame_dur);
        args.extend([
            "-map".to_string(),
            format!("{local_i}:v:0"),
            "-an".to_string(),
            "-sn".to_string(),
            "-dn".to_string(),
            "-t".to_string(),
            format!("{dur:.6}"),
            "-r".to_string(),
            format!("{:.6}", params.fps),
            "-c:v".to_string(),
            "libx264".to_string(),
            "-preset".to_string(),
            params.preset.to_string(),
            "-crf".to_string(),
            params.crf.clamp(0, 51).to_string(),
            "-pix_fmt".to_string(),
            "yuv420p".to_string(),
            "-bf".to_string(),
            "0".to_string(),
            "-threads".to_string(),
            params.schedule.threads_per_worker.to_string(),
            "-video_track_timescale".to_string(),
            params.timescale.to_string(),
            "-x264-params".to_string(),
            format!("sps-id={}:keyint=60", params.enc_sps_id),
        ]);
        if let Some(prof) = params.profile {
            args.extend(["-profile:v".to_string(), prof.to_string()]);
        }
        args.extend(params.color_args.iter().cloned());
        args.push(params.edge_paths[enc_idx].to_string_lossy().into_owned());
    }
    args
}

/// Run `batches` across a fixed pool of at most `workers` concurrent threads.
fn run_bounded_batches<T, F>(
    batches: &[T],
    workers: usize,
    first_err: &Mutex<Option<CoreError>>,
    f: F,
) where
    T: Sync,
    F: Fn(&T) -> CoreResult<()> + Sync,
{
    if batches.is_empty() {
        return;
    }
    let worker_count = workers.max(1).min(batches.len());
    let next_idx = AtomicUsize::new(0);
    std::thread::scope(|scope| {
        for _ in 0..worker_count {
            let next_idx = &next_idx;
            let f = &f;
            scope.spawn(move || loop {
                if first_err.lock().map(|g| g.is_some()).unwrap_or(false) {
                    break;
                }
                let idx = next_idx.fetch_add(1, Ordering::Relaxed);
                if idx >= batches.len() {
                    break;
                }
                if let Err(e) = f(&batches[idx]) {
                    if let Ok(mut g) = first_err.lock() {
                        if g.is_none() {
                            *g = Some(e);
                        }
                    }
                    break;
                }
            });
        }
    });
}

#[derive(Debug, Clone)]
enum VideoPiece {
    Copy {
        start_idx: usize,
        end_idx: usize,
    },
    Encode {
        enc_idx: usize,
    },
}

fn compute_suffix_min_pts(samples: &[mp4::SampleInfo]) -> Vec<i64> {
    let n = samples.len();
    let mut suffix_min = vec![i64::MAX; n];
    if n == 0 {
        return suffix_min;
    }
    suffix_min[n - 1] = samples[n - 1].pts;
    for i in (0..n - 1).rev() {
        suffix_min[i] = samples[i].pts.min(suffix_min[i + 1]);
    }
    suffix_min
}

fn find_closed_gop_idrs(
    idx: &Mp4Index,
    v: &TrackIndex,
    file: &mut File,
    suffix_min_pts: &[i64],
) -> Vec<usize> {
    let mut out = Vec::new();
    for (i, s) in v.samples.iter().enumerate() {
        if !s.is_keyframe {
            continue;
        }
        if suffix_min_pts[i] < s.pts {
            continue;
        }
        if idx.is_idr_sample(file, i).unwrap_or(false) {
            out.push(i);
        }
    }
    out
}

fn profile_name(profile_idc: u8) -> Option<&'static str> {
    match profile_idc {
        66 => Some("baseline"),
        77 => Some("main"),
        100 => Some("high"),
        _ => None,
    }
}

fn color_nclx_args(nclx: Option<(u16, u16, u16, bool)>) -> Vec<String> {
    let Some((prim, trc, mat, full_range)) = nclx else {
        return Vec::new();
    };
    let mut args = Vec::new();
    let p_str = match prim {
        1 => Some("bt709"),
        5 => Some("bt470bg"),
        6 => Some("smpte170m"),
        9 => Some("bt2020"),
        12 => Some("smpte432"),
        _ => None,
    };
    if let Some(p) = p_str {
        args.extend(["-color_primaries".to_string(), p.to_string()]);
    }
    let t_str = match trc {
        1 => Some("bt709"),
        6 => Some("smpte170m"),
        13 => Some("iec61966-2-1"),
        16 => Some("smpte2084"),
        18 => Some("arib-std-b67"),
        _ => None,
    };
    if let Some(t) = t_str {
        args.extend(["-color_trc".to_string(), t.to_string()]);
    }
    let m_str = match mat {
        1 => Some("bt709"),
        5 => Some("bt470bg"),
        6 => Some("smpte170m"),
        9 => Some("bt2020nc"),
        _ => None,
    };
    if let Some(m) = m_str {
        args.extend(["-colorspace".to_string(), m.to_string()]);
    }
    args.extend([
        "-color_range".to_string(),
        if full_range { "pc" } else { "tv" }.to_string(),
    ]);
    args
}

fn build_audio_track_from_m4a(
    m4a_path: &Path,
) -> CoreResult<Option<(OutputAudioTrack, Mp4Index)>> {
    let Some(a_idx) = Mp4Index::parse(m4a_path)? else {
        return Ok(None);
    };
    let Some(a) = a_idx.audio.clone() else {
        return Ok(None);
    };
    let elst_mt = a.elst.first().map(|e| e.media_time).filter(|&t| t != 0);
    let samples = a
        .samples
        .iter()
        .map(|s| OutputSample {
            source_id: 1,
            offset: s.offset,
            size: s.size,
            delta: s.duration,
            ctts: s.ctts,
            is_keyframe: s.is_keyframe,
        })
        .collect();
    Ok(Some((
        OutputAudioTrack {
            timescale: a.timescale,
            stsd_box: a.stsd_box.clone(),
            elst_media_time: elst_mt,
            samples,
        },
        a_idx,
    )))
}

fn slice_source_audio_samples(
    a: &TrackIndex,
    ranges: &[(f64, f64)],
) -> (Vec<OutputSample>, Option<i64>) {
    let ts = a.timescale.max(1) as f64;
    let elst_off = a.elst_media_time();
    let mut out = Vec::new();
    for &(start, end) in ranges {
        let t0 = (start * ts).round() as i64 + elst_off;
        let t1 = (end * ts).round() as i64 + elst_off;
        for s in &a.samples {
            let s_end = s.pts + s.duration as i64;
            if s_end > t0 && s.pts < t1 {
                out.push(OutputSample {
                    source_id: 0,
                    offset: s.offset,
                    size: s.size,
                    delta: s.duration,
                    ctts: s.ctts,
                    is_keyframe: s.is_keyframe,
                });
            }
        }
    }
    (out, None)
}

#[allow(clippy::too_many_arguments)]
fn prepare_audio_m4a(
    ffmpeg: &str,
    input: &str,
    audio_ranges: &[Seg],
    total_duration: f64,
    crossfade_ms: f64,
    normalize: bool,
    normalize_amount: f64,
    tmp_m4a: &Path,
) -> CoreResult<()> {
    if let Some(decoded) = audio_dsp::decode_audio_f32_native(input) {
        let processed = audio_dsp::trim_and_process_audio(
            &decoded,
            audio_ranges,
            total_duration,
            crossfade_ms,
            normalize,
            normalize_amount,
        );
        if !processed.is_empty() {
            return audio_dsp::encode_audio_pcm_to_file(
                ffmpeg,
                &processed,
                decoded.sample_rate,
                decoded.channels,
                tmp_m4a,
            );
        }
    }

    // Fallback to FFmpeg audio-only filtergraph
    let fade_s = (crossfade_ms / 1000.0).clamp(0.0, 0.05);
    let mut script = String::new();
    let mut concat = String::new();
    for (i, seg) in audio_ranges.iter().enumerate() {
        let s0 = seg.start.max(0.0);
        let s1 = seg.end.max(s0 + 0.01);
        let dur = s1 - s0;
        let mut chain = format!("[0:a]atrim=start={s0:.4}:end={s1:.4},asetpts=PTS-STARTPTS");
        if fade_s > 0.001 && dur > 0.03 {
            let f = fade_s.min(dur / 3.0);
            if seg.start > 0.02 {
                chain.push_str(&format!(",afade=t=in:st=0:d={f:.4}"));
            }
            if seg.end < total_duration - 0.02 {
                let st = (dur - f).max(0.0);
                chain.push_str(&format!(",afade=t=out:st={st:.4}:d={f:.4}"));
            }
        }
        chain.push_str(&format!("[a{i}];\n"));
        script.push_str(&chain);
        concat.push_str(&format!("[a{i}]"));
    }
    let n = audio_ranges.len();
    script.push_str(&format!("{concat}concat=n={n}:v=0:a=1[acat]"));
    if normalize {
        script.push_str(&format!(";\n[acat]{}[aout]\n", crate::ffmpeg::podcast_af(normalize_amount)));
    } else {
        script.push_str(";\n[acat]anull[aout]\n");
    }

    let out = Command::new(ffmpeg)
        .args([
            "-y",
            "-hide_banner",
            "-v",
            "error",
            "-i",
            input,
            "-filter_complex",
            &script,
            "-map",
            "[aout]",
            "-vn",
            "-c:a",
            "aac",
            "-aac_coder",
            "fast",
            "-b:a",
            "192k",
            "-ar",
            "48000",
            &tmp_m4a.to_string_lossy(),
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .output()
        .map_err(|e| CoreError::coded("FFMPEG_MISSING", format!("spawn {ffmpeg}: {e}")))?;

    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        return Err(CoreError::coded("FFMPEG_ERROR", ffmpeg_error_line(&stderr)));
    }
    Ok(())
}

/// Pure-Rust `--fast-copy` for MP4/MOV files.
/// Snaps kept segments to closed-GOP IDR boundaries without overlapping/duplicating GOPs.
/// Returns `Ok(false)` if the input is not a compatible MP4 so the caller can fall back.
pub fn fast_copy_mp4<F>(
    ffmpeg: &str,
    payload: &ExportPayload,
    tmp_dir: &Path,
    staged_final: &Path,
    report: &mut F,
) -> CoreResult<bool>
where
    F: FnMut(u32, String),
{
    let in_path = Path::new(&payload.input);
    let Some(idx) = Mp4Index::parse(in_path)? else {
        return Ok(false);
    };
    let (Some(v), Some(a)) = (&idx.video, &idx.audio) else {
        return Ok(false);
    };
    if v.samples.is_empty() || v.timescale == 0 || v.has_multi_entry_elst() {
        return Ok(false);
    }

    let cuts: Vec<crate::Change> = payload
        .changes
        .iter()
        .filter(|c| c.status == "accepted" && c.kind == "cut")
        .cloned()
        .collect();
    let keep = kept_segments(payload.duration, &cuts);
    if keep.is_empty() {
        return Ok(false);
    }

    let mut file = File::open(in_path)?;
    let suffix_min_pts = compute_suffix_min_pts(&v.samples);
    let idrs = find_closed_gop_idrs(&idx, v, &mut file, &suffix_min_pts);
    if idrs.is_empty() {
        return Ok(false);
    }

    let v_ts = v.timescale as f64;
    let v_elst = v.elst_media_time();
    let pts_sec = |i: usize| -> f64 { (v.samples[i].pts - v_elst) as f64 / v_ts };
    let fps = v.fps().max(1.0);
    let eps = 0.5 / fps;

    // Snap each kept segment to [k_start ..= m_end] and merge overlapping GOPs
    let mut gop_spans: Vec<(usize, usize)> = Vec::new();
    for seg in &keep {
        // Latest IDR with pts <= seg.start + eps
        let k_pos = idrs
            .iter()
            .rposition(|&k| pts_sec(k) <= seg.start + eps)
            .unwrap_or(0);
        let k_start = idrs[k_pos];

        // Find mini-GOP cutoff m >= k_start with max_pts >= seg.end - eps
        let mut m_end = v.samples.len() - 1;
        let mut running_max = v.samples[k_start].pts;
        for d in k_start..v.samples.len() {
            running_max = running_max.max(v.samples[d].pts);
            let is_clean_cut = d + 1 == v.samples.len() || running_max < suffix_min_pts[d + 1];
            let end_sec = (running_max + v.samples[d].duration as i64 - v_elst) as f64 / v_ts;
            if is_clean_cut && end_sec >= seg.end - eps {
                m_end = d;
                break;
            }
        }

        if let Some(last) = gop_spans.last_mut() {
            if k_start <= last.1 + 1 {
                last.1 = last.1.max(m_end);
                continue;
            }
        }
        gop_spans.push((k_start, m_end));
    }

    report(20, format!("Stream-copying {} GOP span(s)", gop_spans.len()));

    let mut v_out = Vec::new();
    let mut max_delay = 0i32;
    for &(s, _) in &gop_spans {
        let mut min_c = i32::MAX;
        let lim = (s + 17).min(v.samples.len());
        for sample in &v.samples[s..lim] {
            min_c = min_c.min(sample.ctts);
        }
        if min_c != i32::MAX {
            max_delay = max_delay.max(v.samples[s].ctts - min_c);
        }
    }

    let mut cursor_pts = 0i64;
    let mut audio_ranges = Vec::with_capacity(gop_spans.len());
    for &(s_idx, e_idx) in &gop_spans {
        let orig_dts0 = v.samples[s_idx].dts;
        let orig_pts0 = v.samples[s_idx].pts;
        let orig_ctts0 = v.samples[s_idx].ctts;
        let mut max_pts = orig_pts0;
        let mut last_dur = v.samples[e_idx].duration.max(1);

        let start_s = pts_sec(s_idx);
        for s in &v.samples[s_idx..=e_idx] {
            if s.pts > max_pts {
                max_pts = s.pts;
                last_dur = s.duration.max(1);
            }
            let new_ctts = max_delay + (s.ctts - orig_ctts0);
            v_out.push(OutputSample {
                source_id: 0,
                offset: s.offset,
                size: s.size,
                delta: s.duration,
                ctts: new_ctts,
                is_keyframe: s.is_keyframe,
            });
            let _ = (orig_dts0, cursor_pts);
        }
        let span_dur = (max_pts + last_dur as i64) - orig_pts0;
        cursor_pts += span_dur;
        let end_s = start_s + (span_dur as f64 / v_ts);
        audio_ranges.push(Seg {
            start: start_s,
            end: end_s,
        });
    }

    let video_track = OutputVideoTrack {
        timescale: v.timescale,
        width: v.width,
        height: v.height,
        stsd_box: v.stsd_box.clone(),
        elst_media_time: if max_delay > 0 {
            Some(max_delay as i64)
        } else {
            None
        },
        samples: v_out,
    };

    if payload.normalize {
        report(50, "Normalizing audio".into());
        let tmp_m4a = tmp_dir.join("fastcopy-audio.m4a");
        prepare_audio_m4a(
            ffmpeg,
            &payload.input,
            &audio_ranges,
            payload.duration,
            0.0,
            true,
            payload.normalize_amount,
            &tmp_m4a,
        )?;
        let Some((audio_track, _)) = build_audio_track_from_m4a(&tmp_m4a)? else {
            return Ok(false);
        };
        report(85, "Writing +faststart MP4".into());
        mp4::write_mp4_from_tracks(
            staged_final,
            &[in_path, &tmp_m4a],
            idx.timescale.max(1000),
            Some(video_track),
            Some(audio_track),
        )?;
    } else {
        let range_pairs: Vec<(f64, f64)> = audio_ranges.iter().map(|s| (s.start, s.end)).collect();
        let (a_samples, a_elst) = slice_source_audio_samples(a, &range_pairs);
        let audio_track = OutputAudioTrack {
            timescale: a.timescale,
            stsd_box: a.stsd_box.clone(),
            elst_media_time: a_elst,
            samples: a_samples,
        };
        report(85, "Writing +faststart MP4".into());
        mp4::write_mp4_from_tracks(
            staged_final,
            &[in_path],
            idx.timescale.max(1000),
            Some(video_track),
            Some(audio_track),
        )?;
    }

    Ok(true)
}

/// Frame-accurate Smart Cut for H.264 MP4/MOV files.
/// Stream-copies interior closed-GOPs and only re-encodes cut boundaries in parallel.
/// Returns `Ok(false)` if the input is not eligible so the caller falls back to FFmpeg.
pub fn smart_cut_mp4<F>(
    ffmpeg: &str,
    payload: &ExportPayload,
    opts: &ExportOptions,
    tmp_dir: &Path,
    staged_final: &Path,
    report: &mut F,
) -> CoreResult<bool>
where
    F: FnMut(u32, String),
{
    let in_path = Path::new(&payload.input);
    let Some(idx) = Mp4Index::parse(in_path)? else {
        return Ok(false);
    };
    let (Some(v), Some(a)) = (&idx.video, &idx.audio) else {
        return Ok(false);
    };
    if v.codec != "h264"
        || v.samples.is_empty()
        || v.timescale == 0
        || v.width == 0
        || v.height == 0
        || v.has_multi_entry_elst()
    {
        return Ok(false);
    }
    let Some(src_avcc) = &v.avcc else {
        return Ok(false);
    };
    if src_avcc.nal_length_size != 4 {
        return Ok(false);
    }

    let cuts: Vec<crate::Change> = payload
        .changes
        .iter()
        .filter(|c| c.status == "accepted" && c.kind == "cut")
        .cloned()
        .collect();
    let keep = kept_segments(payload.duration, &cuts);
    if keep.is_empty() {
        return Ok(false);
    }

    let mut file = File::open(in_path)?;
    let suffix_min_pts = compute_suffix_min_pts(&v.samples);
    let idrs = find_closed_gop_idrs(&idx, v, &mut file, &suffix_min_pts);

    let v_ts = v.timescale as f64;
    let v_elst = v.elst_media_time();
    let pts_sec = |i: usize| -> f64 { (v.samples[i].pts - v_elst) as f64 / v_ts };
    let video_end_sec = v.total_duration_secs();
    let fps = v.fps().max(1.0);
    let frame_dur = 1.0 / fps;
    let eps = 0.5 * frame_dur;

    let mut pieces: Vec<VideoPiece> = Vec::new();
    let mut encode_jobs: Vec<(usize, f64, f64)> = Vec::new();

    for seg in &keep {
        let seg_start = seg.start.min(video_end_sec);
        let seg_end = seg.end.min(video_end_sec);
        if seg_end - seg_start <= eps {
            continue;
        }
        let k_first = idrs
            .iter()
            .copied()
            .find(|&k| pts_sec(k) >= seg_start - eps && pts_sec(k) < seg_end - eps);

        if let Some(kf) = k_first {
            let mut best_m: Option<(usize, i64, u32)> = None;
            let mut running_max = v.samples[kf].pts;
            for d in kf..v.samples.len() {
                let p = v.samples[d].pts;
                let p_sec = (p - v_elst) as f64 / v_ts;
                if p_sec > seg_end + eps {
                    break;
                }
                running_max = running_max.max(p);
                let is_clean_cut =
                    d + 1 == v.samples.len() || running_max < suffix_min_pts[d + 1];
                if is_clean_cut {
                    best_m = Some((d, running_max, v.samples[d].duration.max(1)));
                }
            }

            if let Some((m, max_pts_ticks, last_dur)) = best_m {
                let copy_start_sec = pts_sec(kf);
                let copy_dur_ticks = (max_pts_ticks + last_dur as i64) - v.samples[kf].pts;
                let copy_end_sec = copy_start_sec + (copy_dur_ticks as f64 / v_ts);

                if copy_start_sec - seg_start > eps && seg_start < video_end_sec - eps {
                    let enc_idx = encode_jobs.len();
                    encode_jobs.push((enc_idx, seg_start, copy_start_sec));
                    pieces.push(VideoPiece::Encode { enc_idx });
                }
                pieces.push(VideoPiece::Copy {
                    start_idx: kf,
                    end_idx: m,
                });
                if m + 1 < v.samples.len()
                    && seg_end - copy_end_sec > eps
                    && copy_end_sec < video_end_sec - eps
                {
                    let enc_idx = encode_jobs.len();
                    encode_jobs.push((enc_idx, copy_end_sec, seg_end));
                    pieces.push(VideoPiece::Encode { enc_idx });
                }
                continue;
            }
        }

        if seg_end - seg_start > eps && seg_start < video_end_sec - eps {
            let enc_idx = encode_jobs.len();
            encode_jobs.push((enc_idx, seg_start, seg_end));
            pieces.push(VideoPiece::Encode { enc_idx });
        }
    }

    let copy_count = pieces
        .iter()
        .filter(|p| matches!(p, VideoPiece::Copy { .. }))
        .count();
    crate::log::debug(&format!(
        "smart-cut: {} keep(s) -> {} copy span(s), {} boundary encode(s)",
        keep.len(),
        copy_count,
        encode_jobs.len()
    ));
    report(
        10,
        format!(
            "Smart Cut: {} copy span(s), {} boundary encode(s)",
            copy_count,
            encode_jobs.len()
        ),
    );

    let enc_sps_id = (src_avcc.max_sps_id() + 1) % 32;
    let profile = profile_name(src_avcc.profile_idc);
    let color_args = color_nclx_args(v.color_nclx);
    let stream_copy_audio = !payload.normalize && opts.crossfade_ms <= 0.0;
    let cpus = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(4);
    let avail_mem = available_memory_bytes();
    let schedule = choose_encode_schedule(
        v.width,
        v.height,
        encode_jobs.len(),
        opts.jobs,
        cpus,
        avail_mem,
    );
    crate::log::debug(&format!(
        "smart-cut schedule ({}x{}, requested_jobs={}, avail_mib={}): workers={}, batch_size={}, dec_threads={}, enc_threads={}",
        v.width,
        v.height,
        opts.jobs,
        avail_mem
            .map(|b| (b / MIB).to_string())
            .unwrap_or_else(|| "unknown".to_string()),
        schedule.workers,
        schedule.batch_size,
        schedule.threads_per_input,
        schedule.threads_per_worker,
    ));

    let edge_paths: Vec<PathBuf> = (0..encode_jobs.len())
        .map(|i| tmp_dir.join(format!("edge-{i:04}.mp4")))
        .collect();
    let tmp_m4a = tmp_dir.join("smartcut-audio.m4a");

    let first_err: Mutex<Option<CoreError>> = Mutex::new(None);
    let audio_err: Mutex<Option<CoreError>> = Mutex::new(None);

    // Run boundary video encodes (+ audio DSP/AAC encode when needed) in parallel,
    // strictly bounded to `schedule.workers` concurrent ffmpeg processes.
    std::thread::scope(|scope| {
        if !stream_copy_audio {
            let audio_err_ref = &audio_err;
            let tmp_m4a_ref = &tmp_m4a;
            let keep_ref = &keep;
            scope.spawn(move || {
                if let Err(e) = prepare_audio_m4a(
                    ffmpeg,
                    &payload.input,
                    keep_ref,
                    payload.duration,
                    opts.crossfade_ms,
                    payload.normalize,
                    payload.normalize_amount,
                    tmp_m4a_ref,
                ) {
                    *audio_err_ref.lock().unwrap() = Some(e);
                }
            });
        }

        // 2. Bounded pool of video boundary encode workers
        if !encode_jobs.is_empty() {
            let total_jobs = encode_jobs.len();
            let batches: Vec<&[(usize, f64, f64)]> =
                encode_jobs.chunks(schedule.batch_size).collect();
            let done_jobs = AtomicUsize::new(0);
            let params = BoundaryEncodeParams {
                input: &payload.input,
                edge_paths: &edge_paths,
                frame_dur,
                fps,
                preset: &opts.preset,
                crf: opts.crf,
                timescale: v.timescale,
                enc_sps_id,
                profile,
                color_args: &color_args,
                schedule,
            };
            let (tx, rx) = std::sync::mpsc::channel::<usize>();
            let tx_mutex = Mutex::new(tx);
            let first_err_ref = &first_err;
            scope.spawn(move || {
                run_bounded_batches(&batches, schedule.workers, first_err_ref, |batch| {
                    let args = build_boundary_encode_args(&params, batch);
                    let out = Command::new(ffmpeg)
                        .args(&args)
                        .stdin(Stdio::null())
                        .stdout(Stdio::null())
                        .stderr(Stdio::piped())
                        .output()
                        .map_err(|e| {
                            CoreError::coded("FFMPEG_MISSING", format!("spawn {ffmpeg}: {e}"))
                        })?;
                    if !out.status.success() {
                        let msg = ffmpeg_error_line(&String::from_utf8_lossy(&out.stderr));
                        return Err(CoreError::coded("FFMPEG_ERROR", msg));
                    }
                    let done = done_jobs.fetch_add(batch.len(), Ordering::Relaxed) + batch.len();
                    if let Ok(tx) = tx_mutex.lock() {
                        let _ = tx.send(done);
                    }
                    Ok(())
                });
                drop(tx_mutex);
            });
            for done in rx {
                let pct = 10 + ((done as f64 / total_jobs as f64) * 68.0).round() as u32;
                report(
                    pct,
                    format!("Smart Cut: encoded boundary {done}/{total_jobs}"),
                );
            }
        }
    });

    if let Some(e) = first_err.into_inner().ok().flatten() {
        return Err(e);
    }
    if let Some(e) = audio_err.into_inner().ok().flatten() {
        return Err(e);
    }

    report(80, "Stitching MP4 timeline".into());

    // Parse all encoded boundary clips
    let mut enc_indices: Vec<Mp4Index> = Vec::with_capacity(edge_paths.len());
    for p in &edge_paths {
        let Some(ei) = Mp4Index::parse(p)? else {
            crate::log::debug(&format!("smart-cut: failed to parse {}", p.display()));
            return Ok(false);
        };
        if ei.video.as_ref().is_none_or(|ev| ev.samples.is_empty()) {
            crate::log::debug(&format!("smart-cut: empty video in {}", p.display()));
            return Ok(false);
        }
        enc_indices.push(ei);
    }

    // Compute max_delay across all copied spans so every ctts >= 0
    let mut max_delay = 0i32;
    for piece in &pieces {
        if let VideoPiece::Copy { start_idx, end_idx } = *piece {
            let mut min_c = i32::MAX;
            for sample in &v.samples[start_idx..=end_idx.min(start_idx + 16)] {
                min_c = min_c.min(sample.ctts);
            }
            if min_c != i32::MAX {
                max_delay = max_delay.max(v.samples[start_idx].ctts - min_c);
            }
        }
    }

    // Build unified video OutputSamples
    // Source IDs: 0 = input, (1 = tmp_m4a if !stream_copy_audio), edge_base.. = edge_paths[0..]
    let edge_source_base = if stream_copy_audio { 1 } else { 2 };
    let mut v_samples_out = Vec::new();
    for piece in &pieces {
        match *piece {
            VideoPiece::Copy {
                start_idx,
                end_idx,
                ..
            } => {
                let orig_ctts0 = v.samples[start_idx].ctts;
                for s in &v.samples[start_idx..=end_idx] {
                    v_samples_out.push(OutputSample {
                        source_id: 0,
                        offset: s.offset,
                        size: s.size,
                        delta: s.duration,
                        ctts: max_delay + (s.ctts - orig_ctts0),
                        is_keyframe: s.is_keyframe,
                    });
                }
            }
            VideoPiece::Encode { enc_idx } => {
                let ev = enc_indices[enc_idx].video.as_ref().unwrap();
                let source_id = edge_source_base + enc_idx;
                for s in &ev.samples {
                    v_samples_out.push(OutputSample {
                        source_id,
                        offset: s.offset,
                        size: s.size,
                        delta: s.duration,
                        ctts: max_delay,
                        is_keyframe: s.is_keyframe,
                    });
                }
            }
        }
    }

    if v_samples_out.is_empty() {
        return Ok(false);
    }

    // Build final video stsd_box (merged avcC if both copy & encode exist)
    let has_copy = pieces.iter().any(|p| matches!(p, VideoPiece::Copy { .. }));
    let has_enc = !enc_indices.is_empty();
    let final_stsd = if has_copy && has_enc {
        let Some(enc_avcc) = enc_indices[0].video.as_ref().and_then(|ev| ev.avcc.as_ref()) else {
            crate::log::debug("smart-cut: missing avcC in encoded boundary");
            return Ok(false);
        };
        let merged = merge_avcc(&src_avcc.raw, &enc_avcc.raw)?;
        replace_avcc_in_stsd(&v.stsd_box, &merged)?
    } else if has_enc {
        enc_indices[0].video.as_ref().unwrap().stsd_box.clone()
    } else {
        v.stsd_box.clone()
    };

    let audio_track = if stream_copy_audio {
        let range_pairs: Vec<(f64, f64)> = keep.iter().map(|s| (s.start, s.end)).collect();
        let (a_samples, a_elst) = slice_source_audio_samples(a, &range_pairs);
        OutputAudioTrack {
            timescale: a.timescale,
            stsd_box: a.stsd_box.clone(),
            elst_media_time: a_elst,
            samples: a_samples,
        }
    } else {
        let Some((track, _)) = build_audio_track_from_m4a(&tmp_m4a)? else {
            crate::log::debug("smart-cut: failed to parse smartcut-audio.m4a");
            return Ok(false);
        };
        track
    };

    let video_track = OutputVideoTrack {
        timescale: v.timescale,
        width: v.width,
        height: v.height,
        stsd_box: final_stsd,
        elst_media_time: if max_delay > 0 {
            Some(max_delay as i64)
        } else {
            None
        },
        samples: v_samples_out,
    };

    let mut sources: Vec<&Path> = Vec::with_capacity(edge_source_base + edge_paths.len());
    sources.push(in_path);
    if !stream_copy_audio {
        sources.push(&tmp_m4a);
    }
    for p in &edge_paths {
        sources.push(p.as_path());
    }

    mp4::write_mp4_from_tracks(
        staged_final,
        &sources,
        idx.timescale.max(1000),
        Some(video_track),
        Some(audio_track),
    )?;

    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    const GIB: u64 = 1024 * 1024 * 1024;

    #[test]
    fn schedule_4k_disables_multi_input_batching_and_bounds_workers() {
        let s_j2 = choose_encode_schedule(3840, 2160, 206, 2, 8, Some(15 * GIB));
        assert_eq!(s_j2.batch_size, 1);
        assert_eq!(s_j2.workers, 2);
        assert_eq!(s_j2.threads_per_worker, 4);
        assert_eq!(s_j2.threads_per_input, 2);

        let s_auto = choose_encode_schedule(3840, 2160, 206, 0, 8, Some(15 * GIB));
        assert_eq!(s_auto.batch_size, 1);
        assert_eq!(s_auto.workers, 2);

        let s_low_mem = choose_encode_schedule(3840, 2160, 206, 8, 8, Some(4 * GIB));
        assert_eq!(s_low_mem.batch_size, 1);
        assert_eq!(s_low_mem.workers, 1);

        let s_very_low_mem = choose_encode_schedule(3840, 2160, 206, 4, 8, Some(GIB));
        assert_eq!(s_very_low_mem.batch_size, 1);
        assert_eq!(s_very_low_mem.workers, 1);

        let s_5k = choose_encode_schedule(5120, 2880, 20, 0, 16, Some(32 * GIB));
        assert_eq!(s_5k.batch_size, 1);
        assert_eq!(s_5k.workers, 1);
    }

    #[test]
    fn schedule_scales_batch_size_and_caps_workers_to_batches() {
        let s_1080 = choose_encode_schedule(1920, 1080, 50, 2, 8, Some(15 * GIB));
        assert_eq!(s_1080.batch_size, 2);
        assert_eq!(s_1080.workers, 2);
        assert_eq!(s_1080.threads_per_worker, 2);
        assert_eq!(s_1080.threads_per_input, 2);

        let s_720 = choose_encode_schedule(1280, 720, 50, 2, 8, Some(15 * GIB));
        assert_eq!(s_720.batch_size, 4);
        assert_eq!(s_720.workers, 2);
        assert_eq!(s_720.threads_per_worker, 1);
        assert_eq!(s_720.threads_per_input, 1);

        let s_tiny = choose_encode_schedule(1280, 720, 2, 4, 8, Some(15 * GIB));
        assert_eq!(s_tiny.batch_size, 4);
        assert_eq!(s_tiny.workers, 1);
    }

    #[test]
    fn parse_meminfo_prefers_mem_available_then_total() {
        let sample = "\
MemTotal:       16000000 kB
MemFree:         2000000 kB
MemAvailable:   11000000 kB
";
        assert_eq!(parse_meminfo_available_bytes(sample), Some(11_000_000 * 1024));

        let fallback = "MemTotal:       16000000 kB\n";
        assert_eq!(
            parse_meminfo_available_bytes(fallback),
            Some(16_000_000 * 1024)
        );
        assert_eq!(parse_meminfo_available_bytes("Buffers: 100 kB\n"), None);
    }

    #[test]
    fn boundary_encode_args_places_decoder_threads_before_each_input() {
        let schedule = choose_encode_schedule(3840, 2160, 206, 2, 8, Some(15 * GIB));
        let edge_paths = vec![PathBuf::from("/tmp/edge-0000.mp4")];
        let params = BoundaryEncodeParams {
            input: "/tmp/in.mov",
            edge_paths: &edge_paths,
            frame_dur: 1.0 / 30.0,
            fps: 30.0,
            preset: "veryfast",
            crf: 16,
            timescale: 30000,
            enc_sps_id: 1,
            profile: Some("high"),
            color_args: &[],
            schedule,
        };
        let args = build_boundary_encode_args(&params, &[(0, 10.5, 11.25)]);
        let input_positions: Vec<usize> = args
            .iter()
            .enumerate()
            .filter_map(|(i, a)| (a == "-i").then_some(i))
            .collect();
        assert_eq!(input_positions.len(), 1);
        let i_pos = input_positions[0];
        assert_eq!(&args[i_pos - 4..i_pos], &["-threads", "2", "-ss", "10.500000"]);
        let out_threads_pos = args
            .iter()
            .enumerate()
            .find_map(|(i, a)| (i > i_pos && a == "-threads").then_some(i))
            .expect("output -threads");
        assert_eq!(args[out_threads_pos + 1], "4");
    }

    #[test]
    fn run_bounded_batches_never_exceeds_worker_limit() {
        let items: Vec<usize> = (0..26).collect();
        let active = AtomicUsize::new(0);
        let max_active = AtomicUsize::new(0);
        let completed = AtomicUsize::new(0);
        let first_err = Mutex::new(None);

        run_bounded_batches(&items, 2, &first_err, |_| {
            let now = active.fetch_add(1, Ordering::SeqCst) + 1;
            max_active.fetch_max(now, Ordering::SeqCst);
            std::thread::sleep(Duration::from_millis(5));
            active.fetch_sub(1, Ordering::SeqCst);
            completed.fetch_add(1, Ordering::SeqCst);
            Ok(())
        });

        assert!(first_err.into_inner().unwrap().is_none());
        assert_eq!(completed.load(Ordering::SeqCst), 26);
        assert!(
            max_active.load(Ordering::SeqCst) <= 2,
            "exceeded worker bound: {}",
            max_active.load(Ordering::SeqCst)
        );
    }

    #[test]
    fn run_bounded_batches_stops_after_first_error() {
        let items: Vec<usize> = (0..20).collect();
        let ran = AtomicUsize::new(0);
        let first_err = Mutex::new(None);

        run_bounded_batches(&items, 2, &first_err, |&i| {
            ran.fetch_add(1, Ordering::SeqCst);
            if i == 1 {
                return Err(CoreError::coded("FFMPEG_ERROR", "boom"));
            }
            std::thread::sleep(Duration::from_millis(5));
            Ok(())
        });

        let err = first_err.into_inner().unwrap().expect("expected error");
        assert_eq!(err.code(), "FFMPEG_ERROR");
        assert!(ran.load(Ordering::SeqCst) < 20);
    }
}
