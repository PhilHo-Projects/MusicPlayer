use std::{
    sync::mpsc::{self, Receiver},
    sync::{Arc, Mutex},
    time::Duration,
};

pub use crate::queue::PlaybackTrack;
use biquad::{Biquad, Coefficients, DirectForm1, Q_BUTTERWORTH_F32, ToHertz, Type};
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use rubato::{
    Fft, FixedSync, Resampler, WindowFunction, audioadapter_buffers::direct::InterleavedSlice,
};
use symphonia::core::audio::{ChannelLabel, Channels, Position};

pub const EQ_BANDS_HZ: [f32; 10] = [
    31.0, 62.0, 125.0, 250.0, 500.0, 1000.0, 2000.0, 4000.0, 8000.0, 16000.0,
];

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct EqSettings {
    enabled: bool,
    gains_db: [f32; 10],
}

impl Default for EqSettings {
    fn default() -> Self {
        Self {
            enabled: true,
            gains_db: [0.0; 10],
        }
    }
}

impl EqSettings {
    pub fn enabled(&self) -> bool {
        self.enabled
    }

    pub fn set_enabled(&mut self, enabled: bool) {
        self.enabled = enabled;
    }

    pub fn gains_db(&self) -> &[f32; 10] {
        &self.gains_db
    }

    pub fn gain_db(&self, index: usize) -> Option<f32> {
        self.gains_db.get(index).copied()
    }

    pub fn set_gain(&mut self, index: usize, gain_db: f32) {
        if let Some(gain) = self.gains_db.get_mut(index) {
            *gain = gain_db.clamp(-12.0, 12.0);
        }
    }

    pub fn reset(&mut self) {
        self.gains_db = [0.0; 10];
    }
}

pub fn clamp_seek_seconds(seconds: f32, duration: Duration) -> f32 {
    seconds.clamp(0.0, duration.as_secs_f32())
}

pub struct EqProcessor {
    sample_rate: u32,
    channels: usize,
    settings: EqSettings,
    filters: Vec<Vec<DirectForm1<f32>>>,
}

impl EqProcessor {
    pub fn new(sample_rate: u32, channels: usize, settings: EqSettings) -> Self {
        let mut processor = Self {
            sample_rate,
            channels,
            settings,
            filters: Vec::new(),
        };
        processor.rebuild_filters();
        processor
    }

    pub fn update_settings(&mut self, settings: EqSettings) {
        if self.settings != settings {
            self.settings = settings;
            self.rebuild_filters();
        }
    }

    fn reset_history(&mut self) {
        for filter in self.filters.iter_mut().flatten() {
            filter.reset_state();
        }
    }

    pub fn process_frame(&mut self, frame: &mut [f32]) {
        if self.filters.is_empty() {
            return;
        }
        for (sample, filters) in frame.iter_mut().zip(&mut self.filters) {
            if !sample.is_finite() {
                *sample = 0.0;
            }
            for filter in filters.iter_mut() {
                *sample = filter.run(*sample);
                if !sample.is_finite() {
                    for filter in filters.iter_mut() {
                        filter.reset_state();
                    }
                    *sample = 0.0;
                    break;
                }
            }
        }
    }

    fn rebuild_filters(&mut self) {
        if !self.settings.enabled() || self.settings.gains_db().iter().all(|&gain| gain == 0.0) {
            self.filters.clear();
            return;
        }
        let safe_sample_rate = self.sample_rate.max(1) as f32;
        self.filters = (0..self.channels)
            .map(|_| {
                EQ_BANDS_HZ
                    .iter()
                    .zip(self.settings.gains_db().iter())
                    .filter(|(_, gain)| **gain != 0.0)
                    .filter_map(|(frequency, gain)| {
                        let frequency = frequency.min(safe_sample_rate * 0.45);
                        Coefficients::<f32>::from_params(
                            Type::PeakingEQ(*gain),
                            safe_sample_rate.hz(),
                            frequency.hz(),
                            Q_BUTTERWORTH_F32,
                        )
                        .ok()
                        .map(DirectForm1::<f32>::new)
                    })
                    .collect()
            })
            .collect();
    }
}

#[derive(Debug, thiserror::Error)]
pub enum AudioProcessError {
    #[error("Channel count must be greater than zero")]
    InvalidChannels,
    #[error("Audio buffer length is not divisible by channel count")]
    InvalidInterleavedLength,
    #[error("Could not resample audio: {0}")]
    Resample(String),
}

