use std::{
    fs::File,
    io::{self, Seek},
    path::{Path, PathBuf},
    time::Duration,
};

use symphonia::core::{
    audio::Channels,
    codecs::audio::{
        AudioDecoderOptions, CODEC_ID_NULL_AUDIO,
        well_known::{CODEC_ID_AAC, CODEC_ID_FLAC},
    },
    errors::Error as SymphoniaError,
    formats::probe::Hint,
    formats::{FormatOptions, TrackType},
    io::MediaSourceStream,
    meta::MetadataOptions,
};

use crate::waveform::{WaveformAnalysis, analyze_waveform};

/// Analysis resolution. Higher than the on-screen pixel width so the renderer can
/// down-sample to the widget size cleanly instead of stretching a coarse buffer.
pub const WAVEFORM_BINS: usize = 2000;

#[derive(Clone, Debug)]
pub struct DecodedTrack {
    pub path: PathBuf,
    pub samples: Vec<f32>,
    pub sample_rate: u32,
    pub channels: usize,
    pub channel_layout: Option<Channels>,
    pub duration: Duration,
    pub waveform: WaveformAnalysis,
    pub warning: Option<String>,
}

#[derive(Debug, thiserror::Error)]
pub enum DecodeError {
    #[error("Invalid or changing audio format in {path}")]
    FormatChanged { path: PathBuf },
    #[error("{0}")]
    Processing(String),
    #[error("File open canceled")]
    Canceled,
    #[error("Unsupported audio format: {path}")]
    UnsupportedExtension { path: PathBuf },
    #[error("No decodable audio track found in {path}")]
    NoAudioTrack { path: PathBuf },
    #[error("Audio file has no decoded samples: {path}")]
    EmptyAudio { path: PathBuf },
    #[error("Could not open audio file {path}: {source}")]
    Open {
        path: PathBuf,
        #[source]
        source: io::Error,
    },
    #[error("Could not decode audio file {path}: {source}")]
    Decode {
        path: PathBuf,
        #[source]
        source: SymphoniaError,
    },
}

pub fn is_supported_extension(extension: &str) -> bool {
    matches!(
        extension
            .trim_start_matches('.')
            .to_ascii_lowercase()
            .as_str(),
        "mp3" | "wav" | "flac" | "m4a" | "aac"
    )
}

pub fn decode_track_unanalyzed(path: &Path) -> Result<DecodedTrack, DecodeError> {
    decode_track_cancelable(path, || false)
}

pub(crate) fn decode_track_cancelable(
    path: &Path,
    canceled: impl Fn() -> bool,
) -> Result<DecodedTrack, DecodeError> {
    let mut samples = Vec::new();
    if canceled() {
        return Err(DecodeError::Canceled);
    }
    let file = open_source(path)?;
    let result = decode_packets(path, file, canceled, |info, packet| {
        if samples.is_empty()
            && let Some(frames) = info.expected
        {
            let _ = samples.try_reserve_exact(frames.saturating_mul(info.layout.count()));
        }
        samples.extend_from_slice(packet);
        Ok(())
    })?;
    Ok(DecodedTrack {
        path: path.to_owned(),
        samples,
        sample_rate: result.info.sample_rate,
        channels: result.info.layout.count(),
        channel_layout: Some(result.info.layout),
        duration: result.duration,
        waveform: WaveformAnalysis::default(),
        warning: result.warning,
    })
}

#[derive(Clone, Debug)]
pub(crate) struct StreamInfo {
    pub sample_rate: u32,
    pub layout: Channels,
    pub expected: Option<usize>,
}

pub(crate) struct DecodeResult {
    pub info: StreamInfo,
    pub duration: Duration,
    pub warning: Option<String>,
}

pub(crate) fn open_source(path: &Path) -> Result<File, DecodeError> {
    let extension = path
        .extension()
        .and_then(|ext| ext.to_str())
        .unwrap_or_default();
    if !is_supported_extension(extension) {
        return Err(DecodeError::UnsupportedExtension {
            path: path.to_path_buf(),
        });
    }

    File::open(path).map_err(|source| DecodeError::Open {
        path: path.to_owned(),
        source,
    })
}

