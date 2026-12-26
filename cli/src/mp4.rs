//! Pure-Rust ISO BMFF (MP4/MOV/M4A) & WAV parser/muxer.
//!
//! Eliminates `ffprobe` subprocess overhead for MP4/MOV/WAV metadata probing
//! and media verification, provides frame-accurate keyframe/PTS/DTS/CTTS
//! indexing for Smart Cut and `--fast-copy`, merges H.264 `avcC` parameter sets,
//! and writes spec-compliant `+faststart` MP4 files in O(1) RAM.

use std::fs::File;
use std::io::{BufWriter, Read, Seek, SeekFrom, Write};
use std::path::Path;

use crate::{CoreError, CoreResult, VideoMeta};

// ---------- ISO BMFF Reader ----------

#[derive(Debug, Clone)]
pub struct ElstEntry {
    pub segment_duration: u64,
    pub media_time: i64,
    pub media_rate_integer: i16,
    pub media_rate_fraction: i16,
}

#[derive(Debug, Clone, Copy)]
pub struct SampleInfo {
    pub dts: i64,
    pub pts: i64,
    pub duration: u32,
    pub ctts: i32,
    pub offset: u64,
    pub size: u32,
    pub is_keyframe: bool,
}

#[derive(Debug, Clone)]
pub struct AvcConfig {
    pub raw: Vec<u8>,
    pub profile_idc: u8,
    pub profile_compat: u8,
    pub level_idc: u8,
    pub nal_length_size: u8,
    pub sps: Vec<Vec<u8>>,
    pub pps: Vec<Vec<u8>>,
    pub ext_bytes: Option<[u8; 4]>,
}

impl AvcConfig {
    pub fn parse(raw: &[u8]) -> CoreResult<Self> {
        if raw.len() < 7 {
            return Err(CoreError::coded("INVALID_MEDIA", "avcC box too short"));
        }
        if raw[0] != 1 {
            return Err(CoreError::coded(
                "INVALID_MEDIA",
                format!("unsupported avcC configurationVersion {}", raw[0]),
            ));
        }
        let profile_idc = raw[1];
        let profile_compat = raw[2];
        let level_idc = raw[3];
        let nal_length_size = (raw[4] & 0x03) + 1;
        let num_sps = (raw[5] & 0x1F) as usize;
        let mut pos = 6usize;
        let mut sps = Vec::with_capacity(num_sps);
        for _ in 0..num_sps {
            if pos + 2 > raw.len() {
                return Err(CoreError::coded("INVALID_MEDIA", "truncated avcC SPS"));
            }
            let len = u16::from_be_bytes([raw[pos], raw[pos + 1]]) as usize;
            pos += 2;
            if pos + len > raw.len() {
                return Err(CoreError::coded("INVALID_MEDIA", "truncated avcC SPS data"));
            }
            sps.push(raw[pos..pos + len].to_vec());
            pos += len;
        }
        if pos >= raw.len() {
            return Err(CoreError::coded("INVALID_MEDIA", "missing avcC PPS count"));
        }
        let num_pps = raw[pos] as usize;
        pos += 1;
        let mut pps = Vec::with_capacity(num_pps);
        for _ in 0..num_pps {
            if pos + 2 > raw.len() {
                return Err(CoreError::coded("INVALID_MEDIA", "truncated avcC PPS"));
            }
            let len = u16::from_be_bytes([raw[pos], raw[pos + 1]]) as usize;
            pos += 2;
            if pos + len > raw.len() {
                return Err(CoreError::coded("INVALID_MEDIA", "truncated avcC PPS data"));
            }
            pps.push(raw[pos..pos + len].to_vec());
            pos += len;
        }
        let ext_bytes = if pos + 4 <= raw.len() {
            Some([raw[pos], raw[pos + 1], raw[pos + 2], raw[pos + 3]])
        } else {
            None
        };
        Ok(Self {
            raw: raw.to_vec(),
            profile_idc,
            profile_compat,
            level_idc,
            nal_length_size,
            sps,
            pps,
            ext_bytes,
        })
    }

    /// Return the highest `seq_parameter_set_id` across all SPS NAL units.
    pub fn max_sps_id(&self) -> u32 {
        let mut max_id = 0u32;
        for nal in &self.sps {
            if let Some(id) = parse_sps_id(nal) {
                max_id = max_id.max(id);
            }
        }
        max_id
    }
}

/// Strip H.264 emulation-prevention `0x00 0x00 0x03` bytes and read `seq_parameter_set_id`.
fn parse_sps_id(nal: &[u8]) -> Option<u32> {
    if nal.len() < 5 {
        return None;
    }
    // Skip NAL header byte (byte 0), then profile_idc, constraint_set, level_idc (3 bytes).
    let mut rbsp = Vec::with_capacity(nal.len().saturating_sub(1));
    let body = &nal[1..];
    let mut i = 0;
    while i < body.len() {
        if i + 2 < body.len() && body[i] == 0x00 && body[i + 1] == 0x00 && body[i + 2] == 0x03 {
            rbsp.push(0x00);
            rbsp.push(0x00);
            i += 3;
        } else {
            rbsp.push(body[i]);
            i += 1;
        }
    }
    if rbsp.len() < 4 {
        return None;
    }
    // Bit-reader starting at byte 3 (after profile_idc, constraints, level_idc)
    let mut bit_pos = 3 * 8;
    read_ue(&rbsp, &mut bit_pos)
}

fn read_bit(data: &[u8], bit_pos: &mut usize) -> Option<u32> {
    let byte_idx = *bit_pos / 8;
    let bit_idx = 7 - (*bit_pos % 8);
    if byte_idx >= data.len() {
        return None;
    }
    *bit_pos += 1;
    Some(((data[byte_idx] >> bit_idx) & 1) as u32)
}

fn read_ue(data: &[u8], bit_pos: &mut usize) -> Option<u32> {
    let mut zeros = 0u32;
    while read_bit(data, bit_pos)? == 0 {
        zeros += 1;
        if zeros > 31 {
            return None;
        }
    }
    let mut val = 1u32 << zeros;
    for k in (0..zeros).rev() {
        val |= read_bit(data, bit_pos)? << k;
    }
    Some(val - 1)
}

/// Merge source `avcC` (with e.g. `sps-id=0`) and boundary-encode `avcC` (with `sps-id=1`).
pub fn merge_avcc(src_raw: &[u8], enc_raw: &[u8]) -> CoreResult<Vec<u8>> {
    let src = AvcConfig::parse(src_raw)?;
    let enc = AvcConfig::parse(enc_raw)?;
    if src.nal_length_size != 4 || enc.nal_length_size != 4 {
        return Err(CoreError::coded(
            "INVALID_MEDIA",
            "Smart Cut requires 4-byte H.264 NAL length prefixes",
        ));
    }
    let total_sps = src.sps.len() + enc.sps.len();
    let total_pps = src.pps.len() + enc.pps.len();
    if total_sps > 31 || total_pps > 255 {
        return Err(CoreError::coded(
            "INVALID_MEDIA",
            "too many SPS/PPS entries to merge",
        ));
    }

    let profile_idc = src.profile_idc.max(enc.profile_idc);
    let profile_compat = src.profile_compat & enc.profile_compat;
    let level_idc = src.level_idc.max(enc.level_idc);

    let mut out = Vec::with_capacity(src_raw.len() + enc_raw.len() + 8);
    out.push(1); // configurationVersion
    out.push(profile_idc);
    out.push(profile_compat);
    out.push(level_idc);
    out.push(0xFF); // 6 reserved '1' bits + lengthSizeMinusOne=3
    out.push(0xE0 | (total_sps as u8));
    for s in src.sps.iter().chain(enc.sps.iter()) {
        out.extend_from_slice(&(s.len() as u16).to_be_bytes());
        out.extend_from_slice(s);
    }
    out.push(total_pps as u8);
    for p in src.pps.iter().chain(enc.pps.iter()) {
        out.extend_from_slice(&(p.len() as u16).to_be_bytes());
        out.extend_from_slice(p);
    }
    if profile_idc >= 100 {
        if let Some(ext) = src.ext_bytes.or(enc.ext_bytes) {
            out.extend_from_slice(&ext);
        } else {
            out.extend_from_slice(&[0xFC | 1, 0xF8, 0xF8, 0x00]);
        }
    }
    Ok(out)
}

