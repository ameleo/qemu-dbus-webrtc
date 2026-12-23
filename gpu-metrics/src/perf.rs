// SPDX-License-Identifier: MPL-2.0

//! The busy time of a GPU's engines, from the perf PMU of its driver (perf_event_open(2)).
//!
//! i915 only. Its PMU counts, in nanoseconds, the time each engine is busy, for every process
//! and VM (drivers/gpu/drm/i915/i915_pmu.c); counting system-wide takes `CAP_PERFMON`.

use std::fs::File;
use std::io::Read;
use std::os::fd::FromRawFd;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result, bail};

use crate::card::{Card, entries, name, text};

/// `struct perf_event_attr` as first published (`PERF_ATTR_SIZE_VER0`, linux/perf_event.h),
/// which every kernel takes.
#[repr(C)]
#[derive(Default)]
struct Attr {
    kind: u32,
    size: u32,
    config: u64,
    sample_period: u64,
    sample_type: u64,
    read_format: u64,
    flags: u64,
    wakeup_events: u32,
    bp_type: u32,
    config1: u64,
}

const _: () = assert!(size_of::<Attr>() == 64);

/// `PERF_FLAG_FD_CLOEXEC` (linux/perf_event.h).
const FD_CLOEXEC: libc::c_ulong = 1 << 3;

/// An engine's busy time, counted from when it was opened.
pub struct Engine {
    /// As i915 names it: `rcs0`, `vcs1`, ….
    pub name: String,
    counter: File,
    /// The largest time read, in nanoseconds.
    shown: i64,
}

/// The counters of `card`'s engines, from the PMUs in `pmus`: none for another driver than i915.
pub fn open(pmus: &Path, card: &Card) -> Result<Vec<Engine>> {
    if card.driver != "i915" {
        return Ok(Vec::new());
    }
    let pmu = pmu(pmus, &card.address);
    let kind = text(&pmu.join("type"))
        .and_then(|kind| kind.parse().ok())
        .with_context(|| format!("reading the PMU {}", pmu.display()))?;
    let cpu = text(&pmu.join("cpumask")).map_or(Some(0), |mask| first_cpu(&mask));
    let cpu = cpu.with_context(|| format!("reading the CPU of {}", pmu.display()))?;
    busy_events(&pmu)?
        .into_iter()
        .map(|(name, config)| {
            let counter =
                counter(kind, config, cpu).with_context(|| format!("counting {name}-busy"))?;
            Ok(Engine {
                name,
                counter,
                shown: 0,
            })
        })
        .collect()
}

/// The PMU of the i915 GPU at the PCI address `address`: `i915` for the integrated one, always
/// at 0000:00:02.0, the address in the name for the others (`i915_pmu_register`).
fn pmu(pmus: &Path, address: &str) -> PathBuf {
    pmus.join(if address == "0000:00:02.0" {
        "i915".to_owned()
    } else {
        format!("i915_{}", address.replace(':', "_"))
    })
}

/// The first CPU of a sysfs list (`0`, `2-5`, `1,3`): the one that counts for the whole system.
fn first_cpu(mask: &str) -> Option<i32> {
    mask.split([',', '-']).next()?.parse().ok()
}

/// The `<engine>-busy` events of `pmu`: each engine with its event's configuration.
fn busy_events(pmu: &Path) -> Result<Vec<(String, u64)>> {
    let mut events = Vec::new();
    for path in entries(&pmu.join("events")) {
        let event = name(&path);
        let Some(engine) = event.strip_suffix("-busy") else {
            continue;
        };
        let config = text(&path)
            .and_then(|text| u64::from_str_radix(text.strip_prefix("config=0x")?, 16).ok())
            .with_context(|| format!("reading the event {}", path.display()))?;
        events.push((engine.to_owned(), config));
    }
    Ok(events)
}

