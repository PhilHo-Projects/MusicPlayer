//! Keep a single FFT state across all decoded packets. Trim its delay once,
//! including when the entire input is shorter than one FFT block.
use crate::{
    audio::{AudioProcessError, remix_track_channels},
    queue::TrackWriter,
};
use rubato::{
    Fft, FixedSync, Indexing, Resampler, WindowFunction,
    audioadapter_buffers::direct::InterleavedSlice,
};
use symphonia::core::audio::Channels;

pub(crate) const CHUNK_FRAMES: usize = 32_768;

pub(crate) struct Converter {
    pub writer: TrackWriter,
    input_channels: usize,
    layout: Option<Channels>,
    rate: Option<RateChange>,
}

fn scale(frames: usize, from: u32, to: u32) -> usize {
    (frames as u128 * u128::from(to))
        .div_ceil(u128::from(from))
        .min(usize::MAX as u128) as usize
}

impl Converter {
    pub fn new(
        input: (u32, usize),
        layout: Option<&Channels>,
        output: (u32, usize),
        expected: Option<usize>,
    ) -> Result<Self, AudioProcessError> {
        let (from, input_channels) = input;
        let (to, output_channels) = output;
        let channels = input_channels.min(output_channels);
        if channels == 0 {
            return Err(AudioProcessError::InvalidChannels);
        }
        if from == 0 || to == 0 {
            return Err(AudioProcessError::Resample("Invalid sample rate".into()));
        }
        let rate = if from == to {
            None
        } else {
            Some(RateChange::new(from, to, channels, expected)?)
        };
        Ok(Self {
            writer: TrackWriter::new(to, channels, expected.map(|n| scale(n, from, to))),
            input_channels,
            layout: layout.cloned(),
            rate,
        })
    }

    pub fn push(&mut self, samples: Vec<f32>, last: bool) -> Result<(), AudioProcessError> {
        let channels = self.writer.0.channels;
        let samples =
            remix_track_channels(samples, self.input_channels, self.layout.as_ref(), channels);
        let samples = if let Some(rate) = &mut self.rate {
            rate.push(&samples, last)?
        } else {
            samples
        };
        self.writer.append(samples);
        Ok(())
    }
}

struct RateChange {
    fft: Fft<f32>,
    pending: Vec<f32>,
    delay: usize,
    consumed: usize,
    written: usize,
    from: u32,
    to: u32,
}

impl RateChange {
    fn new(
        from: u32,
        to: u32,
        channels: usize,
        frames: Option<usize>,
    ) -> Result<Self, AudioProcessError> {
        let fft = Fft::new_custom(
            from as usize,
            to as usize,
            frames.unwrap_or(4096).clamp(16, 4096),
            2,
            channels,
            WindowFunction::BlackmanHarris2,
            FixedSync::Both,
        )
        .map_err(|err| AudioProcessError::Resample(err.to_string()))?;
        Ok(Self {
            delay: fft.output_delay(),
            fft,
            pending: Vec::new(),
            consumed: 0,
            written: 0,
            from,
            to,
        })
    }

    fn push(&mut self, samples: &[f32], last: bool) -> Result<Vec<f32>, AudioProcessError> {
        let channels = self.fft.nbr_channels();
        self.pending.extend_from_slice(samples);
        let frames = self.pending.len() / channels;
        self.consumed += samples.len() / channels;
        let target = scale(self.consumed, self.from, self.to);
        let input = InterleavedSlice::new(&self.pending, channels, frames)
            .map_err(|err| AudioProcessError::Resample(err.to_string()))?;
        let mut output = Vec::with_capacity((target - self.written) * channels);
        let mut offset = 0;
        while frames - offset >= self.fft.input_frames_next() || (last && self.written < target) {
            let take = (frames - offset).min(self.fft.input_frames_next());
            let index = Indexing::new().input_offset(offset).partial_len(take);
            let block = self
                .fft
                .process(&input, Some(&index))
                .map_err(|err| AudioProcessError::Resample(err.to_string()))?
                .take_data();
            offset += take;
            let skip = self.delay.min(block.len() / channels);
            self.delay -= skip;
            let count = (block.len() / channels - skip).min(target - self.written);
            output.extend_from_slice(&block[skip * channels..(skip + count) * channels]);
            self.written += count;
        }
        self.pending.drain(..offset * channels);
        Ok(output)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::audio::resample_interleaved;

    #[test]
    fn streaming_conversion_matches_batch_including_first_and_last_impulse() {
        for (from, to) in [(44_100, 48_000), (48_000, 44_100), (96_000, 44_100)] {
            for frames in [32, 4096, 32_768, 97_103] {
                let mut input = vec![0.0; frames * 2];
                for index in [0, frames / 3, frames - 1] {
                    input[index * 2] = 0.8;
                    input[index * 2 + 1] = -0.25;
                }
                let reference = resample_interleaved(input.clone(), 2, from, to).unwrap();
                let mut converter = RateChange::new(from, to, 2, Some(frames)).unwrap();
                let mut actual = vec![];
                for chunk in input.chunks(1974) {
                    actual.extend(converter.push(chunk, false).unwrap());
                }
                actual.extend(converter.push(&[], true).unwrap());
                assert_eq!(actual.len(), scale(frames, from, to) * 2);
                assert!(reference.len().abs_diff(actual.len()) <= 2);
                assert!(
                    actual
                        .iter()
                        .zip(reference)
                        .all(|(a, b)| (a - b).abs() < 1e-5)
                );
            }
        }
    }
}