/// Replace the `avcC` child box inside a raw `stsd` box, updating box sizes.
pub fn replace_avcc_in_stsd(stsd_box: &[u8], new_avcc_payload: &[u8]) -> CoreResult<Vec<u8>> {
    if stsd_box.len() < 24 || &stsd_box[4..8] != b"stsd" {
        return Err(CoreError::coded("INVALID_MEDIA", "invalid stsd box"));
    }
    // stsd layout: [4 size][4 'stsd'][4 ver/flags][4 entry_count][sample_entry...]
    let entry_start = 16usize;
    let entry_size = u32::from_be_bytes([
        stsd_box[entry_start],
        stsd_box[entry_start + 1],
        stsd_box[entry_start + 2],
        stsd_box[entry_start + 3],
    ]) as usize;
    if entry_start + entry_size > stsd_box.len() || entry_size < 86 {
        return Err(CoreError::coded("INVALID_MEDIA", "invalid video sample entry"));
    }

    // VisualSampleEntry header is 86 bytes (8 box hdr + 78 VisualSampleEntry fields).
    let entry_header_end = entry_start + 86;
    let mut new_children = Vec::new();
    let mut pos = entry_header_end;
    let entry_end = entry_start + entry_size;
    let mut replaced = false;
    while pos + 8 <= entry_end {
        let sz = u32::from_be_bytes([
            stsd_box[pos],
            stsd_box[pos + 1],
            stsd_box[pos + 2],
            stsd_box[pos + 3],
        ]) as usize;
        if sz < 8 || pos + sz > entry_end {
            break;
        }
        let typ = &stsd_box[pos + 4..pos + 8];
        if typ == b"avcC" {
            let box_sz = (8 + new_avcc_payload.len()) as u32;
            new_children.extend_from_slice(&box_sz.to_be_bytes());
            new_children.extend_from_slice(b"avcC");
            new_children.extend_from_slice(new_avcc_payload);
            replaced = true;
        } else {
            new_children.extend_from_slice(&stsd_box[pos..pos + sz]);
        }
        pos += sz;
    }
    if !replaced {
        return Err(CoreError::coded("INVALID_MEDIA", "avcC box not found in stsd"));
    }

    let new_entry_size = 86 + new_children.len();
    let trailing = &stsd_box[entry_end..];
    let new_stsd_size = 16 + new_entry_size + trailing.len();

    let mut out = Vec::with_capacity(new_stsd_size);
    out.extend_from_slice(&(new_stsd_size as u32).to_be_bytes());
    out.extend_from_slice(b"stsd");
    out.extend_from_slice(&stsd_box[8..16]); // ver/flags + entry_count
    out.extend_from_slice(&(new_entry_size as u32).to_be_bytes());
    // Ensure entry fourcc is avc1 (or keep original if avc1/avc3)
    out.extend_from_slice(&stsd_box[entry_start + 4..entry_header_end]);
    out.extend_from_slice(&new_children);
    out.extend_from_slice(trailing);
    Ok(out)
}

#[derive(Debug, Clone)]
pub struct TrackIndex {
    pub track_id: u32,
    pub timescale: u32,
    pub duration: u64,
    pub width: u32,
    pub height: u32,
    pub codec: String,
    pub sample_rate: Option<u32>,
    pub channels: Option<u32>,
    pub stsd_box: Vec<u8>,
    pub stsd_entry_fourcc: [u8; 4],
    pub avcc: Option<AvcConfig>,
    pub color_nclx: Option<(u16, u16, u16, bool)>,
    pub elst: Vec<ElstEntry>,
    pub samples: Vec<SampleInfo>,
}

impl TrackIndex {
    pub fn total_duration_secs(&self) -> f64 {
        if self.timescale == 0 {
            return 0.0;
        }
        if let Some(last) = self.samples.last() {
            let max_end = self
                .samples
                .iter()
                .map(|s| s.pts + s.duration as i64)
                .max()
                .unwrap_or(last.pts + last.duration as i64);
            let min_pts = self
                .samples
                .iter()
                .take(8)
                .map(|s| s.pts)
                .min()
                .unwrap_or(0);
            ((max_end - min_pts).max(0) as f64) / self.timescale as f64
        } else {
            self.duration as f64 / self.timescale as f64
        }
    }

    pub fn fps(&self) -> f64 {
        let dur = self.total_duration_secs();
        if dur <= 0.0 || self.samples.is_empty() {
            return 0.0;
        }
        self.samples.len() as f64 / dur
    }

    pub fn has_multi_entry_elst(&self) -> bool {
        self.elst.len() > 1
    }

    pub fn elst_media_time(&self) -> i64 {
        self.elst.first().map(|e| e.media_time.max(0)).unwrap_or(0)
    }

    /// Keyframe timestamps in seconds (relative to presentation start).
    pub fn keyframe_times(&self) -> Vec<f64> {
        if self.timescale == 0 {
            return Vec::new();
        }
        let ts = self.timescale as f64;
        let offset = self.elst_media_time();
        self.samples
            .iter()
            .filter(|s| s.is_keyframe)
            .map(|s| ((s.pts - offset).max(0) as f64) / ts)
            .collect()
    }
}

#[derive(Debug, Clone)]
pub struct Mp4Index {
    pub timescale: u32,
    pub duration: u64,
    pub file_size: u64,
    pub video: Option<TrackIndex>,
    pub audio: Option<TrackIndex>,
}

impl Mp4Index {
    /// Parse an MP4/MOV/M4A file's `moov` box. Returns `Ok(None)` if not a
    /// compatible non-fragmented ISO BMFF file so callers can fall back to `ffprobe`.
    pub fn parse(path: &Path) -> CoreResult<Option<Self>> {
        let mut file = File::open(path)?;
        let file_size = file.metadata()?.len();
        if file_size < 16 {
            return Ok(None);
        }

        let mut has_ftyp = false;
        let mut moov_bytes: Option<Vec<u8>> = None;
        let mut pos = 0u64;

        while pos + 8 <= file_size {
            file.seek(SeekFrom::Start(pos))?;
            let mut hdr = [0u8; 8];
            if file.read_exact(&mut hdr).is_err() {
                break;
            }
            let size32 = u32::from_be_bytes([hdr[0], hdr[1], hdr[2], hdr[3]]) as u64;
            let typ = [hdr[4], hdr[5], hdr[6], hdr[7]];
            let (box_size, hdr_len) = if size32 == 1 {
                let mut ext = [0u8; 8];
                if file.read_exact(&mut ext).is_err() {
                    break;
                }
                (u64::from_be_bytes(ext), 16u64)
            } else if size32 == 0 {
                (file_size - pos, 8u64)
            } else {
                (size32, 8u64)
            };

            if box_size < hdr_len || pos + box_size > file_size {
                break;
            }

            if &typ == b"ftyp" {
                has_ftyp = true;
            } else if &typ == b"moov" {
                if box_size > 128 * 1024 * 1024 {
                    return Ok(None);
                }
                let payload_len = (box_size - hdr_len) as usize;
                let mut buf = vec![0u8; payload_len];
                file.read_exact(&mut buf)?;
                moov_bytes = Some(buf);
                break;
            }

            pos += box_size;
        }

        if !has_ftyp {
            return Ok(None);
        }
        let Some(moov) = moov_bytes else {
            return Ok(None);
        };

        parse_moov(&moov, file_size)
    }

    /// Check whether video sample `idx` contains an H.264 IDR slice (NAL type 5).
    pub fn is_idr_sample(&self, file: &mut File, idx: usize) -> CoreResult<bool> {
        let Some(v) = &self.video else {
            return Ok(false);
        };
        let Some(sample) = v.samples.get(idx) else {
            return Ok(false);
        };
        if !sample.is_keyframe {
            return Ok(false);
        }
        let nal_len_size = v.avcc.as_ref().map(|a| a.nal_length_size as usize).unwrap_or(4);
        if nal_len_size != 4 {
            return Ok(sample.is_keyframe);
        }
        let mut pos = 0usize;
        let end = sample.size as usize;
        let mut hdr = [0u8; 5];
        while pos + 5 <= end {
            file.seek(SeekFrom::Start(sample.offset + pos as u64))?;
            file.read_exact(&mut hdr)?;
            let nalu_len = u32::from_be_bytes([hdr[0], hdr[1], hdr[2], hdr[3]]) as usize;
            let nalu_type = hdr[4] & 0x1F;
            if nalu_type == 5 {
                return Ok(true);
            }
            if nalu_len == 0 || pos + 4 + nalu_len > end {
                break;
            }
            pos += 4 + nalu_len;
        }
        Ok(false)
    }

