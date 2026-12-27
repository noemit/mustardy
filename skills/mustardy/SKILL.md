---
name: mustardy
description: Fast offline CLI and agent tool to trim silences, dead air, and filler words from video and audio files, or export zero-reencode FCPXML/EDL timelines.
---

# Mustardy

Use `mustardy` whenever you need to remove dead air, tighten pacing, normalize speech (`-16 LUFS`), cut manual ranges or SRT filler words, or generate `.fcpxml` / `.edl` timelines from video or audio files offline.

## Install

If `mustardy` is not on `PATH` yet:

```bash
# macOS & static Linux (musl), no Rust required:
curl -fsSL https://raw.githubusercontent.com/noemit/mustardy/main/install.sh | sh

# or via cargo-binstall (macOS, Linux, Windows):
cargo binstall -y mustardy
```

## Preflight

Check FFmpeg availability and environment:

```bash
mustardy doctor --json
```

Introspect all commands, flags, presets, and exit codes:

```bash
mustardy schema
```

## Recommended Agent Workflow (`scan` -> edit -> `apply`)

1. **Scan once** to inspect audio diagnostics, detected pauses, and kept segments without encoding:
   ```bash
   mustardy scan talk.mp4 -o plan.json --json
   ```
2. **Edit `plan.json`** (optional) to adjust `cuts` (`start`, `end`, `label`) or inspect `audio` (`speechDb`, `noiseFloorDb`, `lowContrast`).
3. **Apply the plan** to render media or export a zero-reencode timeline:
   ```bash
   mustardy apply plan.json -o talk-trimmed.mp4 --json
   mustardy apply plan.json -o talk.fcpxml --json   # Final Cut / Resolve / Premiere
   mustardy apply plan.json -o talk.edl --json      # CMX 3600 EDL
   ```

## Common One-Shot Commands

- **Default trim (Smart Cut for H.264 MP4/MOV, pure-Rust WAV, `-16 LUFS` podcast DSP):**
  ```bash
  mustardy trim talk.mp4 -o talk-trimmed.mp4 --json
  ```
- **Tight YouTube pacing:**
  ```bash
  mustardy trim talk.mp4 --preset tight --json
  ```
- **Fastest draft (keyframe-snapped stream copy, no normalization):**
  ```bash
  mustardy trim talk.mp4 --fast-copy --no-normalize --no-visual --json
  ```
- **Manual cuts + SRT filler-word removal:**
  ```bash
  mustardy trim talk.mp4 --cut 0:00-0:12 --srt talk.srt --cut-words "um,uh,cut that" --json
  ```
- **Batch directory trim:**
  ```bash
  mustardy trim clips/*.mp4 --out-dir trimmed/ --skip-existing --json
  ```

## Scripting & Progress Contract

- `--json` writes structured JSON (`schemaVersion: 1`) to **stdout**; all logs/progress stay on **stderr**.
- `--progress jsonl` emits newline-delimited progress events on **stderr**.
- Exit codes: `0` success, `1` runtime/FFmpeg error, `2` invalid arguments/plan, `3` unsupported input (e.g. no audio track), `130` interrupted (`Ctrl-C`).
