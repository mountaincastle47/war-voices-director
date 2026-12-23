# war-voices-director

Standalone **pure-Rust** infinite pre-battle speech player, desktop DSP mixer, and faster-than-realtime offline session exporter for Windows.

> **No copyrighted audio is included in this repository.** You supply your own speech clips and seamless ambience loops using the documented `assets/` pack format below.

## Features

- **Native Windows Desktop GUI (`eframe` / `egui`):** Launches directly as a dark desktop application with zero console window (`windows_subsystem = "windows"`).
- **Anti-Repetition Shuffle-Bag Director:** Plays every matching speech before repeating, with zero back-to-back repeats and deterministic `--seed` support.
- **Narrator Bridges Between Fronts:** Automatically transitions between fronts after a configurable number of speeches by playing a front-matched `narration` bridge clip (`Narrator Bridges` toggle + **`Next Front [F]`** button).
- **Bilingual Live Subtitles:** Displays both native-language transcriptions (`original_text`) and indented English translations (`text`) for non-English speeches, with configurable Auto-Clear line caps to prevent memory growth over multi-hour sessions.
- **Real-Time Rust Audio DSP (`cpal` + `ringbuf` + `symphonia`):**
  - Lock-free ring-buffer audio streaming to Windows WASAPI with automatic resampling to any device sample rate and channel count.
  - Persistent, searchable **Output Device Selector** (remembers your endpoint ID and name across restarts, gracefully falling back to System Default if offline).
  - Click-free **30 ms Ambience Bed** toggle (`[B]`) with support for `.opus`, `.ogg`, `.flac`, `.wav`, and `.mp3` seamless loops in `assets/beds/` or via **Browse...**.
  - **Auto-Analyze Ambience Loudness & Ratio Lock** with one-click reset to optimal defaults, plus exact keyboard-editable numeric boxes for every slider.
  - Hearing-safe **5 ms lookahead brickwall peak limiter** capped at `-1.5 dBFS`.
- **Built-In Offline Exporter:** Renders deterministic `.flac` (pure Rust via `flacenc`) or `.opus` (via `ffmpeg`) sessions faster than realtime alongside a timestamped bilingual `.transcript.txt` file.

## Hotkeys

| Key | Action |
|---|---|
| `Space` | Pause / Resume playback |
| `N` | Skip to next speech in the shuffle bag |
| `F` | Transition immediately to a new front with a Narrator bridge |
| `B` | Toggle Ambience Bed ON / OFF (30 ms click-free ramp) |

## CLI Flags

```text
war-voices-director.exe [OPTIONS]

  --assets <PATH>          Path to assets directory [default: assets]
  --seed <U64>             Deterministic RNG seed (defaults to OS entropy)
  --front <ID>             Filter by front (all, western, italian, eastern, middle_east, air_assault, other)
  --faction <NAME>         Filter by faction name (or "all")
  --english-only           Play English-language speeches only
  --no-narrator            Disable narrator bridges between fronts
  --bed <PATH>             Seamless looping ambience bed file
  --no-bed                 Disable ambience bed on startup
  --speech-vol <F32>       Speech volume multiplier (0.0..1.5)
  --bed-vol <F32>          Ambience bed volume multiplier (0.0..1.0)
  --gap-min <F32>          Minimum pause between speeches (seconds)
  --gap-max <F32>          Maximum pause between speeches (seconds)
  --device <NAME>          Preferred audio output device name
  --export-minutes <F64>   Headless offline export duration in minutes
  --out <PATH>             Output path (.flac, .wav, or .opus)
  --also-opus              Also transcode exported audio to .opus via ffmpeg
```

## Custom Audio Pack Layout

Place your own pack next to `war-voices-director.exe`:

```text
assets/
├── manifest.json       # Pack metadata & subtitle cues (see manifest.example.json)
├── clips/              # 48 kHz stereo 16-bit .flac speech & narration clips
└── beds/               # Optional seamless ambience loops (.opus/.ogg/.flac/.wav/.mp3)
```

See [assets/manifest.example.json](assets/manifest.example.json) for the `version: 2` schema:
- `role`: `"attacker"`, `"defender"`, `"briefing"`, or `"narration"`
- `front`: `"western"`, `"italian"`, `"eastern"`, `"middle_east"`, `"air_assault"`, or `"other"`
- `cues`: timestamped subtitle objects with `start_s`, `end_s`, optional `original_text` (for non-English speeches), and `text` (English transcription or translation).

## Building from Source

```powershell
cargo test
cargo build --release
```

The optimized Windows binary is written to `target\release\war-voices-director.exe`.

## License

MIT — see [LICENSE](LICENSE).
