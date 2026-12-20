use std::{fs, io::Cursor, path::Path};

use music_player::{
    audio::PlaybackBuffer,
    decoder::{DecodeError, WAVEFORM_BINS, decode_track, decode_track_unanalyzed},
    metadata::read_track_info,
    waveform::analyze_waveform,
};

#[test]
fn high_rate_aac_uses_the_decoded_rate_and_presentation_length() {
    // FFmpeg AAC-LC, 2 s of digital silence, 96 kHz. The mp4a header says 48 kHz.
    let track = decode_track_unanalyzed(Path::new("tests/fixtures/highrate-aac.m4a")).unwrap();
    assert_eq!(track.sample_rate, 96_000);
    assert_eq!(track.samples.len(), 192_000 * 2);
    assert_eq!(track.duration, std::time::Duration::from_secs(2));
}

#[test]
fn aac_edit_list_trims_priming_and_padding_once() {
    // Two seconds of silence with a single impulse at 250 ms, encoded as AAC-LC.
    let track = decode_track_unanalyzed(Path::new("tests/fixtures/transient-aac.m4a")).unwrap();
    let peak = track
        .samples
        .iter()
        .enumerate()
        .max_by(|a, b| a.1.abs().total_cmp(&b.1.abs()))
        .unwrap();
    assert_eq!(peak.0, 11_025);
    assert_eq!(track.samples.len(), 88_200);
}

#[test]
fn aac_without_a_presentation_edit_keeps_all_decoded_samples() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("unedited.m4a");
    let mut data = fs::read("tests/fixtures/transient-aac.m4a").unwrap();
    let edit = data.windows(4).position(|tag| tag == b"edts").unwrap();
    data[edit..edit + 4].copy_from_slice(b"free");
    fs::write(&path, data).unwrap();
    let decoded = decode_track_unanalyzed(&path).unwrap();
    assert_eq!(decoded.samples.len(), 90_112);
    assert!(decoded.warning.is_none());
}

#[test]
fn truncated_pcm_keeps_valid_samples_with_an_incomplete_warning() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("short.wav");
    write_ramp_wav(&path, 88_200);
    fs::OpenOptions::new()
        .write(true)
        .open(&path)
        .unwrap()
        .set_len(44 + 44_100 * 4)
        .unwrap();
    let decoded = decode_track_unanalyzed(&path).unwrap();
    assert_eq!(decoded.samples.len(), 44_100 * 2);
    assert!(decoded.warning.unwrap().contains("Incomplete"));
}

#[test]
fn float_wav_is_sanitized_before_resampling_or_filtering() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("float.wav");
    write_test_wav(&path);
    let mut bytes = fs::read(&path).unwrap();
    bytes[20..22].copy_from_slice(&3u16.to_le_bytes());
    bytes[28..32].copy_from_slice(&(44_100u32 * 8).to_le_bytes());
    bytes[32..34].copy_from_slice(&8u16.to_le_bytes());
    bytes[34..36].copy_from_slice(&32u16.to_le_bytes());
    for (dst, value) in bytes[44..].as_chunks_mut::<4>().0.iter_mut().zip([
        f32::NAN,
        f32::INFINITY,
        f32::NEG_INFINITY,
        0.25,
    ]) {
        dst.copy_from_slice(&value.to_le_bytes());
    }
    fs::write(&path, bytes).unwrap();
    let track = decode_track_unanalyzed(&path).unwrap();
    assert_eq!(track.samples, [0.0, 0.0, 0.0, 0.25]);
    assert!(track.warning.is_some());
}

#[test]
fn wav_decode_returns_samples_properties_and_waveform() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("untagged test.wav");
    write_test_wav(&path);

    let decoded = decode_track(&path).expect("test WAV should decode");

    assert_eq!(decoded.sample_rate, 44_100);
    assert_eq!(decoded.channels, 2);
    assert_eq!(decoded.samples.len(), 8);
    assert!(decoded.duration.as_secs_f32() > 0.0);
    assert_eq!(decoded.waveform.len(), 2000);
}

