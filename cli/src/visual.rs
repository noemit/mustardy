//! Visual-change scan inside silence ranges — pure pixel diff on tiny raw
//! frames, no model. Where the picture changes mid-pause (scene cut, slide
//! switch, fade/dissolve, screen share kicks in), the change moment is
//! reported so trims split around it instead of cutting through it.

use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Mutex;

use crate::ffmpeg;
use crate::mp4::Mp4Index;
use crate::{CoreResult, SilenceRange};

/// Frames this small make the diff about structure, not sensor noise.
const DIFF_W: u32 = 64;
const DIFF_H: u32 = 36;
const FRAME_BYTES: usize = (DIFF_W * DIFF_H * 3) as usize;
/// A pixel counts as changed when its mean RGB shift passes this (0–255).
const PIXEL_SHIFT: i32 = 40;
/// …and a frame pair counts as a visual change when this fraction of pixels
/// changed. Scene/slide cuts move 40–95%; a talking head leaning stays < 20%.
const CHANGE_FRAC: f64 = 0.28;
/// Shorter pauses can't spare a protected gap and still leave trimmable
/// sides, so there's nothing to scan.
const MIN_SCAN_DUR: f64 = 0.6;
/// Long pauses don't need denser sampling than this.
const MAX_FRAMES_PER_RANGE: usize = 24;
/// Default cap on total pauses scanned on pathological files.
pub const DEFAULT_MAX_RANGES: usize = 1000;

/// Result of a parallel visual-change scan.
#[derive(Debug, Clone)]
pub struct VisualScanResult {
    /// Transition timestamps per input silence range (range-aligned).
    pub times: Vec<Vec<f64>>,
    /// How many ranges were scanned.
    pub scanned: usize,
    /// How many ranges were skipped due to `max_ranges` cap.
    pub truncated: usize,
    /// How many ranges had at least one visual change.
    pub changed_ranges: usize,
}