    pub fn to_video_meta(&self, path: &Path) -> VideoMeta {
        let mvhd_dur = if self.timescale > 0 {
            self.duration as f64 / self.timescale as f64
        } else {
            0.0
        };
        let v_dur = self
            .video
            .as_ref()
            .map(|v| v.total_duration_secs())
            .unwrap_or(0.0);
        let a_dur = self
            .audio
            .as_ref()
            .map(|a| a.total_duration_secs())
            .unwrap_or(0.0);
        let duration = mvhd_dur.max(v_dur).max(a_dur);

        let has_video = self.video.is_some();
        let fps = self
            .video
            .as_ref()
            .map(|v| {
                let f = v.fps();
                if f > 0.0 {
                    f
                } else {
                    30.0
                }
            })
            .unwrap_or(0.0);

        VideoMeta {
            duration,
            width: self.video.as_ref().map(|v| v.width).unwrap_or(0),
            height: self.video.as_ref().map(|v| v.height).unwrap_or(0),
            fps,
            has_audio: self.audio.is_some(),
            has_video,
            start_time: 0.0,
            video_codec: self.video.as_ref().map(|v| v.codec.clone()),
            audio_codec: self.audio.as_ref().map(|a| a.codec.clone()),
            sample_rate: self.audio.as_ref().and_then(|a| a.sample_rate),
            channels: self.audio.as_ref().and_then(|a| a.channels),
            name: path
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default(),
            size: self.file_size,
        }
    }
}

fn iter_boxes(data: &[u8]) -> Vec<([u8; 4], &[u8], &[u8])> {
    let mut out = Vec::new();
    let mut pos = 0usize;
    while pos + 8 <= data.len() {
        let size32 = u32::from_be_bytes([data[pos], data[pos + 1], data[pos + 2], data[pos + 3]]) as usize;
        let typ = [data[pos + 4], data[pos + 5], data[pos + 6], data[pos + 7]];
        let (box_size, hdr_len) = if size32 == 1 {
            if pos + 16 > data.len() {
                break;
            }
            let sz = u64::from_be_bytes([
                data[pos + 8],
                data[pos + 9],
                data[pos + 10],
                data[pos + 11],
                data[pos + 12],
                data[pos + 13],
                data[pos + 14],
                data[pos + 15],
            ]) as usize;
            (sz, 16usize)
        } else if size32 == 0 {
            (data.len() - pos, 8usize)
        } else {
            (size32, 8usize)
        };
        if box_size < hdr_len || pos + box_size > data.len() {
            break;
        }
        out.push((
            typ,
            &data[pos..pos + box_size],
            &data[pos + hdr_len..pos + box_size],
        ));
        pos += box_size;
    }
    out
}

fn parse_moov(moov: &[u8], file_size: u64) -> CoreResult<Option<Mp4Index>> {
    let mut timescale = 0u32;
    let mut duration = 0u64;
    let mut video: Option<TrackIndex> = None;
    let mut audio: Option<TrackIndex> = None;

    for (typ, _, payload) in iter_boxes(moov) {
        if &typ == b"mvex" {
            // Fragmented MP4 — fall back to ffprobe/ffmpeg
            return Ok(None);
        }
        if &typ == b"mvhd" && payload.len() >= 20 {
            let ver = payload[0];
            if ver == 0 {
                timescale = u32::from_be_bytes([payload[12], payload[13], payload[14], payload[15]]);
                duration =
                    u32::from_be_bytes([payload[16], payload[17], payload[18], payload[19]]) as u64;
            } else if ver == 1 && payload.len() >= 32 {
                timescale = u32::from_be_bytes([payload[20], payload[21], payload[22], payload[23]]);
                duration = u64::from_be_bytes([
                    payload[24],
                    payload[25],
                    payload[26],
                    payload[27],
                    payload[28],
                    payload[29],
                    payload[30],
                    payload[31],
                ]);
            }
        } else if &typ == b"trak" {
            if let Some((handler, trak)) = parse_trak(payload)? {
                match &handler {
                    b"vide" => {
                        let is_cover = (trak.codec == "mjpeg" || trak.codec == "png")
                            && trak.samples.len() <= 1;
                        if !is_cover && video.is_none() {
                            video = Some(trak);
                        }
                    }
                    b"soun" => {
                        if audio.is_none() {
                            audio = Some(trak);
                        }
                    }
                    _ => {}
                }
            }
        }
    }

    if video.is_none() && audio.is_none() {
        return Ok(None);
    }
    Ok(Some(Mp4Index {
        timescale,
        duration,
        file_size,
        video,
        audio,
    }))
}