#[test]
fn decode_sizes_the_sample_buffer_once() {
    // Growing to a track-sized buffer by doubling costs a full extra copy and a
    // 1.5x memory spike at the final realloc — on a two-hour set that is over a
    // gigabyte of avoidable churn. The demuxer reports the frame count up front,
    // so the buffer should be allocated at its final size.
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("prealloc.wav");
    let frames = 50_000;
    write_ramp_wav(&path, frames);

    let decoded = decode_track(&path).expect("multi-packet WAV should decode");

    assert_eq!(decoded.samples.capacity(), decoded.samples.len());
}

#[test]
fn unanalyzed_decode_returns_audio_without_the_waveform() {
    // Phase 1 starts playback before the waveform exists, so the decode step has
    // to be able to skip analysis. Everything except the waveform must be
    // identical to a normal decode.
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("unanalyzed.wav");
    write_ramp_wav(&path, 50_000);

    let full = decode_track(&path).expect("WAV should decode");
    let raw = decode_track_unanalyzed(&path).expect("WAV should decode");

    assert!(raw.waveform.is_empty());
    assert_eq!(raw.samples, full.samples);
    assert_eq!(raw.sample_rate, full.sample_rate);
    assert_eq!(raw.channels, full.channels);
    assert_eq!(raw.duration, full.duration);
}

#[test]
fn analysis_from_the_playback_buffer_matches_the_decode_time_waveform() {
    // Phase 1 moves analysis off the decode thread, where it reads the buffer the
    // engine already holds — that is post-resample data. On a device whose rate
    // and layout match the file (the common case, and this machine's) it is the
    // same samples, so the drawn waveform must not change at all.
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("equivalence.wav");
    write_ramp_wav(&path, 50_000);

    let decoded = decode_track(&path).expect("WAV should decode");
    let buffer = PlaybackBuffer::new(
        decoded.samples.clone(),
        decoded.sample_rate,
        decoded.channels,
    );

    let from_buffer = analyze_waveform(
        &buffer.samples,
        buffer.channels,
        buffer.sample_rate,
        WAVEFORM_BINS,
    );

    assert_eq!(from_buffer.peak, decoded.waveform.peak);
    assert_eq!(from_buffer.rms, decoded.waveform.rms);
    assert_eq!(from_buffer.low, decoded.waveform.low);
    assert_eq!(from_buffer.mid, decoded.waveform.mid);
    assert_eq!(from_buffer.high, decoded.waveform.high);
}

#[test]
fn wav_decode_accumulates_all_packets() {
    // A file large enough to span many decoder packets. Regression guard for a
    // bug where the decode loop kept only the final packet (so playback was a
    // tiny fragment). `copy_to_vec_interleaved` overwrites its destination, so
    // every packet must be appended to the full track.
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("long.wav");
    let frames = 50_000;
    write_ramp_wav(&path, frames);

    let decoded = decode_track(&path).expect("multi-packet WAV should decode");

    assert_eq!(decoded.samples.len(), frames * 2);
    assert!((decoded.duration.as_secs_f32() - frames as f32 / 44_100.0).abs() < 0.01);
}

#[test]
fn unsupported_file_extension_returns_visible_error() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("engine.wem");
    fs::write(&path, b"not audio").unwrap();

    let error = decode_track(&path).expect_err("wem should be outside v1 scope");

    assert!(matches!(error, DecodeError::UnsupportedExtension { .. }));
    assert!(error.to_string().contains("Unsupported audio format"));
}

#[test]
fn untagged_metadata_uses_filename_and_audio_properties() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("fresh download.wav");
    write_test_wav(&path);

    let info = read_track_info(&path).expect("metadata fallback should succeed");

    assert_eq!(info.title, "fresh download");
    assert_eq!(info.sample_rate, Some(44_100));
    assert_eq!(info.channels, Some(2));
    assert!(info.duration.unwrap().as_secs_f32() > 0.0);
    assert!(info.cover_art.is_none());
}

#[test]
fn embedded_cover_is_resized_or_skipped_without_losing_audio() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("embedded artwork.mp3");

    write_tagged_mp3(&path, b"APIC", &picture_frame(1600, 800));
    let cover = read_track_info(&path).unwrap().cover_art.unwrap();
    assert_eq!((cover.width, cover.height), (1024, 512));

    write_tagged_mp3(&path, b"APIC", &picture_frame(65_535, 4));
    assert!(read_track_info(&path).unwrap().cover_art.is_none());
    assert!(!decode_track_unanalyzed(&path).unwrap().samples.is_empty());
}

