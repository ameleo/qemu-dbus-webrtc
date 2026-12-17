// SPDX-License-Identifier: MPL-2.0

//! The file list of a file clipboard, as Windows and RDP write it: a CLIPRDR_FILELIST
//! (MS-RDPECLIP 2.2.5.2.3), a little-endian item count followed by one FILEDESCRIPTORW
//! (592 bytes) per file or directory.

/// One file or directory of the list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct File {
    /// Relative to the copied set, `/` separated (Windows writes `\`).
    pub path: String,
    pub directory: bool,
    pub size: u64,
    /// Last modification, in milliseconds since 1970-01-01 UTC; 0 if unknown.
    pub modified_ms: i64,
}

/// The size of a FILEDESCRIPTORW.
const DESCRIPTOR: usize = 592;
/// Where its fields are.
const FLAGS: usize = 0;
const ATTRIBUTES: usize = 36;
const WRITE_TIME: usize = 56;
const SIZE_HIGH: usize = 64;
const SIZE_LOW: usize = 68;
const NAME: usize = 72;
/// cFileName: 260 UTF-16 code units, the last one a terminating zero.
const NAME_UNITS: usize = 260;

/// dwFlags: which fields are valid.
const FD_ATTRIBUTES: u32 = 0x4;
const FD_WRITESTIME: u32 = 0x20;
const FD_FILESIZE: u32 = 0x40;
/// Show the copy progress dialog: Windows shows none for a paste without it.
const FD_PROGRESSUI: u32 = 0x4000;
const FD_UNICODE: u32 = 0x8000_0000;
/// dwFileAttributes.
const FILE_ATTRIBUTE_DIRECTORY: u32 = 0x10;
const FILE_ATTRIBUTE_NORMAL: u32 = 0x80;

/// Milliseconds between 1601-01-01 (FILETIME) and 1970-01-01.
const FILETIME_TO_UNIX_MS: i64 = 11_644_473_600_000;

fn u32_at(b: &[u8], at: usize) -> u32 {
    u32::from_le_bytes(b[at..at + 4].try_into().unwrap())
}

fn u64_at(b: &[u8], at: usize) -> u64 {
    u64::from_le_bytes(b[at..at + 8].try_into().unwrap())
}

/// Whether `path` leaves the copied set, or names nothing: empty, absolute, or through `.` or
/// `..`. A list with one is broken or hostile.
fn escapes(path: &str) -> bool {
    path.is_empty()
        || path
            .split('/')
            .any(|c| c.is_empty() || c == "." || c == "..")
}

/// Read a CLIPRDR_FILELIST. `None` if it is malformed, or if a path leaves the copied set
/// (see `escapes`) or holds a colon, which Windows reads as a drive (`C:\...`, absolute) or a
/// stream: the guest is not trusted, and the client writes the files where the paths say.
pub fn parse(list: &[u8]) -> Option<Vec<File>> {
    let count = u32_at(list.get(..4)?, 0) as usize;
    let descriptors = list.get(4..)?;
    if descriptors.len() != count.checked_mul(DESCRIPTOR)? {
        return None;
    }
    descriptors
        .as_chunks::<DESCRIPTOR>()
        .0
        .iter()
        .map(|d| {
            let flags = u32_at(d, FLAGS);
            let directory =
                flags & FD_ATTRIBUTES != 0 && u32_at(d, ATTRIBUTES) & FILE_ATTRIBUTE_DIRECTORY != 0;
            let size = if flags & FD_FILESIZE != 0 {
                (u64::from(u32_at(d, SIZE_HIGH)) << 32) | u64::from(u32_at(d, SIZE_LOW))
            } else {
                0
            };
            let modified_ms = match u64_at(d, WRITE_TIME) {
                0 => 0,
                filetime if flags & FD_WRITESTIME != 0 => {
                    (filetime / 10_000) as i64 - FILETIME_TO_UNIX_MS
                }
                _ => 0,
            };
            let name: Vec<u16> = d[NAME..NAME + NAME_UNITS * 2]
                .as_chunks::<2>()
                .0
                .iter()
                .map(|&c| u16::from_le_bytes(c))
                .take_while(|&c| c != 0)
                .collect();
            let path = String::from_utf16(&name).ok()?.replace('\\', "/");
            if escapes(&path) || path.contains(':') {
                return None;
            }
            Some(File {
                path,
                directory,
                size,
                modified_ms,
            })
        })
        .collect()
}

