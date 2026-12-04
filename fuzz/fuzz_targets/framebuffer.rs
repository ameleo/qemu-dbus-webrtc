// SPDX-License-Identifier: MPL-2.0

//! A guest framebuffer copied from QEMU, then updated by rectangles: the sizes and rectangles
//! come from the guest's display. Whatever they are, nothing may panic, and an update may
//! write only within the framebuffer: its memory file keeps its size.
//!
//! ```
//! cargo +nightly fuzz run framebuffer
//! ```

#![no_main]

use libfuzzer_sys::fuzz_target;

#[allow(dead_code)]
#[path = "../../server/src/vms/copied.rs"]
mod copied;

/// A little-endian value of `n` bytes from the front of `data`, small ones mostly.
fn take(data: &mut &[u8], n: usize) -> u32 {
    let (head, rest) = data.split_at(n.min(data.len()));
    *data = rest;
    head.iter()
        .rev()
        .fold(0, |value, &b| (value << 8) | u32::from(b))
}

fuzz_target!(|data: &[u8]| {
    let mut data = data;
    let (width, height, stride) = (take(&mut data, 1), take(&mut data, 1), take(&mut data, 2));
    let pixels = vec![0x5a; 64 * 1024];
    let Ok(copied) = copied::Copied::new(width, height, stride, &pixels) else {
        return;
    };
    let size = u64::from(stride) * u64::from(height);
    let file = std::fs::File::from(copied.fd().unwrap());
    while data.len() >= 4 {
        // Signed and possibly huge, as QEMU's D-Bus display gives them.
        let x = take(&mut data, 4) as i32;
        let y = take(&mut data, 4) as i32;
        let w = take(&mut data, 2) as i32;
        let h = take(&mut data, 2) as i32;
        let update_stride = take(&mut data, 2);
        let _ = copied.update(x, y, w, h, update_stride, &pixels);
        assert_eq!(
            file.metadata().unwrap().len(),
            size,
            "an update grew the framebuffer"
        );
    }
});