#[test]
fn traktor_detection_requires_the_private_frame_owner() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("traktor.mp3");

    write_tagged_mp3(&path, b"TIT2", b"\0TRAKTOR Bootleg");
    let info = read_track_info(&path).unwrap();
    assert_eq!(info.title, "TRAKTOR Bootleg");
    assert!(!info.traktor_analyzed);

    write_tagged_mp3(&path, b"PRIV", b"another-owner\0TRAKTOR4");
    assert!(!read_track_info(&path).unwrap().traktor_analyzed);

    write_tagged_mp3(&path, b"PRIV", b"TRAKTOR4\0analysis payload");
    assert!(read_track_info(&path).unwrap().traktor_analyzed);
}

fn picture_frame(width: u32, height: u32) -> Vec<u8> {
    let mut frame = Cursor::new(b"\0image/png\0\x03\0".to_vec());
    frame.set_position(frame.get_ref().len() as u64);
    let picture = image::RgbaImage::from_pixel(width, height, image::Rgba([0, 128, 128, 255]));
    picture
        .write_to(&mut frame, image::ImageFormat::Png)
        .unwrap();
    frame.into_inner()
}

fn write_tagged_mp3(path: &Path, frame_id: &[u8; 4], payload: &[u8]) {
    let tag_size = (10 + payload.len()) as u32;
    let mut bytes = b"ID3\x03\0\0".to_vec();
    bytes.extend([21, 14, 7, 0].map(|shift| ((tag_size >> shift) & 0x7f) as u8));
    bytes.extend(frame_id);
    bytes.extend((payload.len() as u32).to_be_bytes());
    bytes.extend([0, 0]);
    bytes.extend(payload);
    bytes.extend(silent_l3_frame().repeat(30));
    fs::write(path, bytes).unwrap();
}

#[test]
fn mp3_with_oversized_id3_tag_decodes_past_false_frame_syncs() {
    // Regression guard for symphonia's `id3v2` feature (see Cargo.toml). A
    // Traktor-tagged MP3 with embedded art carries a large leading ID3v2 tag; the
    // JPEG inside is full of 0xFF bytes that look like MPEG frame syncs. Without
    // `id3v2`, symphonia's probe never recognizes/skips the tag and locks the MP3
    // demuxer onto a false sync *inside* it — often a Layer I/II frame whose
    // decoder we don't register — so decode dies with "unsupported audio codec".
    //
    // This fixture reproduces that exactly: an ID3v2.3 tag whose body opens with a
    // false Layer I sync pair, followed by real (silent) Layer III audio. Decoding
    // must reach the Layer III audio, proving the tag was skipped.
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("traktor tagged.mp3");
    write_mp3_with_false_sync_in_id3(&path);

    let decoded = decode_track(&path).expect("tagged MP3 should decode past the ID3 tag");

    assert_eq!(decoded.sample_rate, 44_100);
    assert_eq!(decoded.channels, 2);
    // 30 Layer III frames * 1152 samples/frame * 2 channels.
    assert_eq!(decoded.samples.len(), 30 * 1152 * 2);
}

fn write_test_wav(path: &Path) {
    let mut bytes = Vec::new();
    let samples: [i16; 8] = [0, 0, 12_000, -12_000, 24_000, -24_000, -6000, 6000];
    let data_len = (samples.len() * 2) as u32;
    let file_len = 36 + data_len;

    bytes.extend_from_slice(b"RIFF");
    bytes.extend_from_slice(&file_len.to_le_bytes());
    bytes.extend_from_slice(b"WAVE");
    bytes.extend_from_slice(b"fmt ");
    bytes.extend_from_slice(&16_u32.to_le_bytes());
    bytes.extend_from_slice(&1_u16.to_le_bytes());
    bytes.extend_from_slice(&2_u16.to_le_bytes());
    bytes.extend_from_slice(&44_100_u32.to_le_bytes());
    bytes.extend_from_slice(&(44_100_u32 * 2 * 16 / 8).to_le_bytes());
    bytes.extend_from_slice(&(2_u16 * 16 / 8).to_le_bytes());
    bytes.extend_from_slice(&16_u16.to_le_bytes());
    bytes.extend_from_slice(b"data");
    bytes.extend_from_slice(&data_len.to_le_bytes());
    for sample in samples {
        bytes.extend_from_slice(&sample.to_le_bytes());
    }

    fs::write(path, bytes).unwrap();
}

