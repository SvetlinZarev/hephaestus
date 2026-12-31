use crate::domain::{Collector, Metric};
use crate::metrics::no_operation::NoOpCollector;
use crate::metrics::util::{Measurement, into_labels, maybe_gauge};
use prometheus::Registry;
use prometheus::core::Desc;
use prometheus::proto::MetricFamily;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use tokio::time::Instant;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Config {
    pub enabled: bool,
}

impl Default for Config {
    fn default() -> Self {
        Self { enabled: true }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SensorKind {
    Temperature,
    Voltage,
    Current,
    Fan,
    Power,
    PowerAverage,
    Energy,
    Humidity,
    Frequency,
}

impl SensorKind {
    const ALL: [Self; 9] = [
        Self::Temperature,
        Self::Voltage,
        Self::Current,
        Self::Fan,
        Self::Power,
        Self::PowerAverage,
        Self::Energy,
        Self::Humidity,
        Self::Frequency,
    ];

    fn descriptor(self) -> (&'static str, &'static str) {
        match self {
            Self::Temperature => (
                "system_hwmon_temperature_celsius",
                "Hardware sensor temperature in degrees Celsius",
            ),
            Self::Voltage => (
                "system_hwmon_voltage_volts",
                "Hardware sensor voltage in volts",
            ),
            Self::Current => (
                "system_hwmon_current_amperes",
                "Hardware sensor current in amperes",
            ),
            Self::Fan => (
                "system_hwmon_fan_rpm",
                "Hardware sensor fan speed in revolutions per minute",
            ),
            Self::Power => ("system_hwmon_power_watts", "Hardware sensor power in watts"),
            Self::PowerAverage => (
                "system_hwmon_power_average_watts",
                "Hardware sensor average power in watts",
            ),
            Self::Energy => (
                "system_hwmon_energy_joules",
                "Hardware sensor energy in joules",
            ),
            Self::Humidity => (
                "system_hwmon_humidity_percent",
                "Hardware sensor relative humidity in percent",
            ),
            Self::Frequency => (
                "system_hwmon_frequency_hertz",
                "Hardware sensor frequency in hertz",
            ),
        }
    }
}

#[derive(Debug, Clone)]
pub struct SensorStats {
    pub chip: String,
    pub chip_name: String,
    pub sensor: String,
    pub label: String,
    pub kind: SensorKind,
    pub value: f64,
}

#[derive(Debug, Clone)]
pub struct HwmonStats {
    pub timestamp: Instant,
    pub sensors: Vec<SensorStats>,
}

pub trait DataSource {
    fn hwmon(&self) -> impl Future<Output = anyhow::Result<HwmonStats>> + Send;
}

#[derive(Clone)]
struct Metrics {
    state: Measurement<HwmonStats>,
    sensors: Vec<(SensorKind, Desc)>,
}

impl Metrics {
    fn new(state: Measurement<HwmonStats>) -> anyhow::Result<Self> {
        let sensors = SensorKind::ALL
            .into_iter()
            .map(|kind| {
                let (name, help) = kind.descriptor();
                Ok((
                    kind,
                    Desc::new(
                        name.into(),
                        help.into(),
                        vec![
                            "chip".into(),
                            "chip_name".into(),
                            "sensor".into(),
                            "label".into(),
                        ],
                        HashMap::new(),
                    )?,
                ))
            })
            .collect::<anyhow::Result<_>>()?;
        Ok(Self { state, sensors })
    }
}

impl prometheus::core::Collector for Metrics {
    fn desc(&self) -> Vec<&Desc> {
        self.sensors.iter().map(|(_, desc)| desc).collect()
    }

    fn collect(&self) -> Vec<MetricFamily> {
        self.state
            .read(|stats| {
                let mut families = Vec::new();
                for sensor in &stats.sensors {
                    if let Some((_, desc)) =
                        self.sensors.iter().find(|(kind, _)| *kind == sensor.kind)
                    {
                        let labels = into_labels(&[
                            ("chip", &sensor.chip),
                            ("chip_name", &sensor.chip_name),
                            ("sensor", &sensor.sensor),
                            ("label", &sensor.label),
                        ]);
                        maybe_gauge(&mut families, desc, &labels, Some(sensor.value));
                    }
                }
                families
            })
            .unwrap_or_default()
    }
}

pub struct Hwmon<T> {
    config: Config,
    data_source: T,
}

impl<T: DataSource> Hwmon<T> {
    pub fn new(config: Config, data_source: T) -> Self {
        Self {
            config,
            data_source,
        }
    }
}

impl<T: DataSource + Send + Sync + 'static> Metric for Hwmon<T> {
    fn register(self, registry: &Registry) -> anyhow::Result<Box<dyn Collector>> {
        if !self.config.enabled {
            return Ok(Box::new(NoOpCollector::new()));
        }

        let collector = HwmonCollector {
            measurement: Measurement::new(),
            data_source: self.data_source,
        };

        registry.register(Box::new(Metrics::new(collector.measurement.clone())?))?;
        Ok(Box::new(collector))
    }
}

struct HwmonCollector<T> {
    measurement: Measurement<HwmonStats>,
    data_source: T,
}

#[async_trait::async_trait]
impl<T: DataSource + Send + Sync + 'static> Collector for HwmonCollector<T> {
    #[tracing::instrument(level = "debug", skip_all)]
    async fn collect(&self) -> anyhow::Result<()> {
        let stats = self
            .data_source
            .hwmon()
            .await
            .inspect_err(
                |e| tracing::error!(error=?e, "Failed to collect hardware monitor statistics"),
            )
            .ok();
        self.measurement
            .update_if(stats, |old, new| old.timestamp < new.timestamp);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::datasource::hwmon::Hwmon as SysfsHwmon;
    use crate::datasource::tests::HardcodedReader;
    use prometheus::TextEncoder;

    #[tokio::test]
    async fn registers_and_exposes_labels_and_clears_stale_readings() {
        let mut reader = HardcodedReader::new();
        for chip in ["hwmon0", "hwmon1"] {
            reader.add_response(format!("/sys/class/hwmon/{chip}/name"), "spd5118");
            reader.add_response(format!("/sys/class/hwmon/{chip}/temp1_input"), "42500");
            reader.add_response(format!("/sys/class/hwmon/{chip}/temp1_label"), "DIMM");
        }
        let registry = Registry::new();
        let collector = Hwmon::new(Config::default(), SysfsHwmon::new(reader))
            .register(&registry)
            .unwrap();
        assert!(registry.gather().is_empty());
        collector.collect().await.unwrap();
        let families = registry.gather();
        assert_eq!(families.len(), 1);
        assert_eq!(families[0].name(), "system_hwmon_temperature_celsius");
        assert_eq!(families[0].get_metric().len(), 2);
        let text = TextEncoder::new().encode_to_string(&families).unwrap();
        for chip in ["hwmon0", "hwmon1"] {
            assert!(text.contains(&format!("chip=\"{chip}\"")));
        }
        assert!(text.contains("chip_name=\"spd5118\""));
        assert!(text.contains("sensor=\"temp1\""));
        assert!(text.contains("label=\"DIMM\""));
        assert!(text.contains("42.5"));
        // Mock readings are exhausted on the second collection.
        collector.collect().await.unwrap();
        assert!(registry.gather().is_empty());
    }

    #[tokio::test]
    async fn disabled_collector_does_not_register_or_read() {
        let registry = Registry::new();
        let collector = Hwmon::new(
            Config { enabled: false },
            SysfsHwmon::new(HardcodedReader::new()),
        )
        .register(&registry)
        .unwrap();
        collector.collect().await.unwrap();
        assert!(registry.gather().is_empty());
    }

    #[tokio::test]
    async fn failed_collection_clears_stale_metrics() {
        use std::sync::atomic::{AtomicBool, Ordering};
        struct Source(AtomicBool);
        impl DataSource for Source {
            async fn hwmon(&self) -> anyhow::Result<HwmonStats> {
                anyhow::ensure!(!self.0.swap(true, Ordering::SeqCst), "read failed");
                Ok(HwmonStats {
                    timestamp: Instant::now(),
                    sensors: vec![SensorStats {
                        chip: "hwmon0".into(),
                        chip_name: "test".into(),
                        sensor: "temp1".into(),
                        label: "temp1".into(),
                        kind: SensorKind::Temperature,
                        value: 42.0,
                    }],
                })
            }
        }
        let registry = Registry::new();
        let collector = Hwmon::new(Config::default(), Source(AtomicBool::new(false)))
            .register(&registry)
            .unwrap();
        collector.collect().await.unwrap();
        assert!(!registry.gather().is_empty());
        collector.collect().await.unwrap();
        assert!(registry.gather().is_empty());
    }
}
