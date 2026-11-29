// SPDX-License-Identifier: MPL-2.0

//! The STUN parsing that the shared UDP port (`network/mux.rs`) runs on every datagram, before
//! any authentication: whatever the bytes, it must not panic.
//!
//! ```
//! cargo +nightly fuzz run stun
//! ```

#![no_main]

use libfuzzer_sys::fuzz_target;

#[allow(dead_code)]
#[path = "../../server/src/network/stun.rs"]
mod stun;

fuzz_target!(|data: &[u8]| {
    let _ = stun::binding(data);
    let _ = stun::check_receiver(data);
    // The transaction from the message itself, so that the attributes get parsed.
    if let Some(id) = data.get(8..20) {
        let id: [u8; 12] = id.try_into().unwrap();
        let _ = stun::mapped_address(data, &id);
    }
});