/// A system-wide counter of an event.
fn counter(kind: u32, config: u64, cpu: i32) -> Result<File> {
    let attr = Attr {
        kind,
        size: size_of::<Attr>() as u32,
        config,
        ..Attr::default()
    };
    // SAFETY: `attr` is a valid perf_event_attr of the size it gives, which the kernel reads
    // during the call. The process is -1 (every one), the group -1 (none).
    let fd = unsafe {
        libc::syscall(
            libc::SYS_perf_event_open,
            &raw const attr,
            -1 as libc::pid_t,
            cpu,
            -1 as libc::c_int,
            FD_CLOEXEC,
        )
    };
    if fd < 0 {
        return Err(std::io::Error::last_os_error()).context("perf_event_open");
    }
    // SAFETY: the kernel just returned this descriptor, which nothing else owns.
    Ok(unsafe { File::from_raw_fd(fd as i32) })
}

impl Engine {
    pub fn busy(&mut self) -> Result<Duration> {
        let mut count = [0; 8];
        let read = (&self.counter)
            .read(&mut count)
            .with_context(|| format!("reading {}-busy", self.name))?;
        // Nothing to read: an event in error.
        if read != count.len() {
            bail!("reading {}-busy: {read} bytes", self.name);
        }
        Ok(self.show(i64::from_ne_bytes(count)))
    }

    /// The time to show for `count`: i915 adds the differences between what the GPU reports, one
    /// of which may be negative, and a counter must not go back.
    fn show(&mut self, count: i64) -> Duration {
        self.shown = self.shown.max(count);
        Duration::from_nanos(self.shown as u64)
    }
}

#[cfg(test)]
impl Engine {
    /// An engine whose counter reads nothing, as an event in error.
    pub fn silent(name: &str) -> Self {
        Self {
            name: name.into(),
            counter: File::open("/dev/null").unwrap(),
            shown: 0,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::card::tests::Tree;

    #[test]
    fn the_pmu_of_a_gpu() {
        let pmu = |address| pmu(Path::new("/p"), address);
        assert_eq!(pmu("0000:00:02.0"), Path::new("/p/i915"));
        assert_eq!(pmu("0000:03:00.0"), Path::new("/p/i915_0000_03_00.0"));
    }

    #[test]
    fn the_cpu_that_counts() {
        assert_eq!(first_cpu("0"), Some(0));
        assert_eq!(first_cpu("2-5"), Some(2));
        assert_eq!(first_cpu("4,6"), Some(4));
        assert_eq!(first_cpu(""), None);
    }

    /// Only the busy times, not their units nor the other events.
    #[test]
    fn the_busy_events() {
        let tree = Tree::new("events");
        tree.file("pmu/events/rcs0-busy", "config=0x0");
        tree.file("pmu/events/rcs0-busy.unit", "ns");
        tree.file("pmu/events/rcs0-wait", "config=0x1");
        tree.file("pmu/events/vcs1-busy", "config=0x2010");
        tree.file("pmu/events/rc6-residency", "config=0x100003");
        let pmu = tree.0.join("pmu");
        assert_eq!(
            busy_events(&pmu).unwrap(),
            [("rcs0".to_owned(), 0), ("vcs1".to_owned(), 0x2010)]
        );
        tree.file("pmu/events/ccs0-busy", "event=0x1");
        assert!(busy_events(&pmu).is_err());
    }

    /// Another driver has no counters here, and that is no error; i915 without its PMU is one.
    #[test]
    fn a_gpu_without_a_known_pmu() {
        let tree = Tree::new("no-pmu");
        let mut card = tree.card();
        assert!(open(&tree.0.join("none"), &card).is_err());
        card.driver = "amdgpu".into();
        assert!(open(&tree.0.join("none"), &card).unwrap().is_empty());
    }

    #[test]
    fn the_time_never_goes_back() {
        let mut engine = Engine::silent("rcs0");
        assert_eq!(engine.show(-5), Duration::ZERO);
        assert_eq!(engine.show(100), Duration::from_nanos(100));
        assert_eq!(engine.show(90), Duration::from_nanos(100));
        assert_eq!(engine.show(120), Duration::from_nanos(120));
        // An event in error reads as an end of file.
        assert!(engine.busy().is_err());
    }
}
