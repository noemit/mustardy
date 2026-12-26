# Mustardy

A fast, offline CLI and agent tool that trims dead air out of video and audio files.

- **Pure-Rust MP4/MOV/WAV & audio DSP engine** — probes media, decodes 20 ms RMS envelopes in O(1) RAM, normalizes speech (`-16 LUFS` ITU-R BS.1770-4), and writes `+faststart` MP4s and `.wav` files in-process.
- **Smart Cut by default** — stream-copies interior H.264 GOPs losslessly and re-encodes only cut boundaries in parallel, preserving color metadata.
- **GOP-coalesced visual-change protection** — pixel-diffs tiny frames across quiet stretches so scene cuts, slide switches, and dissolves stay intact while static pauses are removed.
- **Zero-reencode NLE timelines** — export `.fcpxml` (Final Cut Pro / DaVinci Resolve / Premiere) or `.edl` (CMX 3600) in milliseconds.
- **Audio-only & batch ready** — trims `.wav`, `.mp3`, `.m4a`, `.flac`, `.ogg`, and multi-file batches (`--out-dir`, `--in-place`, `--skip-existing`).
- **Agent & script native** — `mustardy schema`, composable `scan` → edit → `apply` plan JSON, `--json` output (including structured JSON errors), `--progress jsonl`, and a bundled [SKILL.md](skills/mustardy/SKILL.md).

## Install

Requires `ffmpeg` and `ffprobe` on `PATH` (or in `~/.local/share/mustardy/bin/`, or via `MUSTARDY_FFMPEG` / `MUSTARDY_FFPROBE`).

### Quick install (macOS & static Linux `musl`, no Rust required)

```bash
curl -fsSL https://raw.githubusercontent.com/noemit/mustardy/main/install.sh | sh
```

### Homebrew

```bash
brew install ./Formula/mustardy.rb
```

### Cargo / Cargo Binstall

```bash
cargo binstall mustardy
# or build from source:
cargo install --git https://github.com/noemit/mustardy
```

### Prebuilt releases

Download static Linux (`x86_64`/`aarch64` `musl`), macOS (`aarch64`/`x86_64`), or Windows (`x86_64`) archives from [GitHub Releases](https://github.com/noemit/mustardy/releases).

Verify your setup:

```bash
mustardy doctor
```

## Quickstart

```bash
# Default trim: 30 dB drop, 0.9 s min pause, visual-change check, Smart Cut + -16 LUFS DSP
mustardy trim talk.mp4

# Snappy YouTube pacing
mustardy trim talk.mp4 --preset tight

# Fastest keyframe-snapped stream copy (no re-encode, no normalization)
mustardy trim talk.mp4 --fast-copy --no-normalize --no-visual

# Podcast audio-only trim (zero-FFmpeg pure-Rust WAV, or fast .m4a / .mp3 / .flac)
mustardy trim episode.wav --preset podcast

# Zero-reencode timeline export for DaVinci Resolve / Final Cut / Premiere
mustardy trim talk.mp4 -o talk.fcpxml
mustardy trim talk.mp4 -o talk.edl

# Batch trim a folder of clips
mustardy trim clips/*.mp4 --out-dir trimmed/ --skip-existing

# Combine silence trimming with explicit manual cuts or SRT filler words
mustardy trim talk.mp4 --cut 0:00-0:12 --cut 14:20-end
mustardy trim talk.mp4 --srt talk.srt --cut-words "um,uh,cut that"
```

## Two-Step Agent Workflow (`scan` → `apply`)

Avoid scanning a long recording twice, or let an agent inspect and edit the cut list before rendering:

```bash
# 1. Inspect capabilities & schema
mustardy schema

# 2. Scan once and save a reusable plan JSON
mustardy scan talk.mp4 -o plan.json --json

# 3. Inspect or edit plan.json, then render without re-scanning
mustardy apply plan.json -o talk-trimmed.mp4 --json
mustardy apply plan.json -o talk.fcpxml --json
```

## Presets & Options

| Preset | `--drop` | `--min` | `--pad-before` / `--pad-after` | Normalize |
|---|---|---|---|---|
| `natural` (default) | `30 dB` | `0.90 s` | `0.18 s` / `0.18 s` | on (`0.7`) |
| `tight` | `24 dB` | `0.45 s` | `0.10 s` / `0.08 s` | on (`0.7`) |
| `podcast` | `28 dB` | `0.70 s` | `0.18 s` / `0.14 s` | on (`0.8`) |

Key flags on `mustardy trim`:

- `-o, --output <path>` — output file (default `<input>-trimmed.<ext>`)
- `--format <media|fcpxml|edl>` — output format (auto-detected from `-o` extension)
- `--drop <dB>` — how far below talking counts as a pause (`8–35`, default `30`)
- `--min <seconds>` — shortest pause to remove (default `0.9`)
- `--pad <seconds>` / `--pad-before` / `--pad-after` — breathing room around speech
- `--keep-edges` — keep edge padding at `0:00` and EOF instead of trimming cleanly
- `--no-visual` — skip visual-change scan
- `--no-normalize` / `--normalize-amount <0..1>` — control `-16 LUFS` podcast normalization
- `--hw` / `--codec <name>` / `--crf <0..51>` / `--encode-preset <name>` — encoder tuning
- `--crossfade <ms>` — audio micro-fade at cut joins (default `8`, `0` to disable)
- `--fast-copy` — keyframe-snapped stream copy for instant drafts
- `--full-reencode` — force full video re-encoding instead of Smart Cut
- `--out-dir <dir>` / `--in-place` / `--backup` / `--skip-existing` — batch workflows
- `--dry-run` / `--json` / `--progress <auto|bar|plain|jsonl|none>` / `-q` / `-v`

## Config File

Save defaults in `./.mustardy.toml` or `~/.config/mustardy/config.toml`:

```toml
preset = "tight"
hw = true
crf = 19
crossfade_ms = 8.0
```

CLI flags always override the config file.

## Completions

```bash
mustardy completions zsh  > ~/.zfunc/_mustardy
mustardy completions bash > ~/.local/share/bash-completion/completions/mustardy
mustardy completions fish > ~/.config/fish/completions/mustardy.fish
```

## Agent & Scripting Contract

- `mustardy schema` prints commands, presets, exit codes, and the recommended agent workflow as JSON.
- `--json` writes structured JSON (schema v1, including `video`, `audio` diagnostics, `cuts`, and `keeps`) to **stdout**; all progress stays on **stderr**.
- Errors with `--json` emit `{"ok": false, "code": "...", "error": "..."}` to stdout.
- `--progress jsonl` streams NDJSON progress events (`{"event":"progress","percent":...}`) on stderr.
- Exit codes: `0` success, `1` runtime/FFmpeg error, `2` usage/invalid arguments, `3` unsupported input (e.g. no audio track), `130` interrupted (`Ctrl-C`).

## Environment Variables

- `MUSTARDY_FFMPEG` / `MUSTARDY_FFPROBE` — explicit binary paths
- `MUSTARDY_LOG` — optional path for append-only debug log file (off by default)

## Development

```bash
cargo test --locked
cargo build --release --locked
```
