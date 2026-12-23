// SPDX-License-Identifier: MPL-2.0

//! Recording of an encoded stream to a file, to check it with a reference decoder.
//!
//! HEVC comes out of the encoder in Annex B, which is a file format in itself. VP9
//! frames and AV1 temporal units carry no framing of their own, so they go in IVF: a 32-byte file header, then each
//! frame behind its size and timestamp.

use std::fs::File;
use std::io::{self, Write};
use std::path::PathBuf;
use std::time::Instant;

use crate::encode::Codec;

/// IVF timestamps are in this many units per second.
const IVF_TIMEBASE: u32 = 1000;

pub struct Recorder {
    file: File,
    /// For IVF: when the recording started, the origin of the frame timestamps.
    ivf_start: Option<Instant>,
}

impl Recorder {
    /// Record in a new file, whose path is returned too: `stem` with the codec's extension, or
    /// `stem-2`, `stem-3`... when there is one already. None is written over.
    pub fn create(stem: &str, codec: Codec) -> io::Result<(Self, PathBuf)> {
        let extension = codec.extension();
        let mut number = 1;
        let (mut file, path) = loop {
            let path = PathBuf::from(match number {
                1 => format!("{stem}.{extension}"),
                _ => format!("{stem}-{number}.{extension}"),
            });
            match File::create_new(&path) {
                Ok(file) => break (file, path),
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => number += 1,
                Err(e) => return Err(e),
            }
        };
        let ivf_fourcc = match codec {
            Codec::Av1 => Some(b"AV01"),
            Codec::Vp9 => Some(b"VP90"),
            Codec::Hevc => None,
        };
        let ivf_start = match ivf_fourcc {
            Some(fourcc) => {
                let mut header = Vec::with_capacity(32);
                header.extend_from_slice(b"DKIF");
                header.extend_from_slice(&0u16.to_le_bytes()); // version
                header.extend_from_slice(&32u16.to_le_bytes()); // header size
                header.extend_from_slice(fourcc);
                // Width and height: decoders take them from the frames, which may change size.
                header.extend_from_slice(&0u16.to_le_bytes());
                header.extend_from_slice(&0u16.to_le_bytes());
                header.extend_from_slice(&IVF_TIMEBASE.to_le_bytes()); // timebase denominator
                header.extend_from_slice(&1u32.to_le_bytes()); // timebase numerator
                header.extend_from_slice(&0u32.to_le_bytes()); // frame count, unknown
                header.extend_from_slice(&0u32.to_le_bytes()); // unused
                file.write_all(&header)?;
                Some(Instant::now())
            }
            None => None,
        };
        Ok((Self { file, ivf_start }, path))
    }

    pub fn write(&mut self, frame: &[u8]) -> io::Result<()> {
        if let Some(start) = self.ivf_start {
            let size = u32::try_from(frame.len()).map_err(io::Error::other)?;
            let timestamp = start.elapsed().as_millis() as u64 * u64::from(IVF_TIMEBASE) / 1000;
            self.file.write_all(&size.to_le_bytes())?;
            self.file.write_all(&timestamp.to_le_bytes())?;
        }
        self.file.write_all(frame)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A recording never writes over another, whatever it is named.
    #[test]
    fn each_recording_has_its_file() {
        let dir = std::env::temp_dir().join(format!("qdw-record-{}", std::process::id()));
        std::fs::create_dir(&dir).unwrap();
        let stem = dir.join("vm.1-0");
        let stem = stem.to_str().unwrap();
        let mut names = Vec::new();
        for frame in [b"one", b"two", b"six"] {
            let (mut recorder, path) = Recorder::create(stem, Codec::Hevc).unwrap();
            recorder.write(frame).unwrap();
            assert_eq!(std::fs::read(&path).unwrap(), frame);
            names.push(path.file_name().unwrap().to_str().unwrap().to_owned());
        }
        assert_eq!(names[0], format!("vm.1-0.{}", Codec::Hevc.extension()));
        assert_eq!(names[1], format!("vm.1-0-2.{}", Codec::Hevc.extension()));
        assert_eq!(names[2], format!("vm.1-0-3.{}", Codec::Hevc.extension()));
        assert_eq!(std::fs::read(dir.join(&names[0])).unwrap(), b"one");
        assert!(Recorder::create("/nonexistent/vm", Codec::Hevc).is_err());
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
