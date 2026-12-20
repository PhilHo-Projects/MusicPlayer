//! Symphonia 0.6 reads AAC samples from the media timeline. A normal M4A
//! edit list selects a shorter interval for presentation, excluding priming
//! and padding. Read only the headers we need, seeking past audio and artwork.

use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::ops::Range;

#[derive(Debug)]
pub(crate) struct Edit {
    pub track: u32,
    start: u64,
    duration: u64,
    movie_scale: u32,
    media_scale: u32,
}

impl Edit {
    pub fn frames(&self, rate: u32) -> Option<(usize, usize)> {
        let convert = |ticks: u64, scale: u32| {
            let frames = u128::from(ticks) * u128::from(rate);
            usize::try_from((frames + u128::from(scale / 2)).checked_div(u128::from(scale))?).ok()
        };
        let length = convert(self.duration, self.movie_scale)?;
        (length > 0).then_some((convert(self.start, self.media_scale)?, length))
    }
}

struct Boxes<'a> {
    file: &'a mut File,
    remaining: usize,
}

impl Boxes<'_> {
    fn read<const N: usize>(&mut self, range: &Range<u64>, offset: u64) -> Option<[u8; N]> {
        let start = range.start.checked_add(offset)?;
        if start.checked_add(N as u64)? > range.end {
            return None;
        }
        self.file.seek(SeekFrom::Start(start)).ok()?;
        let mut data = [0; N];
        self.file.read_exact(&mut data).ok()?;
        Some(data)
    }

    fn find(&mut self, parent: &mut Range<u64>, name: &[u8; 4]) -> Option<Range<u64>> {
        while parent.start < parent.end {
            self.remaining = self.remaining.checked_sub(1)?;
            let header = self.read::<8>(parent, 0)?;
            let (prefix, size) = match u32::from_be_bytes(header[..4].try_into().ok()?) {
                0 => (8, parent.end - parent.start),
                1 => (16, u64::from_be_bytes(self.read(parent, 8)?)),
                size => (8, u64::from(size)),
            };
            let end = parent.start.checked_add(size)?;
            if size < prefix || end > parent.end {
                return None;
            }
            let payload = parent.start + prefix..end;
            parent.start = end;
            if &header[4..] == name {
                return Some(payload);
            }
        }
        None
    }

    // mvhd, tkhd and mdhd all begin with version, flags, creation and modification times.
    fn field(&mut self, mut parent: Range<u64>, name: &[u8; 4]) -> Option<u32> {
        let header = self.find(&mut parent, name)?;
        let offset = match self.read::<1>(&header, 0)?[0] {
            0 => 12,
            1 => 20,
            _ => return None,
        };
        Some(u32::from_be_bytes(self.read(&header, offset)?))
    }

    fn edit(&mut self, trak: Range<u64>, movie_scale: u32) -> Option<Edit> {
        let track = self.field(trak.clone(), b"tkhd")?;
        let mdia = self.find(&mut trak.clone(), b"mdia")?;
        let media_scale = self.field(mdia, b"mdhd")?;
        let mut edts = self.find(&mut trak.clone(), b"edts")?;
        let list = self.find(&mut edts, b"elst")?;
        // Multiple edits, empty edits and variable playback rates are not
        // gapless trims. Leave those timelines alone.
        if u32::from_be_bytes(self.read(&list, 4)?) != 1 {
            return None;
        }
        let (duration, start, rate_offset) = match self.read::<1>(&list, 0)?[0] {
            0 => (
                u64::from(u32::from_be_bytes(self.read(&list, 8)?)),
                i64::from(i32::from_be_bytes(self.read(&list, 12)?)),
                16,
            ),
            1 => (
                u64::from_be_bytes(self.read(&list, 8)?),
                i64::from_be_bytes(self.read(&list, 16)?),
                24,
            ),
            _ => return None,
        };
        if u32::from_be_bytes(self.read(&list, rate_offset)?) != 0x10000 {
            return None;
        }
        Some(Edit {
            track,
            start: start.try_into().ok()?,
            duration,
            movie_scale,
            media_scale,
        })
    }
}

pub(crate) fn edits(file: &mut File) -> Vec<Edit> {
    let mut found = Vec::new();
    let mut root = 0..file.metadata().map_or(0, |m| m.len());
    let mut boxes = Boxes {
        file,
        remaining: 4096,
    };
    if let Some(mut movie) = boxes.find(&mut root, b"moov")
        && let Some(scale) = boxes.field(movie.clone(), b"mvhd")
    {
        while let Some(track) = boxes.find(&mut movie, b"trak") {
            if let Some(edit) = boxes.edit(track, scale) {
                found.push(edit);
            }
        }
    }
    found
}
