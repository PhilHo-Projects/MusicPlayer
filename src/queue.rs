//! Append-only audio for the current track. A writer owns one track, so a
//! superseded job cannot append to the next file. Completed chunks stay
//! available for instant seeks and recovery when the original drive is gone.
use crate::audio::PlaybackBuffer;
use std::sync::{Arc, RwLock, RwLockReadGuard};
use std::time::Duration;

#[derive(Debug)]
pub struct PlaybackTrack {
    pub sample_rate: u32,
    pub channels: usize,
    expected: Option<usize>,
    chunks: RwLock<Chunks>,
}

#[derive(Debug, Default)]
pub(crate) struct Chunks {
    // The start index allows variable-size resampler outputs without padding.
    blocks: Vec<(usize, Arc<PlaybackBuffer>)>,
    pub ready: usize,
    pub complete: bool,
}

impl Chunks {
    pub fn samples_at(&self, frame: usize) -> &[f32] {
        if frame >= self.ready {
            return &[];
        }
        let next = self.blocks.partition_point(|(start, _)| *start <= frame);
        let (start, block) = &self.blocks[next - 1];
        &block.samples[(frame - start) * block.channels..block.frame_count() * block.channels]
    }
}

impl PlaybackTrack {
    pub(crate) fn single(buffer: Arc<PlaybackBuffer>) -> Arc<Self> {
        let frames = buffer.frame_count();
        Arc::new(Self {
            sample_rate: buffer.sample_rate,
            channels: buffer.channels,
            expected: Some(frames),
            chunks: RwLock::new(Chunks {
                blocks: vec![(0, buffer)],
                ready: frames,
                complete: true,
            }),
        })
    }

    pub(crate) fn read(&self) -> RwLockReadGuard<'_, Chunks> {
        self.chunks.read().unwrap_or_else(|e| e.into_inner())
    }

    pub(crate) fn has_audio(&self) -> bool {
        self.read().ready > 0
    }

    pub(crate) fn blocks(&self) -> Vec<Arc<PlaybackBuffer>> {
        self.read()
            .blocks
            .iter()
            .map(|(_, block)| Arc::clone(block))
            .collect()
    }

    pub fn frame_count(&self) -> usize {
        let chunks = self.read();
        if chunks.complete {
            chunks.ready
        } else {
            chunks.ready.max(self.expected.unwrap_or(0))
        }
    }

    pub fn duration(&self) -> Duration {
        Duration::from_secs_f64(self.frame_count() as f64 / self.sample_rate.max(1) as f64)
    }
}

pub(crate) struct TrackWriter(pub Arc<PlaybackTrack>);

impl TrackWriter {
    pub fn new(sample_rate: u32, channels: usize, expected: Option<usize>) -> Self {
        Self(Arc::new(PlaybackTrack {
            sample_rate,
            channels,
            expected,
            chunks: RwLock::new(Chunks::default()),
        }))
    }

    pub fn append(&self, samples: Vec<f32>) {
        if samples.is_empty() {
            return;
        }
        let track = &self.0;
        debug_assert!(samples.len().is_multiple_of(track.channels));
        let block = Arc::new(PlaybackBuffer::new(
            samples,
            track.sample_rate,
            track.channels,
        ));
        let mut chunks = track.chunks.write().unwrap_or_else(|e| e.into_inner());
        let start = chunks.ready;
        chunks.ready += block.frame_count();
        chunks.blocks.push((start, block));
    }
}

// Also seal a partial track after cancellation or a failed decode. The
// callback must never wait forever for a producer that no longer exists.
impl Drop for TrackWriter {
    fn drop(&mut self) {
        self.0
            .chunks
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .complete = true;
    }
}
