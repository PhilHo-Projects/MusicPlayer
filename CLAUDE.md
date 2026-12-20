# CLAUDE.md

Guidance for working in this repository.

## What this is

A native Rust desktop music player (`eframe`/`egui`) aimed at DJs whose library
is analyzed in Traktor. See `README.md` for the feature list.

## Repository & CI

- GitHub: <https://github.com/PhilHo-Projects/MusicPlayer.git> (org `PhilHo-Projects`).
- `.github/workflows/ci.yml` runs fmt, Clippy, locked tests and locked release
  builds on Windows and macOS. The Windows job produces the standalone ZIP.
  Run `scripts/smoke-windows.ps1` on a Windows desktop with OpenGL 2.0 or later
  to check packaged MP3 startup and forwarding.
- `.github/workflows/release.yml` — on a `vX.Y.Z` tag, builds the standalone
  **Windows** exe (`scripts\package.ps1`) and a universal **macOS** `.app`
  (unsigned) and attaches both to a GitHub Release. To cut a release: bump
  `version` in `Cargo.toml`, commit, then `git tag vX.Y.Z && git push --tags`.

## Build & run on this machine

`cargo` is **not on the Bash tool's PATH**. Use PowerShell and prepend it:

```powershell
$env:Path = "$env:USERPROFILE\.cargo\bin;$env:Path"
cargo check    # or test / run
```

For long/GUI commands, capture output to a file and read it back
(`cargo ... *> "$env:TEMP\out.txt"`), since live output can be truncated. The app
holds a lock on `target\debug\music_player.exe` while running — stop the process
(`Get-Process music_player | Stop-Process -Force`) before rebuilding.

Open the app on a known-good fixture: `Example\Red Axes - Salty Dog [OHR001].mp3`
(Traktor-analyzed, so it exercises BPM/key, bar jumps, and spectral coloring).

**Packaging a standalone build:** `pwsh -File scripts\package.ps1`. It builds
`--release` with `+crt-static` (so the single exe needs no Visual C++ redist) and
stages `dist\v<version>\MusicPlayer.exe` + a zip. The Rust binary is otherwise
fully self-contained — no DLLs to bundle. `dist/` is gitignored; bump the version
in `Cargo.toml` to stamp a new subfolder.

## Toolkit note — this is egui/eframe 0.34.3, not the stock API

Two things differ from older/standard egui and will trip you up:

- `eframe::App` is implemented via **`fn ui(&mut self, ui: &mut egui::Ui, frame)`**,
  not `fn update(&mut self, ctx, frame)`.
- Panels use a **unified `egui::Panel`** (`Panel::right(id)`, `Panel::top(id)`, …)
  with `.show_inside(ui, …)`. Use `.default_size`/`.size_range` (not the deprecated
  `default_width`/`width_range`).

Always confirm an API against the crate source in
`~/.cargo/registry/src/*/egui-0.34.3/` before assuming it matches what you remember.

## Architecture map

- `app.rs` — UI + app state (`MusicPlayerApp`). Panels: top bar, **spectrum strip**
  (between album art and waveform), bottom transport (waveform + controls + clip
  meter), right **inspector** (collapsible Track info / Waveform / Equalizer
  sections), central album art. **Settings persistence**: the spectrum + waveform
  render params survive restarts via eframe storage (`App::save` +
  `PersistedSettings`, RON at `%APPDATA%\MusicPlayer\data\app.ron`). Scope is
  deliberate — `persist_window` (in `main.rs`) and `persist_egui_memory` are both
  **off**, so *only* those two param sets persist, not window geometry / panel
  layout. EQ isn't persisted (it lives in the audio engine). "Reset" just sets
  defaults, which `save` then writes — so reset-then-close defaults the next launch.
  **Loading is progressive.** A single worker coalesces queued file opens.
  Each request owns a result channel. Dropping the receiver cancels that
  request. The app consumes `Started`, waveform updates and `Finished` from
  that channel and can seek through the available audio during decoding.