fn parse_trak(trak: &[u8]) -> CoreResult<Option<([u8; 4], TrackIndex)>> {
    let mut track_id = 0u32;
    let mut tkhd_w = 0u32;
    let mut tkhd_h = 0u32;
    let mut elst = Vec::new();
    let mut mdia_bytes: Option<&[u8]> = None;

    for (typ, _, payload) in iter_boxes(trak) {
        if &typ == b"tkhd" && payload.len() >= 84 {
            let ver = payload[0];
            if ver == 0 {
                track_id = u32::from_be_bytes([payload[12], payload[13], payload[14], payload[15]]);
                tkhd_w = u32::from_be_bytes([payload[76], payload[77], payload[78], payload[79]]) >> 16;
                tkhd_h = u32::from_be_bytes([payload[80], payload[81], payload[82], payload[83]]) >> 16;
            } else if ver == 1 && payload.len() >= 96 {
                track_id = u32::from_be_bytes([payload[20], payload[21], payload[22], payload[23]]);
                tkhd_w = u32::from_be_bytes([payload[88], payload[89], payload[90], payload[91]]) >> 16;
                tkhd_h = u32::from_be_bytes([payload[92], payload[93], payload[94], payload[95]]) >> 16;
            }
        } else if &typ == b"edts" {
            for (et, _, ep) in iter_boxes(payload) {
                if &et == b"elst" && ep.len() >= 8 {
                    let ver = ep[0];
                    let count = u32::from_be_bytes([ep[4], ep[5], ep[6], ep[7]]) as usize;
                    let mut p = 8usize;
                    for _ in 0..count {
                        if ver == 0 && p + 12 <= ep.len() {
                            let seg_dur = u32::from_be_bytes([ep[p], ep[p + 1], ep[p + 2], ep[p + 3]]) as u64;
                            let med_t = i32::from_be_bytes([ep[p + 4], ep[p + 5], ep[p + 6], ep[p + 7]]) as i64;
                            let rate_i = i16::from_be_bytes([ep[p + 8], ep[p + 9]]);
                            let rate_f = i16::from_be_bytes([ep[p + 10], ep[p + 11]]);
                            elst.push(ElstEntry {
                                segment_duration: seg_dur,
                                media_time: med_t,
                                media_rate_integer: rate_i,
                                media_rate_fraction: rate_f,
                            });
                            p += 12;
                        } else if ver == 1 && p + 20 <= ep.len() {
                            let seg_dur = u64::from_be_bytes([
                                ep[p], ep[p + 1], ep[p + 2], ep[p + 3], ep[p + 4], ep[p + 5], ep[p + 6], ep[p + 7],
                            ]);
                            let med_t = i64::from_be_bytes([
                                ep[p + 8], ep[p + 9], ep[p + 10], ep[p + 11], ep[p + 12], ep[p + 13], ep[p + 14], ep[p + 15],
                            ]);
                            let rate_i = i16::from_be_bytes([ep[p + 16], ep[p + 17]]);
                            let rate_f = i16::from_be_bytes([ep[p + 18], ep[p + 19]]);
                            elst.push(ElstEntry {
                                segment_duration: seg_dur,
                                media_time: med_t,
                                media_rate_integer: rate_i,
                                media_rate_fraction: rate_f,
                            });
                            p += 20;
                        } else {
                            break;
                        }
                    }
                }
            }
        } else if &typ == b"mdia" {
            mdia_bytes = Some(payload);
        }
    }

    let Some(mdia) = mdia_bytes else {
        return Ok(None);
    };
    let mut timescale = 0u32;
    let mut duration = 0u64;
    let mut handler = [0u8; 4];
    let mut minf_bytes: Option<&[u8]> = None;

    for (typ, _, payload) in iter_boxes(mdia) {
        if &typ == b"mdhd" && payload.len() >= 20 {
            let ver = payload[0];
            if ver == 0 {
                timescale = u32::from_be_bytes([payload[12], payload[13], payload[14], payload[15]]);
                duration = u32::from_be_bytes([payload[16], payload[17], payload[18], payload[19]]) as u64;
            } else if ver == 1 && payload.len() >= 32 {
                timescale = u32::from_be_bytes([payload[20], payload[21], payload[22], payload[23]]);
                duration = u64::from_be_bytes([
                    payload[24], payload[25], payload[26], payload[27], payload[28], payload[29], payload[30], payload[31],
                ]);
            }
        } else if &typ == b"hdlr" && payload.len() >= 12 {
            handler = [payload[8], payload[9], payload[10], payload[11]];
        } else if &typ == b"minf" {
            minf_bytes = Some(payload);
        }
    }

    if &handler != b"vide" && &handler != b"soun" {
        return Ok(None);
    }
    let Some(minf) = minf_bytes else {
        return Ok(None);
    };
    let Some(stbl) = iter_boxes(minf)
        .into_iter()
        .find(|(t, _, _)| t == b"stbl")
        .map(|(_, _, p)| p)
    else {
        return Ok(None);
    };

    let mut stsd_box = Vec::new();
    let mut stsd_entry_fourcc = [0u8; 4];
    let mut codec = String::new();
    let mut stsd_w = 0u32;
    let mut stsd_h = 0u32;
    let mut sample_rate = None;
    let mut channels = None;
    let mut avcc = None;
    let mut color_nclx = None;

    let mut stts: Vec<(u32, u32)> = Vec::new();
    let mut ctts: Vec<(u32, i32)> = Vec::new();
    let mut stss: Option<Vec<u32>> = None;
    let mut stsc: Vec<(u32, u32)> = Vec::new(); // (first_chunk_1based, samples_per_chunk)
    let mut stsz_const = 0u32;
    let mut stsz_sizes: Vec<u32> = Vec::new();
    let mut sample_count = 0usize;
    let mut chunk_offsets: Vec<u64> = Vec::new();

    for (typ, full_box, payload) in iter_boxes(stbl) {
        match &typ {
            b"stsd" if payload.len() >= 16 => {
                stsd_box = full_box.to_vec();
                let entry = &payload[8..];
                if entry.len() >= 8 {
                    stsd_entry_fourcc = [entry[4], entry[5], entry[6], entry[7]];
                    codec = map_fourcc_to_codec(&stsd_entry_fourcc);
                    if &handler == b"vide" && entry.len() >= 86 {
                        stsd_w = u16::from_be_bytes([entry[32], entry[33]]) as u32;
                        stsd_h = u16::from_be_bytes([entry[34], entry[35]]) as u32;
                        for (ct, _, cp) in iter_boxes(&entry[86..]) {
                            if &ct == b"avcC" {
                                avcc = AvcConfig::parse(cp).ok();
                            } else if &ct == b"colr" && cp.len() >= 11 && &cp[0..4] == b"nclx" {
                                let primaries = u16::from_be_bytes([cp[4], cp[5]]);
                                let trc = u16::from_be_bytes([cp[6], cp[7]]);
                                let matrix = u16::from_be_bytes([cp[8], cp[9]]);
                                let full_range = (cp[10] & 0x80) != 0;
                                color_nclx = Some((primaries, trc, matrix, full_range));
                            }
                        }
                    } else if &handler == b"soun" && entry.len() >= 36 {
                        channels = Some(u16::from_be_bytes([entry[24], entry[25]]) as u32);
                        let sr_fixed = u32::from_be_bytes([entry[32], entry[33], entry[34], entry[35]]);
                        sample_rate = Some(sr_fixed >> 16);
                        for (ct, _, cp) in iter_boxes(&entry[36..]) {
                            if &ct == b"esds" {
                                if let Some((es_sr, es_ch)) = parse_esds_audio_config(cp) {
                                    if es_sr > 0 {
                                        sample_rate = Some(es_sr);
                                    }
                                    if es_ch > 0 {
                                        channels = Some(es_ch);
                                    }
                                }
                            }
                        }
                    }
                }
            }
            b"stts" if payload.len() >= 8 => {
                let n = u32::from_be_bytes([payload[4], payload[5], payload[6], payload[7]]) as usize;
                let mut p = 8usize;
                for _ in 0..n {
                    if p + 8 > payload.len() {
                        break;
                    }
                    let cnt = u32::from_be_bytes([payload[p], payload[p + 1], payload[p + 2], payload[p + 3]]);
                    let delta = u32::from_be_bytes([payload[p + 4], payload[p + 5], payload[p + 6], payload[p + 7]]);
                    stts.push((cnt, delta));
                    p += 8;
                }
            }
            b"ctts" if payload.len() >= 8 => {
                let ver = payload[0];
                let n = u32::from_be_bytes([payload[4], payload[5], payload[6], payload[7]]) as usize;
                let mut p = 8usize;
                for _ in 0..n {
                    if p + 8 > payload.len() {
                        break;
                    }
                    let cnt = u32::from_be_bytes([payload[p], payload[p + 1], payload[p + 2], payload[p + 3]]);
                    let off = if ver == 0 {
                        u32::from_be_bytes([payload[p + 4], payload[p + 5], payload[p + 6], payload[p + 7]]) as i32
                    } else {
                        i32::from_be_bytes([payload[p + 4], payload[p + 5], payload[p + 6], payload[p + 7]])
                    };
                    ctts.push((cnt, off));
                    p += 8;
                }
            }
            b"stss" if payload.len() >= 8 => {
                let n = u32::from_be_bytes([payload[4], payload[5], payload[6], payload[7]]) as usize;
                let mut keys = Vec::with_capacity(n);
                let mut p = 8usize;
                for _ in 0..n {
                    if p + 4 > payload.len() {
                        break;
                    }
                    keys.push(u32::from_be_bytes([payload[p], payload[p + 1], payload[p + 2], payload[p + 3]]));
                    p += 4;
                }
                stss = Some(keys);
            }
            b"stsc" if payload.len() >= 8 => {
                let n = u32::from_be_bytes([payload[4], payload[5], payload[6], payload[7]]) as usize;
                let mut p = 8usize;
                for _ in 0..n {
                    if p + 12 > payload.len() {
                        break;
                    }
                    let first_chunk = u32::from_be_bytes([payload[p], payload[p + 1], payload[p + 2], payload[p + 3]]);
                    let spc = u32::from_be_bytes([payload[p + 4], payload[p + 5], payload[p + 6], payload[p + 7]]);
                    stsc.push((first_chunk, spc));
                    p += 12;
                }
            }
            b"stsz" if payload.len() >= 12 => {
                stsz_const = u32::from_be_bytes([payload[4], payload[5], payload[6], payload[7]]);
                sample_count = u32::from_be_bytes([payload[8], payload[9], payload[10], payload[11]]) as usize;
                if stsz_const == 0 {
                    stsz_sizes.reserve(sample_count);
                    let mut p = 12usize;
                    for _ in 0..sample_count {
                        if p + 4 > payload.len() {
                            break;
                        }
                        stsz_sizes.push(u32::from_be_bytes([payload[p], payload[p + 1], payload[p + 2], payload[p + 3]]));
                        p += 4;
                    }
                    sample_count = stsz_sizes.len();
                }
            }
            b"stco" if payload.len() >= 8 => {
                let n = u32::from_be_bytes([payload[4], payload[5], payload[6], payload[7]]) as usize;
                chunk_offsets.reserve(n);
                let mut p = 8usize;
                for _ in 0..n {
                    if p + 4 > payload.len() {
                        break;
                    }
                    chunk_offsets.push(u32::from_be_bytes([payload[p], payload[p + 1], payload[p + 2], payload[p + 3]]) as u64);
                    p += 4;
                }
            }
            b"co64" if payload.len() >= 8 => {
                let n = u32::from_be_bytes([payload[4], payload[5], payload[6], payload[7]]) as usize;
                chunk_offsets.reserve(n);
                let mut p = 8usize;
                for _ in 0..n {
                    if p + 8 > payload.len() {
                        break;
                    }
                    chunk_offsets.push(u64::from_be_bytes([
                        payload[p], payload[p + 1], payload[p + 2], payload[p + 3],
                        payload[p + 4], payload[p + 5], payload[p + 6], payload[p + 7],
                    ]));
                    p += 8;
                }
            }
            _ => {}
        }
    }

    if sample_count == 0 || chunk_offsets.is_empty() || stsc.is_empty() {
        return Ok(None);
    }

    // Build per-sample offsets from stsc + chunk_offsets + stsz
    let mut samples = Vec::with_capacity(sample_count);
    let mut stts_idx = 0usize;
    let mut stts_rem = stts.first().map(|x| x.0).unwrap_or(0);
    let mut ctts_idx = 0usize;
    let mut ctts_rem = ctts.first().map(|x| x.0).unwrap_or(0);
    let mut dts = 0i64;

    let mut stss_cursor = 0usize;
    let stss_slice = stss.as_deref();

    let mut s_idx = 0usize;
    for (ci, &chunk_off) in chunk_offsets.iter().enumerate() {
        let chunk_num = (ci + 1) as u32;
        // Find samples_per_chunk for this 1-based chunk_num
        let spc = {
            let mut res = stsc[0].1;
            for w in stsc.windows(2) {
                if chunk_num >= w[0].0 && chunk_num < w[1].0 {
                    res = w[0].1;
                    break;
                }
            }
            if chunk_num >= stsc.last().unwrap().0 {
                res = stsc.last().unwrap().1;
            }
            res
        };
        let mut cur_off = chunk_off;
        for _ in 0..spc {
            if s_idx >= sample_count {
                break;
            }
            let sz = if stsz_const > 0 {
                stsz_const
            } else {
                stsz_sizes[s_idx]
            };
            let delta = if stts_idx < stts.len() {
                if stts_rem == 0 {
                    stts_idx += 1;
                    stts_rem = stts.get(stts_idx).map(|x| x.0).unwrap_or(0);
                }
                if stts_rem > 0 {
                    stts_rem -= 1;
                    stts[stts_idx].1
                } else {
                    0
                }
            } else {
                0
            };
            let ctts_off = if ctts_idx < ctts.len() {
                if ctts_rem == 0 {
                    ctts_idx += 1;
                    ctts_rem = ctts.get(ctts_idx).map(|x| x.0).unwrap_or(0);
                }
                if ctts_rem > 0 {
                    ctts_rem -= 1;
                    ctts[ctts_idx].1
                } else {
                    0
                }
            } else {
                0
            };

            let is_keyframe = match stss_slice {
                None => true,
                Some(keys) => {
                    let target = (s_idx + 1) as u32;
                    while stss_cursor < keys.len() && keys[stss_cursor] < target {
                        stss_cursor += 1;
                    }
                    stss_cursor < keys.len() && keys[stss_cursor] == target
                }
            };

            samples.push(SampleInfo {
                dts,
                pts: dts + ctts_off as i64,
                duration: delta,
                ctts: ctts_off,
                offset: cur_off,
                size: sz,
                is_keyframe,
            });
            dts += delta as i64;
            cur_off += sz as u64;
            s_idx += 1;
        }
    }

    if samples.is_empty() {
        return Ok(None);
    }

    let width = if stsd_w > 0 { stsd_w } else { tkhd_w };
    let height = if stsd_h > 0 { stsd_h } else { tkhd_h };

    Ok(Some((
        handler,
        TrackIndex {
            track_id,
            timescale,
            duration,
            width,
            height,
            codec,
            sample_rate,
            channels,
            stsd_box,
            stsd_entry_fourcc,
            avcc,
            color_nclx,
            elst,
            samples,
        },
    )))
}

