use crate::{
    audio::PlaybackTrack,
    convert::{CHUNK_FRAMES, Converter},
    decoder::{DecodeError, DecodeResult, StreamInfo, WAVEFORM_BINS, decode_packets, open_source},
    metadata::{TrackInfo, read_track_tags},
    waveform::{WaveformAnalysis, WaveformAnalyzer},
};
use std::{
    fs::File,
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, Instant, SystemTime},
};
use symphonia::core::audio::Channels;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Source {
    path: PathBuf,
    identity: (u64, u64),
    length: u64,
    modified: SystemTime,
}

impl Source {
    fn capture(path: &Path, file: &File) -> Option<Self> {
        let meta = file.metadata().ok()?;
        #[cfg(windows)]
        let identity = {
            let info = winapi_util::file::information(file).ok()?;
            (info.volume_serial_number(), info.file_index())
        };
        #[cfg(unix)]
        let identity = {
            use std::os::unix::fs::MetadataExt;
            (meta.dev(), meta.ino())
        };
        #[cfg(not(any(windows, unix)))]
        let identity = return None;
        Some(Self {
            path: path.to_owned(),
            identity,
            length: meta.len(),
            modified: meta.modified().ok()?,
        })
    }

    fn reopen(&self) -> Option<File> {
        let file = File::open(&self.path).ok()?;
        (Self::capture(&self.path, &file)?.eq(self)).then_some(file)
    }
}

pub(crate) struct LoadedTrack {
    pub info: TrackInfo,
    pub source: Option<Source>,
    pub format: StreamInfo,
    pub waveform: WaveformAnalysis,
    pub warning: Option<String>,
}

pub(crate) enum LoadOutcome {
    Started(Box<LoadedTrack>, Arc<PlaybackTrack>),
    Progress(WaveformAnalysis),
    Finished {
        duration: Duration,
        waveform: WaveformAnalysis,
        warning: Option<String>,
    },
    Failed(String),
}

type Output = (u32, usize);

/// Decode into device-rate chunks. The packet observer sees the source
/// before resampling, downmixing or adding empty output channels.
fn render_file(
    path: &Path,
    file: File,
    output: Option<Output>,
    canceled: &impl Fn() -> bool,
    mut observe: impl FnMut(&StreamInfo, &Arc<PlaybackTrack>, &[f32]),
) -> Result<(DecodeResult, Arc<PlaybackTrack>), DecodeError> {
    let mut converter = None;
    let mut staging = Vec::new();
    let convert_error =
        |err: crate::audio::AudioProcessError| DecodeError::Processing(err.to_string());
    let result = decode_packets(path, file, canceled, |info, packet| {
        let channels = info.layout.count();
        let input = (info.sample_rate, channels);
        let stage = match &mut converter {
            Some(stage) => stage,
            None => converter.insert(
                Converter::new(
                    input,
                    Some(&info.layout),
                    output.unwrap_or(input),
                    info.expected,
                )
                .map_err(convert_error)?,
            ),
        };
        // Split the packet that straddles a block boundary. Appending the
        // whole packet would double the capacity of nearly every block.
        let mut rest = packet;
        let size = CHUNK_FRAMES * channels;
        while !rest.is_empty() {
            if staging.is_empty() {
                staging.reserve_exact(size);
            }
            let take = rest.len().min(size - staging.len());
            staging.extend_from_slice(&rest[..take]);
            rest = &rest[take..];
            if staging.len() == size {
                stage
                    .push(std::mem::take(&mut staging), false)
                    .map_err(convert_error)?;
            }
        }
        observe(info, &stage.writer.0, packet);
        Ok(())
    })?;
    if canceled() {
        return Err(DecodeError::Canceled);
    }
    let mut converter = converter.ok_or_else(|| DecodeError::EmptyAudio {
        path: path.to_owned(),
    })?;
    converter.push(staging, true).map_err(convert_error)?;
    Ok((result, Arc::clone(&converter.writer.0)))
}

