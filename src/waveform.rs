use biquad::{Biquad, Coefficients, DirectForm1, Q_BUTTERWORTH_F32, ToHertz, Type};

/// Peak (max absolute amplitude) per bin, normalized to 0..=1. This is the
/// amplitude-accurate reduction — it traces the true peak envelope, which is why
/// loud masters render as a near-solid block.
pub fn build_waveform(samples: &[f32], channels: usize, bin_count: usize) -> Vec<f32> {
    if samples.is_empty() || channels == 0 || bin_count == 0 {
        return Vec::new();
    }

    let frame_count = samples.len() / channels;
    if frame_count == 0 {
        return vec![0.0; bin_count];
    }

    (0..bin_count)
        .map(|bin| {
            let start_frame = bin * frame_count / bin_count;
            let end_frame = ((bin + 1) * frame_count / bin_count).max(start_frame + 1);
            let end_frame = end_frame.min(frame_count);

            let mut peak = 0.0_f32;
            for frame in start_frame..end_frame {
                let sample_offset = frame * channels;
                let mut frame_peak = 0.0_f32;
                for channel in 0..channels {
                    frame_peak = frame_peak.max(samples[sample_offset + channel].abs());
                }
                peak = peak.max(frame_peak);
            }

            peak.clamp(0.0, 1.0)
        })
        .collect()
}

/// How a column of samples is collapsed into one drawn value.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum ReductionMode {
    /// Loudest sample in the bin — accurate, but loud music fills the height.
    Peak,
    /// Average energy in the bin — shorter and reveals the track's dynamics.
    Rms,
}

/// How waveform columns are colored.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum ColorMode {
    /// Single played/unplayed color.
    Solid,
    /// Traktor-style additive RGB from the low/mid/high band energies.
    Spectral,
}

/// Live, tweakable parameters for *drawing* the waveform. These never touch the
/// stored analysis (which stays amplitude-accurate) — they only reshape the draw.
/// `#[serde(default)]` lets a persisted config survive fields being added/removed.
#[derive(Clone, Copy, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct WaveformParams {
    /// Number of drawn bars across the width.
    pub bins: usize,
    pub mode: ReductionMode,
    /// Vertical curve applied to each bar (`< 1.0` lifts quiet parts).
    pub gamma: f32,
    /// Overall amplitude multiplier.
    pub height_scale: f32,
    /// Moving-average radius over columns (0 = off).
    pub smoothing: usize,
    /// Mirror around the centerline (vs. baseline-up bars).
    pub mirror: bool,
    pub color_mode: ColorMode,
}

impl Default for WaveformParams {
    fn default() -> Self {
        Self {
            bins: 1100,
            mode: ReductionMode::Rms,
            gamma: 0.65,
            height_scale: 1.4,
            smoothing: 1,
            mirror: true,
            color_mode: ColorMode::Spectral,
        }
    }
}

/// Per-bin analysis baked once at decode time. All vectors share the same length.
/// `peak`/`rms` are the two reductions; `low`/`mid`/`high` are band energies used
/// for Traktor-style spectral coloring.
#[derive(Clone, Debug, Default)]
pub struct WaveformAnalysis {
    pub peak: Vec<f32>,
    pub rms: Vec<f32>,
    pub low: Vec<f32>,
    pub mid: Vec<f32>,
    pub high: Vec<f32>,
}

impl WaveformAnalysis {
    pub fn len(&self) -> usize {
        self.peak.len()
    }

    pub fn is_empty(&self) -> bool {
        self.peak.is_empty()
    }

    /// The per-bin amplitude array for the chosen reduction.
    pub fn amplitude(&self, mode: ReductionMode) -> &[f32] {
        match mode {
            ReductionMode::Peak => &self.peak,
            ReductionMode::Rms => &self.rms,
        }
    }
}

/// One-pass biquad filter at `f0`, or `None` if the coefficients are invalid for
/// this sample rate.
fn band_filter(filter_type: Type<f32>, sample_rate: f32, f0: f32) -> Option<DirectForm1<f32>> {
    let f0 = f0.min(sample_rate * 0.45);
    Coefficients::<f32>::from_params(filter_type, sample_rate.hz(), f0.hz(), Q_BUTTERWORTH_F32)
        .ok()
        .map(DirectForm1::<f32>::new)
}

/// Build the full per-bin analysis: peak, RMS, and low/mid/high band energies.
/// The band split runs three biquads continuously over a mono mixdown and
/// accumulates RMS per bin. Peak and RMS share bin boundaries, and RMS uses
/// each channel's power so stereo phase cannot erase the amplitude envelope.
pub fn analyze_waveform(
    samples: &[f32],
    channels: usize,
    sample_rate: u32,
    bin_count: usize,
) -> WaveformAnalysis {
    if samples.is_empty() || channels == 0 || bin_count == 0 {
        return WaveformAnalysis::default();
    }
    let mut analyzer =
        WaveformAnalyzer::new(channels, sample_rate, samples.len() / channels, bin_count);
    analyzer.push(samples);
    analyzer.finish()
}