/// The most entries a file list for the guest may hold: a large tree (a source checkout with
/// its dependencies) has tens of thousands; a list beyond is refused whole. Its FILEDESCRIPTORW
/// take 59 MB. (A list from the guest is bounded by its size: 32 MiB hold 56 000 of them.)
pub const MAX_FILES: usize = 100_000;

/// A file list written for Windows.
#[derive(Debug)]
pub struct Built {
    /// The CLIPRDR_FILELIST.
    pub list: Vec<u8>,
    /// For each of its entries, the index of the file in the list it was built from.
    pub kept: Vec<usize>,
}

/// Write a CLIPRDR_FILELIST. `None` if a path is empty, absolute, or goes through `.` or `..`:
/// a list with one is broken or hostile; or if it holds more than `MAX_FILES` entries. A path Windows cannot take is left out, the rest of
/// the list still going: one that holds what Windows reads as a separator, a drive or a stream
/// (`\`, `:`) or a control character, all legal in a name elsewhere ("Screenshot 10:30.png"),
/// which Windows would write where the list does not say; and one too long for a
/// FILEDESCRIPTORW (259 UTF-16 code units, a limit of the Windows format), and so everything
/// under it if it is a directory, whose paths are longer still.
pub fn build(files: &[File]) -> Option<Built> {
    if files.len() > MAX_FILES || files.iter().any(|f| escapes(&f.path)) {
        return None;
    }
    // What is under a directory with such a name has it in its path too: left out with it.
    let unnameable = |path: &str| {
        path.chars()
            .any(|c| c == '\\' || c == ':' || c.is_control())
    };
    // The count first, written once the entries are: one buffer, no copy.
    let mut list = Vec::with_capacity(4 + files.len() * DESCRIPTOR);
    list.extend_from_slice(&[0; 4]);
    let mut kept = Vec::with_capacity(files.len());
    for (index, file) in files.iter().enumerate() {
        if unnameable(&file.path) {
            continue;
        }
        // Read no further than one unit past what fits: each path costs its own length at
        // most, however long.
        let name: Vec<u16> = file
            .path
            .encode_utf16()
            .map(|c| {
                if c == u16::from(b'/') {
                    u16::from(b'\\')
                } else {
                    c
                }
            })
            .take(NAME_UNITS)
            .collect();
        if name.len() >= NAME_UNITS {
            continue;
        }
        let mut d = [0u8; DESCRIPTOR];
        let mut flags = FD_ATTRIBUTES | FD_FILESIZE | FD_PROGRESSUI | FD_UNICODE;
        let attributes = if file.directory {
            FILE_ATTRIBUTE_DIRECTORY
        } else {
            FILE_ATTRIBUTE_NORMAL
        };
        d[ATTRIBUTES..ATTRIBUTES + 4].copy_from_slice(&attributes.to_le_bytes());
        // A time that does not fit a FILETIME is left out, as an unknown one.
        let filetime = (file.modified_ms > 0)
            .then(|| file.modified_ms.checked_add(FILETIME_TO_UNIX_MS))
            .flatten()
            .and_then(|ms| u64::try_from(ms).ok()?.checked_mul(10_000));
        if let Some(filetime) = filetime {
            flags |= FD_WRITESTIME;
            d[WRITE_TIME..WRITE_TIME + 8].copy_from_slice(&filetime.to_le_bytes());
        }
        let size = if file.directory { 0 } else { file.size };
        d[SIZE_HIGH..SIZE_HIGH + 4].copy_from_slice(&((size >> 32) as u32).to_le_bytes());
        d[SIZE_LOW..SIZE_LOW + 4].copy_from_slice(&(size as u32).to_le_bytes());
        d[FLAGS..FLAGS + 4].copy_from_slice(&flags.to_le_bytes());
        for (i, unit) in name.iter().enumerate() {
            d[NAME + i * 2..NAME + i * 2 + 2].copy_from_slice(&unit.to_le_bytes());
        }
        list.extend_from_slice(&d);
        kept.push(index);
    }
    list[..4].copy_from_slice(&u32::try_from(kept.len()).ok()?.to_le_bytes());
    Some(Built { list, kept })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> Vec<File> {
        vec![
            File {
                path: "Photos".into(),
                directory: true,
                size: 0,
                modified_ms: 1_700_000_000_000,
            },
            File {
                path: "Photos/été 2026.jpg".into(),
                directory: false,
                size: 5_000_000_000,
                modified_ms: 1_762_000_000_123,
            },
            File {
                path: "notes.txt".into(),
                directory: false,
                size: 12,
                modified_ms: 0,
            },
        ]
    }

    #[test]
    fn hostile_paths_are_refused() {
        let file = |path: &str| File {
            path: path.into(),
            directory: false,
            size: 1,
            modified_ms: 0,
        };
        for path in ["a/../b", "/etc/passwd", "a//b", "", "./a"] {
            assert!(build(&[file(path)]).is_none(), "{path:?}");
        }
        assert!(build(&[file("a/b c/d.txt")]).is_some());
    }

    /// A name Windows cannot take leaves its file out, and what is under it: the others go.
    #[test]
    fn names_windows_cannot_take_are_left_out() {
        let file = |path: &str| File {
            path: path.into(),
            directory: false,
            size: 1,
            modified_ms: 0,
        };
        let files = [
            file("ok.txt"),
            file("Screenshot 10:30:12.png"),
            file("a\\..\\..\\Windows\\x"),
            file("C:\\Windows\\x"),
            file("a\u{0}b"),
            file("a\nb"),
            file("dir:x/inside.txt"),
            file("last.txt"),
        ];
        let built = build(&files).unwrap();
        assert_eq!(built.kept, [0, 7]);
        let back = parse(&built.list).unwrap();
        assert_eq!(
            back.iter().map(|f| f.path.as_str()).collect::<Vec<_>>(),
            ["ok.txt", "last.txt"]
        );
    }

    #[test]
    fn times_out_of_range_are_left_out() {
        let built = build(&[File {
            path: "f".into(),
            directory: false,
            size: 1,
            modified_ms: i64::MAX,
        }])
        .unwrap();
        assert_eq!(parse(&built.list).unwrap()[0].modified_ms, 0);
    }

    #[test]
    fn round_trip() {
        let built = build(&sample()).unwrap();
        assert_eq!(built.list.len(), 4 + 3 * DESCRIPTOR);
        assert_eq!(built.kept, [0, 1, 2]);
        assert_eq!(parse(&built.list).unwrap(), sample());
    }

    /// The bytes Windows reads: backslashes, sizes over 4 GiB split in two words.
    #[test]
    fn windows_layout() {
        let list = build(&sample()).unwrap().list;
        let second = &list[4 + DESCRIPTOR..4 + 2 * DESCRIPTOR];
        assert_eq!(u32_at(second, SIZE_HIGH), 1);
        assert_eq!(
            u32_at(second, SIZE_LOW),
            (5_000_000_000u64 & 0xFFFF_FFFF) as u32
        );
        assert_ne!(u32_at(second, FLAGS) & FD_PROGRESSUI, 0);
        let backslash = &second[NAME + 6 * 2..NAME + 7 * 2];
        assert_eq!(backslash, b"\\\0");
    }

    #[test]
    fn refuses_escaping_paths() {
        for path in ["../x", "a/../../x", "/abs", "a//b", ""] {
            let file = File {
                path: path.into(),
                directory: false,
                size: 0,
                modified_ms: 0,
            };
            assert!(build(&[file]).is_none(), "{path}");
        }
    }

    /// Too long for Windows: left out, with what a left-out directory holds; the rest goes, and
    /// `kept` says where each entry came from.
    #[test]
    fn leaves_out_long_paths() {
        let long = "d".repeat(300);
        let file = |path: String, directory| File {
            path,
            directory,
            size: 1,
            modified_ms: 0,
        };
        let files = vec![
            file("a.txt".into(), false),
            file(long.clone(), true),
            file(format!("{long}/inner.txt"), false),
            file(format!("{long}x.txt"), false),
            file("b.txt".into(), false),
        ];
        let built = build(&files).unwrap();
        assert_eq!(built.kept, [0, 4]);
        let paths: Vec<String> = parse(&built.list)
            .unwrap()
            .into_iter()
            .map(|f| f.path)
            .collect();
        assert_eq!(paths, ["a.txt", "b.txt"]);
    }

    /// What is under a directory left out goes with it, however deep; a sibling whose name only
    /// starts the same stays.
    #[test]
    fn leaves_out_what_is_under_a_long_directory() {
        let long = "d".repeat(300);
        let file = |path: String, directory| File {
            path,
            directory,
            size: 0,
            modified_ms: 0,
        };
        let files = vec![
            file("x".into(), true),
            file(format!("x/{long}"), true),
            file(format!("x/{long}/y"), true),
            file(format!("x/{long}/y/z.txt"), false),
            file("x/dd.txt".into(), false),
        ];
        assert_eq!(build(&files).unwrap().kept, [0, 4]);
    }

    /// A very deep path costs its length, once: it is left out, and so is what is under it.
    #[test]
    fn a_deep_path_is_cheap() {
        let deep = format!("{}a", "a/".repeat(4 << 20));
        let file = |path: String, directory| File {
            path,
            directory,
            size: 0,
            modified_ms: 0,
        };
        let files = vec![
            file(deep.clone(), true),
            file(format!("{deep}/b"), false),
            file("c".into(), false),
        ];
        let started = std::time::Instant::now();
        assert_eq!(build(&files).unwrap().kept, [2]);
        assert!(started.elapsed() < std::time::Duration::from_secs(5));
    }

    /// A list beyond `MAX_FILES` entries is refused whole.
    #[test]
    fn refuses_too_many_files() {
        let files: Vec<File> = (0..=MAX_FILES)
            .map(|i| File {
                path: format!("{i}"),
                directory: false,
                size: 0,
                modified_ms: 0,
            })
            .collect();
        assert!(build(&files).is_none());
        assert_eq!(build(&files[..MAX_FILES]).unwrap().kept.len(), MAX_FILES);
    }

    /// A guest's list whose name in the first descriptor is `name` (UTF-16, as Windows writes
    /// it), the rest of a list of ours.
    fn guest_list(name: &str) -> Vec<u8> {
        let mut list = build(&sample()).unwrap().list;
        let at = 4 + NAME;
        list[at..at + NAME_UNITS * 2].fill(0);
        for (i, unit) in name.encode_utf16().enumerate() {
            list[at + 2 * i..at + 2 * i + 2].copy_from_slice(&unit.to_le_bytes());
        }
        list
    }

    /// The guest is not trusted: a list with a path that leaves the copied set is refused
    /// whole, as `build` refuses one.
    #[test]
    fn a_guest_list_with_an_escaping_path_is_refused() {
        assert!(parse(&guest_list("Pictures")).is_some());
        for hostile in [
            "",
            "..",
            r"..\..\.bashrc",
            r"\etc\passwd",
            r"a\.\b",
            r"a\\b",
            r"C:\Users\Public\outside.txt",
            "notes.txt:hidden",
        ] {
            assert!(parse(&guest_list(hostile)).is_none(), "{hostile:?}");
        }
    }

    #[test]
    fn refuses_malformed_lists() {
        assert!(parse(&[1, 0, 0, 0]).is_none());
        assert!(parse(&[]).is_none());
    }
}