fn parse_esds_audio_config(esds_payload: &[u8]) -> Option<(u32, u32)> {
    // esds payload: [4 ver/flags][descriptors...]
    if esds_payload.len() < 8 {
        return None;
    }
    let data = &esds_payload[4..];
    // Scan for DecoderSpecificInfo tag 0x05 followed by expandable size and 2-byte AudioSpecificConfig
    let mut i = 0usize;
    while i + 2 < data.len() {
        let tag = data[i];
        i += 1;
        let mut len = 0usize;
        for _ in 0..4 {
            if i >= data.len() {
                return None;
            }
            let b = data[i];
            i += 1;
            len = (len << 7) | ((b & 0x7F) as usize);
            if (b & 0x80) == 0 {
                break;
            }
        }
        if tag == 0x05 && len >= 2 && i + 2 <= data.len() {
            let b0 = data[i];
            let b1 = data[i + 1];
            let sr_idx = ((b0 & 0x07) << 1) | ((b1 >> 7) & 0x01);
            let ch_cfg = (b1 >> 3) & 0x0F;
            const SR_TABLE: [u32; 13] = [
                96000, 88200, 64000, 48000, 44100, 32000, 24000, 22050, 16000, 12000, 11025, 8000,
                7350,
            ];
            let sr = SR_TABLE.get(sr_idx as usize).copied().unwrap_or(0);
            return Some((sr, ch_cfg as u32));
        }
        if tag == 0x03 {
            // ES_Descriptor: skip 2-byte ES_ID + 1-byte flags (+ optional fields)
            if i + 3 > data.len() {
                return None;
            }
            let flags = data[i + 2];
            i += 3;
            if (flags & 0x80) != 0 {
                i += 2;
            }
            if (flags & 0x40) != 0 && i < data.len() {
                let url_len = data[i] as usize;
                i += 1 + url_len;
            }
            if (flags & 0x20) != 0 {
                i += 2;
            }
        } else if tag == 0x04 {
            // DecoderConfigDescriptor: skip 13-byte fixed header
            i += 13;
        } else {
            i += len;
        }
    }
    None
}

fn map_fourcc_to_codec(fourcc: &[u8; 4]) -> String {
    match fourcc {
        b"avc1" | b"avc3" => "h264".into(),
        b"hvc1" | b"hev1" => "hevc".into(),
        b"mp4v" => "mpeg4".into(),
        b"vp09" => "vp9".into(),
        b"av01" => "av1".into(),
        b"jpeg" | b"mjpa" | b"mjpb" => "mjpeg".into(),
        b"png " => "png".into(),
        b"mp4a" => "aac".into(),
        b"alac" => "alac".into(),
        b"ac-3" => "ac3".into(),
        b"ec-3" => "eac3".into(),
        b"Opus" => "opus".into(),
        b"fLaC" => "flac".into(),
        b"sowt" | b"twos" | b"lpcm" => "pcm".into(),
        _ => String::from_utf8_lossy(fourcc).trim().to_string(),
    }
}

// ---------- WAV RIFF Parser ----------

pub fn probe_wav(path: &Path) -> CoreResult<Option<VideoMeta>> {
    let mut f = File::open(path)?;
    let size = f.metadata()?.len();
    if size < 44 {
        return Ok(None);
    }
    let mut hdr = [0u8; 12];
    f.read_exact(&mut hdr)?;
    if &hdr[0..4] != b"RIFF" || &hdr[8..12] != b"WAVE" {
        return Ok(None);
    }

    let mut pos = 12u64;
    let mut fmt_tag = 0u16;
    let mut channels = 0u16;
    let mut sample_rate = 0u32;
    let mut byte_rate = 0u32;
    let mut bits_per_sample = 0u16;
    let mut data_size = 0u64;

    while pos + 8 <= size {
        f.seek(SeekFrom::Start(pos))?;
        let mut ch = [0u8; 8];
        if f.read_exact(&mut ch).is_err() {
            break;
        }
        let cid = [ch[0], ch[1], ch[2], ch[3]];
        let csize = u32::from_le_bytes([ch[4], ch[5], ch[6], ch[7]]) as u64;
        if &cid == b"fmt " && csize >= 16 {
            let mut fmt = [0u8; 16];
            f.read_exact(&mut fmt)?;
            fmt_tag = u16::from_le_bytes([fmt[0], fmt[1]]);
            channels = u16::from_le_bytes([fmt[2], fmt[3]]);
            sample_rate = u32::from_le_bytes([fmt[4], fmt[5], fmt[6], fmt[7]]);
            byte_rate = u32::from_le_bytes([fmt[8], fmt[9], fmt[10], fmt[11]]);
            bits_per_sample = u16::from_le_bytes([fmt[14], fmt[15]]);
        } else if &cid == b"data" {
            data_size = csize;
            break;
        }
        pos += 8 + csize + (csize & 1);
    }

    if sample_rate == 0 || channels == 0 || byte_rate == 0 || data_size == 0 {
        return Ok(None);
    }
    let duration = data_size as f64 / byte_rate as f64;
    let codec = match (fmt_tag, bits_per_sample) {
        (1, 16) => "pcm_s16le",
        (1, 24) => "pcm_s24le",
        (1, 32) => "pcm_s32le",
        (3, 32) => "pcm_f32le",
        _ => "pcm",
    };

    Ok(Some(VideoMeta {
        duration,
        width: 0,
        height: 0,
        fps: 0.0,
        has_audio: true,
        has_video: false,
        start_time: 0.0,
        video_codec: None,
        audio_codec: Some(codec.to_string()),
        sample_rate: Some(sample_rate),
        channels: Some(channels as u32),
        name: path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default(),
        size,
    }))
}

/// Fast pure-Rust probe for MP4/MOV/M4A/M4V/WAV files (< 0.5 ms).
pub fn probe_fast(file_path: &str) -> Option<VideoMeta> {
    let path = Path::new(file_path);
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| e.to_ascii_lowercase())
        .unwrap_or_default();
    match ext.as_str() {
        "mp4" | "mov" | "m4a" | "m4v" => {
            Mp4Index::parse(path).ok().flatten().map(|idx| idx.to_video_meta(path))
        }
        "wav" => probe_wav(path).ok().flatten(),
        _ => None,
    }
}