#[derive(Debug, thiserror::Error)]
pub enum AudioEngineError {
    #[error("No default audio output device is available")]
    NoOutputDevice,
    #[error("Audio output error: {0}")]
    Cpal(#[from] cpal::Error),
    #[error("Unsupported output sample format: {0:?}")]
    UnsupportedSampleFormat(cpal::SampleFormat),
}

#[derive(Clone, Debug)]
pub struct PlaybackBuffer {
    pub samples: Vec<f32>,
    pub sample_rate: u32,
    pub channels: usize,
}

impl PlaybackBuffer {
    pub fn new(samples: Vec<f32>, sample_rate: u32, channels: usize) -> Self {
        Self {
            samples,
            sample_rate,
            channels,
        }
    }

    pub fn frame_count(&self) -> usize {
        self.samples.len().checked_div(self.channels).unwrap_or(0)
    }

    pub fn duration(&self) -> Duration {
        if self.sample_rate == 0 {
            Duration::ZERO
        } else {
            Duration::from_secs_f64(self.frame_count() as f64 / self.sample_rate as f64)
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TransportState {
    Stopped,
    Playing,
    Paused,
}

#[derive(Clone, Debug)]
pub struct PlaybackState {
    track: Option<Arc<PlaybackTrack>>,
    revision: u64,
    cursor_frame: usize,
    transport: TransportState,
    volume: f32,
}

impl Default for PlaybackState {
    fn default() -> Self {
        Self {
            track: None,
            revision: 0,
            cursor_frame: 0,
            transport: TransportState::Stopped,
            volume: 1.0,
        }
    }
}

impl PlaybackState {
    pub fn load(&mut self, track: Arc<PlaybackBuffer>) {
        self.load_track(PlaybackTrack::single(track));
    }

    pub(crate) fn load_track(&mut self, track: Arc<PlaybackTrack>) {
        self.revision = self.revision.wrapping_add(1);
        self.track = Some(track);
        self.cursor_frame = 0;
        self.transport = TransportState::Stopped;
    }

    pub(crate) fn replace_buffer(&mut self, buffer: Arc<PlaybackTrack>) {
        self.revision = self.revision.wrapping_add(1);
        if let Some(previous) = &self.track {
            let frames = buffer.frame_count();
            if self.cursor_frame >= previous.frame_count() {
                self.cursor_frame = frames;
            } else if previous.sample_rate != 0 {
                let rate = u128::from(previous.sample_rate);
                let scaled = self.cursor_frame as u128 * u128::from(buffer.sample_rate);
                self.cursor_frame = ((scaled + rate / 2) / rate).min(frames as u128) as usize;
            }
        }
        self.track = Some(buffer);
    }

    pub fn clear(&mut self) {
        self.track = None;
        self.revision = self.revision.wrapping_add(1);
        self.cursor_frame = 0;
        self.transport = TransportState::Stopped;
    }

    pub fn play(&mut self) {
        let Some(track) = &self.track else { return };
        let chunks = track.read();
        if chunks.ready == 0 {
            return;
        }
        if chunks.complete && self.cursor_frame >= chunks.ready {
            self.cursor_frame = 0;
            self.revision = self.revision.wrapping_add(1);
        }
        self.transport = TransportState::Playing;
    }

    pub fn pause(&mut self) {
        if self.transport == TransportState::Playing {
            self.transport = TransportState::Paused;
        }
    }

    pub fn toggle_playback(&mut self) {
        match self.transport {
            TransportState::Playing => self.pause(),
            TransportState::Paused | TransportState::Stopped => self.play(),
        }
    }

    pub fn seek_seconds(&mut self, seconds: f32) {
        if let Some(track) = &self.track {
            // The displayed f32 duration can round down by several samples.
            let target = if seconds >= track.duration().as_secs_f32() {
                usize::MAX
            } else {
                (f64::from(seconds) * f64::from(track.sample_rate)).round() as usize
            };
            self.set_cursor_frame(target);
        }
    }

    pub fn skip_seconds(&mut self, delta: f32) {
        if let Some(track) = &self.track {
            let frames = (f64::from(delta) * f64::from(track.sample_rate)).round() as isize;
            self.set_cursor_frame(self.cursor_frame.saturating_add_signed(frames));
        }
    }

    pub fn position_seconds(&self) -> f32 {
        self.track.as_ref().map_or(0.0, |track| {
            (self.cursor_frame as f64 / f64::from(track.sample_rate.max(1))) as f32
        })
    }

    pub fn duration(&self) -> Duration {
        self.track
            .as_ref()
            .map(|track| track.duration())
            .unwrap_or(Duration::ZERO)
    }

    pub fn transport(&self) -> TransportState {
        self.transport
    }

    /// The fader position (0..=1), as shown on the volume slider.
    pub fn volume(&self) -> f32 {
        self.volume
    }

    pub fn set_volume(&mut self, volume: f32) {
        self.volume = volume.clamp(0.0, 1.0);
    }

    /// Amplitude gain for the current fader position.
    ///
    /// A straight linear map (fader == amplitude). An earlier log/exponential
    /// taper was "correct" perceptually but made the bottom half of the slider
    /// nearly silent (≈ −36 dB at 40%), so it's gone. Fader 1.0 == unity; 0.0 ==
    /// silence.
    pub fn gain(&self) -> f32 {
        self.volume.clamp(0.0, 1.0)
    }

    pub fn track(&self) -> Option<Arc<PlaybackTrack>> {
        self.track.clone()
    }

    pub fn cursor_frame(&self) -> usize {
        self.cursor_frame
    }

    pub fn set_cursor_frame(&mut self, cursor_frame: usize) {
        let ready = self.track.as_ref().map_or(0, |track| track.read().ready);
        self.cursor_frame = cursor_frame.min(ready);
        self.revision = self.revision.wrapping_add(1);
    }

    pub(crate) fn snapshot(&self) -> PlaybackSnapshot {
        PlaybackSnapshot {
            transport: self.transport(),
            position_seconds: self.position_seconds(),
            duration: self.duration(),
            volume: self.volume(),
            has_track: self.track.is_some(),
            revision: self.revision,
            ready_fraction: self.track.as_ref().map_or(0.0, |track| {
                let frames = track.frame_count();
                (track.read().ready as f64 / frames.max(1) as f64).min(1.0) as f32
            }),
        }
    }
}

#[derive(Clone, Debug)]
pub struct PlaybackSnapshot {
    pub transport: TransportState,
    pub position_seconds: f32,
    pub duration: Duration,
    pub volume: f32,
    pub has_track: bool,
    pub revision: u64,
    pub ready_fraction: f32,
}

/// Peak/clip readings drained from the audio tap once per UI frame.
#[derive(Clone, Copy, Debug, Default)]
pub struct VizLevels {
    /// Peak `|sample|` of the final mix since the last drain, measured *before*
    /// the output clamp — so a value `> 1.0` means the signal is clipping.
    pub peak: f32,
    /// True if any sample exceeded full scale since the last drain.
    pub clipped: bool,
}

/// Mono output samples retained for the live spectrum FFT. Matches the analyzer's
/// window so the UI can always read a full frame's worth. Power of two so the ring
/// wrap is a cheap mask.
const VIZ_RING: usize = 2048;

/// Real-time visualization tap. The audio callback writes the final (post-EQ,
/// post-gain) mono mix into a ring and tracks peak/clip; the UI drains it each
/// frame. Deliberately trivial so the realtime thread does almost no extra work.
struct VizTap {
    ring: Box<[f32; VIZ_RING]>,
    write: usize,
    peak: f32,
    clipped: bool,
}

impl VizTap {
    fn new() -> Self {
        Self {
            ring: Box::new([0.0; VIZ_RING]),
            write: 0,
            peak: 0.0,
            clipped: false,
        }
    }

    #[inline]
    fn push(&mut self, mono: f32, frame_peak: f32) {
        self.ring[self.write] = mono;
        self.write = (self.write + 1) % VIZ_RING;
        self.peak = self.peak.max(frame_peak);
        self.clipped |= frame_peak > 1.0;
    }

    /// Copy the ring into `out` (chronological, oldest-first) and reset peak/clip.
    fn drain(&mut self, out: &mut Vec<f32>) -> VizLevels {
        out.clear();
        out.extend_from_slice(&self.ring[self.write..]);
        out.extend_from_slice(&self.ring[..self.write]);
        let levels = VizLevels {
            peak: self.peak,
            clipped: self.clipped,
        };
        self.peak = 0.0;
        self.clipped = false;
        levels
    }
}

struct EngineShared {
    playback: PlaybackState,
    eq_settings: EqSettings,
    eq_processor: EqProcessor,
    output_channels: usize,
    viz: VizTap,
    conversion_scratch: Vec<f32>,
    rendered_revision: u64,
}

impl EngineShared {
    fn new(sample_rate: u32, output_channels: usize) -> Self {
        let eq_settings = EqSettings::default();
        Self {
            playback: PlaybackState::default(),
            eq_settings,
            eq_processor: EqProcessor::new(sample_rate, output_channels, eq_settings),
            output_channels,
            viz: VizTap::new(),
            conversion_scratch: Vec::new(),
            rendered_revision: 0,
        }
    }

    fn reset_if_moved(&mut self) {
        if self.playback.revision != self.rendered_revision {
            self.eq_processor.reset_history();
            self.viz.ring.fill(0.0);
            self.viz.peak = 0.0;
            self.viz.clipped = false;
            self.rendered_revision = self.playback.revision;
        }
    }

    fn write_output(&mut self, output: &mut [f32]) {
        self.reset_if_moved();
        let Some(track) = self.playback.track.as_ref() else {
            output.fill(0.0);
            return;
        };
        if self.playback.transport != TransportState::Playing {
            output.fill(0.0);
            return;
        }
        let channels = self.output_channels;
        let gain = self.playback.gain();
        let chunks = track.read();
        let mut input = chunks.samples_at(self.playback.cursor_frame);
        // Store only real channels. Mono is duplicated to the front pair,
        // and unused speakers don't dilute either the waveform or FFT tap.
        let active = if track.channels == 1 {
            2.min(channels)
        } else {
            track.channels.min(channels)
        };
        for frame in output.chunks_exact_mut(channels) {
            if input.is_empty() {
                input = chunks.samples_at(self.playback.cursor_frame);
                if input.is_empty() {
                    frame.fill(0.0);
                    continue;
                }
            }
            let (source, rest) = input.split_at(track.channels);
            input = rest;
            for (channel, sample) in frame[..active].iter_mut().enumerate() {
                let value = source[channel.min(track.channels - 1)];
                *sample = if value.is_finite() { value } else { 0.0 };
            }
            frame[active..].fill(0.0);
            self.eq_processor.process_frame(&mut frame[..active]);
            let mut mono = 0.0;
            let mut peak = 0.0_f32;
            for sample in &mut frame[..active] {
                *sample *= gain;
                if !sample.is_finite() {
                    *sample = 0.0;
                }
                mono += *sample;
                peak = peak.max(sample.abs());
                *sample = sample.clamp(-1.0, 1.0);
            }
            self.viz.push(mono / active as f32, peak);
            self.playback.cursor_frame += 1;
        }
        output.chunks_exact_mut(channels).into_remainder().fill(0.0);
        // Starvation is temporary. Only the writer can declare EOF.
        if chunks.complete && self.playback.cursor_frame >= chunks.ready {
            self.playback.transport = TransportState::Stopped;
        }
    }
}

pub struct AudioEngine {
    shared: Arc<Mutex<EngineShared>>,
    _stream: cpal::Stream,
    output_sample_rate: u32,
    output_channels: usize,
    output_errors: Receiver<cpal::Error>,
}

impl AudioEngine {
    pub fn new() -> Result<Self, AudioEngineError> {
        Self::with_error_wake(|| {})
    }

    pub(crate) fn with_error_wake(
        wake: impl Fn() + Send + 'static,
    ) -> Result<Self, AudioEngineError> {
        let host = cpal::default_host();
        let device = host
            .default_output_device()
            .ok_or(AudioEngineError::NoOutputDevice)?;
        let supported_config = device.default_output_config()?;
        let sample_format = supported_config.sample_format();
        let stream_config: cpal::StreamConfig = supported_config.into();
        let output_sample_rate = stream_config.sample_rate;
        let output_channels = stream_config.channels as usize;
        let shared = Arc::new(Mutex::new(EngineShared::new(
            output_sample_rate,
            output_channels,
        )));

        let (output_error_tx, output_errors) = mpsc::sync_channel(1);
        let error_callback = move |error: cpal::Error| {
            eprintln!("audio stream error: {error}");
            if matches!(
                error.kind(),
                cpal::ErrorKind::DeviceBusy
                    | cpal::ErrorKind::DeviceNotAvailable
                    | cpal::ErrorKind::HostUnavailable
                    | cpal::ErrorKind::StreamInvalidated
                    | cpal::ErrorKind::BackendError
            ) && output_error_tx.try_send(error).is_ok()
            {
                wake();
            }
        };
        let stream = match sample_format {
            cpal::SampleFormat::F32 => {
                let shared = Arc::clone(&shared);
                device.build_output_stream(
                    stream_config,
                    move |output: &mut [f32], _| fill_output_f32(output, &shared),
                    error_callback,
                    None,
                )?
            }
            cpal::SampleFormat::I16 => {
                let shared = Arc::clone(&shared);
                device.build_output_stream(
                    stream_config,
                    move |output: &mut [i16], _| fill_output_i16(output, &shared),
                    error_callback,
                    None,
                )?
            }
            cpal::SampleFormat::U16 => {
                let shared = Arc::clone(&shared);
                device.build_output_stream(
                    stream_config,
                    move |output: &mut [u16], _| fill_output_u16(output, &shared),
                    error_callback,
                    None,
                )?
            }
            other => return Err(AudioEngineError::UnsupportedSampleFormat(other)),
        };

        stream.play()?;

        Ok(Self {
            shared,
            _stream: stream,
            output_sample_rate,
            output_channels,
            output_errors,
        })
    }

    pub(crate) fn take_output_error(&self) -> Option<cpal::Error> {
        self.output_errors.try_recv().ok()
    }

    pub(crate) fn suspend_playback(&self) -> PlaybackState {
        self.with_shared(|shared| std::mem::take(&mut shared.playback))
    }

    pub(crate) fn restore_playback(&self, playback: PlaybackState) {
        self.with_shared(|shared| shared.playback = playback);
    }

    pub fn output_sample_rate(&self) -> u32 {
        self.output_sample_rate
    }

    pub fn output_channels(&self) -> usize {
        self.output_channels
    }

    pub fn load(&self, track: Arc<PlaybackBuffer>) {
        self.load_track(PlaybackTrack::single(track));
    }

    pub(crate) fn load_track(&self, track: Arc<PlaybackTrack>) {
        let previous = self.with_shared(|shared| {
            let previous = shared.playback.track.take();
            shared.playback.load_track(track);
            previous
        });
        // Releasing a long set can take time. Let the audio callback run
        // while the old allocation is freed.
        drop(previous);
    }

    pub fn toggle_playback(&self) {
        self.with_shared(|shared| shared.playback.toggle_playback());
    }

    pub fn play(&self) {
        self.with_shared(|shared| shared.playback.play());
    }

    pub fn pause(&self) {
        self.with_shared(|shared| shared.playback.pause());
    }

    pub fn seek_seconds(&self, seconds: f32) {
        self.with_shared(|shared| shared.playback.seek_seconds(seconds));
    }

    pub fn skip_seconds(&self, seconds: f32) {
        self.with_shared(|shared| shared.playback.skip_seconds(seconds));
    }

    pub fn set_volume(&self, volume: f32) {
        self.with_shared(|shared| shared.playback.set_volume(volume));
    }

    pub fn snapshot(&self) -> PlaybackSnapshot {
        self.with_shared(|shared| shared.playback.snapshot())
    }

    /// Drain the visualization tap into `out` (reused to avoid per-frame
    /// allocations); returns the recent mono window in `out` plus peak/clip.
    pub fn drain_viz(&self, out: &mut Vec<f32>) -> VizLevels {
        self.with_shared(|shared| {
            shared.reset_if_moved();
            shared.viz.drain(out)
        })
    }

    pub fn eq_settings(&self) -> EqSettings {
        self.with_shared(|shared| shared.eq_settings)
    }

    pub fn set_eq_settings(&self, settings: EqSettings) {
        self.with_shared(|shared| {
            shared.eq_settings = settings;
            shared.eq_processor.update_settings(settings);
        });
    }

    fn with_shared<T>(&self, f: impl FnOnce(&mut EngineShared) -> T) -> T {
        let mut shared = self
            .shared
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        f(&mut shared)
    }
}

fn fill_output_f32(output: &mut [f32], shared: &Arc<Mutex<EngineShared>>) {
    let mut buffer = shared
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    buffer.write_output(output);
}

fn fill_output_i16(output: &mut [i16], shared: &Arc<Mutex<EngineShared>>) {
    fill_output_converted(output, shared, |sample| (sample * i16::MAX as f32) as i16);
}

fn fill_output_u16(output: &mut [u16], shared: &Arc<Mutex<EngineShared>>) {
    fill_output_converted(output, shared, |sample| {
        let normalized = sample * 0.5 + 0.5;
        (normalized * u16::MAX as f32).round() as u16
    });
}

fn fill_output_converted<T>(
    output: &mut [T],
    shared: &Arc<Mutex<EngineShared>>,
    convert: impl Fn(f32) -> T,
) {
    let mut engine = shared
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let mut scratch = std::mem::take(&mut engine.conversion_scratch);
    scratch.resize(output.len(), 0.0);
    engine.write_output(&mut scratch);
    for (out, &sample) in output.iter_mut().zip(&scratch) {
        *out = convert(sample);
    }
    engine.conversion_scratch = scratch;
}

/// Takes the buffer by value so the common case — a device whose layout already
/// matches the file — hands the same allocation straight back instead of cloning
/// the whole track.
pub fn remix_channels(
    samples: Vec<f32>,
    input_channels: usize,
    output_channels: usize,
) -> Vec<f32> {
    if samples.is_empty() || input_channels == 0 || output_channels == 0 {
        return Vec::new();
    }

    if input_channels == output_channels {
        return samples;
    }

    let frame_count = samples.len() / input_channels;
    let mut remixed = Vec::with_capacity(frame_count * output_channels);

    for frame in 0..frame_count {
        let input_offset = frame * input_channels;
        if output_channels == 1 {
            let sum: f32 = samples[input_offset..input_offset + input_channels]
                .iter()
                .copied()
                .sum();
            remixed.push(sum / input_channels as f32);
        } else if input_channels == 1 {
            let sample = samples[input_offset];
            remixed.extend([sample, sample]);
            remixed.extend(std::iter::repeat_n(0.0, output_channels - 2));
        } else {
            let copied = input_channels.min(output_channels);
            remixed.extend_from_slice(&samples[input_offset..input_offset + copied]);
            remixed.extend(std::iter::repeat_n(0.0, output_channels - copied));
        }
    }

    remixed
}

pub(crate) fn remix_track_channels(
    samples: Vec<f32>,
    input_channels: usize,
    layout: Option<&Channels>,
    output_channels: usize,
) -> Vec<f32> {
    if output_channels != 2 || input_channels <= 2 {
        return remix_channels(samples, input_channels, output_channels);
    }

    let mut weights: Vec<_> = match layout {
        Some(Channels::Positioned(positions)) => positions.iter().map(stereo_weights).collect(),
        Some(Channels::Custom(labels)) => labels
            .iter()
            .map(|label| match label {
                ChannelLabel::Positioned(position) => stereo_weights(*position),
                _ => [0.5, 0.5],
            })
            .collect(),
        _ => return remix_channels(samples, input_channels, output_channels),
    };
    if weights.len() != input_channels {
        return remix_channels(samples, input_channels, output_channels);
    }
    // Scale both sides together to preserve stereo balance and leave headroom
    // when several input channels peak at the same time.
    let left_sum: f32 = weights.iter().map(|weight| weight[0]).sum();
    let right_sum: f32 = weights.iter().map(|weight| weight[1]).sum();
    let scale = left_sum.max(right_sum).max(1.0).recip();
    for [left, right] in &mut weights {
        *left *= scale;
        *right *= scale;
    }
    samples
        .chunks_exact(input_channels)
        .flat_map(|frame| {
            let mut stereo = [0.0; 2];
            for (&sample, &[left, right]) in frame.iter().zip(&weights) {
                stereo[0] += sample * left;
                stereo[1] += sample * right;
            }
            stereo
        })
        .collect()
}

fn stereo_weights(position: Position) -> [f32; 2] {
    use std::f32::consts::FRAC_1_SQRT_2 as MIX;

    match position {
        Position::FRONT_LEFT => [1.0, 0.0],
        Position::FRONT_RIGHT => [0.0, 1.0],
        Position::LFE1 | Position::LFE2 => [0.0, 0.0],
        Position::REAR_LEFT
        | Position::SIDE_LEFT
        | Position::FRONT_LEFT_CENTER
        | Position::TOP_FRONT_LEFT
        | Position::TOP_REAR_LEFT
        | Position::TOP_SIDE_LEFT
        | Position::BOTTOM_FRONT_LEFT
        | Position::FRONT_LEFT_WIDE => [MIX, 0.0],
        Position::REAR_RIGHT
        | Position::SIDE_RIGHT
        | Position::FRONT_RIGHT_CENTER
        | Position::TOP_FRONT_RIGHT
        | Position::TOP_REAR_RIGHT
        | Position::TOP_SIDE_RIGHT
        | Position::BOTTOM_FRONT_RIGHT
        | Position::FRONT_RIGHT_WIDE => [0.0, MIX],
        _ => [MIX, MIX],
    }
}

/// Takes the buffer by value so a device already running at the file's rate
/// returns the same allocation rather than a full duplicate of the track.
pub fn resample_interleaved(
    samples: Vec<f32>,
    channels: usize,
    input_rate: u32,
    output_rate: u32,
) -> Result<Vec<f32>, AudioProcessError> {
    if channels == 0 {
        return Err(AudioProcessError::InvalidChannels);
    }
    if !samples.len().is_multiple_of(channels) {
        return Err(AudioProcessError::InvalidInterleavedLength);
    }
    if input_rate == output_rate {
        return Ok(samples);
    }
    if samples.is_empty() {
        return Ok(Vec::new());
    }

    let input_frames = samples.len() / channels;
    // Resample directly in f32. Promoting the whole clip to f64 (and back) just
    // to feed the resampler doubled both the memory footprint and the work for
    // no audible benefit.
    let input_adapter = InterleavedSlice::new(&samples, channels, input_frames)
        .map_err(|error| AudioProcessError::Resample(error.to_string()))?;

    let chunk_size = input_frames.clamp(16, 4096);
    let mut resampler = Fft::<f32>::new_custom(
        input_rate as usize,
        output_rate as usize,
        chunk_size,
        2,
        channels,
        WindowFunction::BlackmanHarris2,
        FixedSync::Both,
    )
    .map_err(|error| AudioProcessError::Resample(error.to_string()))?;

    resampler
        .process_all(&input_adapter, input_frames, None)
        .map(|output| output.take_data())
        .map_err(|error| AudioProcessError::Resample(error.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::queue::TrackWriter;

    fn with_eq() -> EngineShared {
        let mut engine = EngineShared::new(44_100, 1);
        let mut eq = EqSettings::default();
        eq.set_gain(7, 12.0);
        engine.eq_processor.update_settings(eq);
        let mut data = vec![0.0; 512];
        data[511] = 0.75;
        engine
            .playback
            .load(Arc::new(PlaybackBuffer::new(data, 44_100, 1)));
        engine.playback.play();
        engine.write_output(&mut [0.0; 512]);
        engine
    }

    #[test]
    fn loads_seeks_and_restarts_clear_eq_and_visualization_history() {
        for mode in ["load", "seek", "skip", "replay"] {
            let mut engine = with_eq();
            match mode {
                "load" => {
                    engine
                        .playback
                        .load(Arc::new(PlaybackBuffer::new(vec![0.0; 512], 44_100, 1)))
                }
                "seek" => engine.playback.seek_seconds(0.001),
                "skip" => engine.playback.skip_seconds(-1.0),
                _ => (),
            }
            engine.playback.play();
            let mut out = [1.0; 64];
            engine.write_output(&mut out);
            assert_eq!(out, [0.0; 64], "{mode}");
            let mut viz = vec![];
            let levels = engine.viz.drain(&mut viz);
            assert!(viz.iter().all(|s| *s == 0.0));
            assert_eq!(levels.peak, 0.0);
        }
    }

    #[test]
    fn pause_maintains_filter_history_but_a_muted_tail_is_silent() {
        for muted in [false, true] {
            let mut engine = with_eq();
            engine.playback.load(Arc::new(PlaybackBuffer::new(
                vec![0.75, 0.0, 0.0],
                44_100,
                1,
            )));
            engine.playback.play();
            engine.write_output(&mut [0.0]);
            engine.playback.pause();
            let mut out = [0.0];
            engine.write_output(&mut out);
            assert_eq!(out, [0.0]);
            if muted {
                engine.playback.set_volume(0.0);
            }
            engine.playback.play();
            engine.write_output(&mut out);
            assert_eq!(out[0] == 0.0, muted);
        }
    }

    #[test]
    fn invalid_samples_do_not_reach_the_device_or_poison_eq() {
        let mut engine = with_eq();
        engine.playback.load(Arc::new(PlaybackBuffer::new(
            vec![f32::NAN, f32::MAX, f32::INFINITY, 0.0, 0.2],
            44_100,
            1,
        )));
        engine.playback.play();
        let mut out = [0.0; 5];
        engine.write_output(&mut out);
        assert!(out.iter().all(|s| s.is_finite() && s.abs() <= 1.0));
        assert!(out[4].abs() > 0.0);
    }

    #[test]
    fn starvation_waits_for_more_frames_and_only_real_eof_stops() {
        let writer = TrackWriter::new(10, 1, Some(100));
        writer.append(vec![0.1, 0.2]);
        let mut engine = EngineShared::new(10, 1);
        engine.playback.load_track(Arc::clone(&writer.0));
        engine.playback.play();
        assert_eq!(engine.playback.duration(), Duration::from_secs(10));
        let mut out = [1.0; 4];
        engine.write_output(&mut out);
        assert_eq!(out, [0.1, 0.2, 0.0, 0.0]);
        assert_eq!(engine.playback.transport(), TransportState::Playing);
        engine.playback.seek_seconds(9.0);
        assert_eq!(engine.playback.cursor_frame(), 2);
        writer.append(vec![0.3]);
        writer.append(vec![0.4, 0.5, 0.6]);
        drop(writer);
        engine.write_output(&mut out);
        assert_eq!(out, [0.3, 0.4, 0.5, 0.6]);
        assert_eq!(engine.playback.transport(), TransportState::Stopped);
        assert_eq!(engine.playback.duration(), Duration::from_millis(600));
        engine.playback.play();
        engine.write_output(&mut out);
        assert_eq!(out, [0.1, 0.2, 0.3, 0.4]);
    }

    #[test]
    fn extra_speakers_stay_silent_without_attenuating_the_spectrum() {
        for input in [1, 2] {
            for output in [2, 6, 8] {
                let mut engine = EngineShared::new(44_100, output);
                engine.playback.load(Arc::new(PlaybackBuffer::new(
                    vec![0.5; input],
                    44_100,
                    input,
                )));
                engine.playback.play();
                let mut frame = vec![1.0; output];
                engine.write_output(&mut frame);
                assert_eq!(frame[..2], [0.5; 2]);
                assert!(frame[2..].iter().all(|v| *v == 0.0));
                let mut viz = vec![];
                engine.viz.drain(&mut viz);
                assert_eq!(viz.last(), Some(&0.5));
            }
        }
    }

    #[test]
    fn changing_output_rate_preserves_position_and_playing_state() {
        let mut playback = PlaybackState::default();
        playback.load(Arc::new(PlaybackBuffer::new(vec![0.0; 44_100], 44_100, 1)));
        playback.set_cursor_frame(11_025);
        playback.set_volume(0.4);
        playback.play();

        playback.replace_buffer(PlaybackTrack::single(Arc::new(PlaybackBuffer::new(
            vec![0.0; 96_000],
            48_000,
            2,
        ))));

        assert_eq!(playback.cursor_frame(), 12_000);
        assert_eq!(playback.transport(), TransportState::Playing);
        assert_eq!(playback.volume(), 0.4);
    }

    #[test]
    fn changing_output_keeps_a_paused_track_at_its_end() {
        let mut playback = PlaybackState::default();
        playback.load(Arc::new(PlaybackBuffer::new(vec![0.0; 3], 44_100, 1)));
        playback.play();
        playback.pause();
        playback.set_cursor_frame(3);

        playback.replace_buffer(PlaybackTrack::single(Arc::new(PlaybackBuffer::new(
            vec![0.0; 4],
            48_000,
            1,
        ))));

        assert_eq!(playback.cursor_frame(), 4);
        assert_eq!(playback.transport(), TransportState::Paused);
    }
}