/// Parallel visual-change scan across up to `jobs` worker threads (0 = auto).
pub fn visual_change_times_parallel<F>(
    input: &str,
    ranges: &[SilenceRange],
    jobs: usize,
    max_ranges: usize,
    on_progress: F,
) -> CoreResult<VisualScanResult>
where
    F: Fn(usize, usize) + Sync,
{
    let total = ranges.len();
    let limit = if max_ranges == 0 {
        total
    } else {
        total.min(max_ranges)
    };
    let truncated = total.saturating_sub(limit);
    let mut out = vec![Vec::new(); total];

    if limit == 0 {
        return Ok(VisualScanResult {
            times: out,
            scanned: 0,
            truncated,
            changed_ranges: 0,
        });
    }

    let mut specs: Vec<(usize, f64, f64, f64)> = Vec::with_capacity(limit);
    let mut skipped_short = 0usize;
    for (idx, r) in ranges.iter().take(limit).enumerate() {
        let dur = r.end - r.start;
        if dur < MIN_SCAN_DUR {
            skipped_short += 1;
            continue;
        }
        let n = ((dur / 0.25).round() as usize).clamp(4, MAX_FRAMES_PER_RANGE);
        let fps = n as f64 / dur;
        specs.push((idx, r.start, r.end, fps));
    }

    if skipped_short > 0 {
        on_progress(skipped_short, limit);
    }
    if specs.is_empty() {
        return Ok(VisualScanResult {
            times: out,
            scanned: limit,
            truncated,
            changed_ranges: 0,
        });
    }

    // Coalesce ranges that share the same GOP or are <= 1.5s apart so the same
    // keyframe span is never decoded twice.
    let keyframes = Mp4Index::parse(Path::new(input))
        .ok()
        .flatten()
        .and_then(|idx| idx.video)
        .map(|v| v.keyframe_times())
        .unwrap_or_default();

    struct CoalescedSpan {
        id: usize,
        start: f64,
        end: f64,
        fps: f64,
        prev_kf: Option<usize>,
        members: Vec<(usize, f64, f64)>,
    }

    let prev_kf_for = |t: f64| -> Option<usize> {
        keyframes
            .iter()
            .rposition(|&k| k <= t + 0.05)
    };

    let mut coalesced: Vec<CoalescedSpan> = Vec::new();
    for (idx, start, end, fps) in specs {
        let pkf = prev_kf_for(start);
        if let Some(last) = coalesced.last_mut() {
            let same_gop = pkf.is_some() && last.prev_kf == pkf;
            let close_gap = start - last.end <= 1.5;
            if (same_gop || close_gap) && (end - last.start) <= 12.0 {
                last.end = last.end.max(end);
                last.fps = last.fps.max(fps).min(6.0);
                last.members.push((idx, start, end));
                continue;
            }
        }
        let id = coalesced.len();
        coalesced.push(CoalescedSpan {
            id,
            start,
            end,
            fps,
            prev_kf: pkf,
            members: vec![(idx, start, end)],
        });
    }

    let workers = if jobs == 0 {
        std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(4)
            .clamp(1, 6)
    } else {
        jobs.clamp(1, 16)
    }
    .min(coalesced.len());

    let span_specs: Vec<(usize, f64, f64, f64)> = coalesced
        .iter()
        .map(|s| (s.id, s.start, s.end, s.fps))
        .collect();

    // Batch up to 12 coalesced spans per FFmpeg process so startup cost is amortized.
    let batch_size = span_specs.len().div_ceil(workers).min(12).max(1);
    let batches: Vec<&[(usize, f64, f64, f64)]> = span_specs.chunks(batch_size).collect();
    let next_batch = AtomicUsize::new(0);
    let done_count = AtomicUsize::new(skipped_short);
    let results: Mutex<Vec<(usize, Vec<f64>)>> = Mutex::new(Vec::with_capacity(limit));

    std::thread::scope(|scope| {
        for _ in 0..workers {
            let next_batch = &next_batch;
            let done_count = &done_count;
            let results = &results;
            let on_progress = &on_progress;
            let batches = &batches;
            let coalesced = &coalesced;
            scope.spawn(move || loop {
                let bi = next_batch.fetch_add(1, Ordering::Relaxed);
                if bi >= batches.len() {
                    break;
                }
                let batch = batches[bi];
                let batch_frames = ffmpeg::extract_ranges_frames_batched(input, batch, DIFF_W, DIFF_H)
                    .unwrap_or_default();
                let mut local_out = Vec::new();
                let mut members_done = 0usize;
                for &(span_id, span_start, _span_end, shared_fps) in batch {
                    let span = &coalesced[span_id];
                    members_done += span.members.len();
                    let bytes = batch_frames
                        .iter()
                        .find(|(i, _)| *i == span_id)
                        .map(|(_, b)| b.as_slice())
                        .unwrap_or(&[]);
                    let total_frames = bytes.len() / FRAME_BYTES;
                    for &(orig_idx, orig_start, orig_end) in &span.members {
                        let f0 = (((orig_start - span_start).max(0.0) * shared_fps).floor() as usize)
                            .min(total_frames);
                        let f1 = (((orig_end - span_start).max(0.0) * shared_fps).ceil() as usize)
                            .min(total_frames);
                        let pts = if f1 > f0 + 1 {
                            detect_change_points_flat(
                                &bytes[f0 * FRAME_BYTES..f1 * FRAME_BYTES],
                                FRAME_BYTES,
                                orig_start,
                                shared_fps,
                            )
                        } else {
                            Vec::new()
                        };
                        local_out.push((orig_idx, pts));
                    }
                }
                if let Ok(mut guard) = results.lock() {
                    guard.extend(local_out);
                }
                let finished = done_count.fetch_add(members_done, Ordering::Relaxed) + members_done;
                on_progress(finished.min(limit), limit);
            });
        }
    });

    let mut changed_ranges = 0usize;
    if let Ok(mut guard) = results.into_inner() {
        for (idx, points) in guard.drain(..) {
            if !points.is_empty() {
                changed_ranges += 1;
            }
            out[idx] = points;
        }
    }

    crate::log::debug(&format!(
        "visual scan ({workers} worker(s)): {changed_ranges}/{limit} quiet stretch(es) change on screen{}",
        if truncated > 0 {
            format!(" ({truncated} skipped past cap)")
        } else {
            String::new()
        }
    ));

    Ok(VisualScanResult {
        times: out,
        scanned: limit,
        truncated,
        changed_ranges,
    })
}