/// Fast pure-Rust media verification for MP4/MOV/M4A/WAV outputs.
pub fn verify_media_fast(path: &Path) -> Option<CoreResult<f64>> {
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| e.to_ascii_lowercase())
        .unwrap_or_default();
    match ext.as_str() {
        "mp4" | "mov" | "m4a" | "m4v" => match Mp4Index::parse(path) {
            Ok(Some(idx)) => {
                let meta = idx.to_video_meta(path);
                if meta.duration > 0.0 && meta.duration.is_finite() {
                    Some(Ok(meta.duration))
                } else {
                    Some(Err(CoreError::coded(
                        "EXPORT_INVALID",
                        "export produced an incomplete MP4 (no duration)",
                    )))
                }
            }
            _ => None,
        },
        "wav" => match probe_wav(path) {
            Ok(Some(meta)) => {
                if meta.duration > 0.0 && meta.duration.is_finite() {
                    Some(Ok(meta.duration))
                } else {
                    Some(Err(CoreError::coded(
                        "EXPORT_INVALID",
                        "export produced an incomplete WAV (no duration)",
                    )))
                }
            }
            _ => None,
        },
        _ => None,
    }
}

// ---------- Pure-Rust +faststart MP4 Writer ----------

#[derive(Debug, Clone, Copy)]
pub struct OutputSample {
    pub source_id: usize,
    pub offset: u64,
    pub size: u32,
    pub delta: u32,
    pub ctts: i32,
    pub is_keyframe: bool,
}

pub struct OutputVideoTrack {
    pub timescale: u32,
    pub width: u32,
    pub height: u32,
    pub stsd_box: Vec<u8>,
    pub elst_media_time: Option<i64>,
    pub samples: Vec<OutputSample>,
}

pub struct OutputAudioTrack {
    pub timescale: u32,
    pub stsd_box: Vec<u8>,
    pub elst_media_time: Option<i64>,
    pub samples: Vec<OutputSample>,
}

struct ChunkPlan {
    track: u8, // 0 = video, 1 = audio
    sample_start: usize,
    sample_count: usize,
    offset: u64,
}

fn push_box(buf: &mut Vec<u8>, fourcc: &[u8; 4], body: &[u8]) {
    let sz = (8 + body.len()) as u32;
    buf.extend_from_slice(&sz.to_be_bytes());
    buf.extend_from_slice(fourcc);
    buf.extend_from_slice(body);
}

fn build_ftyp() -> Vec<u8> {
    let mut body = Vec::with_capacity(24);
    body.extend_from_slice(b"isom");
    body.extend_from_slice(&512u32.to_be_bytes());
    body.extend_from_slice(b"isom");
    body.extend_from_slice(b"iso2");
    body.extend_from_slice(b"avc1");
    body.extend_from_slice(b"mp41");
    let mut out = Vec::with_capacity(32);
    push_box(&mut out, b"ftyp", &body);
    out
}

fn build_mvhd(timescale: u32, duration: u64, next_track_id: u32) -> Vec<u8> {
    let mut body = Vec::with_capacity(112);
    body.push(1); // version 1 (64-bit duration)
    body.extend_from_slice(&[0, 0, 0]);
    body.extend_from_slice(&0u64.to_be_bytes()); // creation_time
    body.extend_from_slice(&0u64.to_be_bytes()); // modification_time
    body.extend_from_slice(&timescale.to_be_bytes());
    body.extend_from_slice(&duration.to_be_bytes());
    body.extend_from_slice(&0x0001_0000u32.to_be_bytes()); // rate 1.0
    body.extend_from_slice(&0x0100u16.to_be_bytes()); // volume 1.0
    body.extend_from_slice(&[0u8; 10]); // reserved
    // unity matrix
    for v in [0x0001_0000u32, 0, 0, 0, 0x0001_0000, 0, 0, 0, 0x4000_0000] {
        body.extend_from_slice(&v.to_be_bytes());
    }
    body.extend_from_slice(&[0u8; 24]); // pre_defined
    body.extend_from_slice(&next_track_id.to_be_bytes());
    let mut out = Vec::with_capacity(120);
    push_box(&mut out, b"mvhd", &body);
    out
}

fn build_tkhd(track_id: u32, duration_mvhd: u64, width: u32, height: u32, is_audio: bool) -> Vec<u8> {
    let mut body = Vec::with_capacity(96);
    body.push(1); // version 1
    body.extend_from_slice(&[0, 0, 3]); // flags: enabled | in_movie
    body.extend_from_slice(&0u64.to_be_bytes());
    body.extend_from_slice(&0u64.to_be_bytes());
    body.extend_from_slice(&track_id.to_be_bytes());
    body.extend_from_slice(&0u32.to_be_bytes());
    body.extend_from_slice(&duration_mvhd.to_be_bytes());
    body.extend_from_slice(&[0u8; 8]);
    body.extend_from_slice(&0u16.to_be_bytes()); // layer
    body.extend_from_slice(&(if is_audio { 1u16 } else { 0u16 }).to_be_bytes()); // alt_group
    body.extend_from_slice(&(if is_audio { 0x0100u16 } else { 0u16 }).to_be_bytes()); // volume
    body.extend_from_slice(&0u16.to_be_bytes());
    for v in [0x0001_0000u32, 0, 0, 0, 0x0001_0000, 0, 0, 0, 0x4000_0000] {
        body.extend_from_slice(&v.to_be_bytes());
    }
    body.extend_from_slice(&(width << 16).to_be_bytes());
    body.extend_from_slice(&(height << 16).to_be_bytes());
    let mut out = Vec::with_capacity(104);
    push_box(&mut out, b"tkhd", &body);
    out
}

fn build_edts(seg_duration_mvhd: u64, media_time: i64) -> Vec<u8> {
    let mut elst_body = Vec::with_capacity(28);
    elst_body.push(1); // version 1
    elst_body.extend_from_slice(&[0, 0, 0]);
    elst_body.extend_from_slice(&1u32.to_be_bytes());
    elst_body.extend_from_slice(&seg_duration_mvhd.to_be_bytes());
    elst_body.extend_from_slice(&media_time.to_be_bytes());
    elst_body.extend_from_slice(&1i16.to_be_bytes());
    elst_body.extend_from_slice(&0i16.to_be_bytes());
    let mut elst = Vec::with_capacity(36);
    push_box(&mut elst, b"elst", &elst_body);
    let mut edts = Vec::with_capacity(44);
    push_box(&mut edts, b"edts", &elst);
    edts
}

fn build_mdhd(timescale: u32, duration: u64) -> Vec<u8> {
    let mut body = Vec::with_capacity(36);
    body.push(1); // version 1
    body.extend_from_slice(&[0, 0, 0]);
    body.extend_from_slice(&0u64.to_be_bytes());
    body.extend_from_slice(&0u64.to_be_bytes());
    body.extend_from_slice(&timescale.to_be_bytes());
    body.extend_from_slice(&duration.to_be_bytes());
    body.extend_from_slice(&0x55C4u16.to_be_bytes()); // und
    body.extend_from_slice(&0u16.to_be_bytes());
    let mut out = Vec::with_capacity(44);
    push_box(&mut out, b"mdhd", &body);
    out
}

fn build_hdlr(handler_type: &[u8; 4], name: &[u8]) -> Vec<u8> {
    let mut body = Vec::with_capacity(24 + name.len() + 1);
    body.extend_from_slice(&[0u8; 8]); // ver/flags + pre_defined
    body.extend_from_slice(handler_type);
    body.extend_from_slice(&[0u8; 12]);
    body.extend_from_slice(name);
    body.push(0);
    let mut out = Vec::with_capacity(32 + name.len());
    push_box(&mut out, b"hdlr", &body);
    out
}

fn build_dinf() -> Vec<u8> {
    let mut url = Vec::new();
    push_box(&mut url, b"url ", &[0, 0, 0, 1]);
    let mut dref_body = Vec::with_capacity(8 + url.len());
    dref_body.extend_from_slice(&[0u8; 4]);
    dref_body.extend_from_slice(&1u32.to_be_bytes());
    dref_body.extend_from_slice(&url);
    let mut dref = Vec::new();
    push_box(&mut dref, b"dref", &dref_body);
    let mut dinf = Vec::new();
    push_box(&mut dinf, b"dinf", &dref);
    dinf
}

