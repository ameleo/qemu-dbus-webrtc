// SPDX-License-Identifier: MPL-2.0

//! The DRM cards in sysfs, and what their files, which any user may read, say of the GPU: its
//! sensors (Documentation/hwmon/sysfs-interface.rst) and, for i915, its GTs.

use std::path::{Path, PathBuf};

/// A GPU's card.
#[derive(Debug, PartialEq)]
pub struct Card {
    /// `/sys/class/drm/card<n>`.
    path: PathBuf,
    /// Its PCI address, or the card's name for a GPU off PCI.
    pub address: String,
    /// The kernel driver's name.
    pub driver: String,
}

/// What a card's files say, each by sensor or GT.
#[derive(Debug, Default, PartialEq)]
pub struct Sensors {
    /// In degrees Celsius.
    pub temperatures: Vec<(String, f64)>,
    /// In revolutions per minute.
    pub fans: Vec<(String, f64)>,
    /// In joules.
    pub energy: Vec<(String, f64)>,
    /// The actual frequency, in hertz (i915).
    pub frequencies: Vec<(String, f64)>,
    /// The time in RC6, the idle state, in seconds (i915).
    pub idle: Vec<(String, f64)>,
}

/// The cards of the DRM class directory `drm` (`card0`, not its connectors nor render nodes),
/// by address.
pub fn cards(drm: &Path) -> Vec<Card> {
    let mut cards: Vec<Card> = entries(drm)
        .into_iter()
        .filter(|path| {
            name(path)
                .strip_prefix("card")
                .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
        })
        .map(|path| {
            let device = path.join("device");
            Card {
                address: target(&device).unwrap_or_else(|| name(&path)),
                driver: target(&device.join("driver")).unwrap_or_default(),
                path,
            }
        })
        .collect();
    cards.sort_by(|a, b| a.address.cmp(&b.address));
    cards
}

impl Card {
    /// The GPU's render node in `/dev/dri`, if it has one.
    pub fn render_node(&self) -> Option<PathBuf> {
        entries(&self.path.join("device/drm"))
            .iter()
            .map(|path| name(path))
            .find(|name| name.starts_with("renderD"))
            .map(|name| Path::new("/dev/dri").join(name))
    }

    pub fn sensors(&self) -> Sensors {
        let mut out = Sensors::default();
        for hwmon in entries(&self.path.join("device/hwmon")) {
            for file in entries(&hwmon) {
                let file_name = name(&file);
                let Some(channel) = file_name.strip_suffix("_input") else {
                    continue;
                };
                // The units of the hwmon ABI: millidegrees, microjoules.
                let (sensors, unit) = if channel.starts_with("temp") {
                    (&mut out.temperatures, 1e3)
                } else if channel.starts_with("fan") {
                    (&mut out.fans, 1.0)
                } else if channel.starts_with("energy") {
                    (&mut out.energy, 1e6)
                } else {
                    continue;
                };
                if let Some(value) = number(&file) {
                    let label = text(&hwmon.join(format!("{channel}_label")));
                    sensors.push((label.unwrap_or_else(|| channel.to_owned()), value / unit));
                }
            }
        }
        for gt in entries(&self.path.join("gt")) {
            if let Some(mhz) = number(&gt.join("rps_act_freq_mhz")) {
                out.frequencies.push((name(&gt), mhz * 1e6));
            }
            if let Some(ms) = number(&gt.join("rc6_residency_ms")) {
                out.idle.push((name(&gt), ms / 1e3));
            }
        }
        out
    }
}

/// What the directory `dir` holds, sorted; nothing if it cannot be read.
pub fn entries(dir: &Path) -> Vec<PathBuf> {
    let mut entries: Vec<PathBuf> = std::fs::read_dir(dir)
        .map(|entries| entries.flatten().map(|entry| entry.path()).collect())
        .unwrap_or_default();
    entries.sort();
    entries
}

/// The last component of `path`.
pub fn name(path: &Path) -> String {
    path.file_name()
        .unwrap_or_default()
        .to_string_lossy()
        .into_owned()
}

/// The last component of what the link `path` points to.
fn target(path: &Path) -> Option<String> {
    std::fs::read_link(path).ok().map(|target| name(&target))
}

pub fn text(path: &Path) -> Option<String> {
    Some(std::fs::read_to_string(path).ok()?.trim().to_owned())
}

fn number(path: &Path) -> Option<f64> {
    // An integer in every file read here.
    Some(text(path)?.parse::<i64>().ok()? as f64)
}

#[cfg(test)]
pub mod tests {
    use super::*;

    /// A sysfs like the one of an Arc A380, in a directory of the test's own.
    pub struct Tree(pub PathBuf);

    impl Tree {
        pub fn new(test: &str) -> Self {
            let root = std::env::temp_dir().join(format!("qdw-gpu-{test}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&root);
            let tree = Self(root);
            let pci = "devices/0000:03:00.0";
            tree.file(&format!("{pci}/hwmon/hwmon3/name"), "i915");
            tree.file(&format!("{pci}/hwmon/hwmon3/temp1_input"), "43000");
            tree.file(&format!("{pci}/hwmon/hwmon3/fan1_input"), "817");
            tree.file(&format!("{pci}/hwmon/hwmon3/energy1_input"), "343323077209");
            tree.file(&format!("{pci}/hwmon/hwmon3/energy1_label"), "card");
            tree.file(&format!("{pci}/hwmon/hwmon3/power1_max"), "55000000");
            tree.file(&format!("{pci}/drm/renderD128/dev"), "226:128");
            tree.file("drivers/i915/module", "");
            tree.file("drm/card0/gt/gt0/rps_act_freq_mhz", "2450");
            tree.file("drm/card0/gt/gt0/rc6_residency_ms", "12345678");
            // Neither a connector nor a render node is a card.
            tree.file("drm/card0-DP-1/status", "disconnected");
            tree.file("drm/renderD128/dev", "226:128");
            let link = std::os::unix::fs::symlink::<PathBuf, PathBuf>;
            link(tree.0.join(pci), tree.0.join("drm/card0/device")).unwrap();
            link(tree.0.join("drivers/i915"), tree.0.join(pci).join("driver")).unwrap();
            tree
        }

        pub fn file(&self, path: &str, text: &str) {
            let path = self.0.join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, format!("{text}\n")).unwrap();
        }

        pub fn card(&self) -> Card {
            let mut cards = cards(&self.0.join("drm"));
            assert_eq!(cards.len(), 1);
            cards.remove(0)
        }
    }

    impl Drop for Tree {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn a_card() {
        let tree = Tree::new("card");
        let card = tree.card();
        assert_eq!(card.address, "0000:03:00.0");
        assert_eq!(card.driver, "i915");
        assert_eq!(
            card.render_node(),
            Some(PathBuf::from("/dev/dri/renderD128"))
        );
        let one = |name: &str, value| vec![(name.to_owned(), value)];
        assert_eq!(
            card.sensors(),
            Sensors {
                temperatures: one("temp1", 43.0),
                fans: one("fan1", 817.0),
                energy: one("card", 343_323.077_209),
                frequencies: one("gt0", 2.45e9),
                idle: one("gt0", 12_345.678),
            }
        );
    }
}
