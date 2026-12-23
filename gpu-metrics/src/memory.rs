// SPDX-License-Identifier: MPL-2.0

//! A GPU's own memory and how much of it is in use, from i915's memory region query
//! (`DRM_I915_QUERY_MEMORY_REGIONS`, drm/i915_drm.h). Without `CAP_PERFMON`, i915 answers that
//! all of it is free.

use std::fs::File;
use std::os::fd::AsRawFd;

use anyhow::{Context, Result, bail};

use crate::card::Card;

const QUERY_MEMORY_REGIONS: u64 = 4;
/// `I915_MEMORY_CLASS_DEVICE`: the GPU's own memory, the only kind whose use i915 tells.
const CLASS_DEVICE: u16 = 1;

/// `struct drm_i915_query`.
#[repr(C)]
struct Query {
    num_items: u32,
    flags: u32,
    items: u64,
}

/// `struct drm_i915_query_item`.
#[repr(C)]
struct Item {
    query: u64,
    length: i32,
    flags: u32,
    data: u64,
}

const _: () = assert!(size_of::<Query>() == 16 && size_of::<Item>() == 24);

/// `DRM_IOCTL_I915_QUERY`: `DRM_IOWR(DRM_COMMAND_BASE + DRM_I915_QUERY, struct drm_i915_query)`.
const IOCTL_QUERY: libc::Ioctl = libc::_IOWR::<Query>(b'd' as u32, 0x40 + 0x39);

/// The size of `struct drm_i915_query_memory_regions` before its regions, and of each region
/// (`struct drm_i915_memory_region_info`), in 64-bit words.
const HEADER: usize = 2;
const REGION: usize = 11;

/// A region of the GPU's own memory.
#[derive(Debug, PartialEq)]
pub struct Region {
    /// `local0`, …: the name i915 gives it in the DRM clients' fdinfo.
    pub name: String,
    pub size: u64,
    pub used: u64,
}

pub struct Memory(File);

impl Memory {
    /// The memory of `card`: none for another driver than i915.
    pub fn open(card: &Card) -> Result<Option<Self>> {
        if card.driver != "i915" {
            return Ok(None);
        }
        let node = card.render_node().context("no render node")?;
        let file = File::open(&node).with_context(|| format!("opening {}", node.display()))?;
        let memory = Self(file);
        // An older kernel does not know the query: said once, here.
        memory.read()?;
        Ok(Some(memory))
    }

    /// The regions of the GPU's own memory: none for an integrated GPU.
    pub fn read(&self) -> Result<Vec<Region>> {
        // Asked without room for it, the kernel gives the answer's length; the header must be
        // zero in the second call.
        let length = self.query(&mut [])?;
        let mut answer = vec![0u64; length.div_ceil(8)];
        self.query(&mut answer)?;
        regions(&answer)
    }

    /// The memory region query, answered in `answer`, or its length only if it is empty.
    fn query(&self, answer: &mut [u64]) -> Result<usize> {
        let mut item = Item {
            query: QUERY_MEMORY_REGIONS,
            length: size_of_val(answer).try_into()?,
            flags: 0,
            data: answer.as_mut_ptr() as u64,
        };
        let mut query = Query {
            num_items: 1,
            flags: 0,
            items: &raw mut item as u64,
        };
        // SAFETY: the kernel reads and writes `query`, the one item it points to, and at most
        // the item's `length` bytes of `answer`, all alive during the call.
        let done = unsafe { libc::ioctl(self.0.as_raw_fd(), IOCTL_QUERY, &raw mut query) };
        if done != 0 {
            return Err(std::io::Error::last_os_error()).context("DRM_IOCTL_I915_QUERY");
        }
        if item.length <= 0 {
            // An item's own error comes in its length.
            let error = std::io::Error::from_raw_os_error(-item.length);
            return Err(error).context("DRM_I915_QUERY_MEMORY_REGIONS");
        }
        Ok(item.length as usize)
    }
}

/// The regions of the GPU's own memory in the kernel's `answer`.
fn regions(answer: &[u64]) -> Result<Vec<Region>> {
    let count = answer.first().map_or(0, |word| low(*word) as usize);
    let Some(words) = answer.get(HEADER..HEADER + count * REGION) else {
        bail!("{count} memory regions in {} words", answer.len());
    };
    Ok(words
        .as_chunks::<REGION>()
        .0
        .iter()
        .filter_map(|region| {
            // The class and the instance, two u16 each in its half of the first u32.
            let pair = low(region[0]).to_ne_bytes();
            let class = u16::from_ne_bytes([pair[0], pair[1]]);
            let instance = u16::from_ne_bytes([pair[2], pair[3]]);
            let (size, free) = (region[1], region[2]);
            (class == CLASS_DEVICE).then(|| Region {
                name: format!("local{instance}"),
                size,
                used: size.saturating_sub(free),
            })
        })
        .collect())
}

/// The u32 at the lower address of `word`.
fn low(word: u64) -> u32 {
    let b = word.to_ne_bytes();
    u32::from_ne_bytes([b[0], b[1], b[2], b[3]])
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Two u32 one after the other in memory.
    fn pair(first: u32, second: u32) -> u64 {
        let mut bytes = [0; 8];
        bytes[..4].copy_from_slice(&first.to_ne_bytes());
        bytes[4..].copy_from_slice(&second.to_ne_bytes());
        u64::from_ne_bytes(bytes)
    }

    fn region(class: u16, instance: u16, size: u64, free: u64) -> [u64; REGION] {
        let mut id = [0; 4];
        id[..2].copy_from_slice(&class.to_ne_bytes());
        id[2..].copy_from_slice(&instance.to_ne_bytes());
        let mut words = [0; REGION];
        words[0] = pair(u32::from_ne_bytes(id), 0);
        words[1] = size;
        words[2] = free;
        words
    }

    #[test]
    fn the_ioctl_number() {
        assert_eq!(IOCTL_QUERY, 0xc010_6479);
    }

    /// The host's memory is left out: i915 does not tell its use.
    #[test]
    fn the_gpu_s_own_memory() {
        let mut answer = vec![pair(2, 0), 0];
        answer.extend(region(0, 0, 16 << 30, 16 << 30));
        answer.extend(region(1, 0, 6 << 30, 4 << 30));
        assert_eq!(
            regions(&answer).unwrap(),
            [Region {
                name: "local0".into(),
                size: 6 << 30,
                used: 2 << 30
            }]
        );
        answer.pop();
        assert!(regions(&answer).is_err());
        assert!(regions(&[]).is_err());
    }
}