/// The batch decoder and the player share one packet loop. The callback
/// borrows the same scratch allocation until the next packet is decoded.
pub(crate) fn decode_packets(
    path: &Path,
    mut file: File,
    canceled: impl Fn() -> bool,
    mut consume: impl FnMut(&StreamInfo, &[f32]) -> Result<(), DecodeError>,
) -> Result<DecodeResult, DecodeError> {
    let extension = path
        .extension()
        .and_then(|ext| ext.to_str())
        .unwrap_or_default();
    let edits = if extension.eq_ignore_ascii_case("m4a") {
        let edits = crate::presentation::edits(&mut file);
        file.rewind().map_err(|source| DecodeError::Open {
            path: path.to_owned(),
            source,
        })?;
        edits
    } else {
        Vec::new()
    };

    let mut hint = Hint::new();
    hint.with_extension(extension);

    let source = MediaSourceStream::new(Box::new(file), Default::default());
    let mut format = symphonia::default::get_probe()
        .probe(
            &hint,
            source,
            FormatOptions::default(),
            MetadataOptions::default(),
        )
        .map_err(|source| DecodeError::Decode {
            path: path.to_path_buf(),
            source,
        })?;

    let track =
        format
            .default_track(TrackType::Audio)
            .ok_or_else(|| DecodeError::NoAudioTrack {
                path: path.to_path_buf(),
            })?;

    let track_id = track.id;
    let num_frames = track.num_frames;
    let codec_params = track
        .codec_params
        .as_ref()
        .and_then(|params| params.audio())
        .filter(|params| params.codec != CODEC_ID_NULL_AUDIO)
        .cloned()
        .ok_or_else(|| DecodeError::NoAudioTrack {
            path: path.to_path_buf(),
        })?;
    // MP3 duration can be estimated from a few packets, so a mismatch alone
    // there isn't enough evidence to tell the user their recording is damaged.
    let reliable_length =
        extension.eq_ignore_ascii_case("wav") || codec_params.codec == CODEC_ID_FLAC;
    let edit = edits.iter().find(|edit| {
        edit.track == track_id
            && codec_params.codec == CODEC_ID_AAC
            && track.delay.is_none()
            && track.padding.is_none()
    });

    let mut decoder = symphonia::default::get_codecs()
        .make_audio_decoder(&codec_params, &AudioDecoderOptions::default())
        .map_err(|source| DecodeError::Decode {
            path: path.to_path_buf(),
            source,
        })?;

    let mut info: Option<StreamInfo> = None;
    let mut remaining_skip = 0;
    let mut limit = None;
    let mut frames = 0usize;
    let mut skipped = 0usize;
    let mut invalid = false;
    let mut packet_samples = Vec::new();

    loop {
        if canceled() {
            return Err(DecodeError::Canceled);
        }
        let packet = match format.next_packet() {
            Ok(Some(packet)) => packet,
            Ok(None) => break,
            Err(SymphoniaError::IoError(error)) if error.kind() == io::ErrorKind::UnexpectedEof => {
                break;
            }
            Err(source) => {
                return Err(DecodeError::Decode {
                    path: path.to_path_buf(),
                    source,
                });
            }
        };

        if packet.track_id != track_id {
            continue;
        }

        let decoded = match decoder.decode(&packet) {
            Ok(decoded) => decoded,
            Err(SymphoniaError::DecodeError(_)) => {
                skipped += 1;
                continue;
            }
            Err(source) => {
                return Err(DecodeError::Decode {
                    path: path.to_owned(),
                    source,
                });
            }
        };
        if decoded.frames() == 0 {
            continue;
        }
        let spec = decoded.spec();
        let stream = info.get_or_insert_with(|| {
            if let Some((start, length)) = edit.and_then(|edit| edit.frames(spec.rate())) {
                remaining_skip = start;
                limit = Some(length);
            }
            StreamInfo {
                sample_rate: spec.rate(),
                layout: spec.channels().clone(),
                expected: limit.or_else(|| {
                    num_frames
                        .and_then(|n| usize::try_from(n).ok())
                        .filter(|&n| n > 0)
                }),
            }
        });
        let channels = stream.layout.count();
        if stream.sample_rate == 0
            || channels == 0
            || spec.rate() != stream.sample_rate
            || spec.channels() != &stream.layout
        {
            return Err(DecodeError::FormatChanged {
                path: path.to_owned(),
            });
        }
        let skip = remaining_skip.min(decoded.frames());
        remaining_skip -= skip;
        let n = (decoded.frames() - skip).min(limit.map_or(usize::MAX, |end| end - frames));
        if n == 0 {
            continue;
        }
        decoded.copy_to_vec_interleaved::<f32>(&mut packet_samples);
        let packet = &mut packet_samples[skip * channels..(skip + n) * channels];
        for value in packet.iter_mut() {
            if !value.is_finite() {
                invalid = true;
                *value = 0.0;
            }
        }
        consume(stream, packet)?;
        frames += n;
        if Some(frames) == limit {
            break;
        }
    }
    let info = info
        .filter(|_| frames > 0)
        .ok_or_else(|| DecodeError::EmptyAudio {
            path: path.to_path_buf(),
        })?;
    let short = (reliable_length || limit.is_some()) && info.expected.is_some_and(|n| n > frames);
    let warning = if short || skipped != 0 {
        Some("Incomplete audio. Part of the file could not be decoded.".to_owned())
    } else if invalid {
        Some("Invalid audio samples were replaced with silence.".to_owned())
    } else {
        None
    };
    let duration = Duration::from_secs_f64(frames as f64 / info.sample_rate as f64);
    Ok(DecodeResult {
        info,
        duration,
        warning,
    })
}

/// Decode and bake the waveform in one call. Kept for the batch path and for
/// callers that want a fully-formed track; the app's load path decodes without
/// analysis so playback can start first, then analyses on a background thread.
pub fn decode_track(path: &Path) -> Result<DecodedTrack, DecodeError> {
    let mut decoded = decode_track_unanalyzed(path)?;
    // Bakes peak, RMS, and low/mid/high band energies in one pass.
    decoded.waveform = analyze_waveform(
        &decoded.samples,
        decoded.channels,
        decoded.sample_rate,
        WAVEFORM_BINS,
    );
    Ok(decoded)
}
