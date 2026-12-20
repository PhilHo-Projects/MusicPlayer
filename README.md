# MusicPlayer

A native desktop audio player written in Rust with [`egui`](https://github.com/emilk/egui),
built for DJs who keep their library in [Traktor](https://www.native-instruments.com/en/products/traktor/).
It decodes a track, shows its metadata and cover art, draws a tweakable waveform,
and — when a file has been analyzed by Traktor — lights the waveform up
spectrally and offers bar jumps based on the track's BPM.

## Features

- **Playback** of MP3, WAV, FLAC, M4A, AAC (decode via `symphonia`, output via `cpal`).
- **Progressive loading** starts playback with the first available block. The shaded portion of the waveform marks audio still loading. Seeks stop at the end of the available audio.
- **Audio-device recovery** preserves the track position, EQ and volume. You can pause or seek while the output is disconnected. If the recording was replaced or removed, recovery uses the audio in memory.
- **File checks** flag incomplete recordings and replace non-finite samples with silence.
- **10-band equalizer** (biquad peaking filters), docked in a collapsible inspector.
- **Linear volume** fader — direct gain across the full range of travel.
- **Tweakable waveform** — switch peak ↔ RMS reduction, and adjust bar count,
  gamma, height, smoothing and mirroring live.
- **Live spectrum strip** — a log-spaced FFT analyzer (`realfft`) between the
  album art and the waveform.
- **Traktor awareness** — reads `TBPM`/`TKEY` and detects Traktor's
  `PRIV:TRAKTOR4` analysis frame. Analyzed tracks get:
  - **Spectral waveform coloring** (low → red, mid → green, high → blue).
  - **Bar-jump transport** (`±4 / ±8 / ±16 / ±32` bars) instead of `±10s`.

## Build & run

Requires a recent Rust toolchain (edition 2024).

```sh
cargo run --release            # launch empty
cargo run --release -- "path/to/track.mp3"   # open a file on start
```

You can also drag-and-drop a file onto the window, or use **Open**.
Launching the player again without a file restores its window and keeps the current track.

```sh
cargo test                     # unit + integration tests
```

Run the packaged file-open smoke test from a Windows desktop session with
OpenGL 2.0 or later. Add `-VerifyPlayback` to check MP3 and 96 kHz AAC timing with an audio device.
Add `-VerifyLongSet` to open a one-hour silent MP3, check that playback
advances and switch tracks while the rest of the file loads.

```powershell
pwsh -File scripts/package.ps1
pwsh -File scripts/smoke-windows.ps1 -PackagePath dist/MusicPlayer-v1.1.0.zip
```

## Architecture

| Module | Responsibility |
|---|---|
| `src/main.rs` | eframe bootstrap, window options |
| `src/app.rs` | All UI: top bar, transport, inspector, waveform painting |
| `src/audio.rs` | `cpal` output stream, playback state, EQ processor and channel mapping |
| `src/decoder.rs` | Shared packet decoder for streaming playback and batch decoding |
| `src/presentation.rs` | AAC priming and padding from single, unit-rate M4A edits |
| `src/loader.rs` | Background loading, progress notifications and source verification |
| `src/convert.rs` | Stateful chunked resampling with delay compensation |
| `src/queue.rs` | Seekable playback blocks and the boundary between buffering and EOF |
| `src/metadata.rs` | `lofty` tag reading, BPM/key, Traktor signature detection |
| `src/waveform.rs` | Per-bin analysis (peak/RMS/3-band) + render parameters |
| `src/spectrum.rs` | Real-time FFT spectrum strip (`realfft`) — cosmetic bars + peak-hold |
| `src/single_instance.rs` | Per-user lock and verified file handoff over a system-assigned loopback port |

With a known length, the loader builds the waveform from source samples as
it decodes. If the length is unknown or the estimate is wrong, it computes
the final waveform from the retained playback blocks. The player keeps
those blocks for seeking. A two-hour stereo set at 48 kHz uses about
2.76 GB of sample storage. Conversion works a block at a time.

AAC timing uses the decoded sample rate and the presentation interval
when available. Raw AAC without timing metadata keeps its decoded frames.

## Stack

`eframe`/`egui` · `cpal` · `symphonia` · `rubato` · `biquad` · `lofty` · `image` · `rfd`
