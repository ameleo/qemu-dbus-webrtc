// SPDX-License-Identifier: MPL-2.0

//! The metrics' text, in the OpenMetrics format.

use std::time::Duration;

use prometheus_client::collector::Collector;
use prometheus_client::encoding::{DescriptorEncoder, EncodeMetric};
use prometheus_client::metrics::MetricType;
use prometheus_client::metrics::counter::ConstCounter;
use prometheus_client::metrics::gauge::ConstGauge;
use prometheus_client::registry::{Registry, Unit};

use crate::card::Sensors;
use crate::memory::Region;

/// What was read of a GPU.
#[derive(Debug)]
pub struct Reading {
    pub gpu: String,
    /// Each engine's busy time.
    pub engines: Vec<(String, Duration)>,
    pub memory: Vec<Region>,
    pub sensors: Sensors,
}

/// The metrics of the GPUs, `# EOF` at the end.
pub fn encode(readings: Vec<Reading>) -> String {
    // The server's own prefix: it refuses a metric named otherwise than qdw_gpu_*.
    let mut registry = Registry::with_prefix("qdw_gpu");
    registry.register_collector(Box::new(Readings(readings)));
    let mut text = String::new();
    // Writing to a String does not fail.
    prometheus_client::encoding::text::encode(&mut text, &registry).expect("encoding the metrics");
    text
}

#[derive(Debug)]
struct Readings(Vec<Reading>);

/// A metric: its name, help, unit and type, and the label that tells its samples of one GPU
/// apart.
struct Metric {
    name: &'static str,
    help: &'static str,
    unit: Option<Unit>,
    kind: MetricType,
    label: &'static str,
}

impl Readings {
    /// Encode a metric with the samples `of` each GPU, unless there are none.
    fn metric(
        &self,
        encoder: &mut DescriptorEncoder,
        metric: Metric,
        of: impl Fn(&Reading) -> Vec<(String, f64)>,
    ) -> Result<(), std::fmt::Error> {
        let samples: Vec<_> = self
            .0
            .iter()
            .flat_map(|reading| {
                of(reading).into_iter().map(|(name, value)| {
                    ([("gpu", reading.gpu.clone()), (metric.label, name)], value)
                })
            })
            .collect();
        if samples.is_empty() {
            return Ok(());
        }
        let mut family = encoder.encode_descriptor(
            metric.name,
            metric.help,
            metric.unit.as_ref(),
            metric.kind,
        )?;
        for (labels, value) in samples {
            let sample = family.encode_family(&labels)?;
            match metric.kind {
                MetricType::Counter => ConstCounter::new(value).encode(sample)?,
                _ => ConstGauge::new(value).encode(sample)?,
            }
        }
        Ok(())
    }
}