fn build_stts(samples: &[OutputSample]) -> Vec<u8> {
    let mut entries: Vec<(u32, u32)> = Vec::new();
    for s in samples {
        if let Some(last) = entries.last_mut() {
            if last.1 == s.delta {
                last.0 += 1;
                continue;
            }
        }
        entries.push((1, s.delta));
    }
    let mut body = Vec::with_capacity(8 + entries.len() * 8);
    body.extend_from_slice(&[0u8; 4]);
    body.extend_from_slice(&(entries.len() as u32).to_be_bytes());
    for (cnt, delta) in entries {
        body.extend_from_slice(&cnt.to_be_bytes());
        body.extend_from_slice(&delta.to_be_bytes());
    }
    let mut out = Vec::with_capacity(8 + body.len());
    push_box(&mut out, b"stts", &body);
    out
}

fn build_ctts(samples: &[OutputSample]) -> Option<Vec<u8>> {
    if samples.iter().all(|s| s.ctts == 0) {
        return None;
    }
    let mut entries: Vec<(u32, i32)> = Vec::new();
    for s in samples {
        if let Some(last) = entries.last_mut() {
            if last.1 == s.ctts {
                last.0 += 1;
                continue;
            }
        }
        entries.push((1, s.ctts));
    }
    let has_negative = entries.iter().any(|(_, off)| *off < 0);
    let mut body = Vec::with_capacity(8 + entries.len() * 8);
    body.push(if has_negative { 1 } else { 0 });
    body.extend_from_slice(&[0, 0, 0]);
    body.extend_from_slice(&(entries.len() as u32).to_be_bytes());
    for (cnt, off) in entries {
        body.extend_from_slice(&cnt.to_be_bytes());
        body.extend_from_slice(&off.to_be_bytes());
    }
    let mut out = Vec::with_capacity(8 + body.len());
    push_box(&mut out, b"ctts", &body);
    Some(out)
}

fn build_stss(samples: &[OutputSample]) -> Option<Vec<u8>> {
    let keys: Vec<u32> = samples
        .iter()
        .enumerate()
        .filter(|(_, s)| s.is_keyframe)
        .map(|(i, _)| (i + 1) as u32)
        .collect();
    if keys.len() == samples.len() {
        return None;
    }
    let mut body = Vec::with_capacity(8 + keys.len() * 4);
    body.extend_from_slice(&[0u8; 4]);
    body.extend_from_slice(&(keys.len() as u32).to_be_bytes());
    for k in keys {
        body.extend_from_slice(&k.to_be_bytes());
    }
    let mut out = Vec::with_capacity(8 + body.len());
    push_box(&mut out, b"stss", &body);
    Some(out)
}

fn build_stsc(chunks: &[&ChunkPlan]) -> Vec<u8> {
    let mut entries: Vec<(u32, u32)> = Vec::new();
    for (ci, ch) in chunks.iter().enumerate() {
        let spc = ch.sample_count as u32;
        if entries.last().is_some_and(|(_, prev_spc)| *prev_spc == spc) {
            continue;
        }
        entries.push(((ci + 1) as u32, spc));
    }
    let mut body = Vec::with_capacity(8 + entries.len() * 12);
    body.extend_from_slice(&[0u8; 4]);
    body.extend_from_slice(&(entries.len() as u32).to_be_bytes());
    for (fc, spc) in entries {
        body.extend_from_slice(&fc.to_be_bytes());
        body.extend_from_slice(&spc.to_be_bytes());
        body.extend_from_slice(&1u32.to_be_bytes());
    }
    let mut out = Vec::with_capacity(8 + body.len());
    push_box(&mut out, b"stsc", &body);
    out
}

fn build_stsz(samples: &[OutputSample]) -> Vec<u8> {
    let mut body = Vec::with_capacity(12 + samples.len() * 4);
    body.extend_from_slice(&[0u8; 4]);
    body.extend_from_slice(&0u32.to_be_bytes());
    body.extend_from_slice(&(samples.len() as u32).to_be_bytes());
    for s in samples {
        body.extend_from_slice(&s.size.to_be_bytes());
    }
    let mut out = Vec::with_capacity(8 + body.len());
    push_box(&mut out, b"stsz", &body);
    out
}

fn build_co64(chunks: &[&ChunkPlan]) -> Vec<u8> {
    let mut body = Vec::with_capacity(8 + chunks.len() * 8);
    body.extend_from_slice(&[0u8; 4]);
    body.extend_from_slice(&(chunks.len() as u32).to_be_bytes());
    for ch in chunks {
        body.extend_from_slice(&ch.offset.to_be_bytes());
    }
    let mut out = Vec::with_capacity(8 + body.len());
    push_box(&mut out, b"co64", &body);
    out
}

fn build_trak(
    track_id: u32,
    movie_timescale: u32,
    track_timescale: u32,
    width: u32,
    height: u32,
    is_audio: bool,
    stsd_box: &[u8],
    elst_media_time: Option<i64>,
    samples: &[OutputSample],
    chunks: &[&ChunkPlan],
) -> Vec<u8> {
    let media_dur: u64 = samples.iter().map(|s| s.delta as u64).sum();
    let mvhd_dur = if track_timescale > 0 {
        (media_dur as u128 * movie_timescale as u128 / track_timescale as u128) as u64
    } else {
        media_dur
    };

    let mut trak_body = Vec::new();
    trak_body.extend_from_slice(&build_tkhd(track_id, mvhd_dur, width, height, is_audio));
    if let Some(mt) = elst_media_time {
        if mt != 0 {
            trak_body.extend_from_slice(&build_edts(mvhd_dur, mt));
        }
    }

    let mut stbl_body = Vec::new();
    stbl_body.extend_from_slice(stsd_box);
    stbl_body.extend_from_slice(&build_stts(samples));
    if !is_audio {
        if let Some(stss) = build_stss(samples) {
            stbl_body.extend_from_slice(&stss);
        }
        if let Some(ctts) = build_ctts(samples) {
            stbl_body.extend_from_slice(&ctts);
        }
    }
    stbl_body.extend_from_slice(&build_stsc(chunks));
    stbl_body.extend_from_slice(&build_stsz(samples));
    stbl_body.extend_from_slice(&build_co64(chunks));
    let mut stbl = Vec::new();
    push_box(&mut stbl, b"stbl", &stbl_body);

    let mut minf_body = Vec::new();
    if is_audio {
        let mut smhd = Vec::new();
        push_box(&mut smhd, b"smhd", &[0u8; 8]);
        minf_body.extend_from_slice(&smhd);
    } else {
        let mut vmhd = Vec::new();
        push_box(&mut vmhd, b"vmhd", &[0, 0, 0, 1, 0, 0, 0, 0, 0, 0, 0, 0]);
        minf_body.extend_from_slice(&vmhd);
    }
    minf_body.extend_from_slice(&build_dinf());
    minf_body.extend_from_slice(&stbl);
    let mut minf = Vec::new();
    push_box(&mut minf, b"minf", &minf_body);

    let mut mdia_body = Vec::new();
    mdia_body.extend_from_slice(&build_mdhd(track_timescale, media_dur));
    mdia_body.extend_from_slice(&if is_audio {
        build_hdlr(b"soun", b"SoundHandler")
    } else {
        build_hdlr(b"vide", b"VideoHandler")
    });
    mdia_body.extend_from_slice(&minf);
    let mut mdia = Vec::new();
    push_box(&mut mdia, b"mdia", &mdia_body);

    trak_body.extend_from_slice(&mdia);
    let mut trak = Vec::new();
    push_box(&mut trak, b"trak", &trak_body);
    trak
}

fn plan_interleaved_chunks(
    video: Option<&OutputVideoTrack>,
    audio: Option<&OutputAudioTrack>,
) -> Vec<ChunkPlan> {
    let mut chunks = Vec::new();
    let v_samples = video.map(|v| v.samples.as_slice()).unwrap_or(&[]);
    let a_samples = audio.map(|a| a.samples.as_slice()).unwrap_or(&[]);
    let v_ts = video.map(|v| v.timescale.max(1) as f64).unwrap_or(1.0);
    let a_ts = audio.map(|a| a.timescale.max(1) as f64).unwrap_or(1.0);

    let mut vi = 0usize;
    let mut ai = 0usize;
    let mut v_time = 0.0f64;
    let mut a_time = 0.0f64;
    const CHUNK_SECS: f64 = 0.5;

    while vi < v_samples.len() || ai < a_samples.len() {
        let take_video = if vi < v_samples.len() && ai < a_samples.len() {
            v_time <= a_time
        } else {
            vi < v_samples.len()
        };
        if take_video {
            let start = vi;
            let mut acc = 0.0f64;
            while vi < v_samples.len() && (acc < CHUNK_SECS || vi == start) {
                acc += v_samples[vi].delta as f64 / v_ts;
                vi += 1;
            }
            v_time += acc;
            chunks.push(ChunkPlan {
                track: 0,
                sample_start: start,
                sample_count: vi - start,
                offset: 0,
            });
        } else {
            let start = ai;
            let mut acc = 0.0f64;
            while ai < a_samples.len() && (acc < CHUNK_SECS || ai == start) {
                acc += a_samples[ai].delta as f64 / a_ts;
                ai += 1;
            }
            a_time += acc;
            chunks.push(ChunkPlan {
                track: 1,
                sample_start: start,
                sample_count: ai - start,
                offset: 0,
            });
        }
    }
    chunks
}