- `loader.rs` and `queue.rs` — Each track has a private writer that appends
  immutable blocks of audio. Dropping the writer seals the track even on
  cancellation or failure. Running out of ready frames before that point
  outputs silence without advancing the cursor.
- `convert.rs` — Stateful Rubato FFT conversion. Preserve fractional blocks,
  remove startup delay once and flush the tail on completion. Extra speakers
  are filled by the callback, keeping storage proportional to mapped channels.
- `audio.rs` — `AudioEngine` (cpal stream + `Arc<Mutex<EngineShared>>`),
  `PlaybackState`, `EqProcessor` (biquad peaking, `EQ_BANDS_HZ`), channel remix
  and `rubato` resampling. Volume gain is linear (`PlaybackState::gain`); an
  earlier log taper was reverted because it made the bottom half nearly silent.
  `VizTap` captures the final mono mix + pre-clamp peak/clip for the visualizers;
  the UI drains it via `AudioEngine::drain_viz`.
  The playback path moves owned sample blocks into the queue on matching
  devices. Keep the identity paths of the batch helpers allocation-free too.
  The `*_reuses_allocation_*` tests check pointer identity.
  The app follows the device's mix format and offers **no rate override**: cpal
  drives WASAPI in shared mode only, so anything else would resample twice.
  On a stream failure, the app holds the playback buffer and cursor while the
  track worker retries audio. Matching output formats reuse the buffer. For a
  changed format the worker verifies file identity, size and modification
  time before decoding from the same handle. Held PCM is the fallback.
- `spectrum.rs` — `SpectrumAnalyzer`: one `realfft` pass per frame over the tapped
  output → log-spaced bars + peak-hold caps. Purely cosmetic (like `WaveformParams`).
- `decoder.rs` — Playback and batch callers share the same packet loop and
  read the actual format from decoded samples. `presentation.rs` handles
  AAC priming and padding for single unit-rate M4A edits.
- `metadata.rs` — `read_track_info` via `lofty`; BPM/key/Traktor fields.
- `waveform.rs` — analysis + render params (see below).
- `single_instance.rs` holds a per-user file lock and binds a system-assigned
  loopback port. Both launches prove they have the endpoint record before the
  secondary sends the path, and the primary acknowledges queueing it. A launch
  opens its own window if the handoff fails. The UI reads forwarded paths from
  the receiver returned by `FileRequests::attach`.

## Key facts (verified against the fixture)

- **Traktor signature.** Lofty reads ID3 `PRIV` frames and checks the owner
  `TRAKTOR4` for spectral coloring and bar jumps.
- **Key**: ID3 `TKEY`, in Traktor's Open-Key notation (e.g. `4m`). Shown verbatim.
- **BPM**: ID3 `TBPM` (`ItemKey::IntegerBpm`). Bar jumps are *relative* (need only
  BPM): `bars * 4 beats * 60 / bpm` seconds. The `PRIV:TRAKTOR4` payload also holds
  the full beatgrid/cue chunks (`DMRT`/`SKHC`/`DOMF`) — not yet parsed; parse it if
  you ever need absolute bar snapping or beat markers.

## Waveform pipeline

Two layers, kept separate on purpose:

1. **Analysis** (`WaveformAnalyzer` processes source packets on the track
   worker, with a pass over retained blocks if the frame count was unknown
   or inaccurate). The resulting `WaveformAnalysis` contains
   `peak`, per-channel-power `rms`, and `low`/`mid`/`high` band energies
   (biquad LP 250 / BP 900 / HP 4000 over a mono mixdown).
2. **Render params** (`WaveformParams`, live in `app.rs`): bars, reduction
   (Peak/RMS), gamma, height, smoothing, mirror, color mode. Applied per frame in
   `paint_waveform`.

The user values the waveform staying **amplitude-accurate** — keep new "prettiness"
as draw-time transforms over stored analysis, not edits to the analysis itself.

## Conventions

- Comments explain **why**, not what (match the existing density).
- Tests live in `tests/`; keep `build_waveform`'s contract (peak bins) stable —
  `core_tests` and `decode_tests` depend on it.
