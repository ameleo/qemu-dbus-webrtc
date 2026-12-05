// SPDX-License-Identifier: MPL-2.0

//! A value written in a Linux audit record, such as the user name a client signs in with,
//! before it is authenticated: whatever its bytes, the encoded value must be one field, either
//! quoted printable ASCII without a quote or a space, or hexadecimal that decodes back to it,
//! so that it cannot add fields of its own to the record.
//!
//! ```
//! cargo +nightly fuzz run audit
//! ```

#![no_main]

use libfuzzer_sys::fuzz_target;

#[allow(dead_code)]
#[path = "../../server/src/host/audit.rs"]
mod audit;

/// What audit.rs takes from the rest of the server.
mod vms {
    pub fn normalize(uuid: &str) -> Option<String> {
        Some(uuid.to_ascii_lowercase())
    }
}

fuzz_target!(|data: &[u8]| {
    let encoded = audit::encode(data);
    if let Some(inner) = encoded.strip_prefix('"').and_then(|e| e.strip_suffix('"')) {
        assert!(
            inner
                .bytes()
                .all(|b| (0x21..=0x7e).contains(&b) && b != b'"')
        );
        assert_eq!(inner.as_bytes(), data);
    } else {
        assert!(encoded.len() % 2 == 0);
        assert!(
            encoded
                .bytes()
                .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_lowercase())
        );
        let decoded: Vec<u8> = encoded
            .as_bytes()
            .chunks(2)
            .map(|pair| u8::from_str_radix(std::str::from_utf8(pair).unwrap(), 16).unwrap())
            .collect();
        assert_eq!(decoded, data);
    }
});