/// The same filter history and bin boundaries are used for whole buffers and
/// progressive updates. Incomplete bins stay blank until all their frames arrive.
pub(crate) struct WaveformAnalyzer {
    channels: usize,
    expected: usize,
    requested: usize,
    cursor: usize,
    bin: usize,
    peak: f32,
    power: [f64; 4],
    filters: [Option<DirectForm1<f32>>; 3],
    values: WaveformAnalysis,
}

impl WaveformAnalyzer {
    pub fn new(channels: usize, sample_rate: u32, expected: usize, requested: usize) -> Self {
        let fs = sample_rate.max(1) as f32;
        let bins = requested.min(expected.max(1));
        Self {
            channels,
            expected,
            requested,
            cursor: 0,
            bin: 0,
            peak: 0.0,
            power: [0.0; 4],
            filters: [
                band_filter(Type::LowPass, fs, 250.0),
                band_filter(Type::BandPass, fs, 900.0),
                band_filter(Type::HighPass, fs, 4000.0),
            ],
            values: WaveformAnalysis {
                peak: vec![0.0; bins],
                rms: vec![0.0; bins],
                low: vec![0.0; bins],
                mid: vec![0.0; bins],
                high: vec![0.0; bins],
            },
        }
    }

    pub fn push(&mut self, mut samples: &[f32]) {
        let bins = self.values.len();
        while samples.len() >= self.channels && self.cursor < self.expected && self.bin < bins {
            let boundary = |i: usize| (i as u128 * self.expected as u128 / bins as u128) as usize;
            let end = boundary(self.bin + 1);
            let take = (end - self.cursor).min(samples.len() / self.channels);
            let (part, rest) = samples.split_at(take * self.channels);
            samples = rest;
            for frame in part.chunks_exact(self.channels) {
                let mut mono = 0.0;
                for &sample in frame {
                    self.peak = self.peak.max(sample.abs());
                    self.power[0] += f64::from(sample * sample);
                    mono += sample;
                }
                mono /= self.channels as f32;
                for (filter, sum) in self.filters.iter_mut().zip(&mut self.power[1..]) {
                    if let Some(filter) = filter {
                        let value = filter.run(mono);
                        *sum += f64::from(value * value);
                    }
                }
            }
            self.cursor += take;
            if self.cursor == end {
                let frames = end - boundary(self.bin);
                let rms = |power: f64, count: usize| {
                    ((power / count as f64).sqrt() as f32).clamp(0.0, 1.0)
                };
                self.values.peak[self.bin] = self.peak.clamp(0.0, 1.0);
                self.values.rms[self.bin] = rms(self.power[0], frames * self.channels);
                self.values.low[self.bin] = rms(self.power[1], frames);
                self.values.mid[self.bin] = rms(self.power[2], frames);
                self.values.high[self.bin] = rms(self.power[3], frames);
                self.bin += 1;
                self.peak = 0.0;
                self.power = [0.0; 4];
            }
        }
    }

    pub fn snapshot(&self) -> WaveformAnalysis {
        self.values.clone()
    }

    pub fn finish(self) -> WaveformAnalysis {
        let mut analysis = self.values;
        let bins = analysis.len();
        if bins < self.requested {
            for values in [
                &mut analysis.peak,
                &mut analysis.rms,
                &mut analysis.low,
                &mut analysis.mid,
                &mut analysis.high,
            ] {
                *values = (0..self.requested)
                    .map(|bin| values[bin * bins / self.requested])
                    .collect();
            }
        }
        analysis
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn packet_boundaries_do_not_change_spectral_or_amplitude_bins() {
        for channels in [1, 2, 6] {
            for frames in [3, 1000, 44101] {
                let data: Vec<_> = (0..frames * channels)
                    .map(|i| (i % 77) as f32 / 77.0 - 0.5)
                    .collect();
                let expected = analyze_waveform(&data, channels, 44100, 2000);
                assert_eq!(expected.peak, build_waveform(&data, channels, 2000));
                let mut analyzer = WaveformAnalyzer::new(channels, 44100, frames, 2000);
                for block in data.chunks(127 * channels) {
                    analyzer.push(block);
                }
                let actual = analyzer.finish();
                assert_eq!(actual.peak, expected.peak);
                assert_eq!(actual.rms, expected.rms);
                assert_eq!(actual.low, expected.low);
                assert_eq!(actual.mid, expected.mid);
                assert_eq!(actual.high, expected.high);
            }
        }
    }
}