pub(crate) fn load_track(
    path: PathBuf,
    output: Option<Output>,
    canceled: impl Fn() -> bool,
    mut notify: impl FnMut(LoadOutcome),
) -> Result<LoadOutcome, DecodeError> {
    if canceled() {
        return Err(DecodeError::Canceled);
    }
    let file = open_source(&path)?;
    let source = Source::capture(&path, &file);
    let info = read_track_tags(&path).unwrap_or_else(|_| TrackInfo::fallback(path.clone()));
    let mut pending = Some((info, source));
    let mut last_update = Instant::now();
    let mut analyzer = None;
    let mut frames = 0usize;
    let start = |(mut info, source): (TrackInfo, Option<Source>),
                 format: &StreamInfo,
                 track: &Arc<PlaybackTrack>| {
        info.duration = Some(track.duration());
        info.sample_rate = Some(format.sample_rate);
        info.channels = Some(format.layout.count() as u16);
        LoadOutcome::Started(
            Box::new(LoadedTrack {
                info,
                source,
                format: format.clone(),
                waveform: WaveformAnalysis::default(),
                warning: None,
            }),
            Arc::clone(track),
        )
    };
    let (result, track) = render_file(&path, file, output, &canceled, |format, track, packet| {
        let channels = format.layout.count();
        frames += packet.len() / channels;
        if let Some(expected) = format.expected {
            let analyzer = analyzer.get_or_insert_with(|| {
                WaveformAnalyzer::new(channels, format.sample_rate, expected, WAVEFORM_BINS)
            });
            analyzer.push(packet);
        }
        if pending.is_some()
            && track.has_audio()
            && let Some(data) = pending.take()
        {
            notify(start(data, format, track));
        }
        if pending.is_none() && last_update.elapsed() >= Duration::from_millis(100) {
            if let Some(analyzer) = &analyzer {
                notify(LoadOutcome::Progress(analyzer.snapshot()));
            }
            last_update = Instant::now();
        }
    })?;
    if let Some(data) = pending.take() {
        notify(start(data, &result.info, &track));
    }

    // Unknown lengths and inaccurate VBR estimates need fresh bin boundaries.
    // Walk the retained blocks without constructing a second full-track Vec.
    let waveform = if let Some(analyzer) = analyzer
        && result.info.expected == Some(frames)
    {
        analyzer.finish()
    } else {
        let mut analyzer = WaveformAnalyzer::new(
            track.channels,
            track.sample_rate,
            track.frame_count(),
            WAVEFORM_BINS,
        );
        for block in track.blocks() {
            if canceled() {
                return Err(DecodeError::Canceled);
            }
            analyzer.push(&block.samples);
        }
        analyzer.finish()
    };
    Ok(LoadOutcome::Finished {
        duration: result.duration,
        waveform,
        warning: result.warning,
    })
}