/// Convenience wrapper returning only per-range visual-change timestamps.
pub fn visual_change_times(input: &str, ranges: &[SilenceRange]) -> CoreResult<Vec<Vec<f64>>> {
    Ok(
        visual_change_times_parallel(input, ranges, 0, DEFAULT_MAX_RANGES, |_, _| {})?
            .times,
    )
}

/// Detect both abrupt scene cuts (frame-to-frame) and gradual transitions
/// (dissolves/fades relative to the last stable anchor frame) directly over
/// a flat RGB24 buffer without per-frame allocations.
fn detect_change_points_flat(buf: &[u8], frame_bytes: usize, start: f64, fps: f64) -> Vec<f64> {
    if frame_bytes == 0 || fps <= 0.0 {
        return Vec::new();
    }
    let frame_count = buf.len() / frame_bytes;
    if frame_count < 2 {
        return Vec::new();
    }
    let mut points = Vec::new();
    let mut anchor = &buf[..frame_bytes];
    for i in 1..frame_count {
        let prev = &buf[(i - 1) * frame_bytes..i * frame_bytes];
        let curr = &buf[i * frame_bytes..(i + 1) * frame_bytes];
        let step_diff = changed_frac(prev, curr);
        let anchor_diff = changed_frac(anchor, curr);
        if step_diff > CHANGE_FRAC || anchor_diff > CHANGE_FRAC {
            let t = ((start + (i as f64) / fps) * 100.0).round() / 100.0;
            points.push(t);
            anchor = curr;
        }
    }
    points
}

#[cfg(test)]
fn detect_change_points(frames: &[Vec<u8>], start: f64, fps: f64) -> Vec<f64> {
    if frames.len() < 2 || fps <= 0.0 {
        return Vec::new();
    }
    let mut points = Vec::new();
    let mut anchor = &frames[0];
    for i in 1..frames.len() {
        let step_diff = changed_frac(&frames[i - 1], &frames[i]);
        let anchor_diff = changed_frac(anchor, &frames[i]);
        if step_diff > CHANGE_FRAC || anchor_diff > CHANGE_FRAC {
            let t = ((start + (i as f64) / fps) * 100.0).round() / 100.0;
            points.push(t);
            anchor = &frames[i];
        }
    }
    points
}

/// Fraction of pixels whose mean per-channel shift exceeds PIXEL_SHIFT.
fn changed_frac(a: &[u8], b: &[u8]) -> f64 {
    let px = a.len() / 3;
    if px == 0 || b.len() / 3 != px {
        return 0.0;
    }
    let thresh = PIXEL_SHIFT * 3;
    let mut changed = 0usize;
    for (pa, pb) in a.chunks_exact(3).zip(b.chunks_exact(3)) {
        let d = (pa[0] as i32 - pb[0] as i32).abs()
            + (pa[1] as i32 - pb[1] as i32).abs()
            + (pa[2] as i32 - pb[2] as i32).abs();
        if d > thresh {
            changed += 1;
        }
    }
    changed as f64 / px as f64
}

#[cfg(test)]
mod tests {
    use super::*;

    fn solid_frame(val: u8) -> Vec<u8> {
        vec![val; FRAME_BYTES]
    }

    #[test]
    fn static_frames_produce_no_changes() {
        let frames = vec![solid_frame(50); 6];
        assert!(detect_change_points(&frames, 10.0, 4.0).is_empty());
    }

    #[test]
    fn hard_scene_cut_detected_once() {
        let frames = vec![
            solid_frame(20),
            solid_frame(20),
            solid_frame(200),
            solid_frame(200),
        ];
        let pts = detect_change_points(&frames, 10.0, 4.0);
        assert_eq!(pts.len(), 1);
        assert!((pts[0] - 10.5).abs() < 1e-6);
    }

    #[test]
    fn gradual_fade_detected_via_anchor_frame() {
        // Each step moves by 25 (< PIXEL_SHIFT=40), so pairwise diff would miss it,
        // but total drift from anchor (20 -> 70 -> 95) crosses PIXEL_SHIFT cleanly.
        let frames = vec![
            solid_frame(20),
            solid_frame(45),
            solid_frame(70),
            solid_frame(95),
        ];
        let pts = detect_change_points(&frames, 5.0, 4.0);
        assert!(!pts.is_empty());
    }
}