impl Collector for Readings {
    fn encode(&self, mut encoder: DescriptorEncoder) -> Result<(), std::fmt::Error> {
        let encoder = &mut encoder;
        self.metric(
            encoder,
            Metric {
                name: "engine_busy",
                help: "Time each GPU engine was busy, for all processes and VMs",
                unit: Some(Unit::Seconds),
                kind: MetricType::Counter,
                label: "engine",
            },
            |r| {
                let engines = r.engines.iter();
                engines.map(|(n, t)| (n.clone(), t.as_secs_f64())).collect()
            },
        )?;
        self.metric(
            encoder,
            Metric {
                name: "memory_used",
                help: "GPU local memory in use, by all processes and VMs",
                unit: Some(Unit::Bytes),
                kind: MetricType::Gauge,
                label: "region",
            },
            |r| {
                let regions = r.memory.iter();
                regions.map(|m| (m.name.clone(), m.used as f64)).collect()
            },
        )?;
        self.metric(
            encoder,
            Metric {
                name: "memory_size",
                help: "Size of the GPU local memory",
                unit: Some(Unit::Bytes),
                kind: MetricType::Gauge,
                label: "region",
            },
            |r| {
                let regions = r.memory.iter();
                regions.map(|m| (m.name.clone(), m.size as f64)).collect()
            },
        )?;
        self.metric(
            encoder,
            Metric {
                name: "frequency",
                help: "Actual frequency of the GPU",
                unit: Some(Unit::Other("hertz".into())),
                kind: MetricType::Gauge,
                label: "gt",
            },
            |r| r.sensors.frequencies.clone(),
        )?;
        self.metric(
            encoder,
            Metric {
                name: "idle",
                help: "Time the GPU spent powered down, in RC6",
                unit: Some(Unit::Seconds),
                kind: MetricType::Counter,
                label: "gt",
            },
            |r| r.sensors.idle.clone(),
        )?;
        self.metric(
            encoder,
            Metric {
                name: "temperature",
                help: "Temperature of the GPU",
                unit: Some(Unit::Celsius),
                kind: MetricType::Gauge,
                label: "sensor",
            },
            |r| r.sensors.temperatures.clone(),
        )?;
        self.metric(
            encoder,
            Metric {
                name: "fan_rpm",
                help: "Speed of the GPU's fans, in revolutions per minute",
                unit: None,
                kind: MetricType::Gauge,
                label: "sensor",
            },
            |r| r.sensors.fans.clone(),
        )?;
        self.metric(
            encoder,
            Metric {
                name: "energy",
                help: "Energy the GPU used",
                unit: Some(Unit::Joules),
                kind: MetricType::Counter,
                label: "sensor",
            },
            |r| r.sensors.energy.clone(),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::card::tests::Tree;

    #[test]
    fn the_text() {
        let tree = Tree::new("text");
        let text = encode(vec![Reading {
            gpu: "0000:03:00.0".into(),
            engines: vec![
                ("rcs0".into(), Duration::from_millis(1500)),
                ("vcs0".into(), Duration::ZERO),
            ],
            memory: vec![Region {
                name: "local0".into(),
                size: 6 << 30,
                used: 2 << 30,
            }],
            sensors: tree.card().sensors(),
        }]);
        let gpu = "gpu=\"0000:03:00.0\"";
        for line in [
            "# TYPE qdw_gpu_engine_busy_seconds counter".to_owned(),
            "# UNIT qdw_gpu_engine_busy_seconds seconds".to_owned(),
            format!("qdw_gpu_engine_busy_seconds_total{{{gpu},engine=\"rcs0\"}} 1.5"),
            format!("qdw_gpu_engine_busy_seconds_total{{{gpu},engine=\"vcs0\"}} 0.0"),
            format!("qdw_gpu_memory_used_bytes{{{gpu},region=\"local0\"}} 2147483648.0"),
            format!("qdw_gpu_memory_size_bytes{{{gpu},region=\"local0\"}} 6442450944.0"),
            format!("qdw_gpu_frequency_hertz{{{gpu},gt=\"gt0\"}} 2450000000.0"),
            format!("qdw_gpu_idle_seconds_total{{{gpu},gt=\"gt0\"}} 12345.678"),
            format!("qdw_gpu_temperature_celsius{{{gpu},sensor=\"temp1\"}} 43.0"),
            format!("qdw_gpu_fan_rpm{{{gpu},sensor=\"fan1\"}} 817.0"),
            format!("qdw_gpu_energy_joules_total{{{gpu},sensor=\"card\"}} 343323.077209"),
        ] {
            assert!(text.lines().any(|l| l == line), "{line} not in\n{text}");
        }
        assert!(text.ends_with("# EOF\n"));
    }

    /// A GPU with nothing to read has no metric, and the text is still whole.
    #[test]
    fn nothing_to_read() {
        let reading = Reading {
            gpu: "card0".into(),
            engines: Vec::new(),
            memory: Vec::new(),
            sensors: Sensors::default(),
        };
        assert_eq!(encode(vec![reading]), "# EOF\n");
        assert_eq!(encode(Vec::new()), "# EOF\n");
    }
}
