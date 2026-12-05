// SPDX-License-Identifier: MPL-2.0

//! The file list of a file clipboard, as the guest agent gives it (a CLIPRDR_FILELIST): the
//! guest is not trusted. Whatever the bytes, parsing must not panic, and no path it gives may
//! leave the copied set (empty, absolute, on a drive, or through `.` or `..`): the client
//! writes the files where the paths say. A list written by `build` parses back to the files it
//! kept.
//!
//! ```
//! cargo +nightly fuzz run file_list
//! ```

#![no_main]

use libfuzzer_sys::fuzz_target;
use qdw_qemu::files::{build, parse};

/// Whether `path` stays within the copied set, on Windows too: no drive nor stream (`:`).
fn contained(path: &str) -> bool {
    !path.is_empty()
        && !path.contains(':')
        && path
            .split('/')
            .all(|c| !c.is_empty() && c != "." && c != "..")
}

/// The size of a FILEDESCRIPTORW (MS-RDPECLIP 2.2.5.2.3.1).
const DESCRIPTOR: usize = 592;

fuzz_target!(|data: &[u8]| {
    // As the guest sends them, and well formed: the count of the descriptors that fit, so
    // that the fuzzer works on the descriptors rather than on the length.
    let count = data.len() / DESCRIPTOR;
    let mut list = (count as u32).to_le_bytes().to_vec();
    list.extend_from_slice(&data[..count * DESCRIPTOR]);
    check(&list);
    check(data);
});

fn check(list: &[u8]) {
    let Some(files) = parse(list) else {
        return;
    };
    for file in &files {
        assert!(
            contained(&file.path),
            "a path out of the copied set: {:?}",
            file.path
        );
    }
    if let Some(built) = build(&files) {
        let back = parse(&built.list).expect("a list of ours parses");
        assert_eq!(back.len(), built.kept.len());
        for (file, &index) in back.iter().zip(&built.kept) {
            assert_eq!(file.path, files[index].path);
            assert_eq!(file.directory, files[index].directory);
        }
    }
}