/// Builds an MP3 that mimics a Traktor file with embedded art: a large ID3v2.3
/// tag whose body opens with a *false* MPEG frame-sync pair, followed by real
/// decodable Layer III audio. Used to prove the decoder skips the tag rather than
/// syncing to junk inside it.
fn write_mp3_with_false_sync_in_id3(path: &Path) {
    let mut bytes = id3v2_tag_with_false_sync(1024);
    for _ in 0..30 {
        bytes.extend_from_slice(&silent_l3_frame());
    }
    fs::write(path, bytes).unwrap();
}

/// A valid, decodable MPEG-1 Layer III frame of digital silence: 44.1 kHz,
/// 128 kbps, stereo. All-zero side info and main data decode to 1152 silent
/// samples per channel. `FF FB 90 00` is the frame header; size is
/// 144 * 128000 / 44100 = 417 bytes.
fn silent_l3_frame() -> Vec<u8> {
    let mut frame = vec![0u8; 417];
    frame[0] = 0xFF;
    frame[1] = 0xFB;
    frame[2] = 0x90;
    frame[3] = 0x00;
    frame
}

/// An ID3v2.3 tag of `body_len` bytes whose body opens with two consecutive
/// `FF FF 40 00` headers — a valid MPEG-1 Layer I sync pair (frame size 136), the
/// kind of false sync found inside embedded JPEG art. The demuxer's two-frame
/// check will latch onto this if the tag isn't skipped first.
fn id3v2_tag_with_false_sync(body_len: usize) -> Vec<u8> {
    let mut body = vec![0u8; body_len];
    for &start in &[0usize, 136] {
        body[start] = 0xFF;
        body[start + 1] = 0xFF;
        body[start + 2] = 0x40;
        body[start + 3] = 0x00;
    }

    let mut tag = Vec::new();
    tag.extend_from_slice(b"ID3");
    tag.extend_from_slice(&[0x03, 0x00]); // version 2.3.0
    tag.push(0x00); // flags
    // Tag size is synchsafe: 7 usable bits per byte.
    let size = body_len as u32;
    tag.push(((size >> 21) & 0x7F) as u8);
    tag.push(((size >> 14) & 0x7F) as u8);
    tag.push(((size >> 7) & 0x7F) as u8);
    tag.push((size & 0x7F) as u8);
    tag.extend_from_slice(&body);
    tag
}

fn write_ramp_wav(path: &Path, frames: usize) {
    let channels = 2_u16;
    let bytes_per_sample = 2_u32;
    let block_align = channels as u32 * bytes_per_sample;
    let data_len = frames as u32 * block_align;
    let mut bytes = Vec::with_capacity(44 + data_len as usize);

    bytes.extend_from_slice(b"RIFF");
    bytes.extend_from_slice(&(36 + data_len).to_le_bytes());
    bytes.extend_from_slice(b"WAVE");
    bytes.extend_from_slice(b"fmt ");
    bytes.extend_from_slice(&16_u32.to_le_bytes());
    bytes.extend_from_slice(&1_u16.to_le_bytes());
    bytes.extend_from_slice(&channels.to_le_bytes());
    bytes.extend_from_slice(&44_100_u32.to_le_bytes());
    bytes.extend_from_slice(&(44_100_u32 * block_align).to_le_bytes());
    bytes.extend_from_slice(&(block_align as u16).to_le_bytes());
    bytes.extend_from_slice(&16_u16.to_le_bytes());
    bytes.extend_from_slice(b"data");
    bytes.extend_from_slice(&data_len.to_le_bytes());
    for frame in 0..frames {
        let sample = (frame % 2000) as i16;
        bytes.extend_from_slice(&sample.to_le_bytes());
        bytes.extend_from_slice(&sample.to_le_bytes());
    }

    fs::write(path, bytes).unwrap();
}