/// Prefer a fresh conversion from the same recording. Decode from the
/// verified handle, so a rename between verification and decode is harmless.
pub(crate) fn recovery_buffer(
    buffer: &PlaybackTrack,
    source: Option<&Source>,
    layout: Option<&Channels>,
    output: Output,
    canceled: impl Fn() -> bool,
) -> Result<Option<Arc<PlaybackTrack>>, String> {
    let input = (buffer.sample_rate, buffer.channels);
    let original_channels = layout.map_or(buffer.channels, Channels::count);
    if buffer.sample_rate == output.0 && buffer.channels == output.1.min(original_channels) {
        return Ok(None);
    }
    if let Some(source) = source
        && let Some(file) = source.reopen()
        && let Ok(check) = file.try_clone()
        && let Ok((result, track)) =
            render_file(&source.path, file, Some(output), &canceled, |_, _, _| {})
        && result.warning.is_none()
        && Source::capture(&source.path, &check).as_ref() == Some(source)
    {
        return Ok(Some(track));
    }
    let layout = layout.filter(|layout| layout.count() == buffer.channels);
    let mut converter = Converter::new(input, layout, output, Some(buffer.frame_count()))
        .map_err(|err| err.to_string())?;
    for block in buffer.blocks() {
        if canceled() {
            return Err(DecodeError::Canceled.to_string());
        }
        converter
            .push(block.samples.clone(), false)
            .map_err(|err| err.to_string())?;
    }
    converter
        .push(Vec::new(), true)
        .map_err(|err| err.to_string())?;
    Ok(Some(Arc::clone(&converter.writer.0)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::audio::{PlaybackBuffer, PlaybackState, TransportState};
    use crate::waveform::analyze_waveform;
    use std::cell::Cell;

    const FILE: &str = "tests/fixtures/transient-aac.m4a";

    #[test]
    fn first_chunk_is_playable_before_conversion_and_analysis_finish() {
        let mut playback = PlaybackState::default();
        let mut started = false;
        let result = load_track(
            FILE.into(),
            Some((48_000, 8)),
            || false,
            |event| {
                if let LoadOutcome::Started(_, track) = event {
                    assert!(!started);
                    started = true;
                    assert_eq!(track.channels, 1);
                    assert_eq!(track.frame_count(), 96_000);
                    assert!(!track.read().complete);
                    assert!(track.read().ready < track.frame_count());
                    playback.load_track(track);
                    playback.play();
                    assert_eq!(playback.transport(), TransportState::Playing);
                    playback.pause();
                }
            },
        )
        .unwrap();
        assert!(started);
        let LoadOutcome::Finished {
            waveform, warning, ..
        } = result
        else {
            panic!("expected completion")
        };
        assert!(warning.is_none());
        assert_eq!(playback.transport(), TransportState::Paused);
        let track = playback.track().unwrap();
        assert!(track.read().complete);
        assert_eq!(track.read().ready, 96_000);
        let original = crate::decoder::decode_track_unanalyzed(Path::new(FILE)).unwrap();
        let source = analyze_waveform(&original.samples, 1, 44_100, WAVEFORM_BINS);
        assert_eq!(waveform.rms, source.rms);
        assert_eq!(waveform.high, source.high);
    }

    #[test]
    fn superseded_stream_stops_on_the_next_packet_and_seals_its_own_buffer() {
        let canceled = Cell::new(false);
        let mut initial = None;
        let result = load_track(
            FILE.into(),
            Some((48_000, 2)),
            || canceled.get(),
            |event| {
                if let LoadOutcome::Started(_, track) = event {
                    canceled.set(true);
                    initial = Some(track);
                }
            },
        );
        assert!(matches!(result, Err(DecodeError::Canceled)));
        let initial = initial.unwrap();
        assert!(initial.read().complete);
        assert!(initial.frame_count() < 96_000);
    }

    #[test]
    fn recovery_reopens_an_unchanged_source_but_rejects_replacement_or_deletion() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("export.m4a");
        std::fs::copy(FILE, &path).unwrap();
        let source = Source::capture(&path, &File::open(&path).unwrap()).unwrap();
        let buffer =
            PlaybackTrack::single(Arc::new(PlaybackBuffer::new(vec![0.5; 441], 44_100, 1)));
        let recover = || {
            recovery_buffer(&buffer, Some(&source), None, (48_000, 2), || false)
                .unwrap()
                .unwrap()
        };
        assert_eq!(recover().frame_count(), 96_000);
        std::fs::copy("tests/fixtures/highrate-aac.m4a", &path).unwrap();
        assert_eq!(recover().frame_count(), 480);
        std::fs::remove_file(&path).unwrap();
        let converted = recover();
        assert_eq!(converted.frame_count(), 480);
        assert_eq!(converted.sample_rate, 48_000);
        assert_eq!(converted.channels, 1);
        assert!(converted.read().samples_at(240)[0] > 0.4);
    }

    #[test]
    fn identity_check_survives_same_length_and_timestamp_replacement() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("set.wav");
        std::fs::write(&path, b"first").unwrap();
        let source = Source::capture(&path, &File::open(&path).unwrap()).unwrap();
        std::fs::rename(&path, dir.path().join("old.wav")).unwrap();
        std::fs::write(&path, b"other").unwrap();
        File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_modified(source.modified)
            .unwrap();
        assert!(source.reopen().is_none());
    }
}