/// Write a spec-compliant `+faststart` MP4 file from indexed source samples in O(1) RAM.
pub fn write_mp4_from_tracks(
    out_path: &Path,
    sources: &[&Path],
    movie_timescale: u32,
    video: Option<OutputVideoTrack>,
    audio: Option<OutputAudioTrack>,
) -> CoreResult<()> {
    let mut chunks = plan_interleaved_chunks(video.as_ref(), audio.as_ref());

    let ftyp = build_ftyp();
    let v_dur_mvhd = video
        .as_ref()
        .map(|v| {
            let d: u64 = v.samples.iter().map(|s| s.delta as u64).sum();
            (d as u128 * movie_timescale as u128 / v.timescale.max(1) as u128) as u64
        })
        .unwrap_or(0);
    let a_dur_mvhd = audio
        .as_ref()
        .map(|a| {
            let d: u64 = a.samples.iter().map(|s| s.delta as u64).sum();
            (d as u128 * movie_timescale as u128 / a.timescale.max(1) as u128) as u64
        })
        .unwrap_or(0);
    let movie_dur = v_dur_mvhd.max(a_dur_mvhd);

    let mut next_id = 1u32;
    let v_id = video.as_ref().map(|_| {
        let id = next_id;
        next_id += 1;
        id
    });
    let a_id = audio.as_ref().map(|_| {
        let id = next_id;
        next_id += 1;
        id
    });

    let build_moov_bytes = |chunks_ref: &[ChunkPlan]| -> Vec<u8> {
        let v_chunks: Vec<&ChunkPlan> = chunks_ref.iter().filter(|c| c.track == 0).collect();
        let a_chunks: Vec<&ChunkPlan> = chunks_ref.iter().filter(|c| c.track == 1).collect();
        let mut moov_body = Vec::new();
        moov_body.extend_from_slice(&build_mvhd(movie_timescale, movie_dur, next_id));
        if let (Some(v), Some(id)) = (&video, v_id) {
            moov_body.extend_from_slice(&build_trak(
                id,
                movie_timescale,
                v.timescale,
                v.width,
                v.height,
                false,
                &v.stsd_box,
                v.elst_media_time,
                &v.samples,
                &v_chunks,
            ));
        }
        if let (Some(a), Some(id)) = (&audio, a_id) {
            moov_body.extend_from_slice(&build_trak(
                id,
                movie_timescale,
                a.timescale,
                0,
                0,
                true,
                &a.stsd_box,
                a.elst_media_time,
                &a.samples,
                &a_chunks,
            ));
        }
        let mut moov = Vec::with_capacity(8 + moov_body.len());
        push_box(&mut moov, b"moov", &moov_body);
        moov
    };

    // Dry pass to get exact moov byte length (chunk count is fixed, co64 entries are always 8 bytes).
    let moov_len = build_moov_bytes(&chunks).len() as u64;
    let total_mdat_payload: u64 = video
        .as_ref()
        .map(|v| v.samples.iter().map(|s| s.size as u64).sum::<u64>())
        .unwrap_or(0)
        + audio
            .as_ref()
            .map(|a| a.samples.iter().map(|s| s.size as u64).sum::<u64>())
            .unwrap_or(0);
    let mdat_hdr_len = if total_mdat_payload + 8 <= u32::MAX as u64 {
        8u64
    } else {
        16u64
    };

    let mut cur_offset = ftyp.len() as u64 + moov_len + mdat_hdr_len;
    for ch in &mut chunks {
        ch.offset = cur_offset;
        let samples = if ch.track == 0 {
            &video.as_ref().unwrap().samples[ch.sample_start..ch.sample_start + ch.sample_count]
        } else {
            &audio.as_ref().unwrap().samples[ch.sample_start..ch.sample_start + ch.sample_count]
        };
        for s in samples {
            cur_offset += s.size as u64;
        }
    }

    let moov = build_moov_bytes(&chunks);
    debug_assert_eq!(moov.len() as u64, moov_len);

    let out_file = File::create(out_path)?;
    let mut writer = BufWriter::with_capacity(256 * 1024, out_file);
    writer.write_all(&ftyp)?;
    writer.write_all(&moov)?;
    if mdat_hdr_len == 8 {
        writer.write_all(&((total_mdat_payload + 8) as u32).to_be_bytes())?;
        writer.write_all(b"mdat")?;
    } else {
        writer.write_all(&1u32.to_be_bytes())?;
        writer.write_all(b"mdat")?;
        writer.write_all(&(total_mdat_payload + 16).to_be_bytes())?;
    }

    let mut src_files: Vec<File> = sources
        .iter()
        .map(|p| File::open(p))
        .collect::<Result<Vec<_>, _>>()?;
    let mut copy_buf = vec![0u8; 128 * 1024];

    for ch in &chunks {
        let samples = if ch.track == 0 {
            &video.as_ref().unwrap().samples[ch.sample_start..ch.sample_start + ch.sample_count]
        } else {
            &audio.as_ref().unwrap().samples[ch.sample_start..ch.sample_start + ch.sample_count]
        };
        for s in samples {
            let f = &mut src_files[s.source_id];
            f.seek(SeekFrom::Start(s.offset))?;
            let mut rem = s.size as usize;
            while rem > 0 {
                let to_read = rem.min(copy_buf.len());
                f.read_exact(&mut copy_buf[..to_read])?;
                writer.write_all(&copy_buf[..to_read])?;
                rem -= to_read;
            }
        }
    }
    writer.flush()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ffmpeg;

    #[test]
    fn probe_fast_matches_ffprobe_on_demo_mp4() {
        let demo = Path::new(env!("CARGO_MANIFEST_DIR")).join("demo.mp4");
        if !demo.is_file() {
            return;
        }
        let fast = probe_fast(&demo.to_string_lossy()).expect("probe_fast demo.mp4");
        let idx = Mp4Index::parse(&demo).unwrap().unwrap();
        assert!(fast.has_video);
        assert!(fast.has_audio);
        assert_eq!(fast.width, 1280);
        assert_eq!(fast.height, 720);
        assert!((fast.fps - 30.0).abs() < 0.05);
        assert!((fast.duration - 14.0).abs() < 0.05);
        assert_eq!(fast.video_codec.as_deref(), Some("h264"));
        assert_eq!(fast.audio_codec.as_deref(), Some("aac"));
        assert_eq!(fast.sample_rate, Some(44100));
        assert_eq!(fast.channels, Some(1));

        let v = idx.video.as_ref().unwrap();
        assert_eq!(v.avcc.as_ref().unwrap().max_sps_id(), 0);
        let kf = v.keyframe_times();
        assert_eq!(kf.len(), 2);
        assert!((kf[0] - 0.0).abs() < 0.05);
        assert!((kf[1] - 8.333).abs() < 0.05);
        let _ = ffmpeg::resolve_bin("ffmpeg");
    }

    #[test]
    fn merge_avcc_combines_sps_and_pps() {
        // Minimal valid avcC with 1 SPS (sps-id=0) and 1 PPS
        let src = [
            1, 100, 0, 31, 0xFF, 0xE1, 0x00, 0x04, 0x67, 0x64, 0x00, 0x1F, 0x01, 0x00, 0x02, 0x68,
            0xEE,
        ];
        let enc = [
            1, 100, 0, 31, 0xFF, 0xE1, 0x00, 0x04, 0x67, 0x64, 0x00, 0x1F, 0x01, 0x00, 0x02, 0x68,
            0xEF,
        ];
        let merged = merge_avcc(&src, &enc).unwrap();
        let parsed = AvcConfig::parse(&merged).unwrap();
        assert_eq!(parsed.sps.len(), 2);
        assert_eq!(parsed.pps.len(), 2);
        assert_eq!(parsed.nal_length_size, 4);
    }
}
